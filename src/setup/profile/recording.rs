//! A recording change is scoped to storage and retention. Prepare and
//! save both run off the GTK thread and never launch a recorder.
use super::{replace, Config, Profile, Saved, MAX_BYTES};
use anyhow::{ensure, Context, Result};
use kestrel_wall::storage::Location;
use std::{
    path::PathBuf,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use toml_edit::value;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::setup) struct Draft {
    pub path: PathBuf,
    pub motion: bool,
    pub hours: Option<u32>,
}

impl Draft {
    pub fn recorded(profile: &Profile) -> Option<Self> {
        profile.config.as_ref().map(Self::initial)
    }

    pub fn initial(config: &Config) -> Self {
        Self {
            path: config.store.clone().unwrap_or_default(),
            motion: config.store.is_none() || config.motion_only,
            hours: config.retention_hours,
        }
    }

    pub fn policy(&self) -> String {
        if !self.motion {
            "Continuous recording  ·  No new automatic deletions".into()
        } else if let Some(hours) = self.hours {
            format!("Motion only  ·  Delete after {hours} h")
        } else {
            "Motion only  ·  No new automatic deletions".into()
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
            cfg.store_identity = None;
        }
        let location = if changed_folder || cfg.store_uuid.is_some() {
            Location::inspect(&cfg)?
        } else {
            Location::for_recorder(&cfg)?
        };
        if changed_folder {
            require_empty(&location)?;
            cfg.store_uuid = detect(&location);
            ensure!(
                current.store_uuid.is_none() || cfg.store_uuid.is_some(),
                "Cannot verify a filesystem UUID here. Choose a folder on an identified disk."
            );
        }
        if changed_folder
            || (cfg.retention_hours.is_some()
                && current.retention_hours != cfg.retention_hours
                && cfg.store_identity.is_none())
        {
            cfg.store_identity = Some(location.identity()?);
        }
        let available = check_destination(&profile, &location, &cfg)?;
        let mut doc = profile.document()?;
        let root = doc.as_table_mut();
        if changed_folder {
            replace(root, "store", value(path));
            if let Some(uuid) = &cfg.store_uuid {
                replace(root, "store_uuid", value(uuid));
            }
        }
        if let Some(identity) = cfg
            .store_identity
            .as_ref()
            .filter(|_| cfg.store_identity != current.store_identity)
        {
            replace(root, "store_identity", value(identity.as_str()));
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

    pub fn has_uuid(&self) -> bool {
        self.config.store_uuid.is_some()
    }

    pub fn protected(&self) -> bool {
        self.has_uuid() || self.config.store_identity.is_some()
    }

    pub fn changed(&self) -> bool {
        !self.profile.matches(&self.config)
    }

    pub fn requires_confirmation(&self) -> bool {
        self.new_expiry || self.changed_folder && !self.has_uuid()
    }

    pub fn save(self, confirmed: bool) -> Result<Saved> {
        self.save_with(confirmed, Duration::from_secs(4), check_destination)
    }

    fn save_with(
        self,
        confirmed: bool,
        timeout: Duration,
        check: impl FnOnce(&Profile, &Location, &Config) -> Result<u64> + Send + 'static,
    ) -> Result<Saved> {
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
        let profile = self.profile.clone();
        // Keep the selected directory pinned until publication finishes,
        // even after the checking thread has returned its verdict.
        let pin = Arc::new(self.location);
        folder
            .replace(
                &self.profile.path,
                &self.profile.original,
                &self.data,
                || {
                    let location = pin.clone();
                    recheck(timeout, move || {
                        check(&profile, &location, &self.config)?;
                        if self.changed_folder {
                            require_empty(&location)?;
                        }
                        Ok(())
                    })
                },
            )
            .map(|(saved, _)| saved)
    }
}

// Only this caller holds the profile publication lock. A blocked recording
// disk keeps one read slot until it responds, never the pending save itself.
pub(super) fn recheck<T: Send + 'static>(
    timeout: Duration,
    read: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    static CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let start = Instant::now();
    let slot = CHECKS
        .try_acquire()
        .context("Recording disk checks are busy. Nothing saved.")?;
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("recording-recheck".into())
        .spawn(move || {
            let result = read();
            drop(slot);
            let _ = send.send(result);
        })?;
    match receive.recv_timeout(timeout.saturating_sub(start.elapsed())) {
        Ok(result) if start.elapsed() < timeout => result,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("Recording check interrupted. Nothing saved.")
        }
        _ => {
            anyhow::bail!("Recording disk check timed out. Nothing saved. Check the folder again.")
        }
    }
}

fn check_destination(profile: &Profile, location: &Location, cfg: &Config) -> Result<u64> {
    let old = profile.config.as_ref().context("Missing camera profile")?;
    // An ancestor of the profile can be an alias. Sharing names both
    // sidecars beside the resolved file, even before the folders exist.
    let resolved = Config::resolve(&profile.path)?;
    profile
        .folder
        .as_ref()
        .context("Camera folder unavailable.")?
        .check(&resolved, &profile.original)?;
    let mut keys = resolved.as_os_str().to_owned();
    keys.push(".web-keys");
    for sidecar in [
        kestrel_wall::accounts::resolved_directory(&resolved),
        PathBuf::from(keys),
    ] {
        ensure!(
            !location.root().starts_with(&sidecar) && !sidecar.starts_with(location.root()),
            "Choose a recording folder separate from the private account and key folders."
        );
    }
    if cfg.store != old.store {
        return location.recheck(cfg);
    }
    // Existing unguarded profiles can name a legacy symlink. Check both
    // its resolution and the pinned device and directory on every save.
    let path = cfg.store.as_ref().context("Missing recording folder")?;
    ensure!(
        old.store_uuid == cfg.store_uuid
            && (cfg.store_uuid.is_none() || path == location.root())
            && path.canonicalize()? == location.root(),
        "Recording folder changed. Check the folder again."
    );
    location.verify(cfg)?;
    if relaxes_expiry(old, cfg) {
        return Ok(fs2::available_space(location.media())?);
    }
    location.check_space()
}

fn relaxes_expiry(old: &Config, cfg: &Config) -> bool {
    old.store == cfg.store
        && old.store_uuid == cfg.store_uuid
        && (cfg.motion_only || cfg.retention_hours.is_none())
        && old
            .retention_hours
            .is_some_and(|before| cfg.retention_hours.is_none_or(|after| after > before))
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
    fn stopping_retention_warns_about_pending_deletions_in_both_modes() -> Result<()> {
        let (_root, _file, mut draft) = fixture()?;
        assert!(draft.policy().contains("72 h"));
        draft.hours = None;
        for motion in [false, true] {
            draft.motion = motion;
            assert!(draft.policy().contains("No new automatic deletions"));
        }
        Ok(())
    }

    #[test]
    fn folder_identity_protects_the_store_even_without_a_uuid() -> Result<()> {
        let (_root, file, mut draft) = fixture()?;
        let source = fs::read_to_string(&file)?;
        let store = format!(
            "store = {:?}\nmotion_only = true\nretention_hours = 72\n",
            draft.path
        );
        fs::write(&file, format!("{store}{source}"))?;
        draft.hours = None;
        assert!(!plan(&file, &draft)?.protected());
        let id = Location::inspect(&Config::load(&file)?)?.identity()?;
        fs::write(&file, format!("{store}store_identity = '{id}'\n{source}"))?;
        let checked = plan(&file, &draft)?;
        assert!(!checked.has_uuid() && checked.protected());
        Ok(())
    }

    #[test]
    fn resolved_sidecars_exclude_archives_even_with_an_aliased_ancestor() -> Result<()> {
        let (root, file, mut draft) = fixture()?;
        let real = root.path().join("real/config");
        fs::create_dir_all(&real)?;
        fs::rename(&file, real.join("cameras.toml"))?;
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(real.parent().unwrap(), &alias)?;
        let name = alias.join("config/cameras.toml");
        for suffix in ["web-keys", "web-access"] {
            draft.path = real.join(format!("cameras.toml.{suffix}"));
            fs::DirBuilder::new().mode(0o700).create(&draft.path)?;
            assert!(plan(&name, &draft)
                .err()
                .is_some_and(|error| error.to_string().contains("separate")));
            assert_eq!(fs::read_dir(&draft.path)?.count(), 0);
            fs::remove_dir(&draft.path)?;
        }
        // A legacy store may contain the profile itself. The private
        // folders must be kept clear even before Sharing creates them.
        let source = fs::read_to_string(&name)?;
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700))?;
        fs::write(
            &name,
            format!("store = {real:?}\nmotion_only = true\nretention_hours = 72\n{source}"),
        )?;
        draft.path = real;
        draft.hours = None;
        assert!(plan(&name, &draft)
            .err()
            .is_some_and(|error| error.to_string().contains("separate")));
        Ok(())
    }

    #[test]
    fn expired_recheck_releases_other_saves_and_cannot_publish_later() -> Result<()> {
        use crate::desktop_io::{self, Outcome, Setting};
        use std::sync::mpsc::sync_channel;
        let (_root, file, mut draft) = fixture()?;
        let source = fs::read_to_string(&file)?;
        let old = format!(
            "store = {:?}\nmotion_only = true\nretention_hours = 72\n{source}",
            draft.path
        );
        fs::write(&file, &old)?;
        draft.hours = None;
        let delayed = plan(&file, &draft)?;
        let context = glib::MainContext::new();
        context.with_thread_default(|| -> Result<()> {
            let (release, wait) = sync_channel(1);
            let (late, finished) = sync_channel(1);
            let (send, reply) = tokio::sync::oneshot::channel();
            desktop_io::save_for(
                Setting::Recording,
                move || {
                    delayed.save_with(
                        false,
                        Duration::from_millis(100),
                        move |_, location, cfg| {
                            wait.recv_timeout(Duration::from_secs(3))?;
                            location.verify(cfg)?;
                            late.send(())?;
                            Ok(0)
                        },
                    )
                },
                move |result| {
                    let _ = send.send(result);
                    Outcome::WarningShown
                },
            );
            assert!(desktop_io::saving());
            let error = context.block_on(reply)?.err().unwrap();
            assert!(
                error.to_string().contains("Recording disk check timed out"),
                "{error}"
            );
            assert!(!desktop_io::saving());
            assert_eq!(fs::read_to_string(&file)?, old);
            let profile = Profile::read(&file)?;
            let mut rows = profile.rows();
            rows[0].name = "Renamed".into();
            let (send, reply) = tokio::sync::oneshot::channel();
            desktop_io::save(
                move || profile.save(&rows, &Login::default()),
                move |result| {
                    let _ = send.send(result);
                    Outcome::Saved
                },
            );
            assert!(context.block_on(reply)?? == Saved::Done);
            release.send(())?;
            finished.recv_timeout(Duration::from_secs(2))?;
            let saved = Config::load(&file)?;
            assert_eq!(saved.camera[0].name, "Renamed");
            assert_eq!(saved.retention_hours, Some(72));
            Ok(())
        })?
    }

    #[test]
    fn private_account_and_key_folders_are_not_recording_destinations() -> Result<()> {
        let (_root, file, mut draft) = fixture()?;
        for suffix in [".web-access", ".web-keys"] {
            let mut path = file.as_os_str().to_owned();
            path.push(suffix);
            draft.path = path.into();
            fs::DirBuilder::new().mode(0o700).create(&draft.path)?;
            assert!(plan(&file, &draft)
                .err()
                .unwrap()
                .to_string()
                .contains("separate"));
        }
        Ok(())
    }

    #[test]
    fn saved_expiry_does_not_follow_a_restored_archive_on_the_same_disk() -> Result<()> {
        let (root, file, draft) = fixture()?;
        // Start with an already configured store. This exercises identity
        // checks even on a small test volume below the recording reserve.
        let source = fs::read_to_string(&file)?;
        let mut configured = Config::load(&file)?;
        configured.store = Some(draft.path.clone());
        let identity = Location::inspect(&configured)?.identity()?;
        fs::write(&file, format!("store = {:?}\nstore_identity = '{identity}'\nmotion_only = true\nretention_hours = 72\n{source}", draft.path))?;
        let cfg = Config::load(&file)?;
        Location::for_recorder(&cfg)?;
        fs::rename(&draft.path, root.path().join("previous"))?;
        fs::DirBuilder::new().mode(0o700).create(&draft.path)?;
        let clip = draft.path.join("private.mp4");
        fs::write(&clip, b"restored")?;
        assert!(Location::for_recorder(&cfg).is_err());
        assert!(plan(&file, &draft).is_err());
        assert_eq!(fs::read(clip)?, b"restored");
        Ok(())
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
    fn legacy_alias_can_relax_expiry_but_must_still_name_the_same_directory_at_save() -> Result<()>
    {
        use std::os::unix::fs::symlink;
        let (root, file, mut draft) = fixture()?;
        fs::write(draft.path.join("keep.mp4"), b"existing")?;
        let alias = root.path().join("alias");
        symlink(&draft.path, &alias)?;
        let source = fs::read_to_string(&file)?;
        fs::write(
            &file,
            format!(
                "store='{}'\nmotion_only=true\nretention_hours=72\n{source}",
                alias.display()
            ),
        )?;
        draft.path = alias.clone();
        draft.hours = Some(96);
        let first = plan(&file, &draft)?;
        assert!(!first.new_expiry && !first.changed_folder);
        assert!(matches!(first.save(false)?, Saved::Done));
        draft.hours = None;
        let second = plan(&file, &draft)?;
        fs::remove_file(&alias)?;
        let other = root.path().join("other");
        fs::DirBuilder::new().mode(0o700).create(&other)?;
        symlink(other, alias)?;
        assert!(second.save(false).is_err());
        assert_eq!(Config::load(&file)?.retention_hours, Some(96));
        Ok(())
    }

    #[test]
    fn continuous_can_stop_expiry_on_the_same_store_even_below_reserve() -> Result<()> {
        let (root, file, mut draft) = fixture()?;
        let source = fs::read_to_string(&file)?;
        fs::write(
            &file,
            format!(
                "store='{}'\nmotion_only=true\nretention_hours=72\n{source}",
                draft.path.display()
            ),
        )?;
        draft.motion = false;
        draft.hours = None;
        let stale = plan(&file, &draft)?;
        let original = root.path().join("original");
        fs::rename(&draft.path, &original)?;
        fs::DirBuilder::new().mode(0o700).create(&draft.path)?;
        assert!(stale.save(false).is_err());
        assert_eq!(Config::load(&file)?.retention_hours, Some(72));
        fs::remove_dir(&draft.path)?;
        fs::rename(original, &draft.path)?;
        assert!(plan(&file, &draft)?.save(false)? == Saved::Done);
        let saved = Config::load(&file)?;
        assert!(saved.retention_hours.is_none() && !saved.motion_only);
        Ok(())
    }

    #[test]
    fn only_extending_or_disabling_existing_expiry_can_bypass_the_space_check() -> Result<()> {
        let (_root, file, draft) = fixture()?;
        let mut old = Config::load(&file)?;
        old.store = Some(draft.path);
        old.motion_only = true;
        old.retention_hours = Some(72);
        for (hours, allowed) in [
            (Some(48), false),
            (Some(72), false),
            (Some(96), true),
            (None, true),
        ] {
            let mut cfg = old.clone();
            cfg.retention_hours = hours;
            assert_eq!(relaxes_expiry(&old, &cfg), allowed);
            cfg.motion_only = false;
            assert_eq!(relaxes_expiry(&old, &cfg), hours.is_none());
            cfg.store_uuid = Some("changed".into());
            assert!(!relaxes_expiry(&old, &cfg));
            cfg.store_uuid = old.store_uuid.clone();
            cfg.motion_only = true;
            cfg.store = Some("/other".into());
            assert!(!relaxes_expiry(&old, &cfg));
        }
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
