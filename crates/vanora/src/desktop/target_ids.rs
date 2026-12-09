//! Keep native target identifiers inside the desktop helper.

use std::collections::HashMap;

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::desktop::Target;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::TargetKind;

    #[test]
    fn target_ids_are_opaque_stable_and_do_not_resolve_after_removal() {
        let mut ids = TargetIds::default();
        let native = Target {
            id: "native-handle:pid".into(),
            title: "Editor".into(),
            kind: TargetKind::Window,
        };
        let [public] = ids.refresh(vec![native.clone()]).try_into().unwrap();
        assert_ne!(public.id, native.id);
        assert_eq!(ids.resolve(&public).unwrap(), native);
        assert!(ids.resolve(&native).is_err());
        assert_eq!(
            ids.refresh(vec![native.clone()]).as_slice(),
            std::slice::from_ref(&public)
        );

        ids.refresh(Vec::new());
        assert!(ids.resolve(&public).is_err());
        let [reopened] = ids.refresh(vec![native.clone()]).try_into().unwrap();
        assert_ne!(reopened.id, public.id);
        ids.clear();
        assert!(ids.resolve(&reopened).is_err());
    }
}
