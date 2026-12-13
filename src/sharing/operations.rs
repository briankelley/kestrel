//! Deliberate, local-only actions. No web endpoint can create an account.
//! The GTK thread receives permissions and a filename, never a key.
use kestrel_wall::{
    accounts::{self, Account},
    model::Config,
};
use nix::unistd::Uid;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, &'static str>;
pub(super) enum Action {
    Refresh,
    Issue { name: String, rights: [String; 3] },
    Revoke(Account),
}

pub(super) struct Outcome {
    pub users: Vec<Account>,
    pub message: &'static str,
    pub key: Option<PathBuf>,
}

pub(super) fn valid(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn key_path(config: &Path, cfg: &Config, account: &str) -> Result<PathBuf> {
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
    match fs::DirBuilder::new().mode(0o700).create(&folder) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(_) => return Err(PRIVATE),
    }
    let meta = folder.symlink_metadata().map_err(|_| PRIVATE)?;
    if !meta.is_dir() || meta.uid() != Uid::effective().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(PRIVATE);
    }
    // An earlier, revoked key may still exist. Do not overwrite or open it.
    let mut id = [0; 8];
    getrandom::fill(&mut id).map_err(|_| PRIVATE)?;
    Ok(folder.join(format!("{account}-{:016x}.key", u64::from_le_bytes(id))))
}

pub(super) fn run(path: &Path, cfg: &Config, action: Action) -> Result<Outcome> {
    const RELOAD: &str = "Camera configuration changed or unavailable. Reopen the viewer.";
    const READ: &str = "Cannot read the accounts. Check profile files and their permissions.";
    let config = path.canonicalize().map_err(|_| RELOAD)?;
    // The viewer passes its resolved startup path. Reject a replacement
    // link even when both destinations happen to list the same streams.
    if config != path {
        return Err(RELOAD);
    }
    let disk = Config::load(&config).map_err(|_| RELOAD)?;
    if !disk
        .camera
        .iter()
        .map(|c| (&c.id, &c.name, &c.url))
        .eq(cfg.camera.iter().map(|c| (&c.id, &c.name, &c.url)))
    {
        return Err(RELOAD);
    }
    let dir = accounts::directory(&config);
    let mut key = None;
    let message = match action {
        Action::Refresh => "",
        Action::Issue { name, rights } => {
            let users = accounts::list(&disk, &dir).map_err(|_| READ)?;
            if users.iter().any(|u| u.username == name) {
                return Err("This account name is in use. Choose a different name.");
            }
            let output = key_path(&config, &disk, &name)?;
            accounts::issue(&disk,&dir,&name,&output,&rights)
                .map_err(|_|"Could not finish creating the account. Refresh and check the key folder before retrying.")?;
            key = Some(output);
            "Account created. Restart the web companion to load the new grant."
        }
        Action::Revoke(expected) => {
            accounts::revoke_checked(&dir,&expected)
                .map_err(|_|"Could not verify revocation. The account may have changed. Refresh and check again.")?;
            "Access revoked. Remove any saved copies of the old key."
        }
    };
    let users = accounts::list(&disk, &dir)
        .map_err(|_| "Could not reload the accounts. Check the current list before retrying.")?;
    Ok(Outcome {
        users,
        message,
        key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn browsing_does_not_create_files_and_reissue_keeps_old_key_private() {
        let temp = tempfile::tempdir().unwrap();
        let (path, cfg) = example(temp.path());
        assert!(run(&path, &cfg, Action::Refresh).unwrap().users.is_empty());
        assert_eq!(temp.path().read_dir().unwrap().count(), 1);
        let grant = || Action::Issue {
            name: "viewer".into(),
            rights: ["door".into(), String::new(), String::new()],
        };
        let mut created = run(&path, &cfg, grant()).unwrap();
        let key = created.key.unwrap();
        assert_eq!(key.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            key.parent().unwrap().metadata().unwrap().mode() & 0o777,
            0o700
        );
        assert!(run(&path, &cfg, grant()).is_err());
        let viewer = created.users.remove(0);
        assert!(viewer.zones.is_empty() && viewer.events.is_empty());
        assert!(run(&path, &cfg, Action::Revoke(viewer.clone()))
            .unwrap()
            .users
            .is_empty());
        let second = run(&path, &cfg, grant()).unwrap().key.unwrap();
        assert!(key.exists() && second.exists() && key != second);
        assert!(run(&path, &cfg, Action::Revoke(viewer)).is_err());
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
