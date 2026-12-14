//! Edit only changed camera policies in the original private TOML.
use super::{replace, Config, Item, Profile, Saved, Table, MAX_BYTES};
use anyhow::{ensure, Context, Result};
use kestrel_wall::model::RecordingPolicy;
use std::collections::BTreeMap;
use toml_edit::value;

type Policies = BTreeMap<String, RecordingPolicy>;

impl Profile {
    pub(crate) fn recording_config(&self, running: &Config) -> Result<&Config> {
        let current = self.config.as_ref().context("Save your cameras first.")?;
        // Allow revisiting pending per-camera changes before a restart, but
        // never edit a different camera list, disk or global retention policy.
        let mut expected = running.clone();
        expected.recording.clone_from(&current.recording);
        ensure!(
            *current == expected,
            "The profile changed. Reopen Kestrel before editing camera recording."
        );
        ensure!(
            current.store.is_some(),
            "Choose a recording folder in Recording setup first."
        );
        Ok(current)
    }

    pub(crate) fn needs_expiry_consent(&self, next: &Policies) -> Result<bool> {
        let current = self.config.as_ref().context("Save your cameras first.")?;
        let default = current.recording_default();
        // Returning the last override to the original global motion policy
        // also restores its coverage of cameras no longer in the profile.
        let global =
            !current.recording.is_empty() && next.is_empty() && default.retention_hours.is_some();
        Ok(global
            || current.camera.iter().any(|camera| {
                let old = current.policy(&camera.id);
                let rule = next.get(&camera.id).copied().unwrap_or(default);
                rule.retention_hours.is_some_and(|hours| {
                    old.mode != rule.mode || old.retention_hours.is_none_or(|prior| hours < prior)
                })
            }))
    }

    pub(crate) fn save_policies(&self, next: Policies, approved: bool) -> Result<Saved> {
        let current = self.config.as_ref().context("Save your cameras first.")?;
        let folder = self.folder.as_ref().context("Reopen your camera file.")?;
        ensure!(current.store.is_some(), "Choose a recording folder first.");
        if current.recording == next {
            folder.check(&self.path, &self.original)?;
            return Ok(Saved::Unchanged);
        }
        ensure!(
            approved || !self.needs_expiry_consent(&next)?,
            "Confirm permanent deletion before saving."
        );
        let mut doc = self.document()?;
        let root = doc.as_table_mut();
        if !root.contains_key("recording") {
            let mut group = Table::new();
            group.set_implicit(true);
            root["recording"] = Item::Table(group);
        }
        const FORMAT: &str = "Use [recording.camera_id] sections to edit these settings.";
        let group = root["recording"].as_table_mut().context(FORMAT)?;
        for id in current.recording.keys() {
            if !next.contains_key(id) {
                group.remove(id);
            }
        }
        for (id, rule) in &next {
            if current.recording.get(id) == Some(rule) {
                continue;
            }
            rule.validate()?;
            let table = group
                .entry(id)
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .context(FORMAT)?;
            replace(
                table,
                "mode",
                value(if rule.motion() {
                    "motion"
                } else {
                    "continuous"
                }),
            );
            if let Some(hours) = rule.retention_hours {
                replace(table, "retention_hours", value(i64::from(hours)));
            } else {
                table.remove("retention_hours");
            }
            replace(
                table,
                "pre_trigger_seconds",
                value(i64::from(rule.pre_trigger_seconds)),
            );
            replace(
                table,
                "post_trigger_seconds",
                value(i64::from(rule.post_trigger_seconds)),
            );
        }
        if group.is_empty() {
            root.remove("recording");
        }
        let data = doc.to_string();
        let mut expected = current.clone();
        expected.recording = next;
        ensure!(
            data.len() as u64 <= MAX_BYTES && Config::parse(&data)? == expected,
            "Could not verify camera recording settings. Nothing saved."
        );
        folder
            .replace(&self.path, &self.original, &data, || Ok(()))
            .map(|(saved, _)| saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::model::RecordingMode;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    fn write(path: &std::path::Path, data: &str) -> Result<()> {
        fs::write(path, data)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    #[test]
    fn camera_changes_preserve_other_policies_and_require_consent_for_deletion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cameras.toml");
        let example = include_str!("../../../cameras.example.toml");
        let data = format!("store='/private/archive'\nmotion_only=true\nretention_hours=72\n{example}\n[recording.garage]\nmode='motion' # garage note\n");
        write(&path, &data)?;
        let profile = Profile::read(&path)?;
        let running = Config::load(&path)?;
        let current = profile.recording_config(&running)?;
        let mut next = current.recording.clone();
        let mut gate = current.policy("gate");
        gate.mode = RecordingMode::Continuous;
        gate.retention_hours = Some(168);
        next.insert("gate".into(), gate);
        assert!(profile.save_policies(next.clone(), false).is_err());
        assert_eq!(fs::read_to_string(&path)?, data);
        assert!(profile.save_policies(next.clone(), true)? == Saved::Done);
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains(example) && saved.contains("mode='motion' # garage note"));
        let profile = Profile::read(&path)?;
        let current = profile.recording_config(&running)?;
        assert_eq!(current.recording, next);
        assert!(profile.save_policies(next.clone(), false)? == Saved::Unchanged);
        gate.retention_hours = Some(72);
        next.insert("gate".into(), gate);
        assert!(profile.save_policies(next.clone(), false).is_err());
        gate.retention_hours = None;
        next.insert("gate".into(), gate);
        assert!(profile.save_policies(next, false)? == Saved::Done);
        let profile = Profile::read(&path)?;
        assert!(profile.save_policies(Policies::new(), false).is_err());
        profile.save_policies(Policies::new(), true)?;
        let loaded = Config::load(&path)?;
        assert!(loaded.recording.is_empty());
        assert_eq!(loaded.policy("gate"), running.recording_default());
        assert!(!fs::read_to_string(path)?.contains("[recording"));
        Ok(())
    }

    #[test]
    fn stale_settings_do_not_overwrite_another_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cameras.toml");
        let data = format!(
            "store='/private/archive'\n{}",
            include_str!("../../../cameras.example.toml")
        );
        write(&path, &data)?;
        let profile = Profile::read(&path)?;
        let running = Config::load(&path)?;
        let mut next = Policies::new();
        next.insert(
            "gate".into(),
            RecordingPolicy {
                mode: RecordingMode::Motion,
                post_trigger_seconds: 300,
                pre_trigger_seconds: 0,
                retention_hours: None,
            },
        );
        profile.save_policies(next.clone(), false)?;
        let current = Config::load(&path)?;
        assert_eq!(current.recording, next);
        let profile = Profile::read(&path)?;
        assert!(profile.recording_config(&running).is_ok());
        let changed = data.replace("Gate", "Porch");
        write(&path, &changed)?;
        assert!(profile.save_policies(Policies::new(), true).is_err());
        assert!(Profile::read(&path)?.recording_config(&running).is_err());
        assert_eq!(fs::read_to_string(path)?, changed);
        Ok(())
    }
}
