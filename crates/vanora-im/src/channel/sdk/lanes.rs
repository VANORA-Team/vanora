//! Per-chat ordering for inbound records that wait on slow work.

use std::collections::{HashMap, VecDeque};

use tokio::{
    sync::mpsc,
    task::{self, JoinHandle, JoinSet},
};

use crate::channel::protocol::{AdapterNotice, AdapterRecord, ChatRef, NoticeLevel};

/// The lane of a chat: its id and thread, which is how the bridge keys a
/// chat binding.
pub fn lane_key(chat: &ChatRef) -> String {
    format!(
        "{}\u{1f}{}",
        chat.id,
        chat.thread_id.as_deref().unwrap_or_default()
    )
}

/// Delivers inbound records in the order their work was queued, separately
/// for each lane.
///
/// The bridge relies on the records of one chat arriving in platform order,
/// but nothing orders different chats. Queuing a message's attachment
/// download on its chat's lane keeps that order, while a large download in
/// one chat no longer holds up the records of every other chat.
///
/// Queuing never waits. One task writes the records to `out`; it ends once
/// every clone of the lanes is dropped and the queued work is delivered.
#[derive(Clone, Debug)]
pub struct ChatLanes {
    work: mpsc::UnboundedSender<(String, Work)>,
}

#[derive(Debug)]
enum Work {
    Ready(Vec<AdapterRecord>),
    Pending(JoinHandle<Vec<AdapterRecord>>),
}

impl ChatLanes {
    /// Start the task that writes finished records to `out`. Call it inside a
    /// tokio runtime.
    pub fn new<T>(out: mpsc::Sender<T>) -> Self
    where
        T: From<AdapterRecord> + Send + 'static,
    {
        let (work, queued) = mpsc::unbounded_channel();
        tokio::spawn(forward(queued, out));
        Self { work }
    }

    /// Queue records that are ready, behind the unfinished work of `key`.
    pub fn push_ready(&self, key: String, records: Vec<AdapterRecord>) {
        // The forwarder only stops once the output is closed, and then
        // nothing is left to deliver to.
        let _ = self.work.send((key, Work::Ready(records)));
    }

    /// Queue the records a running task will produce, behind the unfinished
    /// work of `key`.
    pub fn push(&self, key: String, task: JoinHandle<Vec<AdapterRecord>>) {
        let _ = self.work.send((key, Work::Pending(task)));
    }
}

/// The queued work of one lane.
#[derive(Debug, Default)]
struct Lane {
    queue: VecDeque<Work>,
    /// The lane's first task is still running.
    waiting: bool,
}

/// Lanes that wait on a running task, by the task that waits for it.
type Waiters = JoinSet<(String, Vec<AdapterRecord>)>;

async fn forward<T>(mut queued: mpsc::UnboundedReceiver<(String, Work)>, out: mpsc::Sender<T>)
where
    T: From<AdapterRecord> + Send + 'static,
{
    let mut lanes: HashMap<String, Lane> = HashMap::new();
    let mut waiters = Waiters::new();
    let mut waiting_lanes: HashMap<task::Id, String> = HashMap::new();
    let mut receiving = true;
    loop {
        // Lanes without a running task are always drained, so once nothing
        // is waiting every queued record has been written.
        if !receiving && waiters.is_empty() {
            return;
        }
        tokio::select! {
            item = queued.recv(), if receiving => {
                let Some((key, work)) = item else {
                    receiving = false;
                    continue;
                };
                let lane = lanes.entry(key.clone()).or_default();
                lane.queue.push_back(work);
                if !lane.waiting
                    && !advance(&key, &mut lanes, &mut waiters, &mut waiting_lanes, &out).await
                {
                    return;
                }
            }
            Some(finished) = waiters.join_next_with_id() => {
                let (id, key, records) = match finished {
                    Ok((id, (key, records))) => (id, key, records),
                    // The waiter only awaits a join handle; this happens when
                    // the runtime shuts down.
                    Err(error) => {
                        let Some(key) = waiting_lanes.remove(&error.id()) else {
                            continue;
                        };
                        (error.id(), key, vec![task_failed(&error)])
                    }
                };
                waiting_lanes.remove(&id);
                if let Some(lane) = lanes.get_mut(&key) {
                    lane.waiting = false;
                }
                if !send(&out, records).await
                    || !advance(&key, &mut lanes, &mut waiters, &mut waiting_lanes, &out).await
                {
                    return;
                }
            }
        }
    }
}

/// Write the ready records at the front of `key`'s lane and start waiting on
/// its first unfinished task. Returns false once `out` is closed.
async fn advance<T>(
    key: &str,
    lanes: &mut HashMap<String, Lane>,
    waiters: &mut Waiters,
    waiting_lanes: &mut HashMap<task::Id, String>,
    out: &mpsc::Sender<T>,
) -> bool
where
    T: From<AdapterRecord> + Send + 'static,
{
    loop {
        let Some(lane) = lanes.get_mut(key) else {
            return true;
        };
        match lane.queue.pop_front() {
            None => {
                lanes.remove(key);
                return true;
            }
            Some(Work::Ready(records)) => {
                if !send(out, records).await {
                    return false;
                }
            }
            Some(Work::Pending(task)) => {
                lane.waiting = true;
                let owned = key.to_owned();
                let waiter = waiters.spawn(async move {
                    let records = task.await.unwrap_or_else(|error| vec![task_failed(&error)]);
                    (owned, records)
                });
                waiting_lanes.insert(waiter.id(), key.to_owned());
                return true;
            }
        }
    }
}

async fn send<T>(out: &mpsc::Sender<T>, records: Vec<AdapterRecord>) -> bool
where
    T: From<AdapterRecord>,
{
    for record in records {
        if out.send(T::from(record)).await.is_err() {
            return false;
        }
    }
    true
}

fn task_failed(error: &task::JoinError) -> AdapterRecord {
    AdapterRecord::Notice(AdapterNotice {
        level: NoticeLevel::Warn,
        message: format!("an inbound task failed: {error}"),
        chat: None,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::{sleep, timeout};

    use super::*;

    fn notice(message: &str) -> AdapterRecord {
        AdapterRecord::Notice(AdapterNotice {
            level: NoticeLevel::Info,
            message: message.into(),
            chat: None,
        })
    }

    async fn next(records: &mut mpsc::Receiver<AdapterRecord>) -> String {
        match timeout(Duration::from_secs(5), records.recv())
            .await
            .expect("a record in time")
            .expect("the lanes keep running")
        {
            AdapterRecord::Notice(notice) => notice.message,
            other => panic!("unexpected record {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_slow_task_holds_up_only_its_own_chat() {
        let (out, mut records) = mpsc::channel(16);
        let lanes = ChatLanes::new(out);
        lanes.push(
            "a".into(),
            tokio::spawn(async {
                sleep(Duration::from_millis(300)).await;
                vec![notice("a1")]
            }),
        );
        lanes.push_ready("a".into(), vec![notice("a2")]);
        lanes.push_ready("b".into(), vec![notice("b1")]);
        lanes.push(
            "b".into(),
            tokio::spawn(async { vec![notice("b2"), notice("b3")] }),
        );

        assert_eq!(next(&mut records).await, "b1");
        assert_eq!(next(&mut records).await, "b2");
        assert_eq!(next(&mut records).await, "b3");
        assert_eq!(next(&mut records).await, "a1");
        assert_eq!(next(&mut records).await, "a2");
    }

    async fn failing_download() -> Vec<AdapterRecord> {
        panic!("download failed")
    }

    #[tokio::test]
    async fn a_failed_task_becomes_a_notice_and_the_lane_continues() {
        let (out, mut records) = mpsc::channel(16);
        let lanes = ChatLanes::new(out);
        lanes.push("a".into(), tokio::spawn(failing_download()));
        lanes.push_ready("a".into(), vec![notice("after")]);
        assert!(next(&mut records).await.contains("inbound task failed"));
        assert_eq!(next(&mut records).await, "after");
    }

    #[test]
    fn lane_keys_include_the_thread() {
        let chat = |thread: Option<&str>| ChatRef {
            id: "c".into(),
            thread_id: thread.map(str::to_owned),
            kind: Default::default(),
            title: None,
        };
        assert_ne!(lane_key(&chat(None)), lane_key(&chat(Some("t"))));
        assert_eq!(lane_key(&chat(Some("t"))), lane_key(&chat(Some("t"))));
    }
}
