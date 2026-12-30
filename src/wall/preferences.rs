//! Keep unedited settings intact across viewer versions.
use super::Wall;
use anyhow::{ensure, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_BYTES: u64 = 256 * 1024;

#[derive(serde::Deserialize, serde::Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
struct ViewSettings {
    balanced: bool,
    labels: bool,
    #[serde(default)]
    alerts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    order: Vec<String>,
}

fn read(path: &Path) -> Result<Option<String>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    let info = file.metadata()?;
    ensure!(
        info.is_file()
            && info.uid() == nix::unistd::geteuid().as_raw()
            && info.nlink() == 1
            && info.len() <= MAX_BYTES,
        "Expected a private display preferences file"
    );
    let mut data = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut data)?;
    ensure!(data.len() as u64 <= MAX_BYTES, "Oversized preferences");
    Ok(Some(data))
}

struct Store {
    path: PathBuf,
    previous: Option<String>,
}

impl Store {
    fn open(path: PathBuf) -> Result<(Self, Option<ViewSettings>)> {
        let previous = read(&path)?;
        let settings = previous.as_deref().map(toml::from_str).transpose()?;
        Ok((Self { path, previous }, settings))
    }

    fn write(&mut self, view: &ViewSettings) -> Result<()> {
        let data = toml::to_string(view)?;
        ensure!(data.len() as u64 <= MAX_BYTES, "Oversized preferences");
        let parent = self.path.parent().context("Missing preferences folder")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(data.as_bytes())?;
        file.as_file().sync_all()?;
        // Lock the directory only for the comparison and rename. The file
        // itself changes inode on each save. Another viewer may also be open.
        let dir = File::open(parent)?;
        dir.try_lock()?;
        ensure!(read(&self.path)? == self.previous, "Preferences changed");
        if self.previous.is_some() {
            file.persist(&self.path)?;
        } else {
            file.persist_noclobber(&self.path)?;
        }
        self.previous = Some(data);
        dir.sync_all()?;
        Ok(())
    }
}

pub(crate) struct Session {
    store: Store,
    original: ViewSettings,
}

impl Session {
    pub fn restore(wall: &Wall, path: PathBuf) -> Result<Self> {
        let (store, view) = Store::open(path)?;
        let original = view.unwrap_or_else(|| ViewSettings {
            balanced: wall.balanced.get(),
            labels: wall.labels.get(),
            order: Vec::new(),
            alerts: Vec::new(),
        });
        if wall.balanced.get() != original.balanced {
            wall.toggle_layout();
        }
        if wall.labels.get() != original.labels {
            wall.toggle_labels();
        }
        Ok(Self { store, original })
    }

    pub fn finish(mut self, wall: &Wall) -> Result<()> {
        let updated = ViewSettings {
            balanced: wall.balanced.get(),
            labels: wall.labels.get(),
            ..self.original.clone()
        };
        if self.original != updated {
            self.store.write(&updated)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> ViewSettings {
        toml::from_str("balanced = true\nlabels = false\norder = ['side','porch']").unwrap()
    }

    #[test]
    fn autosave_is_atomic_private_and_leaves_concurrent_changes_intact() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("view.toml");
        let (mut first, _) = Store::open(path.clone())?;
        let (mut second, _) = Store::open(path.clone())?;
        let mut settings = settings();
        first.write(&settings)?;
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert!(Store::open(path.clone())?.1 == Some(settings.clone()));
        settings.labels = true;
        assert!(second.write(&settings).is_err());
        first.write(&settings)?;
        assert!(Store::open(path.clone())?.1 == Some(settings.clone()));
        std::fs::write(&path, "external")?;
        assert!(first.write(&settings).is_err());
        assert_eq!(std::fs::read_to_string(&path)?, "external");
        assert_eq!(std::fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn autosave_refuses_broken_future_oversized_or_linked_preferences() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("view.toml");
        let valid = toml::to_string(&settings())?;
        for text in [
            "[".into(),
            format!("{valid}future = 42"),
            " ".repeat(MAX_BYTES as usize + 1),
        ] {
            std::fs::write(&path, text)?;
            assert!(Store::open(path.clone()).is_err());
        }
        std::fs::write(&path, valid)?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(Store::open(link).is_err());
        std::fs::hard_link(&path, temp.path().join("alias"))?;
        assert!(Store::open(path).is_err());
        Ok(())
    }
    #[test]
    fn older_view_settings_remain_compatible() {
        let view: ViewSettings =
            toml::from_str("balanced=true\nlabels=false\nalerts=['gate']").unwrap();
        assert!(view.order.is_empty());
        assert_eq!(view.alerts, ["gate"]);
    }
}
