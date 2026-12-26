//! Edit a single part of the private profile, verify the parsed result and
//! publish atomically. No networking or camera probes here.
mod policies;
pub(super) mod recording;
use crate::model::{Camera, Config};
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    os::unix::io::AsRawFd,
    path::{Path, PathBuf},
    sync::OnceLock,
};
use toml_edit::{value, ArrayOfTables, Document, Item, Table};

const MAX_BYTES: u64 = 1024 * 1024;

pub(super) struct Row {
    pub name: String,
    pub h265: bool,
    pub square: bool,
    // Existing stream addresses never enter the UI, even in hidden entries.
    pub url: Option<String>,
}

impl Default for Row {
    fn default() -> Self {
        Self {
            name: String::new(),
            h265: false,
            square: false,
            url: Some(String::new()),
        }
    }
}

#[derive(Default)]
pub(super) struct Login {
    pub user: String,
    pub password: String,
    pub allow_plain: bool,
    pub share_existing: bool,
}

#[derive(PartialEq)]
struct Original {
    data: String,
    device: u64,
    inode: u64,
}

fn contents(file: File) -> Result<String> {
    let mut data = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut data)?;
    ensure!(data.len() as u64 <= MAX_BYTES, "Camera file is too large.");
    Ok(data)
}

// The viewer can still read linked profiles, but must never block on a
// pipe, follow a new link after resolution, or read an unbounded device.
pub(super) fn load_live(path: &Path) -> Result<(PathBuf, Config)> {
    let path = Config::resolve(path)?;
    let cfg = kestrel_wall::accounts::load_resolved(&path)?;
    cfg.check_transport()?;
    Ok((path, cfg))
}

struct Folder {
    dir: File,
    file: PathBuf,
}

impl Folder {
    fn open(path: &Path) -> Result<Option<Self>> {
        let name = path.file_name().context("Invalid profile name")?;
        let parent = path.parent().context("Invalid profile folder")?;
        let dir = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(parent)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            other => other.context("Use a direct path to your camera folder.")?,
        };
        let info = dir.metadata()?;
        ensure!(
            info.uid() == nix::unistd::geteuid().as_raw() && info.mode() & 0o022 == 0,
            "Choose a private folder owned by your account."
        );
        let file = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name);
        Ok(Some(Self { dir, file }))
    }

    fn read(&self) -> Result<Option<Original>> {
        Self::read_at(&self.file)
    }

    fn read_at(path: &Path) -> Result<Option<Original>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) if e.raw_os_error() == Some(nix::libc::ELOOP) => {
                bail!("Open the camera file directly to edit it. This path is a link.");
            }
            other => other?,
        };
        let info = file.metadata()?;
        ensure!(
            info.is_file()
                && info.nlink() == 1
                && info.uid() == nix::unistd::geteuid().as_raw()
                && info.mode() & 0o077 == 0,
            "Use a private camera file owned by your account with mode 600."
        );
        Ok(Some(Original {
            data: contents(file)?,
            device: info.dev(),
            inode: info.ino(),
        }))
    }

    fn check(&self, path: &Path, original: &Option<Original>) -> Result<()> {
        let pinned = self.dir.metadata()?;
        let current = path.parent().unwrap().symlink_metadata()?;
        ensure!(
            current.is_dir()
                && current.dev() == pinned.dev()
                && current.ino() == pinned.ino()
                && current.uid() == nix::unistd::geteuid().as_raw()
                && current.mode() & 0o022 == 0,
            "The camera folder changed. Reopen setup."
        );
        ensure!(
            &self.read()? == original,
            "The camera file changed. Reopen setup before saving."
        );
        Ok(())
    }

    fn replace(
        &self,
        path: &Path,
        original: &Option<Original>,
        data: &str,
        verify: impl FnOnce() -> Result<()>,
    ) -> Result<(Saved, File)> {
        self.replace_after_check(path, original, data, verify, || Ok(()))
    }

    fn replace_after_check(
        &self,
        path: &Path,
        original: &Option<Original>,
        data: &str,
        verify: impl FnOnce() -> Result<()>,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<(Saved, File)> {
        let mut temp = tempfile::Builder::new()
            .prefix(".kestrel-profile-recovery-")
            .tempfile_in(self.file.parent().unwrap())?;
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        // This lock follows the inode through exchange, even if a recorder
        // opens it during the rollback window. Release explicitly even
        // when a first-run editor keeps the published descriptor pinned.
        let staged = temp.as_file().try_clone()?;
        let _publishing = crate::desktop_io::DirectoryLock::try_acquire(&staged)
            .context("Cannot lock the proposed camera profile.")?;
        temp.write_all(data.as_bytes())?;
        temp.as_file().sync_all()?;
        // A profile can remain open after an error or successful save.
        // Take the lock on a separate open file description so every return
        // releases it, even while the editor retains its original folder.
        let lock = File::open(self.file.parent().unwrap())?;
        let _guard = crate::desktop_io::DirectoryLock::try_acquire(&lock)
            .context("Someone else is saving. Try again.")?;
        verify()?;
        self.check(path, original)?;
        before_publish()?;
        let published = if original.is_none() {
            temp.persist_noclobber(&self.file)
                .map_err(|_| anyhow::anyhow!("Could not create a new camera file."))?
        } else {
            self.exchange(path, original, data, temp)?
        };
        Ok((
            self.confirm(path, &published, data, File::sync_all),
            published,
        ))
    }

    // An external restore may ignore the directory lock. Exchange both
    // names so we can inspect the exact file displaced by this publication.
    fn exchange(
        &self,
        path: &Path,
        original: &Option<Original>,
        data: &str,
        mut temp: tempfile::NamedTempFile,
    ) -> Result<File> {
        use nix::fcntl::{renameat2, RenameFlags, AT_FDCWD};
        let swap = |other: &Path| {
            renameat2(
                AT_FDCWD,
                other,
                AT_FDCWD,
                &self.file,
                RenameFlags::RENAME_EXCHANGE,
            )
        };
        let info = temp.as_file().metadata()?;
        let draft = Some(Original {
            data: data.into(),
            device: info.dev(),
            inode: info.ino(),
        });
        swap(temp.path()).context("Could not safely exchange camera files. Reopen setup.")?;
        // Drop must never remove another writer's version, even on I/O errors.
        temp.disable_cleanup(true);
        let disputed = "Camera file changed. Check the profile and .kestrel-profile-recovery- files in its folder before restarting.";
        if self.check(path, &draft).is_err() {
            let _ = self.dir.sync_all();
            bail!(disputed);
        }
        let displaced = Self::read_at(temp.path());
        if !matches!(&displaced, Ok(saved) if saved == original) {
            // Only restore while our own draft is still installed. If
            // another writer wins the rollback race, keep their file too.
            if self.check(path, &draft).is_err()
                || swap(temp.path()).is_err()
                || !matches!(Self::read_at(temp.path()), Ok(ref saved) if saved == &draft)
            {
                let _ = self.dir.sync_all();
                bail!(disputed);
            }
            std::fs::remove_file(temp.path()).context(disputed)?;
            self.dir.sync_all().context(disputed)?;
            displaced.context("Could not verify the previous profile. It was restored.")?;
            bail!("The camera file changed during save. The other version was restored. Reopen setup.");
        }
        std::fs::remove_file(temp.path()).context(disputed)?;
        Ok(temp.into_file())
    }

    fn confirm(
        &self,
        path: &Path,
        published: &File,
        data: &str,
        sync: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Saved {
        // Verify the configured name after flushing the pinned directory. A
        // successful sync can refer to a folder moved away during a restore.
        let confirmed = || -> Result<()> {
            sync(&self.dir)?;
            let info = published.metadata()?;
            self.check(
                path,
                &Some(Original {
                    data: data.into(),
                    device: info.dev(),
                    inode: info.ino(),
                }),
            )
        };
        if confirmed().is_ok() {
            Saved::Done
        } else {
            Saved::NotSynced
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Saved {
    Unchanged,
    Done,
    NotSynced,
}

pub(crate) struct Profile {
    path: PathBuf,
    // Pin an existing directory even on first launch with no file yet.
    folder: Option<Folder>,
    // The editor can retry a failed save. A created directory may still
    // need its parent's sync. Pin each child before that sync so a retry
    // cannot silently follow a restored or replaced directory.
    missing_dirs: Vec<(PathBuf, OnceLock<File>)>,
    ancestor: Option<File>,
    original: Option<Original>,
    config: Option<Config>,
    confirmed: OnceLock<(File, String)>,
}

const BAD_FORMAT: &str = "Use a separate [[camera]] table for each camera in the file.";

impl Profile {
    pub fn read(path: &Path) -> Result<Self> {
        let path = std::env::current_dir()?.join(path);
        let folder = Folder::open(&path)?;
        let mut missing_dirs = Vec::new();
        let mut ancestor = None;
        if folder.is_none() {
            for dir in path.ancestors().skip(1) {
                if dir.try_exists()? {
                    ancestor = Some(
                        File::options()
                            .read(true)
                            .custom_flags(nix::libc::O_DIRECTORY)
                            .open(dir)?,
                    );
                    break;
                }
                missing_dirs.push((dir.to_owned(), OnceLock::new()));
            }
        }
        let original = folder.as_ref().map(Folder::read).transpose()?.flatten();
        let config = original
            .as_ref()
            .map(|raw| Config::parse(&raw.data))
            .transpose()?;
        let profile = Self {
            path,
            folder,
            missing_dirs,
            ancestor,
            original,
            config,
            confirmed: OnceLock::new(),
        };
        profile.document()?;
        Ok(profile)
    }

    pub fn is_new(&self) -> bool {
        self.config.is_none()
    }

    pub fn uses_login(&self) -> bool {
        self.config.as_ref().is_some_and(|c| !c.username.is_empty())
    }

    pub fn matches(&self, running: &Config) -> bool {
        self.config.as_ref() == Some(running)
    }

    pub(super) fn rows(&self) -> Vec<Row> {
        match &self.config {
            None => vec![Row::default()],
            Some(c) => c
                .camera
                .iter()
                .map(|cam| Row {
                    name: cam.name.clone(),
                    h265: cam.codec == "h265",
                    square: cam.force_square_pixels,
                    url: None,
                })
                .collect(),
        }
    }

    fn document(&self) -> Result<Document> {
        if let Some(original) = &self.original {
            let document = original
                .data
                .parse::<Document>()
                .map_err(|_| anyhow::anyhow!(BAD_FORMAT))?;
            ensure!(
                document.get("camera").is_some_and(Item::is_array_of_tables),
                BAD_FORMAT
            );
            Ok(document)
        } else {
            let mut doc = Document::new();
            doc["camera"] = Item::ArrayOfTables(ArrayOfTables::new());
            Ok(doc)
        }
    }

    fn render(&self, rows: &[Row], login: &Login) -> Result<String> {
        ensure!((1..=36).contains(&rows.len()), "Choose 1 to 36 cameras.");
        let mut doc = self.document()?;
        if self.is_new() {
            ensure!(
                !login.user.contains(char::is_control)
                    && !login.password.contains(char::is_control),
                "Remove line breaks and control characters from the shared login."
            );
            ensure!(
                login.password.is_empty() || !login.user.trim().is_empty(),
                "Enter a username for the shared password."
            );
            ensure!(
                login.user.is_empty() || !login.user.trim().is_empty(),
                "Enter a username or leave the login blank."
            );
            if !login.user.is_empty() {
                doc["username"] = value(&login.user);
                doc["password"] = value(&login.password);
                if login.allow_plain
                    && rows.iter().any(|r| {
                        r.url
                            .as_deref()
                            .is_some_and(|s| s.trim().starts_with("rtsp://"))
                    })
                {
                    doc["allow_insecure_rtsp"] = value(true);
                }
            }
        }
        let tables = doc["camera"].as_array_of_tables_mut().context(BAD_FORMAT)?;
        let mut expected = self
            .config
            .as_ref()
            .map(|c| c.camera.clone())
            .unwrap_or_default();
        let existing = expected.len();
        ensure!(
            existing == tables.len() && rows.len() >= existing,
            "Reopen setup to check the camera list."
        );
        if rows.len() > existing && self.uses_login() {
            ensure!(
                login.share_existing,
                "Confirm the new cameras can receive the existing login."
            );
        }
        for (index, row) in rows.iter().enumerate() {
            let n = index + 1;
            let name = row.name.trim();
            let codec = if row.h265 { "h265" } else { "h264" };
            if index < existing {
                ensure!(
                    row.url.is_none(),
                    "The stream for camera {n} cannot be replaced here."
                );
                let camera = &mut expected[index];
                let table = tables.get_mut(index).context(BAD_FORMAT)?;
                if camera.name != row.name {
                    check_name(&row.name, n)?;
                    camera.name = name.into();
                    replace(table, "name", value(name));
                }
                if camera.codec != codec {
                    camera.codec = codec.into();
                    replace(table, "codec", value(codec));
                }
                if camera.force_square_pixels != row.square {
                    camera.force_square_pixels = row.square;
                    replace(table, "force_square_pixels", value(row.square));
                }
            } else {
                check_name(&row.name, n)?;
                let url = row.url.as_deref().unwrap_or_default().trim();
                check_url(url, n)?;
                ensure!(
                    !expected.iter().any(|c| c.url == url),
                    "Camera {n} repeats another stream address."
                );
                let id = unique_id(&expected, name);
                let mut table = Table::new();
                table.decor_mut().set_prefix("\n");
                table["id"] = value(&id);
                table["name"] = value(name);
                table["url"] = value(url);
                table["codec"] = value(codec);
                if row.square {
                    table["force_square_pixels"] = value(true);
                }
                tables.push(table);
                expected.push(Camera {
                    id,
                    name: name.into(),
                    url: url.into(),
                    codec: codec.into(),
                    force_square_pixels: row.square,
                });
            }
        }

        let data = doc.to_string();
        ensure!(
            data.len() as u64 <= MAX_BYTES,
            "Camera file is too large to save."
        );
        let parsed = Config::parse(&data)?;
        ensure!(
            parsed.camera == expected,
            "Could not verify the new camera list."
        );
        if let Some(cfg) = &self.config {
            let mut updated = cfg.clone();
            updated.camera = expected;
            ensure!(
                updated == parsed,
                "Other settings changed unexpectedly. No changes saved."
            );
        }
        if !parsed.username.is_empty()
            && !parsed.allow_insecure_rtsp
            && parsed.camera.iter().any(|c| c.url.starts_with("rtsp://"))
        {
            if self.is_new() {
                bail!(
                    "Use rtsps:// or explicitly allow an unencrypted login on a trusted network."
                );
            }
            bail!("This profile requires rtsps:// for cameras with a shared login.");
        }
        Ok(data)
    }

    pub(super) fn save(&self, rows: &[Row], login: &Login) -> Result<Saved> {
        self.save_with_sync(rows, login, |_, parent| parent.sync_all())
    }

    fn save_with_sync(
        &self,
        rows: &[Row],
        login: &Login,
        mut sync: impl FnMut(&Path, &File) -> std::io::Result<()>,
    ) -> Result<Saved> {
        let data = self.render(rows, login)?;
        let created;
        let folder = match &self.folder {
            Some(folder) => folder,
            None => {
                let mut pinned = self.ancestor.as_ref().context("Missing profile folder")?;
                for (dir, observed) in self.missing_dirs.iter().rev() {
                    let parent = dir.parent().context("Invalid profile folder")?;
                    check_ancestor(parent, pinned)?;
                    // Create only below the directory pinned at read time.
                    let child = PathBuf::from(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
                        .join(dir.file_name().context("Invalid folder name")?);
                    if observed.get().is_none() {
                        match DirBuilder::new().mode(0o700).create(&child) {
                            Ok(()) => (),
                            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                            Err(e) => return Err(e.into()),
                        }
                    }
                    let next = File::options()
                        .read(true)
                        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
                        .open(&child)?;
                    let next = observed.get_or_init(|| next);
                    check_ancestor(&child, next)?;
                    sync(parent, pinned).context("Cannot sync the camera folder")?;
                    check_ancestor(dir, next)?;
                    pinned = next;
                }
                created = Folder::open(&self.path)?.context("Camera folder disappeared.")?;
                check_ancestor(created.file.parent().unwrap(), pinned)?;
                &created
            }
        };
        folder.check(&self.path, &self.original)?;
        if self.config.as_ref() == Some(&Config::parse(&data)?) {
            return Ok(Saved::Unchanged);
        }
        let (saved, file) = folder.replace(&self.path, &self.original, &data, || Ok(()))?;
        if self.is_new() && saved == Saved::Done {
            let _ = self.confirmed.set((file, data));
        }
        Ok(saved)
    }

    pub fn confirmed_live(&self, path: &Path) -> Result<(PathBuf, Config)> {
        const CHANGED: &str = "Camera file changed after saving. Reopen the viewer.";
        let (file, source) = self.confirmed.get().context(CHANGED)?;
        let info = file.metadata()?;
        let resolved = Config::resolve(path)?;
        ensure!(resolved == Config::resolve(&self.path)?, CHANGED);
        let folder = Folder::open(&resolved)?.context(CHANGED)?;
        folder
            .check(
                &resolved,
                &Some(Original {
                    data: source.clone(),
                    device: info.dev(),
                    inode: info.ino(),
                }),
            )
            .context(CHANGED)?;
        let config = Config::parse(source)?;
        config.check_transport()?;
        Ok((resolved, config))
    }
}

fn check_ancestor(path: &Path, pinned: &File) -> Result<()> {
    let expected = pinned.metadata()?;
    let current = path.metadata()?;
    ensure!(
        (expected.dev(), expected.ino()) == (current.dev(), current.ino()),
        "The camera folder changed. Reopen setup."
    );
    Ok(())
}

fn check_name(name: &str, n: usize) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && name.chars().count() <= 80 && !name.contains(char::is_control),
        "Enter a name up to 80 characters for camera {n}."
    );
    Ok(())
}

fn check_url(url: &str, n: usize) -> Result<()> {
    let message =
        format!("Enter a valid rtsp:// or rtsps:// address for camera {n} without login details.");
    ensure!(
        (url.starts_with("rtsp://") || url.starts_with("rtsps://"))
            && url.len() <= 4096
            && !url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\'),
        message
    );
    let parsed = glib::Uri::parse(url, glib::UriFlags::ENCODED)
        .map_err(|_| anyhow::anyhow!(message.clone()))?;
    ensure!(
        parsed.host().is_some_and(|h| !h.is_empty())
            && parsed.port() != 0
            && parsed.userinfo().is_none()
            && parsed.fragment().is_none(),
        message
    );
    Ok(())
}

fn replace(table: &mut Table, key: &str, mut field: Item) {
    if let (Some(old), Some(new)) = (
        table.get(key).and_then(Item::as_value),
        field.as_value_mut(),
    ) {
        *new.decor_mut() = old.decor().clone();
    }
    table[key] = field;
}

fn unique_id(cameras: &[Camera], name: &str) -> String {
    let mut id = String::new();
    for ch in name.chars().take(48) {
        if ch.is_ascii_alphanumeric() {
            id.push(ch.to_ascii_lowercase());
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    let stem = id.trim_end_matches('-');
    let stem = if stem.is_empty() { "camera" } else { stem };
    let mut number = 1;
    let mut candidate = stem.to_string();
    while cameras.iter().any(|cam| cam.id == candidate) {
        number += 1;
        candidate = format!("{stem}-{number}");
    }
    candidate
}

#[cfg(test)]
mod tests;
