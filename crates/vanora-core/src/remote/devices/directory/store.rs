//! Private, controller-local grants and per-account device caches.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use data_encoding::HEXLOWER;
use ring::hmac;
use serde::{Deserialize, Serialize};

use super::{Device, config_dir};

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Directory {
    manual: BTreeMap<String, Pairing>,
    accounts: BTreeMap<String, BTreeMap<String, Device>>,
}

#[derive(Deserialize, Serialize)]
struct Pairing {
    device: Device,
    bearer_token: String,
}

pub(super) fn account_tag(key: &[u8; 32]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    HEXLOWER.encode(hmac::sign(&key, b"vanora local device directory v1").as_ref())
}

impl Directory {
    pub(super) fn load() -> Result<Self> {
        Self::read(&config_dir()?.join("devices.json"))
    }

    fn read(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => {
                let saved: Self = serde_json::from_slice(&bytes)
                    .with_context(|| format!("read device directory at {}", path.display()))?;
                let manual = saved.manual.iter().map(|(id, pair)| (id, &pair.device));
                let accounts = saved.accounts.values().flatten();
                ensure!(
                    manual
                        .chain(accounts)
                        .all(|(id, device)| id == &device.host_id),
                    "saved device identity does not match its directory key"
                );
                Ok(saved)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    pub(super) fn update<Output>(edit: impl FnOnce(&mut Self) -> Output) -> Result<Output> {
        Self::update_at(&config_dir()?, edit)
    }

    pub(super) fn update_at<Output>(
        directory: &Path,
        edit: impl FnOnce(&mut Self) -> Output,
    ) -> Result<Output> {
        fs::create_dir_all(directory)?;
        let path = directory.join("devices.json");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        let mut devices = Self::read(&path)?;
        let before = serde_json::to_vec(&devices)?;
        let output = edit(&mut devices);
        let after = serde_json::to_vec(&devices)?;
        if before != after {
            let mut staged = tempfile::NamedTempFile::new_in(directory)?;
            staged.write_all(&after)?;
            staged.as_file().sync_all()?;
            crate::file_replace::persist(staged, &path).context("save device directory")?;
        }
        Ok(output)
    }

    pub(super) fn visible(&self, tag: Option<&str>) -> BTreeMap<String, Device> {
        let mut visible: BTreeMap<_, _> = self
            .manual
            .iter()
            .map(|(id, pairing)| (id.clone(), pairing.device.clone()))
            .collect();
        if let Some(tag) = tag
            && let Some(devices) = self.accounts.get(tag)
        {
            for (id, device) in devices {
                let row = visible.entry(id.clone()).or_insert_with(|| device.clone());
                row.account_tag = Some(tag.to_owned());
                row.retain_addresses(device);
            }
        }
        visible
    }

    pub(super) fn token(&self, host_id: &str) -> Option<&str> {
        self.manual
            .get(host_id)
            .map(|pair| pair.bearer_token.as_str())
    }

    pub(super) fn pair(&mut self, device: Device, bearer_token: String) -> Device {
        self.manual.insert(
            device.host_id.clone(),
            Pairing {
                device: device.clone(),
                bearer_token,
            },
        );
        device
    }

    pub(super) fn remember(&mut self, device: &Device) {
        if let Some(pair) = self.manual.get_mut(&device.host_id) {
            let mut current = device.clone();
            current.retain_addresses(&pair.device);
            current.account_tag = None;
            pair.device = current;
        }
        if let Some(tag) = &device.account_tag {
            let devices = self.accounts.entry(tag.clone()).or_default();
            let mut current = device.clone();
            if let Some(previous) = devices.get(&device.host_id) {
                current.retain_addresses(previous);
            }
            devices.insert(device.host_id.clone(), current);
        }
    }

    pub(super) fn withdraw(&mut self, tag: Option<&str>, host_id: &str) {
        if let Some(tag) = tag
            && let Some(devices) = self.accounts.get_mut(tag)
        {
            devices.remove(host_id);
            if devices.is_empty() {
                self.accounts.remove(tag);
            }
        }
    }

    pub(super) fn forget(&mut self, device: &Device) {
        self.withdraw(device.account_tag.as_deref(), &device.host_id);
        self.manual.remove(&device.host_id);
    }
}
