//! Named Vanora server connections available to the terminal frontend.

use std::{collections::BTreeMap, future::Future, pin::Pin};

use serde::Deserialize;
use url::{Host, Url};
use vanora_client::{
    LanHostCredentials, LanInvitation, LanPairingInvitation, RemoteServerHttpError,
};
use vanora_protocol::lan::INVITE_TTL_SECONDS;

use super::*;

pub(crate) type HostProfiles = BTreeMap<String, HostProfile>;
pub type StartLanHost =
    fn(Option<PathBuf>) -> Pin<Box<dyn Future<Output = Result<LanPairingInvitation>> + Send>>;

pub(crate) struct HostInvitation {
    name: String,
    code: String,
    qr: Option<PairingQr>,
}

pub(crate) enum HostPicker {
    List { names: Vec<String>, selected: usize },
    RemoteMenu { selected: usize },
    Invitation { input: String },
    Pairing,
    StartingHost,
    HostError(String),
    ShowInvitation(HostInvitation),
}

pub(crate) fn handle_picker_key(app: &mut App, key: KeyEvent) -> Option<Action> {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    let picker = app.host_picker.as_mut()?;
    if key.code == KeyCode::Esc {
        if !matches!(picker, HostPicker::Pairing | HostPicker::StartingHost) {
            app.host_picker = None;
        }
        return Some(Action::None);
    }
    match picker {
        HostPicker::List { names, selected } => match key.code {
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down => *selected = (*selected + 1).min(names.len().saturating_sub(1)),
            KeyCode::Enter => {
                if let Some(name) = names.get(*selected).cloned() {
                    app.host_picker = None;
                    return Some(Action::OpenHost(name));
                }
            }
            _ => {}
        },
        HostPicker::RemoteMenu { selected } => match key.code {
            KeyCode::Up => *selected = 0,
            KeyCode::Down => *selected = 1,
            KeyCode::Enter if *selected == 0 => return Some(Action::HostOnLan),
            KeyCode::Enter => {
                app.host_picker = Some(HostPicker::Invitation {
                    input: String::new(),
                });
                app.status = "Enter the pairing code or paste the scanned link".to_owned();
            }
            _ => {}
        },
        HostPicker::Invitation { input } => match key.code {
            _ if app
                .keymap
                .current()
                .matches(&key, keymap::CLIPBOARD_PASTE_IMAGE) =>
            {
                return Some(Action::PasteClipboard);
            }
            KeyCode::Enter if !input.is_empty() => {
                return Some(Action::PairHost(std::mem::take(input)));
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && (ch.is_ascii_graphic() || ch == ' ')
                    && input.len() < 8192 =>
            {
                input.push(ch)
            }
            _ => {}
        },
        HostPicker::ShowInvitation(invitation) => match key.code {
            KeyCode::Char('c' | 'C') => {
                return Some(Action::CopyLanPairingCode(invitation.code.clone()));
            }
            KeyCode::Char('r' | 'R') => return Some(Action::HostOnLan),
            _ => {}
        },
        HostPicker::HostError(_) if matches!(key.code, KeyCode::Char('r' | 'R')) => {
            return Some(Action::HostOnLan);
        }
        HostPicker::HostError(_) => {}
        HostPicker::Pairing | HostPicker::StartingHost => {}
    }
    Some(Action::None)
}

pub(crate) fn handle_picker_paste(app: &mut App, pasted: &str) -> bool {
    let Some(picker) = app.host_picker.as_mut() else {
        return false;
    };
    if let HostPicker::Invitation { input } = picker {
        let pasted = pasted.trim();
        if pasted.len() <= 8192 {
            *input = pasted.to_owned();
        } else {
            app.status = "LAN invitation is too large".to_owned();
        }
    }
    true
}

pub(crate) fn render_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    use crate::widgets::text;
    let Some(picker) = &app.host_picker else {
        return Vec::new();
    };
    let width = usize::from(width);
    let row = |token, value: &str| {
        Line::from(text::span(theme::fg(token), text::clip_text(value, width)))
    };
    let mut rows = vec![Line::default(), row("accent", "── Hosts ──")];
    match picker {
        HostPicker::List { names, selected } => {
            let start = selected.saturating_sub(6);
            for (index, name) in names.iter().enumerate().skip(start).take(7) {
                let (token, prefix) = if index == *selected {
                    ("accent", "› ")
                } else {
                    ("text", "  ")
                };
                rows.push(row(token, &format!("{prefix}{name}")));
            }
            if names.is_empty() {
                rows.push(row(
                    "dim",
                    "No saved hosts · Use /remote to pair · Esc close",
                ));
            } else {
                rows.push(row("dim", "↑/↓ select · Enter open · Esc close"));
            }
        }
        HostPicker::RemoteMenu { selected } => {
            rows[1] = row("accent", "── Remote connections ──");
            for (index, label) in ["Host this computer on LAN", "Pair with a LAN host"]
                .into_iter()
                .enumerate()
            {
                let (token, prefix) = if index == *selected {
                    ("accent", "› ")
                } else {
                    ("text", "  ")
                };
                rows.push(row(token, &format!("{prefix}{label}")));
            }
            rows.push(row("dim", "↑/↓ select · Enter open · Esc close"));
        }
        HostPicker::Invitation { input } => {
            if input.is_empty() {
                rows.push(row(
                    "text",
                    "Enter pairing code or paste scanned link · Esc cancel",
                ));
            } else {
                if input.len() <= 24
                    && input
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b' '))
                {
                    rows.push(row("text", &format!("Pairing code  {input}")));
                } else {
                    rows.push(row("text", "Invitation ready"));
                }
                rows.push(row("dim", "Enter pair · Backspace edit · Esc cancel"));
            }
        }
        HostPicker::Pairing => rows.push(row("text", "Pairing LAN host…")),
        HostPicker::StartingHost => rows.push(row("text", "Creating LAN invitation…")),
        HostPicker::HostError(error) => {
            rows.push(row("accent", "Could not create pairing code"));
            rows.extend(text::wrap_lines(&[Line::raw(error.clone())], width));
            rows.push(row("dim", "R retry · Esc close"));
        }
        HostPicker::ShowInvitation(_) => return Vec::new(),
    }
    rows.push(Line::default());
    rows
}

pub(crate) fn begin_hosting(
    start_lan_host: StartLanHost,
    requester: &mut Tab,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    requester.app.host_picker = Some(HostPicker::StartingHost);
    let directory = requester
        .local_resources
        .as_ref()
        .map(|local| local.directory.clone());
    let id = requester.id;
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let result = start_lan_host(directory)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((id, UiEvent::LanInvitationCreated(result)));
    });
}

pub(crate) fn finish_hosting(
    app: &mut App,
    result: std::result::Result<LanPairingInvitation, String>,
) {
    let invitation = result.and_then(|pairing| {
        let qr_text = pairing.qr_text().map_err(|error| format!("{error:#}"))?;
        let code = pairing.pairing_code.to_string();
        let qr = PairingQr::new(&qr_text);
        Ok(HostInvitation {
            name: pairing.invitation.name,
            code,
            qr,
        })
    });
    match invitation {
        Ok(invitation) => {
            app.status = format!("Hosting {} on the local network", invitation.name);
            app.host_picker = Some(HostPicker::ShowInvitation(invitation));
        }
        Err(error) => {
            app.status = "Could not create LAN pairing code".to_owned();
            app.host_picker = Some(HostPicker::HostError(sanitize_terminal_text(&error)));
        }
    }
}

pub(crate) fn draw_invitation(app: &App, frame: &mut Frame) -> bool {
    let Some(HostPicker::ShowInvitation(invite)) = &app.host_picker else {
        return false;
    };
    use ratatui::style::{Color, Style};
    let area = frame.area();
    paint_line(
        frame,
        0,
        Line::styled(
            format!("LAN invitation · {}", invite.name),
            theme::fg("accent"),
        ),
    );
    paint_line(
        frame,
        1,
        Line::raw(format!(
            "Single use · Expires after {} minutes",
            INVITE_TTL_SECONDS / 60
        )),
    );
    paint_line(
        frame,
        2,
        Line::styled(
            format!("Pairing code  {}", invite.code),
            theme::fg("accent"),
        ),
    );
    paint_line(
        frame,
        3,
        Line::styled("C copy code · R regenerate · Esc close", theme::fg("dim")),
    );
    let qr_row = 5;
    let qr = invite
        .qr
        .as_ref()
        .and_then(|qr| qr.rows(usize::from(area.width)));
    if let Some(rows) = qr.filter(|rows| rows.len() + qr_row <= usize::from(area.height)) {
        let qr_style = Style::default().fg(Color::Black).bg(Color::White);
        for (offset, row) in rows.into_iter().enumerate() {
            paint_line(frame, qr_row + offset, Line::styled(row, qr_style));
        }
    } else {
        paint_line(
            frame,
            qr_row,
            Line::raw("Enter the pairing code in /remote on the other device."),
        );
    }
    paint_flash(frame, app);
    true
}

pub(crate) struct Hosts {
    profiles: HostProfiles,
    modes: HashMap<Option<Arc<str>>, SessionMode>,
    pending: HashSet<Arc<str>>,
    primary: Option<Arc<str>>,
    pub(crate) autocomplete: Arc<[PromptAutocompleteItem]>,
}

impl Hosts {
    pub(crate) fn new(profiles: HostProfiles, primary: &Tab, mode: SessionMode) -> Self {
        let autocomplete = autocomplete_items(&profiles, matches!(mode, SessionMode::Local(_)));
        Self {
            profiles,
            modes: HashMap::from([(primary.host.clone(), mode)]),
            pending: HashSet::new(),
            primary: primary.host.clone(),
            autocomplete,
        }
    }

    pub(crate) fn mode(&self, tab: &Tab) -> &SessionMode {
        &self.modes[&tab.host]
    }

    pub(crate) fn mode_mut(&mut self, tab: &Tab) -> &mut SessionMode {
        self.modes.get_mut(&tab.host).expect("registered tab host")
    }

    pub(crate) fn primary(&self) -> &SessionMode {
        &self.modes[&self.primary]
    }

    pub(crate) async fn open(
        &mut self,
        name: String,
        tabs: &mut Vec<Tab>,
        active: &mut usize,
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        if name.is_empty() {
            tabs[*active].app.cancel_prompt_autocomplete();
            tabs[*active].app.host_picker = Some(HostPicker::List {
                names: self
                    .autocomplete
                    .iter()
                    .map(|item| item.value.clone())
                    .collect(),
                selected: 0,
            });
            return;
        }
        let selected = tabs.iter().position(|tab| {
            tab.app.state != RunState::Unavailable
                && (tab.host.as_deref() == Some(name.as_str())
                    || (name == "local" && tab.remote_session_id.is_none()))
        });
        if let Some(selected) = selected {
            *active = selected;
            reset_double_key_timers(&mut tabs[selected].app);
            return;
        }
        if name == "local" && matches!(self.primary(), SessionMode::Local(_)) {
            match self
                .primary()
                .create_tab(*next_tab_id, event_tx.clone())
                .await
            {
                Ok(mut tab) => {
                    tab.app.host_autocomplete_items = Arc::clone(&self.autocomplete);
                    tabs.push(tab);
                    *active = tabs.len() - 1;
                    *next_tab_id += 1;
                }
                Err(error) => {
                    tabs[*active].app.status = format!("Could not open local session · {error:#}")
                }
            }
            return;
        }
        let Some(profile) = self.profiles.get(&name).cloned() else {
            tabs[*active].app.status = format!("Unknown Host · {}", sanitize_terminal_text(&name));
            return;
        };
        let name: Arc<str> = name.into();
        tabs[*active].app.status = format!("Connecting to {name}…");
        if self.pending.insert(Arc::clone(&name)) {
            request_host_tab(
                name,
                profile,
                &tabs[*active],
                *next_tab_id,
                event_tx.clone(),
            );
            *next_tab_id += 1;
        }
    }

    pub(crate) fn finish_open(
        &mut self,
        name: Arc<str>,
        requester: usize,
        result: std::result::Result<ConnectedRemoteTab, String>,
        tabs: &mut Vec<Tab>,
        active: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        self.pending.remove(&name);
        let requester_is_active = tabs[*active].id == requester;
        if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
            let connecting = format!("Connecting to {name}…");
            if tab.app.status == connecting {
                tab.app.status = match &result {
                    Ok(_) => format!("Connected to {name}"),
                    Err(error) => format!(
                        "Could not connect to {name} · {}",
                        sanitize_terminal_text(error)
                    ),
                };
            }
        }
        if let Ok(ConnectedRemoteTab {
            id,
            remote,
            connection,
            ..
        }) = result
        {
            let mut tab = Tab::new_remote(id, connection, &remote, None, event_tx.clone());
            tab.app.host_autocomplete_items = Arc::clone(&self.autocomplete);
            self.modes
                .insert(Some(name), SessionMode::Remote(Box::new(remote)));
            tabs.push(tab);
            if requester_is_active {
                *active = tabs.len() - 1;
            }
        }
    }

    pub(crate) fn begin_pair(
        &self,
        link: String,
        requester: &mut Tab,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        requester.app.host_picker = Some(HostPicker::Pairing);
        requester.app.status = "Pairing LAN host…".to_owned();
        let id = requester.id;
        let reserved = self
            .profiles
            .iter()
            .filter(|(_, profile)| matches!(profile, HostProfile::Configured(_)))
            .map(|(name, _)| name.clone())
            .collect::<HashSet<_>>();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let result = async {
                let invite = LanInvitation::from_pairing_input(&link).await?;
                let name = invite.name.clone();
                let device = env::var("COMPUTERNAME")
                    .or_else(|_| env::var("HOSTNAME"))
                    .unwrap_or_else(|_| "Vanora TUI".to_owned());
                let credentials = invite.pair(device).await?;
                tokio::task::spawn_blocking(move || {
                    let name = save_paired_host(name, &credentials, &reserved)?;
                    Ok::<_, anyhow::Error>((name, credentials))
                })
                .await?
            }
            .await
            .map_err(|error| {
                if error
                    .downcast_ref::<RemoteServerHttpError>()
                    .is_some_and(|error| error.status() == 401)
                {
                    "Invitation is no longer valid. Ask the host for a fresh invitation.".to_owned()
                } else {
                    format!("{error:#}")
                }
            });
            let _ = event_tx.send((id, UiEvent::LanPairingFinished { result }));
        });
    }

    pub(crate) fn finish_pair(
        &mut self,
        requester: usize,
        result: std::result::Result<(String, LanHostCredentials), String>,
        tabs: &mut [Tab],
        next_tab_id: &mut usize,
        event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    ) {
        match result {
            Ok((name, credentials)) => {
                let profile = HostProfile::Paired(credentials);
                self.profiles.insert(name.clone(), profile.clone());
                self.autocomplete = autocomplete_items(
                    &self.profiles,
                    matches!(self.primary(), SessionMode::Local(_)),
                );
                if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                    tab.app.host_picker = None;
                    tab.app.status = format!("Connecting to {name}…");
                    let name: Arc<str> = name.into();
                    if self.pending.insert(Arc::clone(&name)) {
                        request_host_tab(name, profile, tab, *next_tab_id, event_tx.clone());
                        *next_tab_id += 1;
                    }
                }
            }
            Err(error) => {
                if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == requester) {
                    tab.app.host_picker = Some(HostPicker::Invitation {
                        input: String::new(),
                    });
                    tab.app.status = format!(
                        "Could not pair LAN host · {}",
                        sanitize_terminal_text(&error)
                    );
                }
            }
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfiguredHost {
    url: String,
    token_env: String,
}

#[derive(Clone)]
pub(crate) enum HostProfile {
    Configured(ConfiguredHost),
    Paired(LanHostCredentials),
}

pub(crate) fn load_profiles() -> Result<HostProfiles> {
    let path = match env::var_os("VANORA_HOSTS_PATH").filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => user_config_dir()?.join("hosts.json"),
    };
    let manual: BTreeMap<String, ConfiguredHost> = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("read host profiles from {}", path.display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    for (name, profile) in &manual {
        anyhow::ensure!(
            name != "local"
                && (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "invalid host name {name:?} in {}",
            path.display()
        );
        anyhow::ensure!(
            !profile.token_env.is_empty()
                && profile
                    .token_env
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "host {name:?} needs an environment variable name for token_env"
        );
    }
    let mut profiles: HostProfiles = manual
        .into_iter()
        .map(|(name, profile)| (name, HostProfile::Configured(profile)))
        .collect();
    for (name, credentials) in read_paired_hosts(&paired_hosts_path()?)? {
        profiles.insert(name, HostProfile::Paired(credentials));
    }
    Ok(profiles)
}

fn paired_hosts_path() -> Result<PathBuf> {
    Ok(user_config_dir()?.join("paired-hosts.json"))
}

fn read_paired_hosts(path: &Path) -> Result<BTreeMap<String, LanHostCredentials>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("read paired hosts at {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

fn save_paired_host(
    base: String,
    credentials: &LanHostCredentials,
    reserved: &HashSet<String>,
) -> Result<String> {
    use std::io::Write as _;
    let path = paired_hosts_path()?;
    let directory = path.parent().context("missing paired host directory")?;
    std::fs::create_dir_all(directory)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut hosts = read_paired_hosts(&path)?;
    let available_name = |name: &str| {
        !reserved.contains(name)
            && hosts
                .get(name)
                .is_none_or(|previous| previous.same_host(credentials))
    };
    let name = if available_name(&base) {
        base
    } else {
        (2..)
            .map(|index| format!("{base}-{index}"))
            .find(|candidate| available_name(candidate))
            .context("no available LAN host name")?
    };
    hosts.insert(name.clone(), credentials.clone());
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut staged, &hosts)?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    staged.persist(&path).context("save paired LAN host")?;
    Ok(name)
}

fn validate_host_url(raw: &str) -> Result<()> {
    let url = Url::parse(raw).context("parse host URL")?;
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(domain)) => domain == "localhost",
        None => false,
    };
    anyhow::ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "host URL must use HTTPS (HTTP is accepted on loopback)"
    );
    Ok(())
}

impl HostProfile {
    pub(crate) fn client(&self, name: &str) -> Result<RemoteServerClient> {
        match self {
            Self::Paired(credentials) => credentials.client(),
            Self::Configured(profile) => {
                validate_host_url(&profile.url).with_context(|| format!("host {name:?}"))?;
                let token = env::var(&profile.token_env)
                    .with_context(|| format!("read {} for host {name:?}", profile.token_env))?;
                RemoteServerClient::new(&profile.url, token)
                    .with_context(|| format!("host {name:?}"))
            }
        }
    }
}

pub(crate) fn autocomplete_items(
    profiles: &HostProfiles,
    has_local: bool,
) -> Arc<[PromptAutocompleteItem]> {
    has_local
        .then_some("local")
        .into_iter()
        .chain(profiles.keys().map(String::as_str))
        .map(|name| PromptAutocompleteItem {
            value: name.to_owned(),
            label: name.to_owned(),
            description: String::new(),
            is_directory: false,
        })
        .collect::<Vec<_>>()
        .into()
}

pub(crate) fn request_host_tab(
    name: Arc<str>,
    profile: HostProfile,
    requester: &Tab,
    tab_id: usize,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    let requester_id = requester.id;
    let keymap = requester.app.keymap.clone();
    tokio::spawn(async move {
        let result = async {
            let client = profile.client(&name)?;
            let remote =
                RemoteSessionMode::connect(client, Some(Arc::clone(&name)), keymap).await?;
            let session_id = if let Some(id) = remote.access.session_id() {
                id.to_owned()
            } else if let Some(id) = remote.client.list_sessions().await?.into_iter().next() {
                id
            } else {
                remote.client.create_session().await?
            };
            let connection = remote
                .client
                .connect_session_with_subagents(&session_id, None)
                .await?;
            Ok::<_, anyhow::Error>(ConnectedRemoteTab {
                id: tab_id,
                remote,
                connection,
                prefill: None,
                history_anchor: None,
            })
        }
        .await
        .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send((
            requester_id,
            UiEvent::HostTabOpened {
                name,
                result: Box::new(result),
            },
        ));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_picker_copies_the_displayed_lan_code() {
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let code = "AAAA-AAAA-AAAA-AAAA-AAAA";
        finish_hosting(
            &mut app,
            Ok(LanPairingInvitation {
                invitation: LanInvitation {
                    name: "test-host".into(),
                    url: "https://192.168.0.10:7717".into(),
                    certificate: "fixture".into(),
                    code: "0".repeat(64),
                },
                pairing_code: vanora_client::LanPairingCode::parse(code).unwrap(),
            }),
        );
        let action = handle_picker_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
        );
        assert!(matches!(action, Some(Action::CopyLanPairingCode(copied)) if copied == code));
    }

    #[test]
    fn host_picker_keeps_pairing_errors_visible_and_can_retry() {
        crate::widgets::init_test_theme();
        let mut app = App::new("test-provider", None, "test-model", String::new(), None);
        let message = "Pairing codes require an updated background Core";
        finish_hosting(&mut app, Err(message.to_owned()));
        let panel = render_picker(&app, 80);
        assert!(panel.iter().any(|line| line.to_string().contains(message)));
        let action = handle_picker_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
        );
        assert!(matches!(action, Some(Action::HostOnLan)));
    }

    #[test]
    fn permits_authenticated_profiles_over_https_or_loopback() {
        assert!(validate_host_url("https://example.test/vanora").is_ok());
        assert!(validate_host_url("http://[::1]:7717").is_ok());
        assert!(validate_host_url("http://localhost:7717").is_ok());
        assert!(validate_host_url("http://example.test/vanora").is_err());
    }
}
