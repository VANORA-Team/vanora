//! Named Vanora server connections available to the terminal frontend.

use std::collections::BTreeMap;

use serde::Deserialize;
use url::{Host, Url};

use super::*;

pub(crate) type HostProfiles = BTreeMap<String, HostProfile>;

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
            let names = self
                .autocomplete
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>();
            tabs[*active].app.status = if names.is_empty() {
                "Configure named hosts in ~/.vanora/hosts.json".to_owned()
            } else {
                format!("Use /host <name> · {}", names.join(" · "))
            };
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
        }) = result
        {
            let mut tab = Tab::new_remote(id, connection, &remote, event_tx.clone());
            tab.app.host_autocomplete_items = Arc::clone(&self.autocomplete);
            self.modes
                .insert(Some(name), SessionMode::Remote(Box::new(remote)));
            tabs.push(tab);
            if requester_is_active {
                *active = tabs.len() - 1;
            }
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostProfile {
    url: String,
    token_env: String,
}

pub(crate) fn load_profiles() -> Result<HostProfiles> {
    let path = match env::var_os("VANORA_HOSTS_PATH").filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => user_config_dir()?.join("hosts.json"),
    };
    let profiles: HostProfiles = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("read host profiles from {}", path.display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    for (name, profile) in &profiles {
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
    Ok(profiles)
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
        validate_host_url(&self.url).with_context(|| format!("host {name:?}"))?;
        let token = env::var(&self.token_env)
            .with_context(|| format!("read {} for host {name:?}", self.token_env))?;
        RemoteServerClient::new(&self.url, token).with_context(|| format!("host {name:?}"))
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
            let connection = remote.client.connect_session(&session_id).await?;
            Ok::<_, anyhow::Error>(ConnectedRemoteTab {
                id: tab_id,
                remote,
                connection,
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
    fn permits_authenticated_profiles_over_https_or_loopback() {
        assert!(validate_host_url("https://example.test/vanora").is_ok());
        assert!(validate_host_url("http://[::1]:7717").is_ok());
        assert!(validate_host_url("http://localhost:7717").is_ok());
        assert!(validate_host_url("http://example.test/vanora").is_err());
    }
}
