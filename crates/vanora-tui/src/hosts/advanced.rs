//! User settings for the Relay endpoint and the local Core listener.

use std::{
    fs, io,
    net::{IpAddr, SocketAddr},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use vanora_client::{relay::service_url, validate_pairing_name};
use vanora_protocol::lan::is_lan_ip;

use crate::{LineEditor, session::user_config_dir};

const LABELS: [&str; 3] = ["Relay URL", "Hostname", "Listen address"];
const DEFAULTS: [&str; 3] = ["Default Relay", "System hostname", "Auto (IP or IP:port)"];

/// Preferences shared by the remote menu and the Core launcher.
#[derive(Default, Deserialize, Serialize)]
pub struct RemoteOptions {
    pub relay_url: Option<String>,
    pub hostname: Option<String>,
    pub listen: Option<SocketAddr>,
}

impl RemoteOptions {
    pub fn load() -> Result<Self> {
        let path = user_config_dir()?.join("remote.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("read remote settings from {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    fn save(&self, directory: &Path) -> Result<()> {
        fs::create_dir_all(directory)?;
        let file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer_pretty(file.as_file(), self)?;
        file.as_file().sync_all()?;
        file.persist(directory.join("remote.json"))
            .context("save remote settings")?;
        Ok(())
    }
}

pub(crate) struct Advanced {
    fields: [LineEditor; LABELS.len()],
    pub(crate) selected: usize,
    pub(crate) error: Option<String>,
}

impl Advanced {
    pub(crate) const SAVE: usize = LABELS.len();

    pub(crate) fn open() -> Self {
        match RemoteOptions::load() {
            Ok(options) => Self::form(options, None),
            Err(error) => Self::form(RemoteOptions::default(), Some(format!("{error:#}"))),
        }
    }

    fn form(options: RemoteOptions, error: Option<String>) -> Self {
        Self {
            fields: [
                LineEditor::at_end(options.relay_url.unwrap_or_default()),
                LineEditor::at_end(options.hostname.unwrap_or_default()),
                LineEditor::at_end(
                    options
                        .listen
                        .map(|address| address.to_string())
                        .unwrap_or_default(),
                ),
            ],
            selected: 0,
            error,
        }
    }

    pub(crate) fn input(&self) -> Option<(&'static str, &str)> {
        Some((
            LABELS.get(self.selected)?,
            self.fields[self.selected].as_str(),
        ))
    }

    pub(crate) fn editor(&mut self) -> Option<&mut LineEditor> {
        self.fields.get_mut(self.selected)
    }

    pub(crate) fn field(&self, index: usize) -> Option<(&'static str, &'static str, &LineEditor)> {
        let input = self.fields.get(index)?;
        Some((LABELS[index], DEFAULTS[index], input))
    }

    pub(crate) fn save(&self) -> Result<()> {
        let options = self.options()?;
        options.save(&user_config_dir()?)
    }

    fn options(&self) -> Result<RemoteOptions> {
        let [url, hostname, listen] = self.fields.each_ref().map(|input| {
            let value = input.as_str().trim();
            (!value.is_empty()).then_some(value)
        });
        let relay_url = url.map(service_url).transpose()?.map(|url| url.to_string());
        if let Some(hostname) = hostname {
            validate_pairing_name(hostname)?;
        }
        let listen = listen.map(parse_listen_address).transpose()?;
        Ok(RemoteOptions {
            relay_url,
            hostname: hostname.map(str::to_owned),
            listen,
        })
    }
}

fn parse_listen_address(value: &str) -> Result<SocketAddr> {
    let address = value
        .parse::<SocketAddr>()
        .or_else(|_| value.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 7717)))
        .context("enter a listen IP address or IP:port")?;
    ensure!(
        is_lan_ip(address.ip()) || address.ip().is_loopback(),
        "listen address must be a private interface or loopback"
    );
    Ok(address)
}
