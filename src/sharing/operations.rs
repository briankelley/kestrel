//! Deliberate, local-only actions. No web endpoint can create an account.
//! The GTK thread receives permissions and a filename, never a key.
use kestrel_wall::{
    accounts::{self, Account, Change},
    model::Config,
};
use std::{
    fs::File,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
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
    Created(PathBuf, Change),
    Updated(PathBuf, Change),
    Revoked(Change),
}

pub(super) struct Outcome {
    pub users: Result<Vec<Account>>,
    pub receipt: Option<Receipt>,
}

impl Outcome {
    fn reload(cfg: &Config, dir: &Path, receipt: Option<Receipt>) -> Self {
        // A failed refresh cannot undo a visible mutation or lose its key path.
        let users = accounts::list(cfg, dir).map_err(|_| READ);
        Self { users, receipt }
    }

    pub fn notice(&self) -> Option<(String, bool)> {
        let (message, change) = match self.receipt.as_ref()? {
            Receipt::Created(_, change) => ("Account created.", change),
            Receipt::Updated(_, change) => ("Permissions saved.", change),
            Receipt::Revoked(change) => ("Access revoked.", change),
        };
        let mut message = message.to_owned();
        let sync_failed = *change == Change::VisibleNotSynced;
        if sync_failed {
            message.push_str(" Folder sync failed. Verify after restart.");
        }
        if self.users.is_err() {
            message.push_str(" Account refresh failed.");
        }
        if !sync_failed {
            message.push_str(match self.receipt.as_ref()? {
                Receipt::Created(..) => " A running web companion picks up new keys automatically.",
                Receipt::Updated(..) => {
                    " The old key no longer works. Share the new key privately."
                }
                Receipt::Revoked(_) => " Remove any saved copies of the old key.",
            });
        }
        Some((message, sync_failed || self.users.is_err()))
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
    path: PathBuf,
}

impl KeyOutput {
    fn pinned(&self) -> Result<PathBuf> {
        let file = self.path.file_name().ok_or(RELOAD)?;
        Ok(PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd())).join(file))
    }

    fn active(&self, config: &Path, original: &Config) -> bool {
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
            && active_config(config, original).is_ok_and(|cfg| &cfg == original)
    }
}

fn key_path(config: &Path, cfg: &Config, account: &str) -> Result<KeyOutput> {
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
        match root.canonicalize() {
            Ok(root) if folder.starts_with(&root) => return Err(PRIVATE),
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return Err(PRIVATE),
        }
    }
    let directory = accounts::prepare_sidecar(&folder).map_err(|_| PRIVATE)?;
    // An earlier, revoked key may still exist. Do not overwrite or open it.
    let mut id = [0; 8];
    getrandom::fill(&mut id).map_err(|_| PRIVATE)?;
    Ok(KeyOutput {
        directory,
        path: folder.join(format!("{account}-{:016x}.key", u64::from_le_bytes(id))),
    })
}

const RELOAD: &str = "Camera configuration changed or unavailable. Reopen the viewer.";

fn active_config(path: &Path, cfg: &Config) -> Result<Config> {
    if path.canonicalize().map_err(|_| RELOAD)? != path {
        return Err(RELOAD);
    }
    let disk = accounts::load_resolved(path).map_err(|_| RELOAD)?;
    if !disk
        .camera
        .iter()
        .map(|c| (&c.id, &c.name, &c.url))
        .eq(cfg.camera.iter().map(|c| (&c.id, &c.name, &c.url)))
    {
        return Err(RELOAD);
    }
    Ok(disk)
}

#[cfg(test)]
fn run(config: &Path, cfg: &Config, action: Action) -> Result<Outcome> {
    run_with_receipt(config, cfg, action, |_| {})
}

pub(super) fn run_with_receipt(
    config: &Path,
    cfg: &Config,
    action: Action,
    deliver: impl FnOnce(&Receipt),
) -> Result<Outcome> {
    let dir = accounts::resolved_directory(config);
    // A missing or edited configuration prevents granting access, but it
    // should never trap a selected account. Read it only after revocation.
    let disk = || active_config(config, cfg);
    let (disk, receipt) = match action {
        Action::Refresh => (disk()?, None),
        Action::Issue { name, rights } => {
            let disk = disk()?;
            let users = accounts::list(&disk, &dir).map_err(|_| READ)?;
            if users.iter().any(|u| u.username == name) {
                return Err("This account name is in use. Choose a different name.");
            }
            let output = key_path(config, &disk, &name)?;
            let change = accounts::issue_if_current(
                &disk,
                &dir,
                &name,
                &output.pinned()?,
                &rights,
                || output.active(config, &disk),
            )
            .map_err(|_| {
                "Could not create the account. Refresh and check the key folder before retrying."
            })?;
            let receipt = Receipt::Created(output.path, change);
            deliver(&receipt);
            (disk, Some(receipt))
        }
        Action::Update { account, rights } => {
            let disk = disk()?;
            let output = key_path(config, &disk, &account.username)?;
            let change = accounts::update_checked_if_current(&disk, &dir, &account, &output.pinned()?, &rights, || output.active(config, &disk))
                .map_err(|_| "Could not save permissions. Refresh and check the account and key folder before retrying.")?;
            let receipt = Receipt::Updated(output.path, change);
            deliver(&receipt);
            (disk, Some(receipt))
        }
        Action::Revoke(expected) => {
            let change = accounts::revoke_config_checked(config, &expected).map_err(|_| {
                "Could not verify revocation. The account may have changed. Refresh and check again."
            })?;
            let done = Receipt::Revoked(change);
            deliver(&done);
            let receipt = Some(done);
            match disk() {
                Ok(disk) => (disk, receipt),
                Err(error) => {
                    return Ok(Outcome {
                        users: Err(error),
                        receipt,
                    })
                }
            }
        }
    };
    Ok(Outcome::reload(&disk, &dir, receipt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};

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
                Some(Receipt::Revoked(Change::Durable))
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
                || out.active(&path, &cfg),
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
            assert!(matches!(done, Receipt::Revoked(_)));
            fs::remove_file(&path).unwrap();
        })
        .unwrap();
        assert!(result.users.is_err());
        assert!(matches!(result.receipt, Some(Receipt::Revoked(_))));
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
        let Some(Receipt::Created(key, Change::Durable)) = created.receipt else {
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
        let Some(Receipt::Created(second, _)) = run(&path, &cfg, grant()).unwrap().receipt else {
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
        let Some(Receipt::Created(first, _)) = issued.receipt else {
            panic!()
        };
        let old = issued.users.unwrap().remove(0);
        let update = || Action::Update {
            account: old.clone(),
            rights: [String::new(), "door".into(), String::new()],
        };
        let saved = run(&path, &cfg, update()).unwrap();
        assert!(saved.notice().unwrap().0.contains("new key"));
        let Some(Receipt::Updated(key, Change::Durable)) = saved.receipt else {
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
        assert!(matches!(revoked.receipt, Some(Receipt::Revoked(_))));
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
        assert!(matches!(stale.receipt, Some(Receipt::Created(path, _)) if path.is_file()));
        fs::remove_file(&corrupt).unwrap();
        accounts::revoke_checked(&dir, &account).unwrap();
        fs::write(&corrupt, b"invalid").unwrap();
        let stale = Outcome::reload(&cfg, &dir, Some(Receipt::Revoked(Change::VisibleNotSynced)));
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
