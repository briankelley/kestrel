//! A recording change is scoped to four existing fields. Prepare and
//! save both run off the GTK thread and never launch a recorder.
use super::{replace, Config, Profile, Saved, MAX_BYTES};
use anyhow::{ensure, Context, Result};
use kestrel_wall::storage::Location;
use std::{path::PathBuf, sync::Arc};
use toml_edit::value;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::setup) struct Draft {
    pub path: PathBuf,
    pub motion: bool,
    pub hours: Option<u32>,
}

impl Draft {
    pub fn initial(config: &Config) -> Self {
        Self {
            path: config.store.clone().unwrap_or_default(),
            motion: config.store.is_none() || config.motion_only,
            hours: config.retention_hours,
        }
    }

    pub fn policy(&self) -> String {
        if !self.motion {
            "Continuous recording  ·  No automatic deletion".into()
        } else if let Some(hours) = self.hours {
            format!("Motion only  ·  Delete after {hours} h")
        } else {
            "Motion only  ·  No automatic deletion".into()
        }
    }
}

pub(in crate::setup) struct Plan {
    profile: Arc<Profile>,
    location: Location,
    config: Config,
    data: String,
    pub available: u64,
    pub changed_folder: bool,
    pub new_expiry: bool,
}

impl Plan {
    pub fn prepare(profile: Arc<Profile>, draft: Draft) -> Result<Self> {
        Self::build(profile, draft, Location::detect_uuid)
    }

    fn build(
        profile: Arc<Profile>,
        draft: Draft,
        detect: impl FnOnce(&Location) -> Option<String>,
    ) -> Result<Self> {
        let current = profile
            .config
            .as_ref()
            .context("Save the camera list first.")?;
        let changed_folder = current.store.as_ref() != Some(&draft.path);
        let path = draft
            .path
            .to_str()
            .context("Use a UTF-8 recording folder.")?;
        ensure!(
            draft.path.is_absolute() && !path.chars().any(char::is_control),
            "Choose an existing folder using its full path."
        );
        ensure!(
            draft
                .hours
                .is_none_or(|h| draft.motion && (1..=8760).contains(&h)),
            "Choose 1 to 8760 hours for motion recordings."
        );
        let mut cfg = current.clone();
        cfg.store = Some(draft.path.clone());
        cfg.motion_only = draft.motion;
        cfg.retention_hours = draft.hours;
        if changed_folder {
            cfg.store_uuid = None;
        }
        let location = Location::inspect(&cfg)?;
        if changed_folder {
            require_empty(&location)?;
            cfg.store_uuid = detect(&location);
            ensure!(
                current.store_uuid.is_none() || cfg.store_uuid.is_some(),
                "Cannot verify a filesystem UUID here. Choose a folder on an identified disk."
            );
        }
        let available = location.recheck(&cfg)?;
        let mut doc = profile.document()?;
        let root = doc.as_table_mut();
        if changed_folder {
            replace(root, "store", value(path));
            if let Some(uuid) = &cfg.store_uuid {
                replace(root, "store_uuid", value(uuid));
            }
        }
        if cfg.motion_only != current.motion_only {
            replace(root, "motion_only", value(cfg.motion_only));
        }
        if cfg.retention_hours != current.retention_hours {
            if let Some(hours) = cfg.retention_hours {
                replace(root, "retention_hours", value(i64::from(hours)));
            } else {
                root.remove("retention_hours");
            }
        }
        let data = doc.to_string();
        ensure!(
            data.len() as u64 <= MAX_BYTES && Config::parse(&data)? == cfg,
            "Could not verify the new recording profile. Nothing saved."
        );
        let new_expiry = cfg.retention_hours.is_some_and(|hours| {
            changed_folder || current.retention_hours.is_none_or(|old| hours < old)
        }) || changed_folder
            && cfg.recording.values().any(|p| p.retention_hours.is_some());
        Ok(Self {
            profile,
            location,
            config: cfg,
            data,
            available,
            changed_folder,
            new_expiry,
        })
    }

    pub fn guarded(&self) -> bool {
        self.config.store_uuid.is_some()
    }

    pub fn changed(&self) -> bool {
        !self.profile.matches(&self.config)
    }

    pub fn requires_confirmation(&self) -> bool {
        self.new_expiry || self.changed_folder && !self.guarded()
    }

    pub fn save(self, confirmed: bool) -> Result<Saved> {
        ensure!(
            confirmed || !self.requires_confirmation(),
            "Confirm the recording changes before saving."
        );
        let folder = self
            .profile
            .folder
            .as_ref()
            .context("Camera folder unavailable.")?;
        folder.check(&self.profile.path, &self.profile.original)?;
        if !self.changed() {
            return Ok(Saved::Unchanged);
        }
        folder.replace(
            &self.profile.path,
            &self.profile.original,
            &self.data,
            || {
                self.location.recheck(&self.config)?;
                if self.changed_folder {
                    require_empty(&self.location)?;
                }
                Ok(())
            },
        )
    }
}

fn require_empty(location: &Location) -> Result<()> {
    ensure!(
        location.empty()?,
        "Choose an empty folder for a new recording location. Existing files stay in place."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::profile::{Login, Row};
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    };

    fn fixture() -> Result<(tempfile::TempDir, PathBuf, Draft)> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("config.toml");
        let row = Row {
            name: "Front".into(),
            url: Some("rtsps://example.invalid/front".into()),
            ..Row::default()
        };
        Profile::read(&file)?.save(&[row], &Login::default())?;
        let source = fs::read_to_string(&file)?;
        fs::write(
            &file,
            format!("# Front door\nusername='hello'\npassword='sensitive'\n{source}"),
        )?;
        let store = temp.path().join("new");
        fs::DirBuilder::new().mode(0o700).create(&store)?;
        Ok((
            temp,
            file,
            Draft {
                path: store,
                motion: true,
                hours: Some(72),
            },
        ))
    }

    fn plan(file: &std::path::Path, draft: &Draft) -> Result<Plan> {
        Plan::build(Arc::new(Profile::read(file)?), draft.clone(), |_| None)
    }

    #[test]
    fn private_profile_changes_preserve_the_camera_login_and_require_retention_consent(
    ) -> Result<()> {
        let (_root, file, mut draft) = fixture()?;
        let original = fs::read_to_string(&file)?;
        let old = Config::parse(&original)?;
        if fs2::available_space(&draft.path)? < kestrel_wall::RECORDING_RESERVE_BYTES {
            assert!(plan(&file, &draft).is_err());
            return Ok(());
        }
        let first = plan(&file, &draft)?;
        assert!(first.new_expiry && first.changed_folder);
        assert!(first.save(false).is_err());
        assert_eq!(fs::read_to_string(&file)?, original);
        assert!(matches!(plan(&file, &draft)?.save(true)?, Saved::Done));
        let saved = Config::load(&file)?;
        assert!(
            saved.camera == old.camera
                && saved.password == old.password
                && saved.username == old.username
        );
        assert!(Draft::initial(&saved) == draft);
        assert!(fs::read_to_string(&file)?.contains("# Front door"));
        assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
        let unchanged = plan(&file, &draft)?;
        assert!(!unchanged.changed());
        let old_id = file.metadata()?.ino();
        assert!(matches!(unchanged.save(false)?, Saved::Unchanged));
        assert_eq!(file.metadata()?.ino(), old_id);
        fs::write(draft.path.join("kept"), b"existing")?;
        draft.hours = Some(24);
        assert!(plan(&file, &draft)?.save(false).is_err());
        draft.hours = Some(96);
        plan(&file, &draft)?.save(false)?;
        draft.motion = false;
        assert!(plan(&file, &draft).is_err());
        draft.hours = None;
        plan(&file, &draft)?.save(false)?;
        assert!(Draft::initial(&Config::load(&file)?) == draft);
        assert_eq!(fs::read(draft.path.join("kept"))?, b"existing");
        Ok(())
    }

    #[test]
    fn checking_does_not_create_or_adopt_a_folder_or_drop_disk_protection() -> Result<()> {
        let (_root, file, mut draft) = fixture()?;
        let original = fs::read_to_string(&file)?;
        let p = draft.path.clone();
        draft.path.push("missing");
        assert!(plan(&file, &draft).is_err());
        assert!(!draft.path.exists());
        draft.path = p;
        fs::set_permissions(&draft.path, fs::Permissions::from_mode(0o755))?;
        assert!(plan(&file, &draft).is_err());
        assert_eq!(draft.path.metadata()?.mode() & 0o777, 0o755);
        fs::set_permissions(&draft.path, fs::Permissions::from_mode(0o700))?;
        fs::write(draft.path.join(".keep"), b"private")?;
        assert!(plan(&file, &draft).is_err());
        assert_eq!(fs::read_to_string(&file)?, original);
        fs::remove_file(draft.path.join(".keep"))?;
        fs::write(
            &file,
            format!("store='/old'\nstore_uuid='0000-1111'\n{original}"),
        )?;
        assert!(plan(&file, &draft).is_err());
        Ok(())
    }

    #[test]
    fn prepared_plan_cannot_replace_a_newer_profile_or_use_a_changed_folder() -> Result<()> {
        let (_root, file, draft) = fixture()?;
        if fs2::available_space(&draft.path)? < kestrel_wall::RECORDING_RESERVE_BYTES {
            return Ok(());
        }
        let old = fs::read(&file)?;
        let first = plan(&file, &draft)?;
        fs::write(draft.path.join(".arrived"), b"someone else's files")?;
        assert!(first.save(true).is_err());
        assert_eq!(fs::read(&file)?, old);
        fs::remove_file(draft.path.join(".arrived"))?;
        let second = plan(&file, &draft)?;
        fs::rename(&draft.path, draft.path.with_extension("moved"))?;
        fs::DirBuilder::new().mode(0o700).create(&draft.path)?;
        assert!(second.save(true).is_err());
        assert_eq!(fs::read(&file)?, old);
        let third = plan(&file, &draft)?;
        fs::write(&file, "# changed by another session\n")?;
        assert!(third.save(true).is_err());
        assert_eq!(fs::read_to_string(&file)?, "# changed by another session\n");
        Ok(())
    }
}
