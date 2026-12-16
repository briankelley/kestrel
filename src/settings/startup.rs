//! Manage only the login item written by this viewer. The desktop file has
//! one fixed action and contains no camera configuration or shell commands.
use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::fd::AsRawFd,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub(crate) fn check_program_folder(program: &Path) -> Result<()> {
    let owner = nix::unistd::geteuid().as_raw();
    for dir in program.ancestors().skip(1) {
        let info = dir.symlink_metadata()?;
        // A sticky shared ancestor such as /tmp cannot replace an
        // entry owned by this user or root. Never follow links here.
        ensure!(
            info.is_dir()
                && (info.uid() == 0 || info.uid() == owner)
                && (info.mode() & 0o022 == 0 || info.mode() & 0o1000 != 0),
            "Use an installation folder other accounts cannot modify"
        );
    }
    Ok(())
}

pub(super) struct Login {
    target: PathBuf,
    executable: PathBuf,
    entry: String,
}

impl Login {
    pub fn installed() -> Result<Self> {
        Self::new(
            &glib::home_dir(),
            &glib::user_config_dir(),
            &std::env::current_exe()?,
        )
    }

    fn new(home: &Path, config: &Path, running: &Path) -> Result<Self> {
        let executable = home.join(".local/bin/kestrel");
        ensure!(
            config.is_absolute() && running == executable && executable.is_absolute(),
            "Use the installed viewer"
        );
        let name = executable.to_str().context("Expected a UTF-8 path")?;
        // A quoted Desktop Entry argument accepts spaces. Avoid expansion,
        // tokenization and double escaping across desktop implementations.
        ensure!(
            !name.contains(['"', '\\', '`', '$', '%']) && !name.contains(char::is_control),
            "Unsupported login path"
        );
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Kestrel\nComment=Open the camera wall at sign-in\nExec=\"{name}\"\nIcon=kestrel\nTerminal=false\nX-Kestrel-Wall=true\n"
        );
        Ok(Self {
            target: config.join("autostart/kestrel-wall.desktop"),
            executable,
            entry,
        })
    }

    fn check_program(&self) -> Result<()> {
        check_program_folder(&self.executable)?;
        let info = self.executable.symlink_metadata()?;
        ensure!(
            info.is_file()
                && info.uid() == nix::unistd::geteuid().as_raw()
                && info.mode() & 0o122 == 0o100,
            "Unusable login program"
        );
        Ok(())
    }

    pub fn enabled(&self) -> Result<bool> {
        let folder = self.target.parent().context("Missing login folder")?;
        let Some(dir) = Self::open_folder(folder)? else {
            return Ok(false);
        };
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let enabled = self.checked_entry(
            &pinned.join(self.target.file_name().context("Missing login filename")?),
        )?;
        Self::check_folder(folder, &dir)?;
        Ok(enabled.is_some())
    }

    fn open_folder(folder: &Path) -> Result<Option<fs::File>> {
        let dir = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(folder)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        Self::check_folder(folder, &dir)?;
        Ok(Some(dir))
    }

    fn check_folder(folder: &Path, dir: &fs::File) -> Result<()> {
        let metadata = dir.metadata()?;
        let now = folder.symlink_metadata()?;
        ensure!(
            now.is_dir()
                && (now.dev(), now.ino()) == (metadata.dev(), metadata.ino())
                && metadata.uid() == nix::unistd::geteuid().as_raw()
                && metadata.mode() & 0o022 == 0,
            "Expected a private user login folder"
        );
        Ok(())
    }

    fn checked_entry(&self, target: &Path) -> Result<Option<fs::File>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(target)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        let info = file.metadata()?;
        ensure!(
            info.is_file()
                && info.uid() == nix::unistd::geteuid().as_raw()
                && info.nlink() == 1
                && info.len() == self.entry.len() as u64,
            "Login item managed elsewhere"
        );
        let mut contents = String::new();
        (&file).take(info.len() + 1).read_to_string(&mut contents)?;
        ensure!(self.entry == contents, "Login item managed elsewhere");
        Ok(Some(file))
    }

    // Another editor need not honor our folder lock. Move the exact entry
    // out of autostart first, then check both its identity and its contents.
    fn remove_checked(&self, target: &Path, original: &fs::File) -> Result<()> {
        use nix::fcntl::{renameat2, RenameFlags, AT_FDCWD};
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce)?;
        let hidden = target.with_file_name(format!(
            ".kestrel-login-{:032x}",
            u128::from_le_bytes(nonce)
        ));
        let move_new = |from: &Path, to: &Path| {
            renameat2(AT_FDCWD, from, AT_FDCWD, to, RenameFlags::RENAME_NOREPLACE)
        };
        let old = original.metadata()?;
        move_new(target, &hidden)?;
        let verified = self
            .checked_entry(&hidden)
            .ok()
            .flatten()
            .is_some_and(|file| {
                file.metadata()
                    .is_ok_and(|now| (now.dev(), now.ino()) == (old.dev(), old.ino()))
            });
        if !verified {
            move_new(&hidden, target)
                .context("Check the retained .kestrel-login- file in the login folder")?;
            anyhow::bail!("Sign-in setting changed during save");
        }
        fs::remove_file(hidden)?;
        Ok(())
    }

    pub fn set(&self, enable: bool) -> Result<()> {
        self.set_with_sync(enable, fs::File::sync_all)
    }

    fn set_with_sync(
        &self,
        enable: bool,
        mut sync: impl FnMut(&fs::File) -> std::io::Result<()>,
    ) -> Result<()> {
        let folder = self.target.parent().context("Missing login folder")?;
        if enable {
            self.check_program()?;
            if let Err(e) = fs::DirBuilder::new().mode(0o700).create(folder) {
                if e.kind() != ErrorKind::AlreadyExists {
                    return Err(e.into());
                }
            }
        }
        let Some(dir) = Self::open_folder(folder)? else {
            ensure!(!enable, "Missing login folder");
            return Ok(());
        };
        let _guard = crate::desktop_io::DirectoryLock::try_acquire(&dir)?;
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let target = pinned.join(self.target.file_name().context("Missing login filename")?);
        let check_folder = || Self::check_folder(folder, &dir);
        if enable {
            // A previous attempt may have created autostart but failed
            // before its parent directory entry was durable.
            sync(&fs::File::open(pinned.join(".."))?)?;
        }
        match (enable, self.checked_entry(&target)?) {
            (true, None) => {
                let mut temp = tempfile::NamedTempFile::new_in(pinned)?;
                temp.write_all(self.entry.as_bytes())?;
                temp.as_file().sync_all()?;
                check_folder()?;
                self.check_program()?;
                temp.persist_noclobber(&target)?;
            }
            (false, Some(original)) => {
                check_folder()?;
                self.remove_checked(&target, &original)?;
            }
            _ => (),
        }
        sync(&dir)?;
        ensure!(
            self.checked_entry(&target)?.is_some() == enable,
            "Sign-in setting changed during save"
        );
        check_folder()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn fixture() -> Result<(tempfile::TempDir, Login)> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("home with spaces");
        let program = root.join(".local/bin/kestrel");
        fs::create_dir_all(program.parent().unwrap())?;
        fs::write(&program, [])?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
        let config = root.join(".config");
        fs::create_dir_all(&config)?;
        Ok((dir, Login::new(&root, &config, &program)?))
    }

    #[test]
    fn disabling_keeps_a_login_item_replaced_after_the_last_check() -> Result<()> {
        let (_dir, login) = fixture()?;
        fs::create_dir(login.target.parent().unwrap())?;
        fs::write(&login.target, &login.entry)?;
        let original = login.checked_entry(&login.target)?.unwrap();
        let replacement = tempfile::NamedTempFile::new_in(login.target.parent().unwrap())?;
        fs::write(replacement.path(), "another editor")?;
        replacement.persist(&login.target)?;
        assert!(login.remove_checked(&login.target, &original).is_err());
        assert_eq!(fs::read_to_string(&login.target)?, "another editor");
        Ok(())
    }

    #[test]
    fn sign_in_entry_must_still_match_after_sync() -> Result<()> {
        let (_temp, login) = fixture()?;
        login.set(true)?;
        for enable in [false, true] {
            login.set(!enable)?;
            let result = login.set_with_sync(enable, |dir| {
                if enable {
                    fs::remove_file(&login.target)?;
                } else {
                    fs::write(&login.target, &login.entry)?;
                }
                dir.sync_all()
            });
            assert!(result.is_err());
            assert_eq!(login.enabled()?, !enable);
        }
        Ok(())
    }

    #[test]
    fn unsafe_program_ancestors_block_enable_but_not_disable() -> Result<()> {
        let (_temp, login) = fixture()?;
        let bin = login.executable.parent().unwrap();
        login.set(true)?;
        fs::set_permissions(bin, fs::Permissions::from_mode(0o775))?;
        login.set(false)?;
        assert!(login.set(true).is_err());
        fs::set_permissions(bin, fs::Permissions::from_mode(0o755))?;
        let moved = bin.with_file_name("elsewhere");
        fs::rename(bin, &moved)?;
        symlink(&moved, bin)?;
        assert!(login.set(true).is_err());
        fs::remove_dir(login.target.parent().unwrap())?;
        login.set(false)?;
        assert!(!login.enabled()?);
        Ok(())
    }

    #[test]
    fn passive_check_rejects_a_linked_login_folder_before_enabling() -> Result<()> {
        let (tmp, login) = fixture()?;
        let folder = login.target.parent().unwrap();
        assert!(!login.enabled()? && !folder.exists());
        symlink(tmp.path(), folder)?;
        assert!(login.enabled().is_err());
        assert!(login.set(true).is_err());
        assert!(!login.target.exists());
        Ok(())
    }
    #[test]
    fn a_replaced_login_folder_is_never_written_or_confirmed() -> Result<()> {
        for replace_on_sync in [1, 2] {
            let (temp, login) = fixture()?;
            let folder = login.target.parent().unwrap();
            let mut syncs = 0;
            let changed = login.set_with_sync(true, |dir| {
                syncs += 1;
                if syncs == replace_on_sync {
                    fs::rename(folder, temp.path().join("retired"))?;
                    fs::create_dir(folder)?;
                }
                dir.sync_all()
            });
            assert!(changed.is_err());
            assert_eq!(syncs, replace_on_sync);
            assert_eq!(folder.read_dir()?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn retrying_an_unconfirmed_removal_only_flushes_the_directory() -> Result<()> {
        let (_temp, login) = fixture()?;
        login.set(true)?;
        let changed = login.set_with_sync(false, |_| Err(std::io::Error::other("sync failed")));
        assert!(changed.is_err() && !login.enabled()?);
        let mut syncs = 0;
        login.set_with_sync(false, |dir| {
            syncs += 1;
            dir.sync_all()
        })?;
        assert_eq!(syncs, 1);
        assert!(!login.target.exists());
        Ok(())
    }

    #[test]
    fn enabling_retries_the_config_directory_flush_before_publication() -> Result<()> {
        let (_dir, login) = fixture()?;
        let parent = login
            .target
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .metadata()?
            .ino();
        for _ in 0..2 {
            assert!(login
                .set_with_sync(true, |folder| {
                    if folder.metadata()?.ino() == parent {
                        Err(std::io::Error::other("sync failure"))
                    } else {
                        Ok(())
                    }
                })
                .is_err());
            assert!(login.target.parent().unwrap().is_dir());
            assert!(!login.enabled()?);
        }
        login.set(true)?;
        assert!(login.enabled()?);
        Ok(())
    }

    #[test]
    fn reading_is_passive_and_only_the_viewer_is_started() -> Result<()> {
        let (_, login) = &fixture()?;
        assert!(!login.enabled()?);
        assert!(!login.target.parent().unwrap().exists());
        login.set(true)?;
        assert!(login.enabled()?);
        assert_eq!(login.target.metadata()?.mode() & 0o777, 0o600);
        let options = fs::read_to_string(&login.target)?;
        assert!(options.contains(&format!("Exec=\"{}\"\n", login.executable.display())));
        assert!(!options.contains("cameras.toml") && !options.contains("kestrel-record"));
        login.set(true)?;
        login.set(false)?;
        assert!(!login.target.exists());
        Ok(())
    }

    #[test]
    fn avoid_platform_expansion_or_a_non_installed_executable() {
        for text in [
            "/tmp/%f",
            "/tmp/two\nlines",
            "/tmp/$VAR",
            "/tmp/a\"a",
            "/tmp/`name`",
            "/tmp/a\\a",
            "relative",
        ] {
            let home = Path::new(text);
            assert!(Login::new(home, home, &home.join(".local/bin/kestrel")).is_err());
        }
        let home = Path::new("/tmp/home");
        assert!(Login::new(home, home, &home.join("target/debug/kestrel")).is_err());
    }

    #[test]
    fn foreign_modified_or_linked_login_files_are_preserved() -> Result<()> {
        let (_dir, login) = fixture()?;
        login.set(true)?;
        let altered = login.entry.replace("Wall=true", "Wall=TRUE");
        fs::write(&login.target, &altered)?;
        assert!(login.set(true).is_err());
        assert!(login.set(false).is_err());
        assert_eq!(fs::read_to_string(&login.target)?, altered);
        fs::remove_file(&login.target)?;
        symlink(&login.executable, &login.target)?;
        assert!(login.set(false).is_err());
        assert!(login.set(true).is_err());
        assert!(login.target.is_symlink());
        Ok(())
    }

    #[test]
    fn untrusted_executable_or_redirected_autostart_directory_fails_closed() -> Result<()> {
        let (_dir, login) = fixture()?;
        fs::set_permissions(&login.executable, fs::Permissions::from_mode(0o777))?;
        assert!(login.set(true).is_err());
        fs::set_permissions(&login.executable, fs::Permissions::from_mode(0o755))?;
        symlink(
            login.executable.parent().unwrap(),
            login.target.parent().unwrap(),
        )?;
        assert!(login.set(true).is_err());
        assert!(!login.target.exists());
        Ok(())
    }
}
