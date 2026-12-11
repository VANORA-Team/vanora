//! The host picker combines saved connections with devices published to the user's circles.

use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::{StreamExt, stream};

use crate::client::relay::{CircleAuthority, CircleDevice, CircleList};
use crate::tui::{shared_circles::Device, widgets::text};

use super::*;

#[cfg(test)]
mod tests;

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Picker {
    rows: Vec<Row>,
    pub(crate) selected: usize,
    request: Option<u64>,
    notice: Option<String>,
}

enum Row {
    Named(String),
    ReviewWorkspace,
    CircleDevice { circle: String, device: Device },
}

pub(crate) struct CircleDevices {
    rows: Vec<Row>,
    unavailable: usize,
}

impl Picker {
    pub(crate) fn new(names: impl IntoIterator<Item = String>, can_review: bool) -> Self {
        let rows = names
            .into_iter()
            .map(Row::Named)
            .chain(can_review.then_some(Row::ReviewWorkspace))
            .collect();
        Self {
            rows,
            selected: 0,
            request: None,
            notice: None,
        }
    }

    pub(crate) fn load_circles(
        &mut self,
        tab: &Tab,
        events: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        let authority = match shared_circles::authority(&tab.app) {
            Ok(authority) => authority,
            Err(error) => {
                self.notice = Some(format!("Circle devices unavailable · {error:#}"));
                return;
            }
        };
        let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        self.request = Some(request);
        let tab_id = tab.id;
        let events = events.clone();
        tokio::spawn(async move {
            let result = load_devices(&authority)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = events.send((tab_id, UiEvent::HostCircleDevices(request, result)));
        });
    }

    pub(crate) fn deliver(&mut self, request: u64, result: Result<CircleDevices, String>) {
        if self.request != Some(request) {
            return;
        }
        self.request = None;
        match result {
            Ok(devices) => {
                self.rows.extend(devices.rows);
                self.notice = (devices.unavailable > 0).then(|| {
                    format!(
                        "Could not load devices from {} circle(s)",
                        devices.unavailable
                    )
                });
            }
            Err(error) => {
                self.notice = Some(format!("Circle devices unavailable · {error}"));
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn handle_key(&mut self, code: KeyCode) -> Action {
        match code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.len().saturating_sub(1)),
            KeyCode::Enter => match self.rows.get(self.selected) {
                Some(Row::Named(name)) => return Action::OpenHost(name.clone()),
                Some(Row::ReviewWorkspace) => {
                    return Action::HostWorkspace(HostWorkspaceAction::ReviewCurrent);
                }
                Some(Row::CircleDevice { device, .. }) => {
                    return Action::OpenCircleDevice(Box::new(device.clone()));
                }
                None => {}
            },
            _ => {}
        }
        Action::None
    }

    pub(super) fn render(&self, width: usize, max_rows: usize) -> HostPickerRows {
        let row = |token, value: &str| {
            Line::from(text::span(theme::fg(token), text::clip_text(value, width)))
        };
        let mut output = HostPickerRows::default();
        output
            .lines
            .extend([Line::default(), row("accent", "── Hosts ──")]);
        let notice = if self.request.is_some() {
            Some("Loading circle devices…".to_owned())
        } else {
            self.notice.as_deref().map(sanitize_single_line)
        };
        let footer_rows = 1 + usize::from(notice.is_some() && max_rows >= 5);
        let visible = max_rows
            .saturating_sub(output.lines.len() + footer_rows)
            .clamp(1, 7);
        let first = self.selected.saturating_sub(visible - 1);
        for (index, entry) in self.rows.iter().enumerate().skip(first).take(visible) {
            let (token, prefix) = if index == self.selected {
                ("accent", "› ")
            } else {
                ("text", "  ")
            };
            output.mouse_rows.push((
                output.lines.len(),
                PickerMouseRow {
                    target: PickerMouseTarget::Hosts,
                    item: index,
                    activate: PickerMouseActivate::Immediate,
                },
            ));
            output.lines.push(match entry {
                Row::Named(name) => row(token, &format!("{prefix}{name}")),
                Row::ReviewWorkspace => row(token, &format!("{prefix}Workspace trust…")),
                Row::CircleDevice { circle, device } => {
                    let badge = "[Circle] ";
                    let remaining = width.saturating_sub(display_width(prefix) + badge.len() + 3);
                    let circle = text::clip_text(circle, remaining / 2);
                    let status = if device.info.online {
                        "Online"
                    } else {
                        "Offline"
                    };
                    let label = format!(
                        "{circle} / {} · {status}",
                        sanitize_single_line(&device.info.name),
                    );
                    let remaining = width.saturating_sub(display_width(prefix) + badge.len());
                    Line::from(vec![
                        text::span(theme::fg(token), text::clip_text(prefix, width)),
                        text::span(
                            theme::fg("accent").add_modifier(Modifier::BOLD),
                            text::clip_text(badge, width.saturating_sub(display_width(prefix))),
                        ),
                        text::span(theme::fg(token), text::clip_text(&label, remaining)),
                    ])
                }
            });
        }
        if let Some(notice) = notice
            && (footer_rows > 1 || self.rows.is_empty())
        {
            output.lines.push(row("dim", &notice));
        }
        let footer = if self.rows.is_empty() && self.request.is_none() {
            "No hosts · Use /remote to pair · Esc close"
        } else {
            "↑/↓ select · Enter open · Esc close"
        };
        output.lines.push(row("dim", footer));
        output
    }
}

async fn load_devices(authority: &CircleAuthority) -> Result<CircleDevices> {
    let client = authority.connect().await?;
    let CircleList {
        account_id,
        mut circles,
        ..
    } = client.list().await?;
    let mut names = BTreeMap::new();
    for circle in &mut circles {
        circle.name = sanitize_single_line(&circle.name);
        *names.entry(circle.name.clone()).or_insert(0) += 1;
    }
    circles.sort_by_cached_key(|circle| (circle.name.to_lowercase(), circle.id));
    let mut results = stream::iter(circles)
        .map(|circle| {
            let client = &client;
            async move {
                let devices = client.devices(circle.id).await?;
                Ok::<_, anyhow::Error>((
                    circle,
                    serde_json::from_value::<Vec<CircleDevice>>(devices)?,
                ))
            }
        })
        .buffered(4);
    let mut rows = Vec::new();
    let mut unavailable = 0;
    while let Some(result) = results.next().await {
        let Ok((circle, mut devices)) = result else {
            unavailable += 1;
            continue;
        };
        let label = if names[&circle.name] > 1 {
            format!("{} {}", &circle.id.simple().to_string()[..8], circle.name)
        } else {
            circle.name.clone()
        };
        devices.sort_by_cached_key(|device| (device.name.to_lowercase(), device.host_id.clone()));
        rows.extend(devices.into_iter().map(|device| Row::CircleDevice {
            circle: label.clone(),
            device: Device::new(circle.clone(), device, account_id),
        }));
    }
    Ok(CircleDevices { rows, unavailable })
}
