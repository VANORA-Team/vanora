//! Keep native target identifiers inside the desktop helper.

use std::collections::HashMap;

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::computer_use::Target;

#[derive(Default)]
pub(crate) struct TargetIds {
    native: HashMap<String, String>,
}

impl TargetIds {
    pub(crate) fn refresh(&mut self, mut targets: Vec<Target>) -> Vec<Target> {
        let mut previous: HashMap<_, _> = self
            .native
            .drain()
            .map(|(id, native)| (native, id))
            .collect();
        for target in &mut targets {
            let id = previous
                .remove(&target.id)
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let native = std::mem::replace(&mut target.id, id.clone());
            self.native.insert(id, native);
        }
        targets
    }

    pub(crate) fn resolve(&self, target: &Target) -> Result<Target> {
        let id = self
            .native
            .get(&target.id)
            .context("Desktop target is no longer listed")?;
        Ok(Target {
            id: id.clone(),
            title: target.title.clone(),
            kind: target.kind,
        })
    }

    pub(crate) fn clear(&mut self) {
        self.native.clear();
    }
}
