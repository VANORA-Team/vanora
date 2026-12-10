use crate::protocol::browser_use::{ErrorCode, Failure, Reply};
use serde_json::{Value, json};

use super::{Chromium, Document, ElementHandle, as_unknown, delivered, required_string};

// Functions run in an isolated world with a backend node selected from a prior snapshot.
const CLICK_POINT: &str = r#"function() {
  if (!this.isConnected || this.ownerDocument !== document || this.matches?.(':disabled')) return null;
  const viewport = document.documentElement;
  for (const r of this.getClientRects()) {
    const left = Math.max(0, r.left), top = Math.max(0, r.top);
    const right = Math.min(viewport.clientWidth, r.right);
    const bottom = Math.min(viewport.clientHeight, r.bottom);
    if (right <= left || bottom <= top) continue;
    const x = (left + right) / 2, y = (top + bottom) / 2;
    let hit = document.elementFromPoint(x, y);
    while (hit?.shadowRoot) {
      const inner = hit.shadowRoot.elementFromPoint(x, y);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    for (let node = hit; node; node = node.parentNode || node.host) {
      if (node === this) return { x, y };
    }
  }
  return null;
}"#;

const SELECT_FIELD: &str = r#"function() {
  if (!this.isConnected || this.ownerDocument !== document || this.matches?.(':disabled') || this.readOnly) return false;
  const field = this instanceof HTMLTextAreaElement ||
    (this instanceof HTMLInputElement && ['text', 'search', 'tel', 'url', 'email', 'password'].includes(this.type));
  const editable = this instanceof HTMLElement && this.isContentEditable;
  if (!field && !editable) return false;
  this.focus({preventScroll: true});
  if (this.getRootNode().activeElement !== this) return false;
  if (field) this.select();
  else {
    const range = document.createRange();
    range.selectNodeContents(this);
    document.getSelection().removeAllRanges();
    document.getSelection().addRange(range);
  }
  return true;
}"#;

const FIELD_FOCUSED: &str = r#"function() {
  return this.isConnected && this.ownerDocument === document &&
    this.getRootNode().activeElement === this && !this.matches?.(':disabled') && !this.readOnly;
}"#;

impl Chromium {
    pub(super) async fn click(&mut self, tab_id: &str, reference: &str) -> Result<Reply, Failure> {
        let (session, element) = self.resolve_input(tab_id, reference).await?;
        self.cdp()
            .query(
                Some(&session),
                "DOM.scrollIntoViewIfNeeded",
                json!({"backendNodeId":element.node}),
                ErrorCode::TargetChanged,
            )
            .await?;
        let point = self
            .element_function(&session, &element, CLICK_POINT, false)
            .await?;
        let (Some(x), Some(y)) = (point["x"].as_f64(), point["y"].as_f64()) else {
            return Err(Failure::new(
                ErrorCode::InputFailed,
                "The browser element is hidden, disabled, or obscured.",
            ));
        };
        self.ensure_document(&session, &element.document).await?;
        self.cdp().action(Some(&session), "Input.dispatchMouseEvent", json!({"type":"mousePressed","x":x,"y":y,"button":"left","buttons":1,"clickCount":1}), ErrorCode::InputFailed).await?;
        self.ensure_document(&session, &element.document)
            .await
            .map_err(as_unknown)?;
        self.cdp().action(Some(&session), "Input.dispatchMouseEvent", json!({"type":"mouseReleased","x":x,"y":y,"button":"left","buttons":0,"clickCount":1}), ErrorCode::InputFailed).await.map_err(as_unknown)?;
        Ok(delivered())
    }

    pub(super) async fn fill(
        &mut self,
        tab_id: &str,
        reference: &str,
        text: &str,
    ) -> Result<Reply, Failure> {
        let (session, element) = self.resolve_input(tab_id, reference).await?;
        if self
            .element_function(&session, &element, SELECT_FIELD, true)
            .await?
            .as_bool()
            != Some(true)
        {
            self.ensure_document(&session, &element.document)
                .await
                .map_err(as_unknown)?;
            return Err(Failure::new(
                ErrorCode::InputFailed,
                "The element is not a focusable editable text field.",
            ));
        }
        if self
            .element_function(&session, &element, FIELD_FOCUSED, false)
            .await
            .map_err(as_unknown)?
            .as_bool()
            != Some(true)
        {
            return Err(Failure::unknown(
                ErrorCode::TargetChanged,
                "The editable browser element lost focus.",
            ));
        }
        self.ensure_document(&session, &element.document)
            .await
            .map_err(as_unknown)?;
        if text.is_empty() {
            self.send_key(&session, &Key::parse("Backspace")?)
                .await
                .map_err(as_unknown)?;
        } else {
            self.cdp()
                .action(
                    Some(&session),
                    "Input.insertText",
                    json!({"text":text}),
                    ErrorCode::InputFailed,
                )
                .await
                .map_err(as_unknown)?;
        }
        Ok(delivered())
    }

    pub(super) async fn press(&mut self, tab_id: &str, key: &str) -> Result<Reply, Failure> {
        let key = Key::parse(key)?;
        let session = self.attach(tab_id).await?;
        self.document(&session).await?;
        self.send_key(&session, &key).await?;
        Ok(delivered())
    }

    pub(super) async fn scroll(
        &mut self,
        tab_id: &str,
        delta_x: i32,
        delta_y: i32,
    ) -> Result<Reply, Failure> {
        let session = self.attach(tab_id).await?;
        let document = self.document(&session).await?;
        // Chromium only acknowledges compositor wheel input on an active tab.
        self.cdp()
            .query(
                Some(&session),
                "Page.bringToFront",
                json!({}),
                ErrorCode::TargetChanged,
            )
            .await?;
        let viewport = self
            .cdp()
            .query(
                Some(&session),
                "Page.getLayoutMetrics",
                json!({}),
                ErrorCode::InputFailed,
            )
            .await?;
        let viewport = &viewport["cssVisualViewport"];
        let (width, height) = parse_scroll_viewport_dimensions(viewport)?;
        self.ensure_document(&session, &document).await?;
        self.cdp().action(Some(&session), "Input.dispatchMouseEvent", json!({"type":"mouseWheel","x":width / 2.0,"y":height / 2.0,"deltaX":delta_x,"deltaY":delta_y}), ErrorCode::InputFailed).await?;
        Ok(delivered())
    }

    async fn resolve_input(
        &mut self,
        tab_id: &str,
        reference: &str,
    ) -> Result<(String, ElementHandle), Failure> {
        let element = self.element(tab_id, reference)?;
        let session = self.attach(tab_id).await?;
        self.ensure_document(&session, &element.document).await?;
        Ok((session, element))
    }

    async fn element_function(
        &mut self,
        session: &str,
        element: &ElementHandle,
        function: &'static str,
        mutates: bool,
    ) -> Result<Value, Failure> {
        self.ensure_document(session, &element.document).await?;
        let context = self.isolated_world(session, &element.document).await?;
        let resolved = self.cdp().query(Some(session), "DOM.resolveNode", json!({"backendNodeId":element.node,"executionContextId":context,"objectGroup":"vanora-browser-input"}), ErrorCode::TargetChanged).await?;
        let object = required_string(&resolved["object"], "objectId")?;
        let params = json!({"objectId":object,"functionDeclaration":function,"returnByValue":true});
        let result = if mutates {
            self.cdp()
                .action(
                    Some(session),
                    "Runtime.callFunctionOn",
                    params,
                    ErrorCode::InputFailed,
                )
                .await
        } else {
            self.cdp()
                .query(
                    Some(session),
                    "Runtime.callFunctionOn",
                    params,
                    ErrorCode::TargetChanged,
                )
                .await
        };
        // With a failed transport there is nothing to release until the browser stops.
        let result = result?;
        self.cdp()
            .query(
                Some(session),
                "Runtime.releaseObjectGroup",
                json!({"objectGroup":"vanora-browser-input"}),
                ErrorCode::TargetChanged,
            )
            .await
            .map_err(|error| if mutates { as_unknown(error) } else { error })?;
        if result.get("exceptionDetails").is_some() {
            let failure = Failure::new(
                ErrorCode::TargetChanged,
                "The browser element changed during input.",
            );
            return Err(if mutates {
                as_unknown(failure)
            } else {
                failure
            });
        }
        Ok(result["result"]["value"].clone())
    }

    pub(super) async fn isolated_world(
        &mut self,
        session: &str,
        document: &Document,
    ) -> Result<u64, Failure> {
        let world = self
            .cdp()
            .query(
                Some(session),
                "Page.createIsolatedWorld",
                json!({"frameId":document.frame,"worldName":"vanora-browser"}),
                ErrorCode::TargetChanged,
            )
            .await?;
        world["executionContextId"]
            .as_u64()
            .ok_or_else(super::invalid_response)
    }

    async fn send_key(&mut self, session: &str, key: &Key) -> Result<(), Failure> {
        let mut down = json!({"type":"rawKeyDown","key":key.key,"code":key.code,"modifiers":key.modifiers,"windowsVirtualKeyCode":key.virtual_code});
        if let Some(text) = key.text() {
            down["text"] = json!(text);
            down["unmodifiedText"] = json!(text);
            down["type"] = json!("keyDown");
        }
        self.cdp()
            .action(
                Some(session),
                "Input.dispatchKeyEvent",
                down,
                ErrorCode::InputFailed,
            )
            .await?;
        self.cdp().action(Some(session), "Input.dispatchKeyEvent", json!({"type":"keyUp","key":key.key,"code":key.code,"modifiers":key.modifiers,"windowsVirtualKeyCode":key.virtual_code}), ErrorCode::InputFailed).await.map_err(as_unknown)?;
        Ok(())
    }
}

struct Key {
    key: String,
    code: String,
    modifiers: u8,
    virtual_code: u8,
    printable: bool,
}

impl Key {
    fn parse(input: &str) -> Result<Self, Failure> {
        let mut modifiers = 0;
        let mut key = input;
        while key != "+" {
            let Some((prefix, rest)) = key.split_once('+') else {
                break;
            };
            let bit = match prefix {
                "Alt" => 1,
                "Control" | "Ctrl" => 2,
                "Meta" => 4,
                "Shift" => 8,
                _ => return Err(unsupported_key()),
            };
            if modifiers & bit != 0 {
                return Err(unsupported_key());
            }
            modifiers |= bit;
            key = rest;
        }
        key = if key == "Space" { " " } else { key };
        if let Some(virtual_code) = named_key(key) {
            return Ok(Self {
                key: key.to_owned(),
                code: key.to_owned(),
                modifiers,
                virtual_code,
                printable: false,
            });
        }
        let mut chars = key.chars();
        let character = chars
            .next()
            .filter(|character| !character.is_control())
            .ok_or_else(unsupported_key)?;
        if chars.next().is_some() {
            return Err(unsupported_key());
        }
        let (code, virtual_code) = match character {
            c if c.is_ascii_alphabetic() => (
                format!("Key{}", c.to_ascii_uppercase()),
                c.to_ascii_uppercase() as u8,
            ),
            c if c.is_ascii_digit() => (format!("Digit{c}"), c as u8),
            ' ' => ("Space".to_owned(), b' '),
            _ => (String::new(), 0),
        };
        let character = if modifiers & 8 == 8 {
            character.to_ascii_uppercase()
        } else {
            character
        };
        Ok(Self {
            key: character.to_string(),
            code,
            modifiers,
            virtual_code,
            printable: true,
        })
    }

    fn text(&self) -> Option<&str> {
        if self.modifiers & 7 != 0 {
            return None;
        }
        if self.key == "Enter" {
            return Some("\r");
        }
        self.printable.then_some(&self.key)
    }
}

fn named_key(key: &str) -> Option<u8> {
    match key {
        "Backspace" => Some(8),
        "Tab" => Some(9),
        "Enter" => Some(13),
        "Escape" => Some(27),
        "PageUp" => Some(33),
        "PageDown" => Some(34),
        "End" => Some(35),
        "Home" => Some(36),
        "ArrowLeft" => Some(37),
        "ArrowUp" => Some(38),
        "ArrowRight" => Some(39),
        "ArrowDown" => Some(40),
        "Insert" => Some(45),
        "Delete" => Some(46),
        _ => key
            .strip_prefix('F')
            .and_then(|number| number.parse::<u8>().ok())
            .filter(|number| (1..=12).contains(number))
            .map(|number| number + 111),
    }
}

fn parse_scroll_viewport_dimensions(viewport: &Value) -> Result<(f64, f64), Failure> {
    let (Some(width), Some(height)) = (
        viewport["clientWidth"].as_f64(),
        viewport["clientHeight"].as_f64(),
    ) else {
        return Err(Failure::new(
            ErrorCode::InputFailed,
            "Chromium returned no visible viewport.",
        ));
    };
    if !(width > 0.0 && height > 0.0 && width.is_finite() && height.is_finite()) {
        return Err(Failure::new(
            ErrorCode::InputFailed,
            "Chromium viewport is too small to scroll.",
        ));
    }
    Ok((width, height))
}

fn unsupported_key() -> Failure {
    Failure::new(
        ErrorCode::UnsupportedAction,
        "A browser key is a single character or named key, optionally with Ctrl, Alt, Shift, or Meta.",
    )
}

#[cfg(test)]
mod tests {
    use crate::protocol::browser_use::Delivery;

    use super::*;

    #[test]
    fn parse_scroll_viewport_dimensions_rejects_zero_and_missing_sizes() {
        assert_eq!(
            parse_scroll_viewport_dimensions(&json!({"clientWidth": 800.0, "clientHeight": 600.0}))
                .unwrap(),
            (800.0, 600.0)
        );
        for invalid in [
            json!({"clientWidth": 0.0, "clientHeight": 600.0}),
            json!({"clientWidth": 800.0, "clientHeight": 0.0}),
            json!({"clientWidth": -10.0, "clientHeight": 600.0}),
            json!({"clientWidth": null, "clientHeight": 600.0}),
        ] {
            let err = parse_scroll_viewport_dimensions(&invalid).unwrap_err();
            assert_eq!(err.code, ErrorCode::InputFailed, "{invalid}");
            assert_eq!(err.delivery, Delivery::NotSent, "{invalid}");
        }
    }
}
