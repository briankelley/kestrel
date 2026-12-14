//! Private device observations. Loading and importing surveys are offline.
//! Only an explicit ISAPI refresh contacts a camera.
pub mod isapi;

use crate::model::{stream_identity, Camera};
use anyhow::{anyhow, ensure, Context, Result};
use nix::{
    errno::Errno,
    fcntl::{openat, openat2, OFlag, OpenHow, ResolveFlag, AT_FDCWD},
    sys::stat::{mkdirat, Mode},
    unistd::Uid,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    os::{
        fd::{AsFd, AsRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 16 * 1024;
const CONTROLS: &[&str] = &[
    "Color",
    "Exposure",
    "Shutter",
    "Gain",
    "Sharpness",
    "WhiteBalance",
    "IrcutFilter",
    "WDR",
    "BLC",
    "HLC",
    "NoiseReduce",
    "ImageFlip",
    "DigitalZoom",
    "LensDistortionCorrection",
    "Dehaze",
    "PowerLineFrequency",
    "Corridor",
    "Scene",
];

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Motion {
    pub enabled: bool,
    pub columns: u16,
    pub rows: u16,
    pub sensitivity: Option<u8>,
}

impl Motion {
    fn valid(&self) -> bool {
        (1..=256).contains(&self.columns)
            && (1..=256).contains(&self.rows)
            && self.sensitivity.is_none_or(|s| s <= 100)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Survey {
    pub observed_at: i64,
    pub model: String,
    pub firmware: String,
    pub width: u16,
    pub height: u16,
    pub codec: String,
    pub motion: Option<Motion>,
    pub image: Vec<String>,
}

fn model_name(name: &str) -> bool {
    let mut depth = 0;
    if !(1..=32).contains(&name.len()) || !name.bytes().any(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'0'..=b'9' | b'-' => (),
            b'(' => depth += 1,
            b')' if depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    depth == 0 && !name.contains("()")
}

impl Survey {
    fn validate(&self) -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        ensure!(
            self.observed_at > 0 && self.observed_at as u64 <= now,
            "Invalid survey date"
        );
        ensure!(model_name(&self.model), "Invalid camera model");
        let version = self.firmware.strip_prefix('V').unwrap_or(&self.firmware);
        ensure!(
            self.firmware.len() <= 32
                && self.firmware.parse::<std::net::IpAddr>().is_err()
                && version
                    .split('.')
                    .all(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit())),
            "Invalid firmware version"
        );
        ensure!(
            (1..=16384).contains(&self.width)
                && (1..=16384).contains(&self.height)
                && matches!(self.codec.as_str(), "h264" | "h265"),
            "Invalid surveyed video format"
        );
        if let Some(m) = &self.motion {
            ensure!(m.valid(), "Invalid camera motion grid");
        }
        ensure!(
            self.image.len() <= CONTROLS.len()
                && self.image.iter().enumerate().all(|(i, name)| {
                    CONTROLS.contains(&name.as_str()) && !self.image[..i].contains(name)
                }),
            "Unknown or duplicate image control"
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u8,
    binding: String,
    survey: Survey,
}

fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| glib::home_dir().join(".local/state"))
}

fn binding(config: &Path, camera: &Camera) -> String {
    let mut hash = Sha256::new();
    hash.update(b"kestrel-device-survey-v1\0");
    hash.update(config.as_os_str().as_bytes());
    hash.update([0]);
    hash.update(camera.id.as_bytes());
    hash.update([0]);
    hash.update(stream_identity(camera));
    format!("{:x}", hash.finalize())
}

fn private(info: &std::fs::Metadata) -> bool {
    info.uid() == Uid::effective().as_raw() && info.mode() & 0o077 == 0
}

// Pin each directory before descending. In particular, do not create a
// folder under a symlink masquerading as a missing inventory directory.
fn directory(state: &Path, create: bool) -> Result<Option<File>> {
    ensure!(state.is_absolute(), "Invalid state directory");
    let mut folder = File::open("/")?;
    for part in state.join("kestrel/devices").components() {
        let name = match part {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => anyhow::bail!("Invalid state directory"),
        };
        let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let open = || openat(&folder, name, flags, Mode::empty());
        let child = match open() {
            Err(Errno::ENOENT) if !create => return Ok(None),
            Err(Errno::ENOENT) => {
                match mkdirat(&folder, name, Mode::S_IRWXU) {
                    Ok(()) | Err(Errno::EEXIST) => (),
                    Err(e) => return Err(e.into()),
                }
                open()?
            }
            other => other?,
        };
        // Retry the parent flush even if an interrupted first import
        // already created this component.
        if create {
            folder.sync_all()?;
        }
        folder = File::from(child);
    }
    ensure!(
        private(&folder.metadata()?),
        "Use a private survey directory"
    );
    Ok(Some(folder))
}

fn pinned(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn read<T: DeserializeOwned>(base: impl AsFd, path: &Path) -> Result<Option<T>> {
    // Inspect with O_PATH before opening a potentially blocking special file.
    let how = OpenHow::new()
        .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
        .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS);
    let file = match openat2(&base, path, how) {
        Err(Errno::ENOENT) => return Ok(None),
        other => File::from(other?),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && private(&meta),
        "Use a private regular survey file"
    );
    ensure!(meta.len() <= MAX_BYTES, "Survey file too large");
    let mut bytes = Vec::new();
    File::open(pinned(&file))?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "Survey file too large");
    let current = File::from(openat2(base, path, how)?).metadata()?;
    ensure!(
        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
            == (
                current.dev(),
                current.ino(),
                current.ctime(),
                current.ctime_nsec()
            ),
        "Survey changed while reading"
    );
    // JSON errors can contain arbitrary text from the file.
    Ok(Some(
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("Invalid survey JSON"))?,
    ))
}

fn existing(folder: &File, id: &str) -> Result<Option<Survey>> {
    let name = format!("{id}.device.json");
    let Some(doc) = read::<Document>(folder, Path::new(&name))? else {
        return Ok(None);
    };
    ensure!(
        doc.version == 1 && doc.binding == id,
        "Survey does not match this camera"
    );
    doc.survey.validate()?;
    Ok(Some(doc.survey))
}

fn save(state: &Path, id: String, input: &Path) -> Result<()> {
    let survey = read::<Survey>(AT_FDCWD, input)?.context("Missing survey file")?;
    match publish(state, id, survey, finish_save)? {
        Publication::Confirmed => Ok(()),
        Publication::Unconfirmed(error) => Err(error),
    }
}

// After a successful rename the new snapshot may already be visible.
// Preserve that distinction even if syncing or validating the folder fails.
enum Publication {
    Confirmed,
    Unconfirmed(anyhow::Error),
}

fn publish(
    state: &Path,
    id: String,
    survey: Survey,
    finish: impl FnOnce(&Path, &File) -> Result<()>,
) -> Result<Publication> {
    survey.validate()?;
    let document = Document {
        version: 1,
        binding: id,
        survey,
    };
    let folder = directory(state, true)?.context("Missing survey directory")?;
    folder
        .try_lock()
        .map_err(|_| anyhow!("Device inventory is busy"))?;
    let folder = crate::LockedDirectory(folder);
    let root = pinned(&folder);
    let mut stage =
        tempfile::NamedTempFile::new_in(&root).map_err(|_| anyhow!("Cannot stage survey"))?;
    serde_json::to_writer(&mut stage, &document)?;
    stage.as_file().sync_all()?;
    let target = root.join(format!("{}.device.json", document.binding));
    let publish = if let Some(old) = existing(&folder, &document.binding)? {
        ensure!(
            old == document.survey || old.observed_at < document.survey.observed_at,
            "A different survey at the same time or a newer one is already saved"
        );
        stage.persist(target)
    } else {
        stage.persist_noclobber(target)
    };
    publish.map_err(|_| anyhow!("Cannot publish survey"))?;
    let confirmed = finish(state, &folder).and_then(|()| {
        ensure!(
            existing(&folder, &document.binding)?.as_ref() == Some(&document.survey),
            "Cannot verify the published survey"
        );
        Ok(())
    });
    Ok(match confirmed {
        Ok(()) => Publication::Confirmed,
        Err(error) => Publication::Unconfirmed(error),
    })
}

fn finish_save(state: &Path, folder: &File) -> Result<()> {
    folder
        .sync_all()
        .map_err(|_| anyhow!("Survey is visible but the folder failed to sync"))?;
    // Publication through the pinned descriptor may have succeeded in a
    // retired directory. Preserve the file there but never claim it is live.
    let moved = "Survey directory changed during import";
    let active = directory(state, false)?.context(moved)?.metadata()?;
    let saved = folder.metadata()?;
    ensure!(
        (active.dev(), active.ino()) == (saved.dev(), saved.ino()),
        moved
    );
    Ok(())
}

/// Pass the configuration path resolved at viewer startup.
pub fn import(config_path: &Path, cam: &Camera, input: &Path) -> Result<()> {
    save(&state_dir(), binding(config_path, cam), input)
}

/// Read only this camera's snapshot. A missing survey creates no directories.
pub fn load(config_path: &Path, cam: &Camera) -> Result<Option<Survey>> {
    load_at(&state_dir(), &binding(config_path, cam))
}

fn load_at(state: &Path, binding: &str) -> Result<Option<Survey>> {
    let Some(folder) = directory(state, false)? else {
        return Ok(None);
    };
    existing(&folder, binding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
    };

    #[test]
    fn moved_survey_folder_cannot_report_a_successful_import() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let folder = directory(state, true)?.unwrap();
        let original = state.join("kestrel/devices");
        fs::write(original.join("saved"), b"survey")?;
        finish_save(state, &folder)?;
        let retired = state.join("retired");
        fs::rename(&original, &retired)?;
        assert!(finish_save(state, &folder).is_err());
        directory(state, true)?;
        assert!(finish_save(state, &folder).is_err());
        assert_eq!(fs::read(retired.join("saved"))?, b"survey");
        Ok(())
    }

    fn fixture() -> Value {
        json!({
            "observed_at":1_700_000_000, "model":"CAM-2(L)", "firmware":"V5.7.18",
            "width":1920, "height":1080, "codec":"h265",
            "motion":{"enabled":true,"columns":22,"rows":18,"sensitivity":0},
            "image":["Color","IrcutFilter","WDR"]
        })
    }

    #[test]
    fn private_inventory_binds_the_config_camera_and_stream_without_storing_them() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("SECRET-config");
        let state = temp.path().join("state");
        let mut cam = Camera {
            id: "SECRET-id".into(),
            name: "SECRET-display".into(),
            url: "rtsp://127.0.0.1:1/SECRET-route".into(),
            codec: "h265".into(),
            force_square_pixels: false,
        };
        let id = binding(&config, &cam);
        assert!(directory(&state, false)?.is_none() && !state.exists());
        let input = tempfile::NamedTempFile::new_in(temp.path())?;
        fs::write(input.path(), fixture().to_string())?;
        save(&state, id.clone(), input.path())?;
        let dir = directory(&state, false)?.unwrap();
        let path = pinned(&dir).join(format!("{id}.device.json"));
        assert_eq!(dir.metadata()?.mode() & 0o777, 0o700);
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert!(!fs::read_to_string(&path)?.contains("SECRET") && !config.exists());
        assert_eq!(
            existing(&dir, &id)?,
            Some(serde_json::from_value(fixture())?)
        );
        assert!(existing(&dir, &binding(temp.path(), &cam))?.is_none());
        cam.name.clear();
        assert_eq!(binding(&config, &cam), id);
        cam.url.push('2');
        let other = binding(&config, &cam);
        assert!(existing(&dir, &other)?.is_none());
        cam.url.pop();
        cam.id.push('2');
        assert!(existing(&dir, &binding(&config, &cam))?.is_none());
        fs::copy(&path, pinned(&dir).join(format!("{other}.device.json")))?;
        assert!(existing(&dir, &other).is_err());
        assert!(save(&state, other, input.path()).is_err());
        Ok(())
    }

    #[test]
    fn only_newer_surveys_can_replace_a_different_valid_snapshot() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path();
        let input = tempfile::NamedTempFile::new_in(state)?;
        let update = |value: &Value| -> Result<()> {
            fs::write(input.path(), value.to_string())?;
            save(state, "test".into(), input.path())
        };
        update(&fixture())?;
        let mut next = fixture();
        next["observed_at"] = json!(1_700_000_001);
        next["motion"] = Value::Null;
        next["firmware"] = json!("5.8.0");
        update(&next)?;
        update(&next)?;
        assert!(update(&fixture()).is_err());
        let dir = directory(state, false)?.unwrap();
        let path = pinned(&dir).join("test.device.json");
        let saved = fs::read(&path)?;
        next["width"] = json!(640);
        assert!(update(&next).is_err());
        next["observed_at"] = json!(1_700_000_002);
        dir.lock()?;
        assert!(update(&next).is_err());
        dir.unlock()?;
        assert_eq!(fs::read(&path)?, saved);
        fs::write(&path, b"unrelated")?;
        assert!(update(&next).is_err());
        assert_eq!(fs::read(&path)?, b"unrelated");
        Ok(())
    }

    #[test]
    fn invalid_data_and_errors_never_publish_file_contents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("state");
        let input = tempfile::NamedTempFile::new_in(temp.path())?;
        for (field, value) in [
            ("SECRET", json!("extra")),
            ("observed_at", json!(i64::MAX)),
            ("model", json!("127.0.0.1")),
            ("model", json!("ABC)(")),
            ("model", json!("ABC-1\nSECRET")),
            ("model", json!("aBc")),
            ("firmware", json!("1.2.3.4")),
            ("firmware", json!("V1..2")),
            ("width", json!(0)),
            ("codec", json!("SECRET")),
            (
                "motion",
                json!({"enabled":false,"columns":22,"rows":1,"sensitivity":101}),
            ),
            ("motion", json!({"enabled":true,"columns":0,"rows":1})),
            ("motion", json!({"enabled":true,"columns":1,"rows":257})),
            (
                "motion",
                json!({"enabled":true,"columns":1,"rows":1,"SECRET":"extra"}),
            ),
            ("image", json!(["Color", "Color"])),
            ("image", json!(["SECRET"])),
        ] {
            let mut invalid = fixture();
            invalid[field] = value;
            fs::write(input.path(), invalid.to_string())?;
            let error = save(&state, "test".into(), input.path()).unwrap_err();
            assert!(!format!("{error:#}").contains("SECRET"));
        }
        assert!(!state.exists());
        Ok(())
    }

    #[test]
    fn rejects_public_linked_oversized_and_special_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path().join("state");
        let file = tempfile::NamedTempFile::new_in(temp.path())?;
        fs::write(file.path(), fixture().to_string())?;
        let link = temp.path().join("alias");
        let check = |path| save(&state, "test".into(), path);
        symlink(file.path(), &link)?;
        assert!(check(&link).is_err());
        fs::remove_file(&link)?;
        fs::hard_link(file.path(), &link)?;
        assert!(check(file.path()).is_err());
        fs::remove_file(&link)?;
        nix::unistd::mkfifo(&link, Mode::S_IRUSR | Mode::S_IWUSR)?;
        assert!(check(&link).is_err());
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o640))?;
        assert!(check(file.path()).is_err());
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o600))?;
        file.as_file().set_len(MAX_BYTES + 1)?;
        assert!(check(file.path()).is_err());
        assert!(!state.exists());
        symlink(temp.path(), &state)?;
        assert!(directory(&state, true).is_err());
        assert!(!temp.path().join("kestrel").exists());
        Ok(())
    }
}
