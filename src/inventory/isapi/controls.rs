//! An editor for one known ISAPI document at a time. The raw XML, device
//! fingerprint and credentials stay in memory and out of diagnostics.
use super::{
    channel, child, number, survey_origin, transport, xml, Camera, Result, INVALID, MISMATCH,
};
use crate::{accounts, model::Config};
use roxmltree::Node;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    os::{
        linux::net::SocketAddrExt,
        unix::fs::{MetadataExt, OpenOptionsExt},
        unix::net::{SocketAddr, UnixDatagram},
    },
    path::{Path, PathBuf},
};

mod fields;
mod grid;
#[cfg(test)]
mod tests;
pub use fields::{Field, Limits};
pub use grid::Grid;

pub const MISSING_LOGIN: &str = "Add the top-level username and password fields to your private camera profile, then restart Kestrel.";

/// The reservation failed before any settings write. The draft is safe to retry.
pub const BUSY: &str =
    "Camera controls are busy. Your edits are still here. Try Apply again shortly.";
const CHANGED: &str = "Camera or settings changed. Reload before editing again.";
const CONFIG: &str = "Camera setup changed or unavailable. Reopen Kestrel to use the latest setup.";
/// The write may have reached the camera, with no trustworthy readback.
pub const UNCONFIRMED: &str =
    "The camera may have changed. Reload and check its settings before trying again.";
pub(super) const UNSUPPORTED: &str = "This camera did not report editable controls for this page.";

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Section {
    Image,
    Video,
    Motion,
}

impl Section {
    fn path(self, id: u16) -> String {
        let input = id / 100;
        match self {
            Self::Image => format!("Image/channels/{input}"),
            Self::Video => format!("Streaming/channels/{id}"),
            Self::Motion => format!("System/Video/inputs/channels/{input}/motionDetection"),
        }
    }

    fn root(self) -> &'static str {
        match self {
            Self::Image => "ImageChannel",
            Self::Video => "StreamingChannel",
            Self::Motion => "MotionDetection",
        }
    }

    fn verify(self, root: Node<'_, '_>, id: u16, capabilities: bool) -> Result<()> {
        let input = id / 100;
        let check =
            |parent: Node<'_, '_>, key: &str, expected: u16, required: bool| -> Result<()> {
                // A capability can omit an ID or carry just an opt attribute.
                // Reject duplicate, foreign or structured IDs.
                if !parent.children().any(|n| n.tag_name().name() == key) {
                    return if !required || capabilities {
                        Ok(())
                    } else {
                        Err(MISMATCH)
                    };
                }
                let node = at(parent, key).ok_or(MISMATCH)?;
                if capabilities && (!node.has_children() || scalar(parent, key) == Some("")) {
                    return Ok(());
                }
                (scalar(parent, key).and_then(|s| s.parse().ok()) == Some(expected))
                    .then_some(())
                    .ok_or(MISMATCH)
            };
        check(
            root,
            "id",
            if self == Self::Video { id } else { input },
            self != Self::Motion,
        )?;
        check(root, "videoInputID", input, false)?;
        if self == Self::Video {
            check(
                at(root, "Video").ok_or(MISMATCH)?,
                "videoInputChannelID",
                input,
                true,
            )?;
        }
        Ok(())
    }
}

fn at<'a, 'i>(root: Node<'a, 'i>, path: &str) -> Option<Node<'a, 'i>> {
    path.split('/').try_fold(root, |n, key| {
        child(n, key).filter(|c| c.tag_name().namespace() == n.tag_name().namespace())
    })
}

fn scalar<'a>(root: Node<'a, '_>, path: &str) -> Option<&'a str> {
    let node = at(root, path)?;
    let text = node.first_child()?;
    if !text.is_text() || text.next_sibling().is_some() {
        return None;
    }
    text.text().map(str::trim)
}

// Both discovery and submission require a literal scalar. XML decoding
// may turn a character reference or CDATA into an otherwise valid value.
fn patch_range(root: Node<'_, '_>, path: &str) -> Option<std::ops::Range<usize>> {
    let old = scalar(root, path)?;
    let range = at(root, path)?.first_child()?.range();
    let raw = root.document().input_text().get(range.clone())?;
    if raw.trim() != old {
        return None;
    }
    let start = range.start + raw.len() - raw.trim_start().len();
    Some(start..start + old.len())
}

// Camera setup replaces the profile under an exclusive lock on its parent.
// Share that lock across independent cameras, including the final identity
// request and PUT. Explicit unlock also releases any pre-exec duplicates.
struct ProfileLock(File);

impl ProfileLock {
    fn acquire(path: &Path) -> Result<Self> {
        let folder = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(path.parent().ok_or(CONFIG)?)
            .map_err(|_| CONFIG)?;
        folder.try_lock_shared().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => BUSY,
            _ => CONFIG,
        })?;
        Ok(Self(folder))
    }

    fn current(&self, path: &Path) -> Result<()> {
        let pinned = self.0.metadata().map_err(|_| CONFIG)?;
        let current = path
            .parent()
            .ok_or(CONFIG)?
            .symlink_metadata()
            .map_err(|_| CONFIG)?;
        (current.is_dir() && (pinned.dev(), pinned.ino()) == (current.dev(), current.ino()))
            .then_some(())
            .ok_or(CONFIG)
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Clone)]
pub struct Target {
    profile: PathBuf,
    camera: Camera,
    index: usize,
    user: String,
    password: String,
    origin: String,
    mode: transport::WriteMode,
    allow_legacy: bool,
    id: u16,
}

impl Target {
    pub fn new(path: &Path, config: &Config, index: usize) -> Result<Self> {
        let camera = config.camera.get(index).ok_or(CONFIG)?;
        // Camera controls always start on verified HTTPS, independent of the
        // protocol used for read-only surveys and previews.
        let origin = survey_origin(camera).ok_or(UNSUPPORTED)?;
        let id = channel(camera).ok_or(UNSUPPORTED)?;
        if config.username.is_empty() || config.password.is_empty() {
            return Err(MISSING_LOGIN);
        }
        Ok(Self {
            profile: path.to_owned(),
            camera: camera.clone(),
            index,
            user: config.username.clone(),
            password: config.password.clone(),
            origin,
            mode: transport::WriteMode::VerifiedHttps,
            allow_legacy: true,
            id,
        })
    }

    /// The Settings permission covers only the displayed HTTPS origin.
    pub fn for_settings(path: &Path, config: &Config, index: usize) -> Result<Self> {
        let mut target = Self::new(path, config, index)?;
        target.allow_legacy = false;
        Ok(target)
    }

    pub fn legacy_http(&self) -> bool {
        self.mode == transport::WriteMode::LegacyHttp
    }

    pub fn https_failed(&self, error: &str) -> bool {
        !self.legacy_http() && error == transport::FAILED
    }

    pub fn offer_legacy_http(&self, error: &str) -> bool {
        self.allow_legacy && self.https_failed(error) && self.camera.url.starts_with("rtsp://")
    }

    /// Only after a separate operator confirmation for this editor. HTTP
    /// provides neither camera authentication nor message integrity.
    pub fn enable_legacy_http(&mut self) -> Result<()> {
        if !self.allow_legacy || !self.camera.url.starts_with("rtsp://") || self.legacy_http() {
            return Err(INVALID);
        }
        self.origin = self.origin.replacen("https://", "http://", 1);
        self.mode = transport::WriteMode::LegacyHttp;
        Ok(())
    }

    fn check(&self) -> Result<()> {
        self.mode.validate(&self.origin)?;
        let cfg = accounts::load_resolved(&self.profile).map_err(|_| CONFIG)?;
        if cfg.camera.get(self.index) != Some(&self.camera)
            || cfg.username != self.user
            || cfg.password != self.password
        {
            return Err(CONFIG);
        }
        cfg.check_transport().map_err(|_| CONFIG)
    }

    fn get(&self, path: &str) -> Result<String> {
        transport::page(
            &format!("{}ISAPI/{path}", self.origin),
            &self.user,
            &self.password,
            self.mode,
        )
        .map(|page| page.text)
    }

    // An abstract bind coordinates local editors across processes without a
    // lock file. One device can expose multiple channels via HTTP and HTTPS.
    fn reserve(&self) -> Result<UnixDatagram> {
        let address = self.origin.split_once("://").ok_or(INVALID)?.1;
        let name = format!(
            "kestrel-camera-write-{:x}",
            Sha256::digest(address.as_bytes())
        );
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).map_err(|_| BUSY)?;
        UnixDatagram::bind_addr(&addr).map_err(|_| BUSY)
    }

    fn fingerprint(&self) -> Result<[u8; 32]> {
        let info = self.get("System/deviceInfo")?;
        let doc = xml(&info, "DeviceInfo")?;
        let serial = scalar(doc.root_element(), "serialNumber")
            .filter(|s| !s.is_empty())
            .ok_or("Camera identity unavailable. Editing is disabled.")?;
        Ok(Sha256::digest(serial.as_bytes()).into())
    }

    pub fn read(&self, section: Section) -> Result<Page> {
        // Reload must show the effective settings even when the camera
        // no longer offers edits. Apply separately rechecks permissions.
        self.reported(section)
    }

    // After a write the device may no longer offer that setting. Its
    // current values still matter for verification and recorder timing.
    fn reported(&self, section: Section) -> Result<Page> {
        self.check()?;
        let fingerprint = self.fingerprint()?;
        let path = section.path(self.id);
        let source = transport::page(
            &format!("{}ISAPI/{path}", self.origin),
            &self.user,
            &self.password,
            self.mode,
        )?;
        let capabilities = self.get(&format!("{path}/capabilities")).ok();
        // Each fetch uses a separate connection. Never attach a previous
        // device's serial to a page from its replacement.
        if self.fingerprint()? != fingerprint {
            return Err(CHANGED);
        }
        let mut page = Page::parse(section, self.id, fingerprint, source.text, capabilities)?;
        page.revision = source.revision;
        Ok(page)
    }

    #[cfg(test)]
    fn apply(&self, page: &Page, draft: &Draft) -> Result<(Page, Confirmation)> {
        self.apply_if(page, draft, || true)
    }

    /// Call only after explicit confirmation. Require a stable device and
    /// a single administrator. No ISAPI serial precondition is available
    /// and firmware can ignore HTTP revision checks.
    ///
    /// Check that the operator still permits the write after the potentially
    /// slow device checks. Once authorized, finish readback even on shutdown.
    pub fn apply_if(
        &self,
        page: &Page,
        draft: &Draft,
        allowed: impl FnOnce() -> bool,
    ) -> Result<(Page, Confirmation)> {
        let body = page.edit(draft)?;
        let _reservation = self.reserve()?;
        let latest = self.reported(page.section)?.editable()?;
        if page.fingerprint != latest.fingerprint
            || page.id != latest.id
            || page.source != latest.source
            || page.revision != latest.revision
            || page.capabilities != latest.capabilities
        {
            return Err(CHANGED);
        }
        let profile = ProfileLock::acquire(&self.profile)?;
        self.check()?;
        let url = format!("{}ISAPI/{}", self.origin, page.section.path(self.id));
        if self.fingerprint()? != page.fingerprint {
            return Err(CHANGED);
        }
        // A restore or an external editor may ignore the advisory lock.
        self.check()?;
        profile.current(&self.profile)?;
        if !allowed() {
            return Err("Save canceled before sending changes.");
        }
        let uncertain = match transport::put(
            &url,
            &self.user,
            &self.password,
            &body,
            page.revision.as_deref(),
            self.mode,
        ) {
            Ok(()) => false,
            // Even a valid rejection may be for curl's replay following
            // a committed first write. Read back without issuing another PUT.
            Err(transport::Failure::Ambiguous(_) | transport::Failure::Rejected(_)) => true,
            Err(transport::Failure::NotSent(message)) => return Err(message),
        };
        drop(profile);
        let after = self.reported(page.section).map_err(|_| UNCONFIRMED)?;
        if page.fingerprint != after.fingerprint {
            return Err(UNCONFIRMED);
        }
        let readback = if uncertain {
            Confirmation {
                status: Readback::Unconfirmed,
                timing_warning: after.timing_warning(),
            }
        } else {
            page.readback(draft, &after).map_err(|_| UNCONFIRMED)?
        };
        Ok((after, readback))
    }
}

/// Compare the values requested with the same camera's effective settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readback {
    Verified,
    Adjusted,
    GridChanged,
    /// Current settings were read back but the write was not acknowledged.
    Unconfirmed,
    /// The camera acknowledged the write but reported different settings.
    Mismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confirmation {
    pub status: Readback,
    pub timing_warning: Option<&'static str>,
}

impl Confirmation {
    pub fn verified(self) -> bool {
        self.status == Readback::Verified && self.timing_warning.is_none()
    }
}

#[derive(Clone)]
pub struct Page {
    section: Section,
    id: u16,
    fingerprint: [u8; 32],
    source: String,
    revision: Option<String>,
    capabilities: Option<String>,
    codec: Option<&'static str>,
    fields: Vec<Field>,
    readings: Vec<(&'static str, String)>,
    timing: Result<Option<&'static str>>,
    grid: Option<Grid>,
    editable_grid: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Draft {
    pub values: Vec<String>,
    pub grid: Option<Grid>,
}

impl Page {
    fn parse(
        section: Section,
        id: u16,
        fingerprint: [u8; 32],
        source: String,
        capabilities: Option<String>,
    ) -> Result<Self> {
        let doc = xml(&source, section.root())?;
        let root = doc.root_element();
        section.verify(root, id, false)?;
        // A camera can report the current encoding without making it editable.
        let codec = if section == Section::Video {
            scalar(root, fields::CODEC).map(|name| super::codec_name(name).unwrap_or("unsupported"))
        } else {
            None
        };
        // Track the original cells even if this mask cannot be edited.
        // Updating sensitivity must still report a firmware reset.
        let grid = (section == Section::Motion)
            .then(|| Grid::parse(root))
            .flatten();
        // Only a valid capability document for this channel grants edits.
        // An outage or invalid document never invalidates the settings we
        // already verified, including the effective codec and timing pair.
        let controls = capabilities.as_deref().and_then(|text| {
            let caps = xml(text, section.root()).ok()?;
            let support = caps.root_element();
            section.verify(support, id, true).ok()?;
            let fields = fields::discover(section, root, support);
            let editable_grid = grid.is_some()
                && at(support, grid::MASK).is_some()
                && patch_range(root, grid::MASK).is_some();
            Some((fields, editable_grid))
        });
        let (fields, editable_grid) = controls.unwrap_or_default();
        let mut readings = fields::readings(section, root, &fields);
        if let Some(grid) = grid.as_ref().filter(|_| !editable_grid) {
            let (cols, rows) = grid.size();
            readings.push((
                "Motion grid",
                format!("{cols} × {rows}   ·   {} cells watched", grid.count()),
            ));
        }
        // Assess the reported pair even after a lost PUT response or a
        // capabilities failure. Keep unsafe values visible for recovery.
        let timing = if section == Section::Video {
            fields::timing(root).map_err(|_| {
                "Camera reports unsafe timing. Restore a shorter keyframe interval and verify a new recording."
            })
        } else {
            Ok(None)
        };
        Ok(Self {
            section,
            id,
            fingerprint,
            source,
            revision: None,
            capabilities,
            codec,
            fields,
            readings,
            timing,
            grid,
            editable_grid,
        })
    }

    fn editable(self) -> Result<Self> {
        if self.fields.is_empty() && !self.editable_grid {
            return Err(UNSUPPORTED);
        }
        Ok(self)
    }

    /// None means this page makes no claim about the stream encoding.
    pub fn codec(&self) -> Option<&'static str> {
        self.codec
    }

    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    pub fn readings(&self) -> &[(&'static str, String)] {
        &self.readings
    }

    /// Only draft().grid authorizes edits. A reported layout may still
    /// be needed to check a previous write after a capability outage.
    pub fn reported_grid(&self) -> Option<&Grid> {
        self.grid.as_ref()
    }

    pub fn timing_warning(&self) -> Option<&'static str> {
        self.timing.unwrap_or_else(Some)
    }

    pub fn draft(&self) -> Draft {
        Draft {
            values: self.fields.iter().map(|f| f.current().to_owned()).collect(),
            grid: self.grid.as_ref().filter(|_| self.editable_grid).cloned(),
        }
    }

    /// Validate before the user confirms so an invalid combination leaves
    /// the draft editable. Recheck on the worker regardless of UI state.
    pub fn review(&self, draft: &Draft) -> Result<Option<&'static str>> {
        self.prepare(draft).map(|(_, warning)| warning)
    }

    fn edit(&self, draft: &Draft) -> Result<String> {
        self.prepare(draft).map(|(body, _)| body)
    }

    fn prepare(&self, draft: &Draft) -> Result<(String, Option<&'static str>)> {
        if draft.values.len() != self.fields.len() || draft.grid.is_some() != self.editable_grid {
            return Err(INVALID);
        }
        let doc = xml(&self.source, self.section.root())?;
        let mut patches = Vec::new();
        let mut patch = |path: &str, new: &str| -> Result<()> {
            let range = patch_range(doc.root_element(), path).ok_or(INVALID)?;
            patches.push((range, new.to_owned()));
            Ok(())
        };
        for (field, new) in self.fields.iter().zip(&draft.values) {
            if field.current() != new {
                field.patch(new, &mut patch)?;
            }
        }
        if let (Some(old), Some(new)) = (&self.grid, &draft.grid) {
            if old != new {
                patch(grid::MASK, &old.encode(new).ok_or(INVALID)?)?;
            }
        }
        if patches.is_empty() {
            return Err("There are no changes to apply.");
        }
        patches.sort_unstable_by_key(|(range, _)| range.start);
        let mut body = self.source.clone();
        for (range, new) in patches.into_iter().rev() {
            body.replace_range(range, &new)
        }
        if body.len() > transport::MAX_XML {
            return Err("These changes make the settings page too large to send. Adjust the draft and try again.");
        }
        let result = xml(&body, self.section.root())?;
        let warning = if fields::changes_timing(&self.fields, &draft.values) {
            fields::timing(result.root_element())?
        } else {
            None
        };
        Ok((body, warning))
    }

    fn readback(&self, draft: &Draft, after: &Self) -> Result<Confirmation> {
        let read = xml(&after.source, self.section.root())?;
        let root = read.root_element();
        // Even a codec-only edit can reset timing values in firmware.
        let timing_warning = after.timing_warning();
        // Firmware can also switch a read-only encoding during a frame-rate
        // edit. Editable codecs are compared against the draft below.
        let mut feedback = if self.codec != after.codec && !self.fields.iter().any(Field::codec) {
            Readback::Adjusted
        } else {
            Readback::Verified
        };
        for (old, new) in self.fields.iter().zip(&draft.values) {
            if !old.reported(root, new) {
                if old.current() != new {
                    return Ok(Confirmation {
                        status: Readback::Mismatch,
                        timing_warning,
                    });
                }
                feedback = Readback::Adjusted;
            }
        }
        if self.editable_grid && self.grid != draft.grid {
            if draft.grid != after.grid {
                feedback = Readback::Mismatch;
            }
        } else if self.grid.is_some() && self.grid != after.grid {
            feedback = Readback::GridChanged;
        }
        Ok(Confirmation {
            status: feedback,
            timing_warning,
        })
    }
}
