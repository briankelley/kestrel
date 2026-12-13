//! Camera-local motion settings. Coordinates refer to the full, unzoomed frame.
use anyhow::{ensure, Context, Result};
use nix::{fcntl::OFlag, unistd::Uid};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
};

pub const WIDTH: usize = 160;
pub const HEIGHT: usize = 90;
const FORMAT: &str = "kestrel-motion-zones-v1";
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Zone {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub exclude: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub zones: Vec<Zone>,
    pub sensitivity: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            zones: vec![],
            sensitivity: 50,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=100).contains(&self.sensitivity),
            "Choose a sensitivity from 1 to 100"
        );
        for zone in &self.zones {
            ensure!(
                zone.x >= 0.0
                    && zone.y >= 0.0
                    && zone.w > 0.0
                    && zone.h > 0.0
                    && zone.x + zone.w <= 1.0
                    && zone.y + zone.h <= 1.0,
                "Draw each motion zone inside the picture"
            );
        }
        ensure!(
            self.mask().contains(&true),
            "Leave some visible area for motion detection"
        );
        Ok(())
    }

    /// Row-major mask. Each sample belongs to a rectangle if its center falls
    /// between the inclusive top/left and exclusive bottom/right edges.
    pub fn mask(&self) -> Vec<bool> {
        fn edge(position: f64, size: usize) -> usize {
            // Adding a normalized origin and width can round an exact center
            // slightly upward. Keep that boundary on the intended sample.
            let index = position * size as f64 - 0.5;
            ((index - size as f64 * f64::EPSILON).ceil() as usize).min(size)
        }
        let mut mask = vec![self.zones.iter().all(|z| z.exclude); WIDTH * HEIGHT];
        // Apply exclusions last regardless of how the user drew the zones.
        for exclude in [false, true] {
            for z in self.zones.iter().filter(|z| z.exclude == exclude) {
                let left = edge(z.x, WIDTH);
                let right = edge(z.x + z.w, WIDTH).max(left);
                for y in edge(z.y, HEIGHT)..edge(z.y + z.h, HEIGHT) {
                    mask[y * WIDTH + left..y * WIDTH + right].fill(!exclude);
                }
            }
        }
        mask
    }

    /// Changed pixels needed in a sample. Preserve the original 35 at 50.
    pub fn threshold(&self) -> usize {
        let remaining = usize::from(100u8.saturating_sub(self.sensitivity));
        1 + (34 * remaining + 25) / 50
    }
}

pub fn settings_path(config: &Path, camera_id: &str) -> PathBuf {
    let mut dir = config.as_os_str().to_owned();
    dir.push(".motion-zones");
    // Valid camera IDs are already plain filenames. Keep even arbitrary input
    // within the sidecar directory and separate from valid IDs.
    let name = camera_id.replace('%', "%25").replace('/', "%2F");
    PathBuf::from(dir).join(format!("{name}.toml"))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    format: String,
    settings: Settings,
}

// Pin the directory throughout a save, including creation of the temporary file.
fn directory(path: &Path, create: bool) -> Result<Option<File>> {
    let parent = path.parent().context("Missing motion settings directory")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    if create {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(parent)?;
    }
    let result = File::options()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
        .open(parent);
    let dir = match result {
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other.context("Cannot open motion settings directory")?,
    };
    if create {
        let info = dir.metadata()?;
        ensure!(
            info.uid() == Uid::effective().as_raw() && info.mode() & 0o022 == 0,
            "Use a private motion settings directory"
        );
    }
    Ok(Some(dir))
}

fn pinned(dir: &File, path: &Path) -> Result<PathBuf> {
    Ok(
        PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(
            path.file_name()
                .context("Missing motion settings filename")?,
        ),
    )
}

fn read(path: &Path) -> Result<Option<Settings>> {
    let result = File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path);
    let file = match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other.context("Cannot open motion settings")?,
    };
    let info = file.metadata()?;
    ensure!(
        info.is_file() && info.nlink() == 1 && info.uid() == Uid::effective().as_raw(),
        "Use a regular motion settings file owned by this user"
    );
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_BYTES,
        "Motion settings file is too large"
    );
    // Never include an excerpt of unknown file contents in diagnostics.
    let doc: Document =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid motion settings file"))?;
    ensure!(doc.format == FORMAT, "Unknown motion settings format");
    doc.settings.validate()?;
    Ok(Some(doc.settings))
}

pub fn load(path: &Path) -> Result<Settings> {
    let Some(dir) = directory(path, false)? else {
        return Ok(Settings::default());
    };
    Ok(read(&pinned(&dir, path)?)?.unwrap_or_default())
}

pub fn save(path: &Path, settings: &Settings) -> Result<()> {
    settings.validate()?;
    let text = toml::to_string(&Document {
        format: FORMAT.to_owned(),
        settings: settings.clone(),
    })?;
    ensure!(
        text.len() as u64 <= MAX_BYTES,
        "Motion settings file is too large"
    );
    let dir = directory(path, true)?.context("Missing motion settings directory")?;
    dir.try_lock()
        .context("Motion settings are being updated")?;
    let target = pinned(&dir, path)?;
    let mut tmp = tempfile::NamedTempFile::new_in(target.parent().unwrap())?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    // Replace only a recognized Kestrel sidecar. Refuse any other file, including
    // unknown versions, symlinks and hard links. Publish new files without clobbering.
    if read(&target)?.is_some() {
        tmp.persist(&target)?;
    } else {
        tmp.persist_noclobber(&target)?;
    }
    dir.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn strip(x: f64, w: f64, exclude: bool) -> Zone {
        Zone {
            x,
            w,
            y: 0.0,
            h: 1.0,
            exclude,
        }
    }

    #[test]
    fn defaults_and_sensitivity() {
        let mut settings = Settings::default();
        assert_eq!(settings.threshold(), 35);
        assert_eq!(settings.mask(), vec![true; WIDTH * HEIGHT]);
        let mut previous = usize::MAX;
        for value in 1..=100 {
            settings.sensitivity = value;
            assert!((1..=previous).contains(&settings.threshold()));
            previous = settings.threshold();
        }
        assert_eq!(previous, 1);
        for value in [0, 101] {
            settings.sensitivity = value;
            assert!(settings.validate().is_err());
        }
    }

    #[test]
    fn inclusion_union_exclusions_and_sample_centers() -> Result<()> {
        let mut settings = Settings::default();
        settings.zones.push(strip(0.25, 0.25, true));
        assert_eq!(settings.mask().iter().filter(|&&x| x).count(), 120 * HEIGHT);
        settings.zones.push(strip(0.0, 0.5, false));
        settings.zones.push(strip(0.25, 0.5, false));
        settings.validate()?;
        for row in settings.mask().as_chunks::<WIDTH>().0 {
            for (x, &active) in row.iter().enumerate() {
                assert_eq!(active, x < 40 || (80..120).contains(&x));
            }
        }
        settings.zones = vec![Zone {
            x: 0.5 / WIDTH as f64,
            w: 1.0 / WIDTH as f64,
            y: 0.4 / HEIGHT as f64,
            h: 0.2 / HEIGHT as f64,
            exclude: false,
        }];
        let mask = settings.mask();
        assert!(mask[0]);
        assert!(!mask[1..].contains(&true));
        Ok(())
    }

    #[test]
    fn invalid_or_empty_areas_fail() {
        for zone in [
            strip(-0.1, 0.5, false),
            strip(0.8, 0.3, true),
            strip(0.1, 0.0, true),
            strip(0.0, 0.0001, false),
            strip(0.0, 1.0, true),
            strip(f64::NAN, 0.1, false),
            strip(0.0, f64::INFINITY, true),
        ] {
            let settings = Settings {
                zones: vec![zone],
                ..Settings::default()
            };
            assert!(settings.validate().is_err());
        }
    }

    #[test]
    fn private_atomic_replacement_and_config_isolation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cfg = tmp.path().join("one.toml");
        let path = settings_path(&cfg, "gate");
        assert_eq!(path.parent(), settings_path(&cfg, "/../bad").parent());
        assert_eq!(load(&path)?, Settings::default());
        assert!(!path.parent().unwrap().exists());
        let mut settings = Settings {
            zones: vec![strip(0.1, 0.6, true)],
            sensitivity: 78,
        };
        save(&path, &settings)?;
        assert_eq!(load(&path)?, settings);
        assert_eq!(load(&settings_path(&cfg, "gate2"))?, Settings::default());
        assert_eq!(
            load(&settings_path(&tmp.path().join("two.toml"), "gate"))?,
            Settings::default()
        );
        let original = File::open(&path)?;
        assert_eq!(original.metadata()?.mode() & 0o777, 0o600);
        assert_eq!(path.parent().unwrap().metadata()?.mode() & 0o777, 0o700);
        settings.sensitivity = 23;
        save(&path, &settings)?;
        assert_ne!(original.metadata()?.ino(), path.metadata()?.ino());
        assert_eq!(load(&path)?, settings);
        assert!(save(
            &path,
            &Settings {
                sensitivity: 0,
                ..settings.clone()
            }
        )
        .is_err());
        assert_eq!(load(&path)?, settings);
        Ok(())
    }

    #[test]
    fn refuses_unrecognized_files_and_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cfg = tmp.path().join("one.toml");
        let path = settings_path(&cfg, "gate");
        let settings = Settings::default();
        save(&path, &settings)?;
        let other = settings_path(&cfg, "other");
        fs::hard_link(&path, &other)?;
        assert!(save(&other, &settings).is_err());
        fs::remove_file(&other)?;
        symlink(&path, &other)?;
        assert!(load(&other).is_err());
        assert!(save(&other, &settings).is_err());
        assert!(other.is_symlink());
        fs::remove_file(&other)?;
        fs::write(&other, "unrelated = true")?;
        assert!(load(&other).is_err());
        assert!(save(&other, &settings).is_err());
        assert_eq!(fs::read_to_string(&other)?, "unrelated = true");
        let alias = settings_path(&tmp.path().join("alias.toml"), "gate");
        symlink(path.parent().unwrap(), alias.parent().unwrap())?;
        assert!(load(&alias).is_err());
        assert!(save(&alias, &settings).is_err());
        assert_eq!(load(&path)?, settings);
        Ok(())
    }
}
