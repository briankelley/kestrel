use super::*;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

fn cam(name: &str, url: &str) -> Row {
    Row {
        name: name.into(),
        url: Some(url.into()),
        ..Default::default()
    }
}

fn simple() -> Row {
    cam("Driveway · 1", "rtsps://one.example.invalid:554/stream?a=b")
}

fn shared() -> Login {
    Login {
        user: "guest".into(),
        password: "opaque-\\literal!¹\"'".into(),
        ..Default::default()
    }
}

#[test]
fn first_launch_is_passive_then_creates_private_file_with_literal_credentials() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config/kestrel/wall.toml");
    let profile = Profile::read(&path)?;
    assert!(profile.is_new());
    assert!(!path.parent().unwrap().exists());
    let draft = [
        simple(),
        cam("Driveway · 1", "rtsps://[::1]/two"),
        cam("門", "rtsps://example.invalid/three"),
    ];
    let login = shared();
    assert!(profile.save(&draft, &login)? == Saved::Done);
    let cfg = Config::load(&path)?;
    assert_eq!(cfg.password, login.password);
    assert_eq!(
        cfg.camera.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["driveway-1", "driveway-1-2", "camera"]
    );
    assert!(cfg.store.is_none() && !cfg.motion_only && !cfg.allow_insecure_rtsp);
    assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
    assert_eq!(path.parent().unwrap().metadata()?.mode() & 0o777, 0o700);
    assert!(profile.save(&draft, &login).is_err());
    Ok(())
}

#[test]
fn retry_syncs_the_parent_even_after_a_failed_save_created_the_folder() -> Result<()> {
    for failure_depth in [0, 1] {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("config");
        let path = config.join("kestrel/wall.toml");
        let profile = Profile::read(&path)?;
        let parents = [temp.path(), config.as_path()];
        let save = || {
            profile.save_with_sync(&[simple()], &Login::default(), |parent, pinned| {
                if parent == parents[failure_depth] {
                    Err(std::io::Error::other("sync failed"))
                } else {
                    pinned.sync_all()
                }
            })
        };
        assert!(save().is_err());
        assert!(config.is_dir());
        assert!(save().is_err());
        assert!(!path.exists());
        let mut synced = Vec::new();
        let saved = profile.save_with_sync(&[simple()], &Login::default(), |parent, pinned| {
            synced.push(parent.to_owned());
            pinned.sync_all()
        })?;
        assert_eq!(synced, parents);
        assert!(saved == Saved::Done);
        assert!(path.is_file());
    }
    Ok(())
}

#[test]
fn first_run_retry_refuses_a_replaced_child_at_each_sync_boundary() -> Result<()> {
    for depth in [0, 1] {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("config");
        let leaf = config.join("kestrel");
        let path = leaf.join("wall.toml");
        let profile = Profile::read(&path)?;
        let child = [&config, &leaf][depth];
        let failed = profile.save_with_sync(&[simple()], &Login::default(), |parent, pinned| {
            if Some(parent) == child.parent() {
                return Err(std::io::Error::other("sync failed"));
            }
            pinned.sync_all()
        });
        assert!(failed.is_err());
        let retired = temp.path().join("retired");
        fs::rename(child, &retired)?;
        fs::create_dir(child)?;
        assert!(profile.save(&[simple()], &Login::default()).is_err());
        assert_eq!(child.read_dir()?.count(), 0);
        fs::remove_dir(child)?;
        fs::rename(retired, child)?;
        assert!(profile.save(&[simple()], &Login::default())? == Saved::Done);
        assert!(path.is_file());
    }
    Ok(())
}

#[test]
fn bad_input_never_prints_the_url_or_shared_login_and_creates_nothing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("new/wall.toml");
    let profile = Profile::read(&path)?;
    for url in [
        "https://secret.invalid/stream",
        "rtsp://",
        "rtsp://secret.invalid/stream",
        "rtsps://secret.invalid:0/stream",
        "rtsps://secret.invalid:99999/stream",
        "rtsps://secret.invalid:notaport/stream",
        "rtsps://secret.invalid/line\nbreak",
        "rtsps://secret.invalid/#private",
        "rtsps://guest:private@secret.invalid/stream",
        "rtsps:///empty",
        "rtsps://secret.invalid/\\bad",
        "rtsps://secret.invalid/\0",
    ] {
        let failure = profile
            .save(&[cam("Camera", url)], &shared())
            .err()
            .context("Unexpected address acceptance")?;
        let message = format!("{failure:#}");
        assert!(
            !message.contains("secret.invalid")
                && !message.contains("guest")
                && !message.contains("opaque")
        );
    }
    assert!(profile.save(&[simple(), simple()], &shared()).is_err());
    assert!(!path.parent().unwrap().exists());
    let mut login = shared();
    login.allow_plain = true;
    profile.save(&[cam("Driveway", "rtsp://test.invalid/")], &login)?;
    assert!(Config::load(&path)?.allow_insecure_rtsp);
    Ok(())
}

#[test]
fn editing_retains_comments_camera_ids_credentials_and_storage_policy() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("wall.toml");
    let input=format!("# keep top note\nusername='sample'\npassword='opaque'\nallow_insecure_rtsp=true\nstore='/mnt/test'\nmotion_only=true\nretention_hours=72\n{}",
        include_str!("../../../cameras.example.toml").replace("name = 'Gate'", "name = 'Gate' # keep camera note"));
    fs::write(&path, input)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let before = Config::load(&path)?;
    let profile = Profile::read(&path)?;
    assert!(profile.matches(&before));
    let mut rows = profile.rows();
    assert!(rows.iter().all(|r| r.url.is_none()));
    assert!(profile.save(&rows, &Login::default())? == Saved::Unchanged);
    rows[0].name = "West gate".into();
    rows[1].square = true;
    rows[1].h265 = true;
    rows.push(simple());
    assert!(profile.save(&rows, &shared()).is_err());
    let login = Login {
        share_existing: true,
        ..shared()
    };
    profile.save(&rows, &login)?;
    let after = Config::load(&path)?;
    assert!(after.camera[0].name == "West gate" && after.camera[0].id == before.camera[0].id);
    assert!(after.camera[1].force_square_pixels && after.camera[1].codec == "h265");
    assert!(
        after.password == before.password
            && after.retention_hours == Some(72)
            && after.camera.len() == 3
    );
    let saved = fs::read_to_string(&path)?;
    assert!(saved.contains("# keep top note") && saved.contains("# keep camera note"));
    Ok(())
}

#[test]
fn setup_cannot_delete_or_retarget_a_configured_camera() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("wall.toml");
    Profile::read(&path)?.save(&[simple()], &shared())?;
    let profile = Profile::read(&path)?;
    assert!(profile.save(&[], &Login::default()).is_err());
    assert!(profile
        .save(
            &[cam("Changed", "rtsps://other.invalid/")],
            &Login::default()
        )
        .is_err());
    let mut rows = profile.rows();
    rows.push(cam("New", "rtsp://plain.invalid/"));
    let login = Login {
        share_existing: true,
        allow_plain: true,
        ..Login::default()
    };
    assert!(profile.save(&rows, &login).is_err());
    Ok(())
}

#[test]
fn refuse_stale_saves_even_if_a_profile_was_restored_byte_for_byte() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("wall.toml");
    Profile::read(&path)?.save(&[simple()], &Login::default())?;
    let before = Profile::read(&path)?;
    let mut rows = before.rows();
    rows[0].name = "New name".into();
    fs::rename(&path, temp.path().join("moved"))?;
    fs::copy(temp.path().join("moved"), &path)?;
    assert!(before.save(&rows, &Login::default()).is_err());
    assert!(before.save(&before.rows(), &Login::default()).is_err());
    let last = Profile::read(&path)?;
    fs::write(&path, "invalid")?;
    assert!(last.save(&rows, &Login::default()).is_err());
    assert_eq!(fs::read_to_string(&path)?, "invalid");
    Ok(())
}

#[test]
fn first_run_never_creates_missing_descendants_under_a_replacement_ancestor() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().join("base");
    fs::create_dir(&base)?;
    let profile = Profile::read(&base.join("config/kestrel/wall.toml"))?;
    fs::rename(&base, temp.path().join("previous"))?;
    fs::create_dir(&base)?;
    assert!(profile.save(&[simple()], &Login::default()).is_err());
    assert!(!base.join("config").exists());
    assert!(!temp.path().join("previous/config").exists());
    Ok(())
}

#[test]
fn first_run_cannot_save_into_a_replacement_folder() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let folder = temp.path().join("private");
    let other = temp.path().join("old");
    let path = folder.join("wall.toml");
    fs::DirBuilder::new().mode(0o700).create(&folder)?;
    let profile = Profile::read(&path)?;
    fs::rename(&folder, &other)?;
    fs::DirBuilder::new().mode(0o700).create(&folder)?;
    assert!(profile.save(&[simple()], &shared()).is_err());
    assert_eq!(folder.read_dir()?.count(), 0);
    assert_eq!(other.read_dir()?.count(), 0);
    Ok(())
}

#[test]
fn live_launch_allows_read_only_aliases_but_rejects_unsafe_input() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("wall.toml");
    let alias = temp.path().join("alias");
    Profile::read(&path)?.save(&[simple()], &shared())?;
    symlink(&path, &alias)?;
    let (resolved, cfg) = load_live(&alias)?;
    assert_eq!(resolved, path.canonicalize()?);
    assert!(cfg == Config::load(&path)?);
    assert!(Profile::read(&alias).is_err());
    let private = fs::read_to_string(&path)?;
    fs::write(&path, private.replace("rtsps://", "rtsp://"))?;
    assert!(load_live(&alias).is_err());
    fs::write(
        &path,
        format!("{private}{}", " ".repeat(MAX_BYTES as usize)),
    )?;
    assert!(load_live(&alias).is_err());
    fs::write(&path, "password = 'secret-value")?;
    let err = load_live(&alias)
        .err()
        .context("Invalid profile accepted")?;
    assert!(!format!("{err:#}").contains("secret-value"));
    assert!(load_live(temp.path()).is_err());
    Ok(())
}

#[test]
fn shared_linked_or_unexpected_inputs_are_never_overwritten() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("wall.toml");
    let profile = Profile::read(&path)?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o777))?;
    assert!(profile.save(&[simple()], &Login::default()).is_err());
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
    let target = temp.path().join("other");
    symlink(&target, &path)?;
    assert!(profile.save(&[simple()], &Login::default()).is_err());
    assert!(!target.exists());
    fs::remove_file(&path)?;
    profile.save(&[simple()], &Login::default())?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    assert!(Profile::read(&path).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::hard_link(&path, target)?;
    assert!(Profile::read(&path).is_err());
    Ok(())
}

#[test]
fn saving_releases_the_folder_lock_even_with_the_editor_still_open() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("wall.toml");
    let first = Profile::read(&file)?;
    first.save(&[simple()], &Login::default())?;
    let lock = File::open(temp.path())?;
    let guard = crate::desktop_io::DirectoryLock::try_acquire(&lock)?;
    let _inherited = lock.try_clone()?;
    let second = Profile::read(&file)?;
    let folder = second.folder.as_ref().unwrap();
    let attempt = || {
        folder.replace(&file, &second.original, "", || {
            anyhow::bail!("Folder changed during confirmation")
        })
    };
    assert!(attempt()
        .err()
        .unwrap()
        .to_string()
        .contains("Someone else"));
    drop(guard);
    drop(lock);
    assert!(attempt()
        .err()
        .unwrap()
        .to_string()
        .contains("Folder changed"));
    fs2::FileExt::try_lock_exclusive(&File::open(temp.path())?)?;
    assert!(Config::load(&file).is_ok());
    Ok(())
}

#[test]
fn a_restore_during_the_final_profile_sync_prevents_confirmation() -> Result<()> {
    for directory in [true, false] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("config");
        fs::create_dir(&root)?;
        let path = root.join("demo.toml");
        let pin = Folder::open(&path)?.unwrap();
        let published = File::create(&path)?;
        published.set_permissions(fs::Permissions::from_mode(0o600))?;
        let result = pin.confirm(&path, &published, "", |_| {
            if directory {
                fs::rename(&root, tmp.path().join("previous"))?;
                fs::create_dir(&root)?;
            } else {
                fs::rename(&path, tmp.path().join("previous"))?;
            }
            File::create(&path)?.set_permissions(fs::Permissions::from_mode(0o600))
        });
        assert!(matches!(result, Saved::NotSynced));
    }
    Ok(())
}

#[test]
fn first_open_requires_the_saved_name_inode_and_contents() -> Result<()> {
    for replace in [true, false] {
        let root = tempfile::tempdir()?;
        let path = root.path().join("new.toml");
        let profile = Profile::read(&path)?;
        assert!(profile.save(&[simple()], &Login::default())? == Saved::Done);
        let (_, opened) = profile.confirmed_live(&path)?;
        assert_eq!(opened.camera[0].name, "Driveway · 1");
        if replace {
            let other = root.path().join("other");
            fs::copy(&path, &other)?;
            fs::rename(other, &path)?;
        } else {
            let original = fs::read_to_string(&path)?;
            fs::write(&path, original.replace("Driveway", "Elsewhere"))?;
        }
        assert!(profile.confirmed_live(&path).is_err());
    }
    Ok(())
}

#[test]
fn profile_exchange_preserves_a_restore_after_the_final_check() -> Result<()> {
    for in_place in [false, true] {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("cameras.toml");
        fs::write(&path, "retention_hours = 20")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let folder = Folder::open(&path)?.unwrap();
        let old = folder.read()?;
        let other = "retention_hours = 48";
        let result = folder.replace_after_check(
            &path,
            &old,
            "retention_hours = 1",
            || Ok(()),
            || {
                if in_place {
                    fs::write(&path, other)?;
                } else {
                    let mut staged = tempfile::NamedTempFile::new_in(temp.path())?;
                    staged.write_all(other.as_bytes())?;
                    staged.persist(&path)?;
                }
                Ok(())
            },
        );
        assert_eq!(fs::read_to_string(&path)?, other);
        assert!(result.is_err());
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
    }
    Ok(())
}

#[test]
fn profile_exchange_never_clobbers_a_concurrent_first_save() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("cameras.toml");
    let folder = Folder::open(&path)?.unwrap();
    let result = folder.replace_after_check(
        &path,
        &None,
        "draft",
        || Ok(()),
        || {
            fs::write(&path, "other")?;
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(&path)?, "other");
    Ok(())
}

#[test]
fn recorder_cannot_load_a_draft_during_profile_exchange() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("cameras.toml");
    Profile::read(&path)?.save(&[simple()], &shared())?;
    let data = fs::read_to_string(&path)?;
    let folder = Folder::open(&path)?.unwrap();
    let old = folder.read()?;
    let mut opened = None;
    let (saved, _retained) = folder.replace_after_check(
        &path,
        &old,
        &data,
        || Ok(()),
        || {
            let draft = fs::read_dir(temp.path())?
                .map(|f| f.unwrap().path())
                .find(|p| p != &path)
                .unwrap();
            // Read the staged inode via its temporary name. The lock must
            // follow it when exchange puts it under the configured name.
            assert!(Config::load(&draft).is_err());
            assert!(load_live(&draft).is_err());
            opened = Some(File::open(&draft)?);
            Ok(())
        },
    )?;
    assert!(saved == Saved::Done);
    Config::load(&path)?;
    assert_eq!(opened.unwrap().metadata()?.ino(), path.metadata()?.ino());
    Ok(())
}
