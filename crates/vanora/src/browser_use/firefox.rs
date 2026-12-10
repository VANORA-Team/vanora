//! Firefox automation for a locally owned browser and WebDriver BiDi session.

mod bidi;
mod driver;
mod process;

use std::collections::HashMap;

use crate::protocol::browser_use::{
    Delivery, Element, ErrorCode, Failure, LaunchOptions, Reply, Request, Snapshot, Tab,
};
use bidi::Bidi;
use driver::{Driver, Started};
use serde_json::{Value, json};

use crate::browser_use::{
    NavigationPolicy, is_controllable_url, validate_landing_url, validate_navigation_url,
};

const PAGE_SNAPSHOT: &str = include_str!("firefox/snapshot.js");
const MAX_FILL_BYTES: usize = 16 * 1024;

pub(crate) struct Firefox {
    bidi: Bidi,
    driver: Driver,
    version: String,
    policy: NavigationPolicy,
    observations: HashMap<String, Observation>,
    snapshot_id: u64,
}

#[derive(PartialEq, Eq)]
struct Document {
    node: String,
    epoch: u64,
}

struct Observation {
    document: Document,
    nodes: HashMap<String, String>,
}

impl Firefox {
    pub(crate) async fn launch(
        options: &LaunchOptions,
        policy: NavigationPolicy,
    ) -> Result<Self, Failure> {
        let Started {
            mut driver,
            socket,
            version,
        } = Driver::start(options).await?;
        let bidi = match Bidi::connect(&socket).await {
            Ok(bidi) => bidi,
            Err(error) => {
                let _ = driver.stop().await;
                return Err(error);
            }
        };
        Ok(Self {
            bidi,
            driver,
            version,
            policy,
            observations: HashMap::new(),
            snapshot_id: 0,
        })
    }

    pub(crate) fn is_running(&mut self) -> bool {
        self.bidi.poll_connected() && self.driver.is_running()
    }

    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    pub(crate) async fn stop(&mut self) -> Result<(), Failure> {
        self.observations.clear();
        self.bidi.close().await;
        self.driver.stop().await
    }

    pub(crate) async fn execute(&mut self, request: Request) -> Result<Reply, Failure> {
        if !self.is_running() {
            return Err(Failure::new(ErrorCode::Disconnected, "Firefox has exited."));
        }
        match request {
            Request::Tabs => self.tabs().await,
            Request::Open { url } => self.open(&url).await,
            Request::Navigate { tab_id, url } => {
                self.require_tab(&tab_id).await?;
                self.navigate(&tab_id, &url).await
            }
            Request::Close { tab_id } => {
                self.require_tab(&tab_id).await?;
                self.observations.remove(&tab_id);
                self.bidi
                    .command("browsingContext.close", json!({"context": tab_id}))
                    .await
                    .map_err(after_dispatch)?;
                Ok(done())
            }
            Request::Snapshot { tab_id } => self.snapshot(&tab_id).await,
            Request::Screenshot { tab_id } => self.screenshot(&tab_id).await,
            Request::Click {
                tab_id,
                element_ref,
            } => {
                let (node, _) = self.prepare_element(&tab_id, &element_ref, false).await?;
                self.click_node(&tab_id, &node).await?;
                Ok(done())
            }
            Request::Fill {
                tab_id,
                element_ref,
                text,
            } => self.fill(&tab_id, &element_ref, &text).await,
            Request::Press { tab_id, key } => {
                let actions = press_actions(&key)?;
                self.require_tab(&tab_id).await?;
                self.document(&tab_id).await?;
                self.keyboard(&tab_id, actions).await?;
                Ok(done())
            }
            Request::Scroll {
                tab_id,
                delta_x,
                delta_y,
            } => {
                self.require_tab(&tab_id).await?;
                let before = self.document(&tab_id).await?;
                // Gecko routes native wheel scrolling only to the active tab.
                self.bidi
                    .command("browsingContext.activate", json!({"context": tab_id}))
                    .await?;
                let viewport = self
                    .script(
                        &tab_id,
                        "() => JSON.stringify([Math.floor(innerWidth / 2), Math.floor(innerHeight / 2)])",
                        vec![],
                    )
                    .await?;
                let (x, y) = parse_viewport_center(&viewport)?;
                if before != self.document(&tab_id).await? {
                    return Err(target_changed());
                }
                self.perform(
                    &tab_id,
                    json!({
                        "id": "vanora-wheel",
                        "type": "wheel",
                        "actions": [{
                            "type": "scroll", "origin": "viewport", "x": x, "y": y,
                            "deltaX": delta_x, "deltaY": delta_y, "duration": 0,
                        }],
                    }),
                )
                .await?;
                Ok(done())
            }
        }
    }

    async fn contexts(&mut self, root: Option<&str>) -> Result<Vec<(String, String)>, Failure> {
        let mut params = json!({"maxDepth": 0});
        if let Some(id) = root {
            params["root"] = json!(id);
        }
        let result = self.bidi.command("browsingContext.getTree", params).await?;
        let result = result["contexts"]
            .as_array()
            .ok_or_else(|| protocol_error("Firefox did not return a context list"))?;
        result
            .iter()
            .filter(|item| item["parent"].is_null())
            .map(|item| {
                Ok((
                    string_field(item, "context")?.to_owned(),
                    string_field(item, "url")?.to_owned(),
                ))
            })
            .collect()
    }

    async fn require_tab(&mut self, tab: &str) -> Result<(), Failure> {
        let contexts = self.contexts(Some(tab)).await?;
        let (_, url) = contexts.first().ok_or_else(target_changed)?;
        if !is_controllable_url(url, self.policy) {
            return Err(outside_scope());
        }
        validate_landing_url(url, self.policy).await?;
        self.bidi.watch(tab);
        Ok(())
    }

    async fn tabs(&mut self) -> Result<Reply, Failure> {
        let contexts = self.contexts(None).await?;
        self.observations
            .retain(|id, _| contexts.iter().any(|(context, _)| context == id));
        let mut tabs = Vec::with_capacity(contexts.len());
        for (context, url) in contexts {
            if !is_controllable_url(&url, self.policy) {
                continue;
            }
            match self.tab(&context).await {
                Ok(tab) => tabs.push(tab),
                Err(error)
                    if matches!(
                        error.code,
                        ErrorCode::TargetChanged | ErrorCode::PermissionDenied
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Reply::Tabs { tabs })
    }

    async fn open(&mut self, url: &str) -> Result<Reply, Failure> {
        validate_navigation_url(url, self.policy).await?;
        let response = self
            .bidi
            .command("browsingContext.create", json!({"type": "tab"}))
            .await
            .map_err(after_dispatch)?;
        let context = string_field(&response, "context")
            .map_err(after_dispatch)?
            .to_owned();
        self.bidi.watch(&context);
        let nav = self.navigate(&context, url).await;
        finalize_open_navigation(nav, || async {
            self.observations.remove(&context);
            self.bidi
                .command("browsingContext.close", json!({"context": context}))
                .await
                .map(|_| ())
        })
        .await
    }

    async fn navigate(&mut self, context: &str, url: &str) -> Result<Reply, Failure> {
        validate_navigation_url(url, self.policy).await?;
        self.observations.remove(context);
        let result = self
            .bidi
            .command(
                "browsingContext.navigate",
                json!({"context": context, "url": url, "wait": "interactive"}),
            )
            .await
            .map_err(|error| operation_failed(error, ErrorCode::NavigationFailed))?;
        // Navigation may redirect. Validate both the BiDi-confirmed URL and the live document URL.
        let Some(confirmed_url) = result["url"].as_str() else {
            return Err(Failure::unknown(
                ErrorCode::ProtocolError,
                "Firefox did not confirm the URL of the navigation",
            ));
        };
        if let Err(error) = validate_landing_url(confirmed_url, self.policy).await {
            if let Err(scrub_error) = self
                .bidi
                .command(
                    "browsingContext.navigate",
                    json!({"context": context, "url": "about:blank", "wait": "interactive"}),
                )
                .await
            {
                return Err(after_dispatch(scrub_error));
            }
            return Err(finalize_post_navigation_error(error));
        }
        let tab = match self.tab(context).await {
            Ok(tab) => tab,
            Err(error) if error.code == ErrorCode::PermissionDenied => {
                if let Err(scrub_error) = self
                    .bidi
                    .command(
                        "browsingContext.navigate",
                        json!({"context": context, "url": "about:blank", "wait": "interactive"}),
                    )
                    .await
                {
                    return Err(after_dispatch(scrub_error));
                }
                return Err(error);
            }
            Err(error) => return Err(operation_failed(error, ErrorCode::NavigationFailed)),
        };
        Ok(Reply::Tab {
            tab,
            delivery: Delivery::Delivered,
        })
    }

    async fn tab(&mut self, context: &str) -> Result<Tab, Failure> {
        let result = self
            .script(
                context,
                "() => JSON.stringify({url: location.href, title: document.title.slice(0, 512).toWellFormed()})",
                vec![],
            )
            .await?;
        let tab = self.tab_from(context, &parse_script_json(&result)?)?;
        validate_landing_url(&tab.url, self.policy).await?;
        Ok(tab)
    }

    fn tab_from(&self, id: &str, data: &Value) -> Result<Tab, Failure> {
        let url = string_field(data, "url")?;
        if !is_controllable_url(url, self.policy) {
            return Err(outside_scope());
        }
        Ok(Tab {
            id: id.to_owned(),
            url: url.to_owned(),
            title: string_field(data, "title")?.to_owned(),
        })
    }

    async fn document(&mut self, context: &str) -> Result<Document, Failure> {
        self.bidi.watch(context);
        let value = self.script(context, "() => document", vec![]).await?;
        self.document_from(context, &value)
    }

    fn document_from(&self, context: &str, value: &Value) -> Result<Document, Failure> {
        Ok(Document {
            node: string_field(value, "sharedId")?.to_owned(),
            epoch: self.bidi.epoch(context).ok_or_else(target_changed)?,
        })
    }

    async fn snapshot(&mut self, context: &str) -> Result<Reply, Failure> {
        self.require_tab(context).await?;
        let value = self.script(context, PAGE_SNAPSHOT, vec![]).await?;
        let values = value["value"]
            .as_array()
            .filter(|values| values.len() >= 2)
            .ok_or_else(|| protocol_error("Firefox did not return the page snapshot"))?;
        let data = parse_script_json(&values[0])?;
        let tab = self.tab_from(context, &data)?;
        validate_landing_url(&tab.url, self.policy).await?;
        let document = self.document_from(context, &values[1])?;
        let entries = data["elements"]
            .as_array()
            .filter(|entries| entries.len() == values.len() - 2)
            .ok_or_else(|| protocol_error("Firefox returned inconsistent snapshot nodes"))?;
        self.snapshot_id += 1;
        let mut elements = Vec::with_capacity(entries.len());
        let mut nodes = HashMap::new();
        for (index, (item, remote)) in entries.iter().zip(&values[2..]).enumerate() {
            let reference = format!("{}-{}", self.snapshot_id, index + 1);
            nodes.insert(
                reference.clone(),
                string_field(remote, "sharedId")?.to_owned(),
            );
            elements.push(Element {
                reference,
                role: string_field(item, "role")?.to_owned(),
                name: string_field(item, "name")?.to_owned(),
            });
        }
        let generation = format!("{}:{}", document.node, document.epoch);
        self.observations
            .insert(context.to_owned(), Observation { document, nodes });
        Ok(Reply::Snapshot {
            snapshot: Snapshot {
                tab,
                document: generation,
                text: string_field(&data, "text")?.to_owned(),
                elements,
            },
        })
    }

    async fn screenshot(&mut self, context: &str) -> Result<Reply, Failure> {
        self.require_tab(context).await?;
        let before = self.document(context).await?;
        let tab = self.tab(context).await?;
        let result = self
            .bidi
            .command(
                "browsingContext.captureScreenshot",
                json!({"context": context, "origin": "viewport", "format": {"type": "image/png"}}),
            )
            .await?;
        if before != self.document(context).await? {
            return Err(target_changed());
        }
        crate::browser_use::screenshot(tab, string_field(&result, "data")?)
    }

    async fn prepare_element(
        &mut self,
        context: &str,
        reference: &str,
        editable: bool,
    ) -> Result<(String, bool), Failure> {
        self.require_tab(context).await?;
        let document = self.document(context).await?;
        let observation = self
            .observations
            .get(context)
            .filter(|observation| observation.document == document)
            .ok_or_else(target_changed)?;
        let node = observation
            .nodes
            .get(reference)
            .ok_or_else(target_changed)?
            .clone();
        let trial = self
            .script(
                context,
                "(element, editable) => {
                   if (!element.isConnected || element.ownerDocument !== document ||
                       !element.checkVisibility({opacityProperty:true, visibilityProperty:true}) ||
                       element.matches(':disabled') || element.closest('[inert]')) return null;
                   const input = element.localName === 'input' &&
                       ['text','search','email','tel','url','password','number'].includes(element.type);
                   const textarea = element.localName === 'textarea';
                   const content = element.isContentEditable;
                   if (editable && (!(input || textarea || content) || element.readOnly)) return null;
                   element.scrollIntoView({block:'center', inline:'center', behavior:'instant'});
                   const rect = element.getClientRects()[0];
                   if (!rect) return null;
                   const left = Math.max(0, rect.left);
                   const right = Math.min(innerWidth, rect.right);
                   const top = Math.max(0, rect.top);
                   const bottom = Math.min(innerHeight, rect.bottom);
                   if (right <= left || bottom <= top) return null;
                   const at = document.elementFromPoint((left + right) / 2, (top + bottom) / 2);
                   if (at !== element && !element.contains(at)) return null;
                   return textarea || content;
                }",
                vec![
                    json!({"sharedId": node}),
                    json!({"type": "boolean", "value": editable}),
                ],
            )
            .await?;
        if self.document(context).await? != document {
            return Err(target_changed());
        }
        let multiline = trial["value"].as_bool().ok_or_else(|| {
            Failure::new(
                ErrorCode::InputFailed,
                "the observed element is hidden, obstructed, disabled, or not editable",
            )
        })?;
        Ok((node, multiline))
    }

    async fn click_node(&mut self, context: &str, node: &str) -> Result<(), Failure> {
        self.perform(
            context,
            json!({
                "id": "vanora-pointer",
                "type": "pointer",
                "parameters": {"pointerType": "mouse"},
                "actions": [
                    {"type": "pointerMove", "x": 0, "y": 0, "duration": 0,
                     "origin": {"type": "element", "element": {"sharedId": node}}},
                    {"type": "pointerDown", "button": 0},
                    {"type": "pointerUp", "button": 0},
                ],
            }),
        )
        .await
    }

    async fn fill(&mut self, context: &str, reference: &str, text: &str) -> Result<Reply, Failure> {
        if text.len() > MAX_FILL_BYTES
            || text.chars().any(|c| {
                ('\u{e000}'..='\u{f8ff}').contains(&c)
                    || (c.is_control() && !matches!(c, '\n' | '\r'))
            })
        {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "fill text is too long or contains an unsupported control character",
            ));
        }
        let (node, multiline) = self.prepare_element(context, reference, true).await?;
        if !multiline && text.contains(['\n', '\r']) {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "the referenced element accepts one line of text",
            ));
        }
        let document = self.document(context).await?;
        self.click_node(context, &node).await?;
        self.require_focus(context, &node, &document).await?;
        let modifier = if cfg!(target_os = "macos") {
            "\u{e03d}"
        } else {
            "\u{e009}"
        };
        self.keyboard(
            context,
            vec![
                key_event("keyDown", modifier),
                key_event("keyDown", "a"),
                key_event("keyUp", "a"),
                key_event("keyUp", modifier),
                key_event("keyDown", "\u{e003}"),
                key_event("keyUp", "\u{e003}"),
            ],
        )
        .await?;
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut characters = normalized.chars();
        loop {
            let mut actions = Vec::new();
            for character in characters.by_ref().take(128) {
                let key = if character == '\n' {
                    '\u{e007}'
                } else {
                    character
                }
                .to_string();
                actions.push(key_event("keyDown", &key));
                actions.push(key_event("keyUp", &key));
            }
            if actions.is_empty() {
                break;
            }
            self.require_focus(context, &node, &document).await?;
            self.keyboard(context, actions).await?;
        }
        Ok(done())
    }

    async fn require_focus(
        &mut self,
        context: &str,
        node: &str,
        document: &Document,
    ) -> Result<(), Failure> {
        let focus = self
            .script(
                context,
                "(element) => element.isConnected && document.activeElement === element",
                vec![json!({"sharedId": node})],
            )
            .await
            .map_err(after_dispatch)?;
        if focus["value"].as_bool() != Some(true)
            || self.document(context).await.map_err(after_dispatch)? != *document
        {
            return Err(after_dispatch(target_changed()));
        }
        Ok(())
    }

    async fn keyboard(&mut self, context: &str, actions: Vec<Value>) -> Result<(), Failure> {
        self.perform(
            context,
            json!({"id": "vanora-keyboard", "type": "key", "actions": actions}),
        )
        .await
    }

    async fn perform(&mut self, context: &str, source: Value) -> Result<(), Failure> {
        let result = self
            .bidi
            .command(
                "input.performActions",
                json!({"context": context, "actions": [source]}),
            )
            .await;
        if let Err(error) = result {
            if self.bidi.is_connected() {
                let _ = self
                    .bidi
                    .command("input.releaseActions", json!({"context": context}))
                    .await;
            }
            return Err(operation_failed(error, ErrorCode::InputFailed));
        }
        Ok(())
    }

    async fn script(
        &mut self,
        context: &str,
        declaration: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, Failure> {
        // The browser can navigate again after getTree. Check the URL in the
        // same isolated realm and call that observes or prepares the document.
        let guarded = format!(
            "(...args) => {{
                const url = new URL(location.href);
                if (url.href !== 'about:blank' &&
                    (url.protocol !== 'http:' && url.protocol !== 'https:' ||
                     !url.hostname || url.username || url.password)) {{
                    throw new Error('Document outside browser tool scope');
                }}
                return ({declaration})(...args);
            }}"
        );
        let params = json!({
            "functionDeclaration": guarded,
            "awaitPromise": false,
            "arguments": arguments,
            "target": {"context": context, "sandbox": "vanora-browser"},
            "serializationOptions": {"maxObjectDepth": 1, "maxDomDepth": 0},
        });
        let mut reply = self.bidi.command("script.callFunction", params).await?;
        if reply["type"] != "success" {
            return Err(Failure::new(
                ErrorCode::TargetChanged,
                "Firefox could no longer read the observed document",
            ));
        }
        Ok(reply["result"].take())
    }
}

fn done() -> Reply {
    Reply::Done {
        delivery: Delivery::Delivered,
    }
}

fn string_field<'a>(value: &'a Value, key: &str) -> Result<&'a str, Failure> {
    value[key]
        .as_str()
        .ok_or_else(|| protocol_error(format!("Firefox response had no {key} field")))
}

fn remote_text(value: &Value) -> Result<&str, Failure> {
    string_field(value, "value")
}

fn parse_script_json(value: &Value) -> Result<Value, Failure> {
    serde_json::from_str(remote_text(value)?)
        .map_err(|_| protocol_error("Firefox returned invalid page metadata"))
}

fn parse_viewport_center(viewport: &Value) -> Result<(u64, u64), Failure> {
    let center = parse_script_json(viewport)?;
    let x = center[0]
        .as_u64()
        .ok_or_else(|| protocol_error("Firefox returned an invalid viewport width"))?;
    let y = center[1]
        .as_u64()
        .ok_or_else(|| protocol_error("Firefox returned an invalid viewport height"))?;
    if x == 0 || y == 0 {
        return Err(Failure::new(
            ErrorCode::InputFailed,
            "Firefox viewport is too small to scroll",
        ));
    }
    Ok((x, y))
}

fn key_event(kind: &str, key: &str) -> Value {
    json!({"type": kind, "value": key})
}

fn webdriver_key(name: &str) -> Option<&str> {
    let code = match name {
        "Shift" => "\u{e008}",
        "Alt" => "\u{e00a}",
        "Control" | "Ctrl" => "\u{e009}",
        "Meta" | "Command" | "Cmd" => "\u{e03d}",
        "Backspace" => "\u{e003}",
        "Tab" => "\u{e004}",
        "Enter" | "Return" => "\u{e007}",
        "Escape" | "Esc" => "\u{e00c}",
        "Space" => " ",
        "PageUp" => "\u{e00e}",
        "PageDown" => "\u{e00f}",
        "End" => "\u{e010}",
        "Home" => "\u{e011}",
        "ArrowLeft" => "\u{e012}",
        "ArrowUp" => "\u{e013}",
        "ArrowRight" => "\u{e014}",
        "ArrowDown" => "\u{e015}",
        "Insert" => "\u{e016}",
        "Delete" => "\u{e017}",
        key if key.chars().count() == 1
            && key
                .chars()
                .all(|c| !c.is_control() && !('\u{e000}'..='\u{f8ff}').contains(&c)) =>
        {
            key
        }
        _ => return None,
    };
    Some(code)
}

fn press_actions(key: &str) -> Result<Vec<Value>, Failure> {
    let invalid = || {
        Failure::new(
            ErrorCode::UnsupportedAction,
            "unsupported browser key or chord",
        )
    };
    let mut components = if key == "+" {
        vec![key]
    } else {
        key.split('+').collect::<Vec<_>>()
    };
    let primary = components
        .pop()
        .and_then(webdriver_key)
        .ok_or_else(invalid)?;
    let mut held = Vec::new();
    for name in components {
        let modified = webdriver_key(name).ok_or_else(invalid)?;
        if !matches!(modified, "\u{e008}" | "\u{e009}" | "\u{e00a}" | "\u{e03d}")
            || held.contains(&modified)
            || modified == primary
        {
            return Err(invalid());
        }
        held.push(modified);
    }
    let mut actions = Vec::with_capacity(2 * (held.len() + 1));
    actions.extend(held.iter().map(|key| key_event("keyDown", key)));
    actions.push(key_event("keyDown", primary));
    actions.push(key_event("keyUp", primary));
    actions.extend(held.iter().rev().map(|key| key_event("keyUp", key)));
    Ok(actions)
}

fn protocol_error(message: impl Into<String>) -> Failure {
    Failure::new(ErrorCode::ProtocolError, message)
}

fn outside_scope() -> Failure {
    Failure::new(
        ErrorCode::PermissionDenied,
        "This Firefox tab is outside the browser tool's web-page scope.",
    )
}

fn target_changed() -> Failure {
    Failure::new(
        ErrorCode::TargetChanged,
        "the Firefox page changed; take a new snapshot",
    )
}

fn after_dispatch(error: Failure) -> Failure {
    Failure::unknown(error.code, error.message)
}

fn finalize_post_navigation_error(error: Failure) -> Failure {
    if error.code == ErrorCode::PermissionDenied {
        error
    } else {
        after_dispatch(error)
    }
}

async fn finalize_open_navigation<CloseFut>(
    nav: Result<Reply, Failure>,
    close: impl FnOnce() -> CloseFut,
) -> Result<Reply, Failure>
where
    CloseFut: std::future::Future<Output = Result<(), Failure>>,
{
    match nav {
        Ok(reply) => Ok(reply),
        Err(error) if error.code == ErrorCode::PermissionDenied => {
            if let Err(close_error) = close().await {
                return Err(after_dispatch(close_error));
            }
            Err(error)
        }
        Err(error) => Err(after_dispatch(error)),
    }
}

fn operation_failed(error: Failure, default: ErrorCode) -> Failure {
    let code = if error.code == ErrorCode::ProtocolError {
        default
    } else {
        error.code
    };
    Failure::unknown(code, error.message)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::protocol::browser_use::Engine;

    use super::*;

    #[tokio::test]
    #[ignore = "requires native Firefox and geckodriver"]
    async fn firefox_rejects_live_navigation_outside_web_scope() {
        let mut browser = Firefox::launch(
            &LaunchOptions {
                engine: Engine::Firefox,
                headless: true,
                browser_path: std::env::var_os("VANORA_FIREFOX").map(PathBuf::from),
                driver_path: std::env::var_os("VANORA_GECKODRIVER").map(PathBuf::from),
            },
            NavigationPolicy::default(),
        )
        .await
        .unwrap();
        let Reply::Tabs { tabs } = browser.execute(Request::Tabs).await.unwrap() else {
            panic!("Firefox did not list its initial tab");
        };
        let tab_id = tabs.first().unwrap().id.clone();
        // A person using the managed window can change its URL without the tool.
        browser
            .bidi
            .command(
                "browsingContext.navigate",
                json!({
                    "context": tab_id,
                    "url": "data:text/html,<title>Outside the web scope</title>",
                    "wait": "interactive",
                }),
            )
            .await
            .unwrap();
        let Reply::Tabs { tabs } = browser.execute(Request::Tabs).await.unwrap() else {
            panic!("Firefox did not list its remaining web tabs");
        };
        assert!(!tabs.iter().any(|tab| tab.id == tab_id));
        for request in [
            Request::Snapshot {
                tab_id: tab_id.clone(),
            },
            Request::Screenshot {
                tab_id: tab_id.clone(),
            },
            Request::Press {
                tab_id: tab_id.clone(),
                key: "Enter".to_owned(),
            },
            Request::Click {
                tab_id,
                element_ref: "1-1".to_owned(),
            },
        ] {
            let error = browser.execute(request).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::PermissionDenied);
            assert_eq!(error.delivery, Delivery::NotSent);
        }
        browser.stop().await.unwrap();
    }

    #[test]
    fn parse_viewport_center_classifies_zero_dimensions_as_input_failed() {
        assert_eq!(
            parse_viewport_center(&json!({"value": "[400, 300]"})).unwrap(),
            (400, 300)
        );
        for tiny in ["[0, 300]", "[400, 0]", "[0, 0]"] {
            let err = parse_viewport_center(&json!({"value": tiny})).unwrap_err();
            assert_eq!(err.code, ErrorCode::InputFailed, "{tiny}");
            assert_eq!(err.delivery, Delivery::NotSent, "{tiny}");
        }
        for malformed in ["[\"bad\", 300]", "[400, null]", "not-json"] {
            let err = parse_viewport_center(&json!({"value": malformed})).unwrap_err();
            assert_eq!(err.code, ErrorCode::ProtocolError, "{malformed}");
        }
    }

    #[tokio::test]
    async fn open_closes_context_on_permission_denied_and_marks_close_failure_unknown() {
        let mut closed = false;
        let denied = Failure::new(ErrorCode::PermissionDenied, "blocked redirect");
        let err = finalize_open_navigation(Err(denied), || {
            closed = true;
            async { Ok(()) }
        })
        .await
        .unwrap_err();
        assert!(closed);
        assert_eq!(err.code, ErrorCode::PermissionDenied);
        assert_eq!(err.delivery, Delivery::NotSent);

        let denied = Failure::new(ErrorCode::PermissionDenied, "blocked redirect");
        let err = finalize_open_navigation(Err(denied), || async {
            Err(Failure::new(ErrorCode::ProtocolError, "close failed"))
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::ProtocolError);
        assert_eq!(err.delivery, Delivery::Unknown);

        // Non-PermissionDenied errors after creating the context must report Delivery::Unknown.
        let nav_err = Failure::new(ErrorCode::NavigationFailed, "dns lookup failed");
        let err = finalize_open_navigation(Err(nav_err), || async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NavigationFailed);
        assert_eq!(err.delivery, Delivery::Unknown);

        let post_nav = finalize_post_navigation_error(Failure::new(
            ErrorCode::InvalidRequest,
            "redirected to unsupported scheme",
        ));
        assert_eq!(post_nav.code, ErrorCode::InvalidRequest);
        assert_eq!(post_nav.delivery, Delivery::Unknown);
    }
}
