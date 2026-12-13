//! Long-lived tool-list subscriptions on stateless connections.

use super::*;
use tokio::sync::mpsc;

const RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];

enum Event {
    Other,
    Acknowledged,
    Changed,
    Declined,
    Ended,
    Ignore,
}

fn event(message: &Value, id: u64) -> Event {
    if message["jsonrpc"] != "2.0" {
        return Event::Other;
    }
    let params = &message["params"];
    match message["method"].as_str() {
        None if jsonrpc_id_matches(message.get("id"), id) => Event::Ended,
        Some("notifications/cancelled") if jsonrpc_id_matches(params.get("requestId"), id) => {
            Event::Ended
        }
        Some(
            method @ ("notifications/subscriptions/acknowledged"
            | "notifications/tools/list_changed"),
        ) => {
            if !jsonrpc_id_matches(
                params["_meta"].get("io.modelcontextprotocol/subscriptionId"),
                id,
            ) {
                return Event::Ignore;
            }
            if method == "notifications/tools/list_changed" {
                Event::Changed
            } else if params["notifications"]["toolsListChanged"] == true {
                Event::Acknowledged
            } else {
                Event::Declined
            }
        }
        _ => Event::Other,
    }
}

fn listen(id: u64) -> Value {
    let mut params = json!({"notifications":{"toolsListChanged":true}});
    stateless::add_metadata(&mut params);
    json!({"jsonrpc":"2.0","id":id,"method":"subscriptions/listen","params":params})
}

#[derive(Default)]
struct Retry {
    attempts: usize,
}

impl Retry {
    fn delay(&mut self, started: Instant) -> Option<Duration> {
        if started.elapsed() > RETRIES[2] {
            self.attempts = 0;
        }
        let delay = *RETRIES.get(self.attempts)?;
        self.attempts += 1;
        Some(delay)
    }
}

impl McpHttpClient {
    pub(super) async fn follow_tools(self) {
        let mut retry = Retry::default();
        loop {
            let started = Instant::now();
            let id = self.next_id();
            let result = self.listen_once(id, retry.attempts > 0).await;
            if matches!(result, Ok(false)) || self.closed.load(Ordering::Acquire) {
                return;
            }
            let Some(delay) = retry.delay(started) else {
                self.push_log(format!(
                    "MCP server {:?} ended its tool subscription repeatedly",
                    self.server_name
                ));
                return;
            };
            if let Err(error) = result {
                self.push_stream_error(&error);
                if error.is::<McpAuthRequiredError>() {
                    return;
                }
            }
            tokio::time::sleep(delay).await;
        }
    }

    /// Return false if the server explicitly declined this notification type.
    async fn listen_once(&self, id: u64, reopened: bool) -> Result<bool> {
        let mut retry = true;
        let message = listen(id);
        let mut response = timeout(self.timeout, async {
            match self.send_post(&message, Some(id)).await {
                Err(error)
                    if error.is::<McpAuthRequiredError>() && self.auth_provider.is_some() =>
                {
                    self.refresh_provider_auth().await?;
                    self.send_post(&message, Some(id)).await
                }
                result => result,
            }
        })
        .await
        .context("MCP tool subscription timed out")??;
        if response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .is_none_or(|mime| !mime.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            bail!("MCP subscriptions/listen expected a text/event-stream response");
        }
        let mut acknowledged = false;
        consume_sse(
            &mut response,
            &mut SseCursor::default(),
            Some((&self.state.stream_notify, &self.state.stream_closed)),
            |message| {
                match event(&message, id) {
                    Event::Declined => {
                        retry = false;
                        return Ok(true);
                    }
                    Event::Ended => return Ok(true),
                    Event::Acknowledged => {
                        acknowledged = true;
                        // A list change may have occurred while disconnected.
                        if reopened {
                            self.state.tools_changed.store(true, Ordering::Release);
                        }
                    }
                    Event::Changed if acknowledged => {
                        self.state.tools_changed.store(true, Ordering::Release)
                    }
                    _ => {}
                }
                Ok(false)
            },
        )
        .await?;
        Ok(retry)
    }
}

pub(super) struct StdioSubscription {
    incoming: mpsc::Receiver<Result<Value>>,
    worker: tokio::task::JoinHandle<()>,
}

impl Drop for StdioSubscription {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl StdioSubscription {
    pub(super) async fn next(&mut self) -> Result<Value> {
        self.incoming
            .recv()
            .await
            .context("MCP server closed stdout before replying")?
    }
}

impl McpStdioClient {
    pub(super) async fn follow_tools(&mut self) -> Result<()> {
        let mut stdout = self.stdout.take().context("missing MCP stdout")?;
        let mut id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        self.notify_message(&listen(id)).await?;
        let next = Arc::clone(&self.next_request_id);
        let stdin = Arc::clone(&self.stdin);
        let changed = Arc::clone(&self.tools_changed);
        let poisoned = Arc::clone(&self.poisoned);
        let request_timeout = self.timeout;
        // One reader owns stdout even while no foreground request is active.
        // Its bounded queue cannot accumulate arbitrary unsolicited messages.
        let (outgoing, incoming) = mpsc::channel(1);
        let worker = tokio::spawn(async move {
            let mut acknowledged = false;
            let mut retry = Retry::default();
            let mut started = Instant::now();
            let mut reopen = None;
            loop {
                // Keep a partially read frame alive when the retry timer fires.
                let frame = Self::read_frame(&mut stdout);
                tokio::pin!(frame);
                let result = if let Some(deadline) = reopen {
                    tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => {
                            reopen = None;
                            id = next.fetch_add(1, Ordering::Relaxed);
                            started = Instant::now();
                            if !matches!(timeout(request_timeout, Self::write_frame(&stdin, &listen(id))).await,Ok(Ok(()))) {
                                poisoned.store(true, Ordering::Release);
                                return;
                            }
                            frame.await
                        }
                        result = &mut frame => result,
                    }
                } else {
                    frame.await
                };
                let message = match result {
                    Ok(message) => message,
                    Err(error) => {
                        poisoned.store(true, Ordering::Release);
                        let _ = outgoing.send(Err(error)).await;
                        return;
                    }
                };
                match event(&message, id) {
                    Event::Other => {
                        if outgoing.send(Ok(message)).await.is_err() {
                            return;
                        }
                    }
                    Event::Acknowledged => {
                        acknowledged = true;
                        if retry.attempts > 0 {
                            changed.store(true, Ordering::Release);
                        }
                    }
                    Event::Changed if acknowledged => changed.store(true, Ordering::Release),
                    Event::Declined => {
                        acknowledged = false;
                        let _ = timeout(
                            request_timeout,
                            Self::write_frame(
                                &stdin,
                                &cancelled_notification(id, "tool changes unavailable"),
                            ),
                        )
                        .await;
                        id = 0;
                    }
                    Event::Ended => {
                        acknowledged = false;
                        reopen = retry.delay(started).map(|delay| Instant::now() + delay);
                    }
                    _ => {}
                }
            }
        });
        self.subscription = Some(StdioSubscription { incoming, worker });
        Ok(())
    }
}
