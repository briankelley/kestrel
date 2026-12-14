//! Manage only the login item written by this viewer. The desktop file has
//! one fixed action and contains no camera configuration or shell commands.
use anyhow::{ensure, Context, Result};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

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
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&self.target)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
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
        file.take(info.len() + 1).read_to_string(&mut contents)?;
        ensure!(self.entry == contents, "Login item managed elsewhere");
        Ok(true)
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
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(folder)?;
        let metadata = dir.metadata()?;
        ensure!(
            metadata.uid() == nix::unistd::geteuid().as_raw() && metadata.mode() & 2 == 0,
            "Expected a user login folder"
        );
        fs2::FileExt::try_lock_exclusive(&dir)?;
        if enable {
            // A previous attempt may have created autostart but failed
            // before its parent directory entry was durable.
            sync(&fs::File::open(
                folder.parent().context("Missing config folder")?,
            )?)?;
        }
        if self.enabled()? == enable {
            sync(&dir)?;
            return Ok(());
        }
        if enable {
            let mut temp = tempfile::NamedTempFile::new_in(folder)?;
            temp.write_all(self.entry.as_bytes())?;
            temp.as_file().sync_all()?;
            temp.persist_noclobber(&self.target)?;
        } else {
            fs::remove_file(&self.target)?;
        }
        sync(&dir)?;
        Ok(())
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
