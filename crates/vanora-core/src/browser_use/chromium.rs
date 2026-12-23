//! Chromium automation through its inherited, private CDP pipe.

mod input;
mod process;
mod transport;

use std::{collections::HashMap, ffi::OsString, time::Duration};

use crate::protocol::browser_use::{
    Delivery, Element, Engine, ErrorCode, Failure, LaunchOptions, Reply, Request, Snapshot, Tab,
};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

use crate::browser_use::{
    NAVIGATION_TIMEOUT, NavigationPolicy, finish_open, is_controllable_url, must_leave_page,
    navigation_failure, profile::Profile, validate_landing_url, validate_navigation_url,
};

use self::{process::Process, transport::Cdp};

const MAX_ELEMENTS: usize = 256;
const TEXT_LIMIT: usize = 16 * 1024;

pub(crate) struct Chromium {
    cdp: Option<Cdp>,
    process: Process,
    _profile: Option<Profile>,
    version: String,
    policy: NavigationPolicy,
    tabs: HashMap<String, AttachedTab>,
    next_snapshot: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Document {
    frame: String,
    loader: String,
    url: String,
    generation: u64,
}

#[derive(Clone)]
struct ElementHandle {
    node: u64,
    document: Document,
}

struct AttachedTab {
    session: String,
    elements: HashMap<String, ElementHandle>,
}

impl Chromium {
    pub(crate) async fn launch(
        options: &LaunchOptions,
        policy: NavigationPolicy,
    ) -> Result<Self, Failure> {
        let path = process::find_chromium(options.browser_path.as_deref()).ok_or_else(|| {
            Failure::new(
                ErrorCode::LaunchFailed,
                "Install Chrome or Chromium, or configure its executable path.",
            )
        })?;
        let profile = Profile::create(Engine::Chromium).map_err(|error| {
            Failure::new(
                ErrorCode::LaunchFailed,
                format!("Could not create the Chromium profile: {error}"),
            )
        })?;
        let mut data_dir = OsString::from("--user-data-dir=");
        data_dir.push(profile.path().join("data"));
        let mut args = vec![
            data_dir,
            "--remote-debugging-pipe".into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--disable-background-networking".into(),
            "--disable-component-update".into(),
            "--disable-sync".into(),
            "--disable-breakpad".into(),
            "--disable-crash-reporter".into(),
        ];
        if options.headless {
            args.push("--headless".into());
        }
        args.push("about:blank".into());
        let launched = process::launch(&path, &args, profile.owner()).map_err(|error| {
            Failure::new(
                ErrorCode::LaunchFailed,
                format!("Could not start Chromium: {error}"),
            )
        })?;
        let mut browser = Self {
            cdp: Some(Cdp::new(launched.read, launched.write)),
            process: launched.process,
            _profile: Some(profile),
            version: String::new(),
            policy,
            tabs: HashMap::new(),
            next_snapshot: 0,
        };
        let version = browser
            .cdp()
            .query(
                None,
                "Browser.getVersion",
                json!({}),
                ErrorCode::LaunchFailed,
            )
            .await
            .map_err(|failure| {
                Failure::new(
                    ErrorCode::LaunchFailed,
                    format!(
                        "Chromium could not establish its debugging pipe: {}",
                        failure.message
                    ),
                )
            })?;
        browser.version = required_string(&version, "product")?.to_owned();
        browser
            .cdp()
            .query(
                None,
                "Browser.setDownloadBehavior",
                download_behavior_params(),
                ErrorCode::LaunchFailed,
            )
            .await?;
        Ok(browser)
    }

    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    pub(crate) fn is_running(&mut self) -> bool {
        self.cdp.is_some() && self.process.is_running()
    }

    pub(crate) async fn stop(&mut self) -> Result<(), Failure> {
        if let Some(mut cdp) = self.cdp.take() {
            let closed = timeout(
                Duration::from_secs(2),
                cdp.action(None, "Browser.close", json!({}), ErrorCode::Disconnected),
            )
            .await;
            drop(cdp);
            if matches!(closed, Ok(Ok(_))) {
                let deadline = Instant::now() + Duration::from_millis(500);
                while self.process.is_running() && Instant::now() < deadline {
                    sleep(Duration::from_millis(20)).await;
                }
            }
        }
        self.process.terminate().map_err(|error| {
            Failure::new(
                ErrorCode::Disconnected,
                format!("Could not close the Chromium process tree: {error}"),
            )
        })?;
        if let Some(profile) = self._profile.take() {
            profile.close().map_err(|error| {
                Failure::new(
                    ErrorCode::Disconnected,
                    format!("Could not remove the managed Chromium profile: {error}"),
                )
            })?;
        }
        Ok(())
    }

    pub(crate) async fn execute(&mut self, request: Request) -> Result<Reply, Failure> {
        if !self.is_running() {
            return Err(Failure::new(
                ErrorCode::Disconnected,
                "Chromium has exited.",
            ));
        }
        match request {
            Request::Tabs => self.tabs().await,
            Request::Open { url } => self.open(&url).await,
            Request::Navigate { tab_id, url } => self.navigate(&tab_id, &url).await,
            Request::Close { tab_id } => self.close(&tab_id).await,
            Request::Snapshot { tab_id } => self.snapshot(&tab_id).await,
            Request::Screenshot { tab_id } => self.screenshot(&tab_id).await,
            Request::Click {
                tab_id,
                element_ref,
            } => self.click(&tab_id, &element_ref).await,
            Request::Fill {
                tab_id,
                element_ref,
                text,
            } => self.fill(&tab_id, &element_ref, &text).await,
            Request::Press { tab_id, key } => self.press(&tab_id, &key).await,
            Request::Scroll {
                tab_id,
                delta_x,
                delta_y,
            } => self.scroll(&tab_id, delta_x, delta_y).await,
        }
    }

    fn cdp(&mut self) -> &mut Cdp {
        self.cdp.as_mut().expect("active Chromium session")
    }

    async fn targets(&mut self) -> Result<Vec<Value>, Failure> {
        let mut result = self
            .cdp()
            .query(
                None,
                "Target.getTargets",
                json!({}),
                ErrorCode::TargetChanged,
            )
            .await?;
        result
            .get_mut("targetInfos")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .ok_or_else(invalid_response)
    }

    async fn tabs(&mut self) -> Result<Reply, Failure> {
        let targets = self.targets().await?;
        let policy = self.policy;
        let mut tabs = Vec::new();
        for target in &targets {
            let Some(tab) = tab_from_target(target, policy) else {
                continue;
            };
            match validate_landing_url(&tab.url, policy).await {
                Ok(()) => tabs.push(tab),
                Err(error)
                    if matches!(
                        error.code,
                        ErrorCode::PermissionDenied | ErrorCode::TargetChanged
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Reply::Tabs { tabs })
    }

    async fn tab(&mut self, tab_id: &str) -> Result<Tab, Failure> {
        let result = self
            .cdp()
            .query(
                None,
                "Target.getTargetInfo",
                json!({"targetId": tab_id}),
                ErrorCode::TargetChanged,
            )
            .await?;
        let tab = parse_page_target(&result["targetInfo"], self.policy)?;
        validate_landing_url(&tab.url, self.policy).await?;
        Ok(tab)
    }

    async fn open(&mut self, url: &str) -> Result<Reply, Failure> {
        validate_navigation_url(url, self.policy).await?;
        let result = self
            .cdp()
            .action(
                None,
                "Target.createTarget",
                json!({"url":"about:blank"}),
                ErrorCode::NavigationFailed,
            )
            .await?;
        let tab_id = required_string(&result, "targetId")
            .map_err(as_unknown)?
            .to_owned();
        let navigation = self.navigate(&tab_id, url).await;
        finish_open(navigation, || self.close_target(&tab_id)).await
    }

    async fn navigate(&mut self, tab_id: &str, url: &str) -> Result<Reply, Failure> {
        validate_navigation_url(url, self.policy).await?;
        let session = self.attach(tab_id).await?;
        let previous = self.document(&session).await?;
        self.invalidate_refs(tab_id);
        self.cdp().deadline = Some(Instant::now() + NAVIGATION_TIMEOUT);
        let loaded = self.load(tab_id, &session, &previous, url).await;
        self.cdp().deadline = None;
        match loaded {
            Ok(tab) => Ok(Reply::Tab {
                tab,
                delivery: Delivery::Delivered,
            }),
            Err(error) if must_leave_page(&error) => {
                self.leave_page(&session).await.map_err(as_unknown)?;
                Err(error)
            }
            Err(error) => Err(navigation_failure(error, self.cdp().is_usable())),
        }
    }

    /// Load `url` in place of `previous` and wait until the page can be read.
    async fn load(
        &mut self,
        tab_id: &str,
        session: &str,
        previous: &Document,
        url: &str,
    ) -> Result<Tab, Failure> {
        let result = self
            .cdp()
            .action(
                Some(session),
                "Page.navigate",
                json!({"url":url}),
                ErrorCode::NavigationFailed,
            )
            .await?;
        let error = result["errorText"].as_str();
        if error.is_some() || result["isDownload"].as_bool() == Some(true) {
            // An aborted request, such as a download, keeps the previous page. After any
            // other one Chromium shows an error page, which is out of scope for requests.
            if error.is_some_and(|error| error != "net::ERR_ABORTED") {
                self.leave_page(session).await?;
            }
            return Err(Failure {
                code: ErrorCode::NavigationFailed,
                message: "Chromium could not navigate to a document.".to_owned(),
                delivery: Delivery::Delivered,
            });
        }
        if result["loaderId"].is_string() {
            self.wait_for_navigation(session, previous).await?;
        }
        self.tab(tab_id).await
    }

    async fn wait_for_navigation(
        &mut self,
        session: &str,
        previous: &Document,
    ) -> Result<(), Failure> {
        loop {
            // A page can send the tab on to another one while it loads.
            let document = self.document(session).await?;
            if document.loader != previous.loader {
                let state = self
                    .evaluate(
                        session,
                        &document,
                        "document.readyState",
                        ErrorCode::NavigationFailed,
                    )
                    .await;
                match state {
                    Ok(state) if matches!(state.as_str(), Some("complete" | "interactive")) => {
                        return Ok(());
                    }
                    Err(error)
                        if !matches!(
                            error.code,
                            ErrorCode::TargetChanged | ErrorCode::NavigationFailed
                        ) =>
                    {
                        return Err(error);
                    }
                    _ => {}
                }
            }
            if self
                .cdp()
                .deadline
                .is_none_or(|deadline| Instant::now() >= deadline)
            {
                return Err(Failure::new(
                    ErrorCode::TimedOut,
                    "Chromium did not finish navigating.",
                ));
            }
            sleep(Duration::from_millis(50)).await;
        }
    }

    /// Replace a page that must not or cannot stay with an empty one.
    async fn leave_page(&mut self, session: &str) -> Result<(), Failure> {
        let cdp = self.cdp();
        cdp.deadline = None;
        cdp.query(
            Some(session),
            "Page.navigate",
            json!({"url":"about:blank"}),
            ErrorCode::ProtocolError,
        )
        .await?;
        Ok(())
    }

    async fn close(&mut self, tab_id: &str) -> Result<Reply, Failure> {
        self.tab(tab_id).await?;
        self.close_target(tab_id).await?;
        Ok(delivered())
    }

    async fn close_target(&mut self, tab_id: &str) -> Result<(), Failure> {
        let result = self
            .cdp()
            .action(
                None,
                "Target.closeTarget",
                json!({"targetId":tab_id}),
                ErrorCode::TargetChanged,
            )
            .await?;
        if result["success"].as_bool() == Some(false) {
            return Err(Failure::unknown(
                ErrorCode::TargetChanged,
                "Chromium could not close the tab.",
            ));
        }
        // The command acknowledges the close request before the target disappears.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let targets = match self.targets().await {
                Ok(targets) => targets,
                Err(_) if !self.process.is_running() => break,
                Err(failure) => return Err(as_unknown(failure)),
            };
            if !targets
                .iter()
                .any(|target| target["targetId"].as_str() == Some(tab_id))
            {
                break;
            }
            if Instant::now() >= deadline {
                return Err(Failure::unknown(
                    ErrorCode::TimedOut,
                    "Chromium did not finish closing the tab.",
                ));
            }
            sleep(Duration::from_millis(20)).await;
        }
        self.tabs.remove(tab_id);
        Ok(())
    }

    async fn attach(&mut self, tab_id: &str) -> Result<String, Failure> {
        if let Some(attached) = self.tabs.get(tab_id) {
            let session = attached.session.clone();
            if self.cdp().generation(&session).is_some() {
                return Ok(session);
            }
        }
        self.tab(tab_id).await?;
        let result = self
            .cdp()
            .query(
                None,
                "Target.attachToTarget",
                json!({"targetId":tab_id,"flatten":true}),
                ErrorCode::TargetChanged,
            )
            .await?;
        let session = required_string(&result, "sessionId")?.to_owned();
        self.cdp().track(&session);
        self.cdp()
            .query(
                Some(&session),
                "Page.enable",
                json!({}),
                ErrorCode::TargetChanged,
            )
            .await?;
        self.tabs.insert(
            tab_id.to_owned(),
            AttachedTab {
                session: session.clone(),
                elements: HashMap::new(),
            },
        );
        Ok(session)
    }

    async fn document(&mut self, session: &str) -> Result<Document, Failure> {
        let result = self
            .cdp()
            .query(
                Some(session),
                "Page.getFrameTree",
                json!({}),
                ErrorCode::TargetChanged,
            )
            .await?;
        let frame = &result["frameTree"]["frame"];
        let url = required_string(frame, "url")?;
        if !is_controllable_url(url, self.policy) {
            return Err(Failure::new(
                ErrorCode::PermissionDenied,
                "This Chromium tab is outside the browser tool's web-page scope.",
            ));
        }
        validate_landing_url(url, self.policy).await?;
        Ok(Document {
            frame: required_string(frame, "id")?.to_owned(),
            loader: required_string(frame, "loaderId")?.to_owned(),
            url: url.to_owned(),
            generation: self.cdp().generation(session).ok_or_else(target_changed)?,
        })
    }

    async fn ensure_document(&mut self, session: &str, expected: &Document) -> Result<(), Failure> {
        if self.document(session).await? != *expected {
            return Err(target_changed());
        }
        Ok(())
    }

    async fn evaluate(
        &mut self,
        session: &str,
        document: &Document,
        expression: &'static str,
        code: ErrorCode,
    ) -> Result<Value, Failure> {
        let context = self.isolated_world(session, document).await?;
        let result = self
            .cdp()
            .query(
                Some(session),
                "Runtime.evaluate",
                json!({"expression":expression,"contextId":context,"returnByValue":true}),
                code,
            )
            .await?;
        if result.get("exceptionDetails").is_some() {
            return Err(Failure::new(code, "Could not read the document."));
        }
        result["result"]
            .get("value")
            .cloned()
            .ok_or_else(invalid_response)
    }

    async fn snapshot(&mut self, tab_id: &str) -> Result<Reply, Failure> {
        let session = self.attach(tab_id).await?;
        let document = self.document(&session).await?;
        let result = self
            .cdp()
            .query(
                Some(&session),
                "Accessibility.getFullAXTree",
                json!({"frameId":document.frame}),
                ErrorCode::TargetChanged,
            )
            .await?;
        let text = self
            .evaluate(
                &session,
                &document,
                "(document.body?.innerText || '').slice(0, 16384).toWellFormed()",
                ErrorCode::TargetChanged,
            )
            .await?;
        let nodes = result["nodes"].as_array().ok_or_else(invalid_response)?;
        let tab = self.tab(tab_id).await?;
        self.ensure_document(&session, &document).await?;
        self.next_snapshot += 1;
        let mut handles = HashMap::new();
        let mut elements = Vec::new();
        for node in nodes {
            let Some(backend_node) = node["backendDOMNodeId"].as_u64() else {
                continue;
            };
            if node["ignored"].as_bool() != Some(false) {
                continue;
            }
            let role = node["role"]["value"].as_str().unwrap_or_default();
            let name = node["name"]["value"].as_str().unwrap_or_default();
            if matches!(
                role,
                "" | "generic" | "StaticText" | "InlineTextBox" | "RootWebArea" | "none"
            ) {
                continue;
            }
            let reference = format!("{}:{}", self.next_snapshot, elements.len() + 1);
            handles.insert(
                reference.clone(),
                ElementHandle {
                    node: backend_node,
                    document: document.clone(),
                },
            );
            elements.push(Element {
                reference,
                role: truncate(role, 80),
                name: truncate(name, 512),
            });
            if elements.len() == MAX_ELEMENTS {
                break;
            }
        }
        self.tabs
            .get_mut(tab_id)
            .ok_or_else(target_changed)?
            .elements = handles;
        Ok(Reply::Snapshot {
            snapshot: Snapshot {
                tab,
                document: format!("{}:{}", document.loader, document.generation),
                text: truncate(text.as_str().unwrap_or_default(), TEXT_LIMIT),
                elements,
            },
        })
    }

    async fn screenshot(&mut self, tab_id: &str) -> Result<Reply, Failure> {
        let session = self.attach(tab_id).await?;
        let document = self.document(&session).await?;
        let tab = self.tab(tab_id).await?;
        // The visible Chromium renderer can suspend compositor updates on background tabs.
        self.cdp()
            .query(
                Some(&session),
                "Page.bringToFront",
                json!({}),
                ErrorCode::CaptureFailed,
            )
            .await?;
        self.ensure_document(&session, &document).await?;
        let captured = self
            .cdp()
            .query(
                Some(&session),
                "Page.captureScreenshot",
                json!({"format":"png","fromSurface":true,"captureBeyondViewport":false}),
                ErrorCode::CaptureFailed,
            )
            .await?;
        self.ensure_document(&session, &document).await?;
        crate::browser_use::screenshot(tab, required_string(&captured, "data")?)
    }

    fn invalidate_refs(&mut self, tab_id: &str) {
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            tab.elements.clear();
        }
    }

    fn element(&self, tab_id: &str, reference: &str) -> Result<ElementHandle, Failure> {
        self.tabs
            .get(tab_id)
            .and_then(|tab| tab.elements.get(reference))
            .cloned()
            .ok_or_else(target_changed)
    }
}

fn required_string<'a>(value: &'a Value, field: &str) -> Result<&'a str, Failure> {
    value[field].as_str().ok_or_else(invalid_response)
}

fn invalid_response() -> Failure {
    Failure::new(
        ErrorCode::ProtocolError,
        "Chromium returned an incomplete debugging response.",
    )
}

fn target_changed() -> Failure {
    Failure::new(
        ErrorCode::TargetChanged,
        "The browser tab, document, or element changed. Previous snapshot references are stale.",
    )
}

fn as_unknown(mut failure: Failure) -> Failure {
    failure.delivery = Delivery::Unknown;
    failure
}

fn delivered() -> Reply {
    Reply::Done {
        delivery: Delivery::Delivered,
    }
}

fn download_behavior_params() -> Value {
    json!({"behavior": "deny"})
}

fn parse_page_target(target: &Value, policy: NavigationPolicy) -> Result<Tab, Failure> {
    if target["type"].as_str() != Some("page") {
        return Err(target_changed());
    }
    let id = target["targetId"].as_str().ok_or_else(target_changed)?;
    let url = target["url"].as_str().ok_or_else(target_changed)?;
    if !is_controllable_url(url, policy) {
        return Err(Failure::new(
            ErrorCode::PermissionDenied,
            "This Chromium tab is outside the browser tool's web-page scope.",
        ));
    }
    Ok(Tab {
        id: id.to_owned(),
        url: url.to_owned(),
        title: truncate(target["title"].as_str().unwrap_or_default(), 512),
    })
}

fn tab_from_target(target: &Value, policy: NavigationPolicy) -> Option<Tab> {
    parse_page_target(target, policy).ok()
}

fn truncate(text: &str, limit: usize) -> String {
    text[..text.floor_char_boundary(limit)].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_from_target_rejects_non_page_targets() {
        let worker = json!({
            "type": "service_worker",
            "targetId": "sw-1",
            "url": "https://example.com/sw.js",
            "title": ""
        });
        assert_eq!(
            parse_page_target(&worker, NavigationPolicy::default())
                .unwrap_err()
                .code,
            ErrorCode::TargetChanged
        );
    }
}
