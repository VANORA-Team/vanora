//! An X11 clipboard owner serving only the text supplied for paste.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use x11rb::{
    NONE,
    connection::Connection,
    protocol::{
        Event,
        xproto::{
            Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
            SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Timestamp, Window,
            WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// Selection events require a responsive connection while the desktop helper is idle.
pub(super) struct Owner {
    window: Window,
    clipboard: Atom,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Owner {
    pub(super) fn owns_selection(&self, connection: &RustConnection) -> Result<bool> {
        Ok(connection
            .get_selection_owner(self.clipboard)?
            .reply()?
            .owner
            == self.window)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

pub(super) struct Selection {
    connection: RustConnection,
    window: Window,
    clipboard: Atom,
    targets: Atom,
    multiple: Atom,
    atom_pair: Atom,
    timestamp: Atom,
    utf8: Atom,
    text: Atom,
    mime: Atom,
    utf8_mime: Atom,
    value: String,
    latin1: Option<Vec<u8>>,
    time: Timestamp,
}

impl Selection {
    pub(super) fn prepare(display: Option<&str>, value: &str) -> Result<Self> {
        let (connection, screen) = RustConnection::connect(display)?;
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id()?;
        connection
            .create_window(
                0,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )?
            .check()?;
        let atom = |name: &[u8]| -> Result<Atom> {
            Ok(connection.intern_atom(false, name)?.reply()?.atom)
        };
        let clipboard = atom(b"CLIPBOARD")?;
        let targets = atom(b"TARGETS")?;
        let multiple = atom(b"MULTIPLE")?;
        let atom_pair = atom(b"ATOM_PAIR")?;
        let timestamp = atom(b"TIMESTAMP")?;
        let utf8 = atom(b"UTF8_STRING")?;
        let text = atom(b"TEXT")?;
        let mime = atom(b"text/plain")?;
        let utf8_mime = atom(b"text/plain;charset=utf-8")?;
        // The server timestamp identifies the clipboard takeover without reading any selection.
        connection
            .change_property8(PropMode::REPLACE, window, timestamp, AtomEnum::INTEGER, &[])?
            .check()?;
        let Event::PropertyNotify(event) = connection.wait_for_event()? else {
            anyhow::bail!("X11 did not report the clipboard ownership timestamp");
        };
        let latin1: Option<Vec<u8>> = value
            .chars()
            .map(|character| u8::try_from(u32::from(character)).ok())
            .collect();
        Ok(Self {
            connection,
            window,
            clipboard,
            targets,
            multiple,
            atom_pair,
            timestamp,
            utf8,
            text,
            mime,
            utf8_mime,
            value: value.to_owned(),
            latin1,
            time: event.time,
        })
    }

    pub(super) fn claim(self) -> Result<Owner> {
        self.connection
            .set_selection_owner(self.window, self.clipboard, self.time)?
            .check()?;
        ensure!(
            self.connection
                .get_selection_owner(self.clipboard)?
                .reply()?
                .owner
                == self.window,
            "X11 did not grant clipboard selection ownership"
        );
        let mut owner = Owner {
            window: self.window,
            clipboard: self.clipboard,
            stopped: Arc::new(AtomicBool::new(false)),
            worker: None,
        };
        let stopped = Arc::clone(&owner.stopped);
        owner.worker = Some(
            thread::Builder::new()
                .name("x11-clipboard".to_owned())
                .spawn(move || self.serve(&stopped))?,
        );
        Ok(owner)
    }

    fn serve(self, stopped: &AtomicBool) {
        while !stopped.load(Ordering::Acquire) {
            match self.connection.poll_for_event() {
                Ok(Some(Event::SelectionRequest(request)))
                    if request.selection == self.clipboard =>
                {
                    let _ = self.respond(request);
                }
                Ok(Some(Event::SelectionClear(event))) if event.selection == self.clipboard => {
                    break;
                }
                Err(_) => break,
                Ok(None) => thread::park_timeout(Duration::from_millis(10)),
                Ok(Some(_)) => {}
            }
        }
        let _ = self.connection.destroy_window(self.window);
        let _ = self.connection.flush();
    }

    fn respond(&self, request: SelectionRequestEvent) -> Result<()> {
        let requested = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        let converted = if request.target == self.multiple {
            request.property != NONE && self.convert_multiple(request.requestor, requested).is_ok()
        } else {
            self.convert(request.requestor, request.target, requested)
                .is_ok()
        };
        self.connection
            .send_event(
                false,
                request.requestor,
                EventMask::NO_EVENT,
                SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property: if converted { requested } else { NONE },
                },
            )?
            .check()?;
        Ok(())
    }

    fn convert_multiple(&self, requestor: Window, property: Atom) -> Result<()> {
        // Only these conversion arguments are read. The previous clipboard is never requested.
        let reply = self
            .connection
            .get_property(false, requestor, property, self.atom_pair, 0, 32)?
            .reply()?;
        let mut pairs: Vec<Atom> = reply
            .value32()
            .context("Invalid X11 clipboard targets")?
            .collect();
        let (conversions, trailing) = pairs.as_chunks_mut::<2>();
        ensure!(
            reply.bytes_after == 0 && trailing.is_empty(),
            "Invalid X11 clipboard target pairs"
        );
        for pair in conversions {
            if pair[1] == NONE
                || pair[1] == property
                || self.convert(requestor, pair[0], pair[1]).is_err()
            {
                pair[1] = NONE;
            }
        }
        self.connection
            .change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                self.atom_pair,
                &pairs,
            )?
            .check()?;
        Ok(())
    }

    fn convert(&self, requestor: Window, target: Atom, property: Atom) -> Result<()> {
        let mode = PropMode::REPLACE;
        if target == self.targets {
            let mut supported = vec![
                self.targets,
                self.multiple,
                self.timestamp,
                self.utf8,
                self.text,
                self.mime,
                self.utf8_mime,
            ];
            if self.latin1.is_some() {
                supported.push(AtomEnum::STRING.into());
            }
            self.connection
                .change_property32(mode, requestor, property, AtomEnum::ATOM, &supported)?
                .check()?;
        } else if target == self.timestamp {
            self.connection
                .change_property32(mode, requestor, property, AtomEnum::INTEGER, &[self.time])?
                .check()?;
        } else {
            let (encoding, bytes) = if target == Atom::from(AtomEnum::STRING) {
                (
                    target,
                    self.latin1
                        .as_deref()
                        .context("X11 clipboard text requires UTF-8")?,
                )
            } else if target == self.text {
                (self.utf8, self.value.as_bytes())
            } else {
                ensure!(
                    [self.utf8, self.mime, self.utf8_mime].contains(&target),
                    "Unsupported X11 clipboard target"
                );
                (target, self.value.as_bytes())
            };
            self.connection
                .change_property8(mode, requestor, property, encoding, bytes)?
                .check()?;
        }
        Ok(())
    }
}
