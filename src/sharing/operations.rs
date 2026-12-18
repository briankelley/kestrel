//! Deliberate, local-only actions. No web endpoint can create an account.
//! The GTK thread receives permissions and a filename, never a key.
use kestrel_wall::{
    accounts::{self, Account, Change},
    model::Config,
};
use std::{
    fs::{File, Metadata},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

type Result<T> = std::result::Result<T, &'static str>;
pub(super) enum Action {
    Refresh,
    Issue {
        name: String,
        rights: [String; 3],
    },
    Update {
        account: Account,
        rights: [String; 3],
    },
    Revoke(Account),
}

const READ: &str = "Cannot read the accounts. Check profile files and their permissions.";

#[derive(Clone)]
pub(super) enum Receipt {
    Created(Option<PathBuf>, Change, Option<Account>),
    Updated(Option<PathBuf>, Change, Option<Account>),
    Revoked(Change, Account),
}

impl Receipt {
    pub fn reconcile(&self, cached: &mut Vec<Account>, requested: Option<&str>) {
        match self {
            Self::Created(_, _, account) | Self::Updated(_, _, account) => {
                cached.retain(|u| Some(u.username.as_str()) != requested);
                if let Some(user) = account {
                    cached.push(user.clone());
                    cached.sort_unstable_by(|a, b| a.username.cmp(&b.username));
                }
            }
            Self::Revoked(_, removed) => cached.retain(|u| u != removed),
        }
    }
}

pub(super) struct Outcome {
    pub users: Result<Vec<Account>>,
    pub receipt: Option<Receipt>,
}

impl Outcome {
    fn reload(cfg: &Config, dir: &Path, receipt: Option<Receipt>) -> Self {
        // A failed refresh cannot undo a visible mutation or lose its key path.
        let users = accounts::desktop_list(cfg, dir).map_err(|_| READ);
        Self { users, receipt }
    }

    pub fn notice(&self) -> Option<(String, bool)> {
        let (message, change) = match self.receipt.as_ref()? {
            Receipt::Created(_, change, _) => ("Account created.", change),
            Receipt::Updated(_, change, _) => ("Permissions saved.", change),
            Receipt::Revoked(change, _) => ("Access revoked.", change),
        };
        let mut message = message.to_owned();
        let missing_key = matches!(
            self.receipt.as_ref()?,
            Receipt::Created(None, ..) | Receipt::Updated(None, ..)
        );
        if missing_key {
            message
                .push_str(" Could not confirm the new key location. Check the private key folder.");
        }
        let sync_failed = change.sync_failed();
        if change.cleanup_pending() {
            message.push_str(" An old account file remains. Check the private account folder before another change.");
        }
        if sync_failed {
            message.push_str(" Folder sync failed. Verify after restart.");
        }
        if self.users.is_err() {
            message.push_str(" Account refresh failed.");
        }
        if !sync_failed && !missing_key {
            message.push_str(match self.receipt.as_ref()? {
                Receipt::Created(..) => " A running web companion picks up new keys automatically.",
                Receipt::Updated(..) => {
                    " The old key no longer works. Share the new key privately."
                }
                Receipt::Revoked(..) => " Remove any saved copies of the old key.",
            });
        }
        Some((
            message,
            missing_key || sync_failed || change.cleanup_pending() || self.users.is_err(),
        ))
    }
}

pub(super) fn valid(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

struct KeyOutput {
    directory: File,
    saved: OnceLock<(File, Metadata)>,
    path: PathBuf,
}

impl KeyOutput {
    fn pinned(&self) -> Result<PathBuf> {
        let file = self.path.file_name().ok_or(RELOAD)?;
        Ok(PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd())).join(file))
    }

    fn confirmation(
        self: &Arc<Self>,
        config: &Path,
        original: &Config,
    ) -> impl FnOnce() -> bool + Send + 'static {
        let config = config.to_owned();
        let original = original.clone();
        let output = self.clone();
        move || {
            active_config(&config, scope(&original)).is_ok_and(|cfg| cfg == original)
                && output.active()
                && output.capture()
        }
    }

    // Pin only the identity. Never read or return any key material to GTK.
    fn capture(&self) -> bool {
        use nix::fcntl::OFlag;
        let Ok(path) = self.pinned() else {
            return false;
        };
        let Ok(file) = File::options()
            .read(true)
            .custom_flags((OFlag::O_PATH | OFlag::O_NOFOLLOW).bits())
            .open(path)
        else {
            return false;
        };
        let Ok(info) = file.metadata() else {
            return false;
        };
        info.is_file() && self.saved.set((file, info)).is_ok()
    }

    fn confirmed_path(&self) -> Option<PathBuf> {
        let (_pin, saved) = self.saved.get()?;
        let now = self.path.symlink_metadata().ok()?;
        (self.active() && kestrel_wall::seal::unchanged(saved, &now)).then(|| self.path.clone())
    }

    fn active(&self) -> bool {
        let Some(dir) = self.path.parent() else {
            return false;
        };
        let (Ok(before), Ok(now)) = (self.directory.metadata(), dir.symlink_metadata()) else {
            return false;
        };
        now.is_dir()
            && now.mode() & 0o077 == 0
            && now.uid() == nix::unistd::Uid::effective().as_raw()
            && (before.dev(), before.ino()) == (now.dev(), now.ino())
    }
}

// Resolve existing components, then append missing names. Dangling links
// and unresolved parent traversal cannot prove that storage is separate.
fn planned_path(root: &Path) -> std::io::Result<PathBuf> {
    let mut path = std::path::absolute(root)?;
    let mut suffix = Vec::new();
    loop {
        match path.symlink_metadata() {
            Ok(_) => {
                let mut full = path.canonicalize()?;
                for name in suffix.into_iter().rev() {
                    full.push(name);
                }
                return Ok(full);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = path.file_name() else {
                    return Err(e);
                };
                suffix.push(name.to_owned());
                path.pop();
            }
            Err(e) => return Err(e),
        }
    }
}

fn key_path(config: &Path, cfg: &Config, account: &str) -> Result<Arc<KeyOutput>> {
    const PRIVATE: &str = "Cannot create a private key folder beside this configuration.";
    if !valid(account) {
        return Err("Choose a short account name with letters, digits, dashes or underscores.");
    }
    let mut path = config.as_os_str().to_owned();
    path.push(".web-keys");
    let folder = PathBuf::from(path);
    for root in [&cfg.store, &cfg.recordings, &cfg.thumbnails]
        .into_iter()
        .flatten()
    {
        let root = planned_path(root).map_err(|_| PRIVATE)?;
        let access = accounts::resolved_directory(config);
        if [&folder, &access]
            .iter()
            .any(|path| path.starts_with(&root) || root.starts_with(path))
        {
            return Err(PRIVATE);
        }
    }
    let directory = accounts::prepare_sidecar(&folder).map_err(|_| PRIVATE)?;
    // An earlier, revoked key may still exist. Do not overwrite or open it.
    let mut id = [0; 8];
    getrandom::fill(&mut id).map_err(|_| PRIVATE)?;
    Ok(Arc::new(KeyOutput {
        directory,
        saved: OnceLock::new(),
        path: folder.join(format!("{account}-{:016x}.key", u64::from_le_bytes(id))),
    }))
}

const RELOAD: &str = "Camera configuration changed or unavailable. Reopen the viewer.";

pub(super) fn scope(cfg: &Config) -> Option<[u8; 32]> {
    accounts::viewer_revision(cfg, []).ok()
}

fn active_config(path: &Path, expected: Option<[u8; 32]>) -> Result<Config> {
    if path.canonicalize().map_err(|_| RELOAD)? != path {
        return Err(RELOAD);
    }
    let disk = accounts::load_resolved(path).map_err(|_| RELOAD)?;
    if expected.is_none() || scope(&disk) != expected {
        return Err(RELOAD);
    }
    Ok(disk)
}

#[cfg(test)]
fn run(config: &Path, cfg: &Config, action: Action) -> std::result::Result<Outcome, String> {
    run_with_receipt(config, cfg, action, |_| {})
}

fn publication_error(error: &anyhow::Error, path: &Path, fallback: &str) -> String {
    if error.is::<accounts::UnconfirmedGrant>() {
        format!("Could not confirm account permissions. Keep the previous key and {}. Refresh accounts before retrying.",path.display())
    } else if error.is::<accounts::UnconfirmedKey>() {
        format!(
            "Account unchanged. Check the unused key at {} before retrying.",
            path.display()
        )
    } else {
        fallback.to_owned()
    }
}

#[cfg(test)]
fn run_with_receipt(
    config: &Path,
    cfg: &Config,
    action: Action,
    deliver: impl FnOnce(&Receipt),
) -> std::result::Result<Outcome, String> {
    perform(
        config,
        scope(cfg),
        action,
        &tokio::sync::Semaphore::new(1),
        deliver,
    )
}

pub(super) fn perform(
    config: &Path,
    expected: Option<[u8; 32]>,
    action: Action,
    reload: &tokio::sync::Semaphore,
    deliver: impl FnOnce(&Receipt),
) -> std::result::Result<Outcome, String> {
    const BUSY: &str = "Account refresh is already running. Retry shortly.";
    let dir = accounts::resolved_directory(config);
    // A missing or edited configuration prevents granting access, but it
    // should never trap a selected account. Read it only after revocation.
    let disk = || active_config(config, expected);
    let mut saved = None;
    let receipt = match action {
        Action::Refresh => {
            let _slot = reload.try_acquire().map_err(|_| BUSY)?;
            return Ok(Outcome::reload(&disk()?, &dir, None));
        }
        Action::Issue { name, rights } => {
            let disk = disk()?;
            let users = accounts::list(&disk, &dir).map_err(|_| READ)?;
            if users.iter().any(|u| u.username == name) {
                return Err("This account name is in use. Choose a different name.".into());
            }
            let output = key_path(config, &disk, &name)?;
            let (change, published) = accounts::issue_if_current(
                &disk,
                &dir,
                &name,
                &output.pinned()?,
                &rights,
                output.confirmation(config, &disk),
            )
            .map_err(|error|publication_error(&error,&output.path,"Could not create the account. Refresh and check the key folder before retrying."))?;
            let location = output.confirmed_path();
            saved = Some(output);
            Receipt::Created(location, change, published)
        }
        Action::Update { account, rights } => {
            let disk = disk()?;
            let output = key_path(config, &disk, &account.username)?;
            let (change, published) = accounts::update_checked_if_current(&disk, &dir, &account, &output.pinned()?, &rights, output.confirmation(config, &disk))
                .map_err(|error| publication_error(&error,&output.path,"Could not save permissions. Refresh and check the account and key folder before retrying."))?;
            let location = output.confirmed_path();
            saved = Some(output);
            Receipt::Updated(location, change, published)
        }
        Action::Revoke(expected) => {
            let change = accounts::revoke_config_checked(config, &expected).map_err(|_| {
                "Could not verify revocation. The account may have changed. Refresh and check again."
            })?;
            Receipt::Revoked(change, expected)
        }
    };
    // Publication unlocks the form. Reserve the read before notifying GTK
    // so a redundant refresh cannot discard this receipt or its reload.
    let slot = reload.try_acquire();
    deliver(&receipt);
    let receipt = Some(receipt);
    let Ok(_slot) = slot else {
        return Ok(Outcome {
            users: Err(BUSY),
            receipt,
        });
    };
    // A different viewer may have changed streams since publication.
    let mut result = match disk() {
        Ok(disk) => Outcome::reload(&disk, &dir, receipt),
        Err(error) => Outcome {
            users: Err(error),
            receipt,
        },
    };
    // The reload can outlast a local restore. Do not repeat a stale path
    // in the later receipt or offer to open an unrelated directory.
    if let (Some(output), Some(Receipt::Created(path, ..) | Receipt::Updated(path, ..))) =
        (saved, &mut result.receipt)
    {
        *path = output.confirmed_path();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};

    #[test]
    fn only_unconfirmed_keys_identify_the_exact_unused_file() {
        let path = Path::new("sample.web-keys/account-123.key");
        let text = publication_error(&accounts::UnconfirmedKey.into(), path, "failed");
        assert!(text.contains(path.to_str().unwrap()));
        assert_eq!(
            publication_error(&anyhow::anyhow!("private"), path, "failed"),
            "failed"
        );
    }
    #[test]
    fn publishing_a_receipt_already_reserves_the_reload() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let reload = tokio::sync::Semaphore::new(1);
        let issue = Action::Issue {
            name: "viewer".into(),
            rights: ["door".into(), String::new(), String::new()],
        };
        let result = perform(&path, scope(&cfg), issue, &reload, |_| {
            assert_eq!(reload.available_permits(), 0);
        })
        .unwrap();
        assert_eq!(result.users.unwrap().len(), 1);
        assert_eq!(reload.available_permits(), 1);
    }

    #[test]
    fn post_mutation_reload_cannot_trap_checked_revoke() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let pending = tokio::sync::Semaphore::new(0);
        let issue = Action::Issue {
            name: "viewer".into(),
            rights: ["door".into(), String::new(), String::new()],
        };
        let mut users = Vec::new();
        let created = perform(&path, scope(&cfg), issue, &pending, |receipt| {
            receipt.reconcile(&mut users, Some("viewer"))
        })
        .unwrap();
        assert!(created.users.is_err());
        let expected = users[0].clone();
        let done = perform(
            &path,
            scope(&cfg),
            Action::Revoke(expected),
            &pending,
            |receipt| receipt.reconcile(&mut users, None),
        )
        .unwrap();
        assert!(done.users.is_err());
        assert!(users.is_empty());
        assert!(run(&path, &cfg, Action::Refresh)
            .unwrap()
            .users
            .unwrap()
            .is_empty());
    }

    #[test]
    fn account_storage_cannot_share_a_recording_directory_or_its_alias() {
        let temp = tempfile::tempdir().unwrap();
        let (path, mut cfg) = example(temp.path());
        let access = accounts::resolved_directory(&path);
        cfg.store = Some(access.clone());
        assert!(key_path(&path, &cfg, "reader").is_err());
        assert!(!access.exists());
        fs::create_dir(&access).unwrap();
        let alias = temp.path().join("recordings");
        std::os::unix::fs::symlink(&access, &alias).unwrap();
        cfg.store = Some(alias);
        assert!(key_path(&path, &cfg, "reader").is_err());
    }

    #[test]
    fn an_absent_recording_root_cannot_become_the_private_key_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (path, mut cfg) = example(tmp.path());
        let mut folder = path.as_os_str().to_owned();
        folder.push(".web-keys");
        let folder = PathBuf::from(folder);
        for root in [folder.clone(), folder.join("nested")] {
            cfg.store = Some(root);
            assert!(key_path(&path, &cfg, "reader").is_err());
            assert!(!folder.exists());
        }
    }

    #[test]
    fn checked_revoke_survives_missing_or_invalid_config_but_rejects_links_and_stale_accounts() {
        for missing in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let (path, cfg) = example(temp.path());
            let grant = || Action::Issue {
                name: "viewer".into(),
                rights: ["door".into(), String::new(), String::new()],
            };
            let first = run(&path, &cfg, grant()).unwrap().users.unwrap().remove(0);
            run(&path, &cfg, Action::Revoke(first.clone())).unwrap();
            let reader = run(&path, &cfg, grant()).unwrap().users.unwrap().remove(0);
            let backup = temp.path().join("other.toml");
            fs::rename(&path, &backup).unwrap();
            std::os::unix::fs::symlink(&backup, &path).unwrap();
            assert!(run(&path, &cfg, Action::Revoke(reader.clone())).is_err());
            fs::remove_file(&path).unwrap();
            if !missing {
                fs::write(&path, "[broken").unwrap();
            }
            assert!(run(&path, &cfg, grant()).is_err());
            assert!(run(&path, &cfg, Action::Revoke(first)).is_err());
            let result = run(&path, &cfg, Action::Revoke(reader)).unwrap();
            assert!(matches!(
                result.receipt,
                Some(Receipt::Revoked(Change::Durable, _))
            ));
            assert!(result.users.is_err());
            assert!(accounts::list(&cfg, &accounts::resolved_directory(&path))
                .unwrap()
                .is_empty());
        }
    }

    fn example(temp: &Path) -> (PathBuf, Config) {
        let path = temp.join("example.toml");
        fs::write(
            &path,
            "[[camera]]\nid='door'\nname='Test'\ncodec='h264'\nurl='rtsp://127.0.0.1:1/test'\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        (path, cfg)
    }

    #[test]
    fn stale_refresh_after_publication_preserves_exact_revoke_selection() {
        for update in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (path, cfg) = example(temp.path());
            let issue = || Action::Issue {
                name: "viewer".into(),
                rights: ["door".into(), String::new(), String::new()],
            };
            let mut cached = Vec::new();
            let action = if update {
                cached = run(&path, &cfg, issue()).unwrap().users.unwrap();
                Action::Update {
                    account: cached[0].clone(),
                    rights: [String::new(), "door".into(), String::new()],
                }
            } else {
                issue()
            };
            let changed = fs::read_to_string(&path).unwrap().replace("/test", "/new");
            let out = run_with_receipt(&path, &cfg, action, |_| fs::write(&path, changed).unwrap())
                .unwrap();
            assert!(matches!(out.users, Err(RELOAD)));
            let receipt = out.receipt.unwrap();
            receipt.reconcile(&mut cached, Some("viewer"));
            assert_eq!(cached.len(), 1);
            assert!(!cached[0].valid && cached[0].live.is_empty() == update);
            let revoked = run(&path, &cfg, Action::Revoke(cached[0].clone())).unwrap();
            assert!(matches!(revoked.users, Err(RELOAD)));
            revoked.receipt.unwrap().reconcile(&mut cached, None);
            assert!(cached.is_empty());
        }
    }

    #[test]
    fn publication_receipt_does_not_authorize_revoking_a_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let dir = accounts::resolved_directory(&path);
        let issue = Action::Issue {
            name: "viewer".into(),
            rights: ["door".into(), String::new(), String::new()],
        };
        let out = run_with_receipt(&path, &cfg, issue, |_| {
            let profile = dir.join("viewer.toml");
            let copy = dir.join("staged");
            fs::copy(&profile, &copy).unwrap();
            fs::rename(&copy, &profile).unwrap();
            fs::write(dir.join("broken.toml"), "").unwrap();
        })
        .unwrap();
        assert!(matches!(out.users, Err(READ)));
        let mut cached = Vec::new();
        out.receipt.unwrap().reconcile(&mut cached, Some("viewer"));
        assert!(run(&path, &cfg, Action::Revoke(cached.remove(0))).is_err());
        assert!(dir.join("viewer.toml").is_file());
    }

    #[test]
    fn a_replacement_key_is_never_reported_as_the_approved_output() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let output = key_path(&path, &cfg, "viewer").unwrap();
        fs::write(&output.path, "sample").unwrap();
        assert!(output.confirmation(&path, &cfg)());
        assert_eq!(output.confirmed_path().as_ref(), Some(&output.path));
        fs::rename(&output.path, temp.path().join("prior")).unwrap();
        fs::write(&output.path, "sample").unwrap();
        assert!(output.confirmed_path().is_none());
    }

    #[test]
    fn a_moved_key_folder_does_not_turn_a_committed_change_into_a_retry() {
        for update in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (path, cfg) = example(temp.path());
            let issue = Action::Issue {
                name: "viewer".into(),
                rights: ["door".into(), String::new(), String::new()],
            };
            let action = if update {
                let account = run(&path, &cfg, issue).unwrap().users.unwrap().remove(0);
                Action::Update {
                    account,
                    rights: [String::new(), "door".into(), String::new()],
                }
            } else {
                issue
            };
            let folder = temp.path().join("example.toml.web-keys");
            let moved = temp.path().join("moved");
            let result = run_with_receipt(&path, &cfg, action, |_| {
                fs::rename(&folder, &moved).unwrap();
                accounts::prepare_sidecar(&folder).unwrap();
            })
            .unwrap();
            let (message, warning) = result.notice().unwrap();
            assert!(warning && message.contains("key location") && !message.contains("retry"));
            assert!(message.contains(if update { "saved" } else { "created" }));
            assert!(matches!(
                result.receipt,
                Some(Receipt::Created(None, ..) | Receipt::Updated(None, ..))
            ));
            assert_eq!(result.users.unwrap().len(), 1);
            assert_eq!(
                moved.read_dir().unwrap().count(),
                if update { 2 } else { 1 }
            );
            assert_eq!(folder.read_dir().unwrap().count(), 0);
        }
    }

    #[test]
    fn folder_replacement_and_camera_changes_prevent_publication() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let out = key_path(&path, &cfg, "viewer").unwrap();
        let keys = out.path.parent().unwrap();
        let dir = accounts::resolved_directory(&path);
        let issue = || {
            accounts::issue_if_current(
                &cfg,
                &dir,
                "viewer",
                &out.pinned().unwrap(),
                &["door".into(), String::new(), String::new()],
                out.confirmation(&path, &cfg),
            )
        };
        let old = temp.path().join("old");
        fs::rename(keys, &old).unwrap();
        std::os::unix::fs::symlink(temp.path(), keys).unwrap();
        assert!(issue().is_err());
        assert_eq!(old.read_dir().unwrap().count(), 0);
        assert!(!temp.path().join(out.path.file_name().unwrap()).exists());
        fs::remove_file(keys).unwrap();
        fs::rename(&old, keys).unwrap();
        let changed = fs::read_to_string(&path).unwrap().replace("/test", "/new");
        fs::write(&path, changed).unwrap();
        assert!(issue().is_err());
        assert_eq!(keys.read_dir().unwrap().count(), 0);
        assert!(accounts::list(&cfg, &dir).unwrap().is_empty());
    }

    #[test]
    fn revoked_receipt_precedes_reading_the_configuration_again() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let issued = run(
            &path,
            &cfg,
            Action::Issue {
                name: "viewer".into(),
                rights: ["door".into(), String::new(), String::new()],
            },
        )
        .unwrap();
        let account = issued.users.unwrap().remove(0);
        let result = run_with_receipt(&path, &cfg, Action::Revoke(account), |done| {
            assert!(matches!(done, Receipt::Revoked(..)));
            fs::remove_file(&path).unwrap();
        })
        .unwrap();
        assert!(result.users.is_err());
        assert!(matches!(result.receipt, Some(Receipt::Revoked(..))));
    }

    #[test]
    fn browsing_does_not_create_files_and_reissue_keeps_old_key_private() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        assert!(run(&path, &cfg, Action::Refresh)
            .unwrap()
            .users
            .unwrap()
            .is_empty());
        assert_eq!(temp.path().read_dir().unwrap().count(), 1);
        let grant = || Action::Issue {
            name: "viewer".into(),
            rights: ["door".into(), String::new(), String::new()],
        };
        let created = run(&path, &cfg, grant()).unwrap();
        let Some(Receipt::Created(Some(key), Change::Durable, _)) = created.receipt else {
            panic!("Expected a saved key");
        };
        assert_eq!(key.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            key.parent().unwrap().metadata().unwrap().mode() & 0o777,
            0o700
        );
        assert!(run(&path, &cfg, grant()).is_err());
        let viewer = created.users.unwrap().remove(0);
        assert!(viewer.zones.is_empty() && viewer.events.is_empty());
        assert!(run(&path, &cfg, Action::Revoke(viewer.clone()))
            .unwrap()
            .users
            .unwrap()
            .is_empty());
        let Some(Receipt::Created(Some(second), _, _)) = run(&path, &cfg, grant()).unwrap().receipt
        else {
            panic!("Expected another saved key");
        };
        assert!(key.exists() && second.exists() && key != second);
        assert!(run(&path, &cfg, Action::Revoke(viewer)).is_err());
    }

    #[test]
    fn editing_an_account_issues_one_private_key_and_invalidates_the_original_selection() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let issued = run(
            &path,
            &cfg,
            Action::Issue {
                name: "viewer".into(),
                rights: ["door".into(), String::new(), String::new()],
            },
        )
        .unwrap();
        let Some(Receipt::Created(Some(first), _, _)) = issued.receipt else {
            panic!()
        };
        let old = issued.users.unwrap().remove(0);
        let update = || Action::Update {
            account: old.clone(),
            rights: [String::new(), "door".into(), String::new()],
        };
        let saved = run(&path, &cfg, update()).unwrap();
        assert!(saved.notice().unwrap().0.contains("new key"));
        let Some(Receipt::Updated(Some(key), Change::Durable, _)) = saved.receipt else {
            panic!()
        };
        assert!(key != first && first.exists() && key.exists());
        let current = saved.users.unwrap().remove(0);
        assert!(current.valid && current.live.is_empty() && current.events == ["door"]);
        assert!(run(&path, &cfg, update()).is_err());
        assert_eq!(key.parent().unwrap().read_dir().unwrap().count(), 2);
    }

    #[test]
    fn replaced_configuration_path_cannot_switch_account_directories() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let other = temp.path().join("replacement.toml");
        fs::rename(&path, &other).unwrap();
        std::os::unix::fs::symlink(other, &path).unwrap();
        assert!(run(&path, &cfg, Action::Refresh).is_err());
    }

    #[test]
    fn retargeting_a_launch_alias_keeps_the_original_account_directory() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let other = temp.path().join("copy.toml");
        fs::copy(&path, &other).unwrap();
        let alias = temp.path().join("launch.toml");
        symlink(&path, &alias).unwrap();
        let resolved = Config::resolve(&alias).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(&other, &alias).unwrap();
        let grant = Action::Issue {
            name: "viewer".into(),
            rights: ["door".into(), String::new(), String::new()],
        };
        let created = run(&resolved, &cfg, grant).unwrap();
        let account = created.users.unwrap().remove(0);
        assert!(accounts::current(&accounts::directory(&path), &account)
            .unwrap()
            .is_some());
        assert!(!accounts::directory(&other).exists());
    }

    #[test]
    fn changing_only_the_archive_blocks_grants_but_keeps_checked_revocation() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let issue = |name: &str| Action::Issue {
            name: name.into(),
            rights: [String::new(), "door".into(), String::new()],
        };
        let account = run(&path, &cfg, issue("reader"))
            .unwrap()
            .users
            .unwrap()
            .remove(0);
        let changed = format!(
            "store='{}'\n{}",
            temp.path().join("another").display(),
            fs::read_to_string(&path).unwrap()
        );
        fs::write(&path, changed).unwrap();
        let current = Config::load(&path).unwrap();
        assert!(current.camera == cfg.camera && current.store != cfg.store);
        assert!(matches!(run(&path, &cfg, issue("other")), Err(e) if e == RELOAD));
        let update = Action::Update {
            account: account.clone(),
            rights: ["door".into(), "door".into(), String::new()],
        };
        assert!(matches!(run(&path, &cfg, update), Err(e) if e == RELOAD));
        assert!(run(&path, &cfg, Action::Refresh).is_err());
        let revoked = run(&path, &cfg, Action::Revoke(account)).unwrap();
        assert!(matches!(revoked.receipt, Some(Receipt::Revoked(..))));
        assert!(revoked.users.is_err());
        assert!(accounts::list(&current, &accounts::directory(&path))
            .unwrap()
            .is_empty());
        assert!(run(&path, &current, issue("other")).is_ok());
    }

    #[test]
    fn checked_revocation_survives_a_camera_edit_without_reloading_stale_grants() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let grant = || Action::Issue {
            name: "viewer".into(),
            rights: ["door".into(), String::new(), String::new()],
        };
        let account = run(&path, &cfg, grant()).unwrap().users.unwrap().remove(0);
        let updated = fs::read_to_string(&path).unwrap().replace("/test", "/new");
        fs::write(&path, updated).unwrap();
        assert!(run(&path, &cfg, Action::Refresh).is_err());
        let revoked = run(&path, &cfg, Action::Revoke(account)).unwrap();
        assert!(matches!(revoked.receipt, Some(Receipt::Revoked(..))));
        assert!(revoked.users.is_err());
        assert!(accounts::list(&cfg, &accounts::directory(&path))
            .unwrap()
            .is_empty());
        assert!(run(&path, &cfg, grant()).is_err());
    }

    #[test]
    fn failed_refresh_preserves_the_mutation_and_key_path() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        let dir = accounts::directory(&path);
        let grant = Action::Issue {
            name: "viewer".into(),
            rights: ["door".into(), String::new(), String::new()],
        };
        let created = run(&path, &cfg, grant).unwrap();
        let account = created.users.unwrap().remove(0);
        let corrupt = dir.join("broken.toml");
        fs::write(&corrupt, b"invalid").unwrap();
        let stale = Outcome::reload(&cfg, &dir, created.receipt);
        assert!(stale.users.is_err());
        let (notice, warning) = stale.notice().unwrap();
        assert!(warning && notice.contains("created") && notice.contains("refresh failed"));
        assert!(
            matches!(stale.receipt, Some(Receipt::Created(Some(path), _, _)) if path.is_file())
        );
        fs::remove_file(&corrupt).unwrap();
        accounts::revoke_checked(&dir, &account).unwrap();
        fs::write(&corrupt, b"invalid").unwrap();
        let cleanup = Outcome {
            users: Ok(Vec::new()),
            receipt: Some(Receipt::Revoked(Change::CleanupPending, account.clone())),
        };
        let (notice, warning) = cleanup.notice().unwrap();
        assert!(warning && notice.contains("old account file") && !notice.contains("sync failed"));
        let stale = Outcome::reload(
            &cfg,
            &dir,
            Some(Receipt::Revoked(Change::VisibleNotSynced, account)),
        );
        let (notice, warning) = stale.notice().unwrap();
        assert!(
            warning
                && notice.contains("revoked")
                && notice.contains("sync failed")
                && notice.contains("refresh failed")
        );
    }

    #[test]
    fn key_storage_rejects_linked_or_public_directories_and_stale_camera_lists() {
        let temp = tempfile::tempdir().unwrap();
        let (path, mut cfg) = example(temp.path());
        let keydir = temp.path().join("example.toml.web-keys");
        std::os::unix::fs::symlink(temp.path(), &keydir).unwrap();
        assert!(key_path(&path, &cfg, "reader").is_err());
        fs::remove_file(&keydir).unwrap();
        fs::create_dir(&keydir).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&keydir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(key_path(&path, &cfg, "reader").is_err());
        assert!(key_path(&path, &cfg, "../reader").is_err());
        cfg.camera[0].url.push('x');
        assert!(run(&path, &cfg, Action::Refresh).is_err());
    }
}
