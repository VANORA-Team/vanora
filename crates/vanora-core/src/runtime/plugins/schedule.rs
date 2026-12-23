//! Plugin-owned one-shot timers driven by the Durable task scheduler.

use std::{
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use futures_util::{FutureExt, future::BoxFuture};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::PluginManager;
use crate::runtime::storage::durable::{
    Harness, TaskDefinition, TaskFuture, TaskOutcome, TaskRecord, TaskRegistry, TaskRuntime,
    TaskState, now_ms,
};

const KIND: &str = "plugin.schedule";
const RETRY_MS: &[u64] = &[1_000, 5_000, 30_000, 120_000];

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Request {
    Schedule {
        key: String,
        after_ms: u64,
        #[serde(default)]
        payload: Value,
    },
    Cancel {
        key: String,
    },
    List,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Timer {
    plugin: String,
    key: String,
    payload: Value,
    cwd: PathBuf,
    session_id: String,
    due_at_ms: u64,
}

type Deliver =
    Box<dyn Fn(String, Value, PathBuf, String) -> BoxFuture<'static, Result<()>> + Send + Sync>;

pub(crate) struct PluginScheduler {
    harness: Harness,
}

impl PluginScheduler {
    pub(crate) fn open(agent_dir: &Path, manager: &Arc<PluginManager>) -> Result<Arc<Self>> {
        let manager = Arc::downgrade(manager);
        Self::with_delivery(
            agent_dir,
            Box::new(move |plugin, event, cwd, session_id| {
                let manager = manager.upgrade();
                Box::pin(async move {
                    manager
                        .context("plugin manager has stopped")?
                        .deliver_scheduled(&plugin, event, &cwd, &session_id)
                        .await
                })
            }),
        )
    }

    fn with_delivery(agent_dir: &Path, deliver: Deliver) -> Result<Arc<Self>> {
        let mut registry = TaskRegistry::default();
        registry.register(ScheduledTask(deliver))?;
        let path = agent_dir.join("plugin-data").join("schedule.sqlite");
        let harness = Harness::open(path, registry, 5)?;
        Ok(Arc::new(Self { harness }))
    }

    pub(crate) async fn run(self: Arc<Self>, shutdown: watch::Receiver<bool>) -> Result<()> {
        let result = AssertUnwindSafe(self.harness.run_forever(4, shutdown))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(anyhow!("the scheduler panicked")));
        // Nobody waits for the result before the host stops.
        if let Err(error) = &result {
            log::error!("plugin timers are not delivered until the next start: {error:#}");
        }
        result
    }

    pub(crate) async fn request(
        &self,
        plugin: &str,
        request: Value,
        cwd: &Path,
        session_id: &str,
    ) -> Result<Value> {
        let request: Request = serde_json::from_value(request)?;
        let plugin = plugin.to_owned();
        let cwd = cwd.to_owned();
        let session_id = session_id.to_owned();
        let harness = self.harness.clone();
        self.harness
            .store()
            .blocking(move |store| match request {
                Request::Schedule {
                    key,
                    after_ms,
                    payload,
                } => {
                    let due_at_ms = now_ms()
                        .checked_add(after_ms)
                        .context("schedule deadline out of range")?;
                    let input = serde_json::to_value(Timer {
                        plugin: plugin.clone(),
                        key: key.clone(),
                        payload,
                        cwd,
                        session_id,
                        due_at_ms,
                    })?;
                    let id = harness
                        .set_timer(KIND, &plugin, &key, Some((due_at_ms, input)))?
                        .context("timer was not scheduled")?;
                    Ok(json!({"id": id.to_string(), "key": key, "dueAtMs": due_at_ms}))
                }
                Request::Cancel { key } => {
                    let removed = harness.set_timer(KIND, &plugin, &key, None)?;
                    Ok(json!({"cancelled": removed.is_some()}))
                }
                Request::List => {
                    let mut timers = Vec::new();
                    for task in store.timers(KIND, &plugin)? {
                        let checkpoint = task
                            .state
                            .checkpoint()
                            .context("missing timer checkpoint")?;
                        timers.push(json!({
                            "id": task.id.to_string(), "key": task.input["key"],
                            "dueAtMs": checkpoint["dueAtMs"], "payload": task.input["payload"]
                        }));
                    }
                    Ok(Value::Array(timers))
                }
            })
            .await
    }
}

struct ScheduledTask(Deliver);

impl TaskDefinition for ScheduledTask {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn version(&self) -> u32 {
        1
    }

    fn initial_checkpoint(&self, input: &Value) -> Result<Value> {
        Ok(json!({"attempt": 0, "dueAtMs": input["dueAtMs"]}))
    }

    fn run<'a>(&'a self, task: &'a TaskRecord, runtime: &'a TaskRuntime) -> TaskFuture<'a> {
        Box::pin(async move {
            let timer: Timer = serde_json::from_value(task.input.clone())?;
            let attempt = task
                .state
                .checkpoint()
                .and_then(|checkpoint| checkpoint["attempt"].as_u64())
                .context("invalid schedule retry checkpoint")?;
            if runtime.is_cancelled() {
                return self.abort(task, runtime).await;
            }
            let event =
                json!({"id": task.id.to_string(), "key": timer.key, "payload": timer.payload});
            match (self.0)(timer.plugin, event, timer.cwd, timer.session_id).await {
                Ok(()) => Ok(TaskState::Terminal {
                    outcome: TaskOutcome::Completed {
                        result: Value::Null,
                    },
                }),
                Err(error) => {
                    let Some(delay) = RETRY_MS.get(attempt as usize) else {
                        log::warn!("plugin schedule {} exhausted retries: {error:#}", task.id);
                        return Err(error);
                    };
                    let due = now_ms() + delay;
                    Ok(TaskState::Sleeping {
                        checkpoint: json!({"attempt": attempt + 1, "dueAtMs": due}),
                        until_ms: Some(due),
                        signals: Vec::new(),
                    })
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{Notify, mpsc};

    #[tokio::test]
    async fn only_the_owners_latest_timer_survives_reopen_and_cancellation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cwd = dir.path();
        let (sent, mut received) = mpsc::unbounded_channel();
        let open = || {
            let sent = sent.clone();
            PluginScheduler::with_delivery(
                cwd,
                Box::new(move |plugin, event, path, session| {
                    sent.send((plugin, event, path, session)).unwrap();
                    Box::pin(async { Ok(()) })
                }),
            )
        };
        let scheduler = open()?;
        let schedule =
            |n| json!({"action":"schedule", "key":"sync", "afterMs":60_000, "payload":n});
        scheduler.request("a", schedule(1), cwd, "old").await?;
        scheduler.request("b", schedule(2), cwd, "other").await?;
        let latest = scheduler.request("a", schedule(3), cwd, "new").await?;
        drop(scheduler);

        let scheduler = open()?;
        let list = json!({"action":"list"});
        assert_eq!(
            scheduler.request("a", list.clone(), cwd, "viewer").await?,
            json!([{
                "key":"sync", "payload":3, "id":latest["id"], "dueAtMs":latest["dueAtMs"]
            }])
        );
        let store = scheduler.harness.store();
        store.wake_ready_tasks(u64::MAX)?;
        for cancelled in [true, false] {
            let request = json!({"action":"cancel", "key":"sync"});
            assert_eq!(
                scheduler.request("b", request, cwd, "other").await?["cancelled"],
                cancelled
            );
        }
        scheduler.harness.run_until_idle(1).await?;
        let event = json!({"id": latest["id"], "key":"sync", "payload":3});
        assert_eq!(
            received.try_recv()?,
            ("a".to_owned(), event, cwd.to_owned(), "new".to_owned())
        );
        assert!(received.try_recv().is_err());
        assert_eq!(
            scheduler.request("a", list, cwd, "viewer").await?,
            json!([])
        );
        scheduler.request("a", schedule(4), cwd, "next").await?;
        assert_eq!(store.tasks(None)?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn rearming_at_the_same_deadline_wins_over_an_inflight_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (sent, mut received) = mpsc::unbounded_channel();
        let finish = Arc::new(Notify::new());
        let gate = finish.clone();
        let scheduler = PluginScheduler::with_delivery(
            dir.path(),
            Box::new(move |_, event, _, _| {
                let first = event["payload"] == 1;
                sent.send(event).unwrap();
                let gate = gate.clone();
                Box::pin(async move {
                    if first {
                        gate.notified().await;
                        anyhow::bail!("delivery failed");
                    }
                    Ok(())
                })
            }),
        )?;
        let schedule = json!({"action":"schedule", "key":"job", "afterMs":0, "payload":1});
        let first = scheduler
            .request("owner", schedule, dir.path(), "s")
            .await?;
        let harness = &scheduler.harness;
        let (run, replacement) = tokio::join!(harness.run_until_idle(1), async {
            assert_eq!(received.recv().await.unwrap()["id"], first["id"]);
            // Reuse the exact stored deadline without relying on wall-clock resolution.
            let mut task = harness.store().tasks(None).unwrap().pop().unwrap();
            task.input["payload"] = json!(2);
            let deadline = first["dueAtMs"].as_u64().unwrap();
            let replacement = harness
                .set_timer(KIND, "owner", "job", Some((deadline, task.input)))
                .unwrap()
                .unwrap();
            finish.notify_one();
            replacement.to_string()
        });
        run?;
        assert_ne!(first["id"], replacement);
        assert_eq!(
            received.try_recv()?,
            json!({"key":"job", "payload":2, "id":replacement})
        );
        assert_eq!(harness.store().wake_ready_tasks(u64::MAX)?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn retries_keep_the_event_id_and_stop_across_restarts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cwd = dir.path();
        let (sent, mut received) = mpsc::unbounded_channel();
        let mut schedule = Value::Null;
        for attempt in 0..=RETRY_MS.len() {
            let (stop, shutdown) = watch::channel(false);
            let sent = sent.clone();
            let scheduler = PluginScheduler::with_delivery(
                cwd,
                Box::new(move |_, event, _, _| {
                    sent.send(event).unwrap();
                    stop.send_replace(true);
                    Box::pin(async { anyhow::bail!("unavailable") })
                }),
            )?;
            let list = json!({"action":"list"});
            if attempt == 0 {
                let request = json!({"action":"schedule", "key":"job", "afterMs":0});
                schedule = scheduler.request("owner", request, cwd, "s").await?;
            } else {
                let timers = scheduler.request("owner", list.clone(), cwd, "s").await?;
                assert_eq!(timers[0], schedule);
            }
            let due = schedule["dueAtMs"].as_u64().unwrap();
            let store = scheduler.harness.store();
            assert_eq!(store.wake_ready_tasks(due - 1)?, 0);
            assert_eq!(store.wake_ready_tasks(due)?, 1);
            scheduler.clone().run(shutdown).await?;
            assert_eq!(received.try_recv()?["id"], schedule["id"]);
            let timers = scheduler.request("owner", list, cwd, "s").await?;
            if attempt == RETRY_MS.len() {
                assert_eq!(timers, json!([]));
            } else {
                assert_eq!(timers[0]["id"], schedule["id"]);
                assert!(timers[0]["dueAtMs"].as_u64().unwrap() > due);
                schedule = timers[0].clone();
            }
        }
        Ok(())
    }
}
