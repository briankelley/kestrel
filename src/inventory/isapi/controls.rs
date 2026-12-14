//! An editor for one known ISAPI document at a time. The raw XML, device
//! fingerprint and credentials stay in memory and out of diagnostics.
use super::{channel, child, number, portal, transport, xml, Camera, Result, INVALID, MISMATCH};
use crate::{accounts, model::Config};
use roxmltree::Node;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

mod fields;
mod grid;
#[cfg(test)]
mod tests;
pub use fields::{Field, Limits};
pub use grid::Grid;

const CHANGED: &str = "Camera or settings changed. Reload before editing again.";
const CONFIG: &str = "Camera setup changed or unavailable. Reopen Kestrel to use the latest setup.";
const UNCONFIRMED: &str =
    "Could not verify every change. Reload and check the camera before trying again.";
const UNSUPPORTED: &str = "This camera did not report editable controls for this page.";

#[derive(Clone, Copy, PartialEq, Eq)]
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

#[derive(Clone)]
pub struct Target {
    profile: PathBuf,
    camera: Camera,
    index: usize,
    user: String,
    password: String,
    origin: String,
    id: u16,
}

impl Target {
    pub fn new(path: &Path, config: &Config, index: usize) -> Result<Self> {
        let camera = config.camera.get(index).ok_or(CONFIG)?;
        let origin = portal(camera).ok_or(UNSUPPORTED)?;
        let id = channel(camera).ok_or(UNSUPPORTED)?;
        if config.username.is_empty() || config.password.is_empty() {
            return Err("Set a camera login in Camera setup before using camera controls.");
        }
        Ok(Self {
            profile: path.to_owned(),
            camera: camera.clone(),
            index,
            user: config.username.clone(),
            password: config.password.clone(),
            origin,
            id,
        })
    }

    fn check(&self) -> Result<()> {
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
        transport::get(
            &format!("{}ISAPI/{path}", self.origin),
            &self.user,
            &self.password,
        )?
        .ok_or(UNSUPPORTED)
    }

    pub fn read(&self, section: Section) -> Result<Page> {
        self.check()?;
        let info = self.get("System/deviceInfo")?;
        let doc = xml(&info, "DeviceInfo")?;
        let serial = scalar(doc.root_element(), "serialNumber")
            .filter(|s| !s.is_empty())
            .ok_or("Camera identity unavailable. Editing is disabled.")?;
        let fingerprint = Sha256::digest(serial.as_bytes()).into();
        let path = section.path(self.id);
        let source = self.get(&path)?;
        let capabilities = self.get(&format!("{path}/capabilities"))?;
        Page::parse(section, self.id, fingerprint, source, capabilities)
    }

    /// Call only after explicit confirmation. Re-read just before writing
    /// so a device swap or concurrent edit does not get silently overwritten.
    pub fn apply(&self, page: &Page, draft: &Draft) -> Result<(Page, Readback)> {
        let body = page.edit(draft)?;
        let latest = self.read(page.section)?;
        if page.fingerprint != latest.fingerprint
            || page.id != latest.id
            || page.source != latest.source
            || page.capabilities != latest.capabilities
        {
            return Err(CHANGED);
        }
        self.check()?;
        let url = format!("{}ISAPI/{}", self.origin, page.section.path(self.id));
        transport::put(&url, &self.user, &self.password, &body).map_err(|_| UNCONFIRMED)?;
        let after = self.read(page.section).map_err(|_| UNCONFIRMED)?;
        if page.fingerprint != after.fingerprint {
            return Err(UNCONFIRMED);
        }
        let readback = page.readback(draft, &after)?;
        Ok((after, readback))
    }
}

/// The requested edits matched. Firmware may also update other controls,
/// for example the gain in automatic exposure mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readback {
    Verified,
    Adjusted,
    GridChanged,
}

#[derive(Clone)]
pub struct Page {
    section: Section,
    id: u16,
    fingerprint: [u8; 32],
    source: String,
    capabilities: String,
    fields: Vec<Field>,
    grid: Option<Grid>,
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
        capabilities: String,
    ) -> Result<Self> {
        let doc = xml(&source, section.root())?;
        let caps = xml(&capabilities, section.root())?;
        let root = doc.root_element();
        let support = caps.root_element();
        section.verify(root, id, false)?;
        section.verify(support, id, true)?;
        let fields = fields::discover(section, root, support);
        let grid = (section == Section::Motion && at(support, grid::MASK).is_some())
            .then(|| Grid::parse(root))
            .flatten();
        if fields.is_empty() && grid.is_none() {
            return Err(UNSUPPORTED);
        }
        Ok(Self {
            section,
            id,
            fingerprint,
            source,
            capabilities,
            fields,
            grid,
        })
    }

    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    pub fn draft(&self) -> Draft {
        Draft {
            values: self.fields.iter().map(|f| f.current().to_owned()).collect(),
            grid: self.grid.clone(),
        }
    }

    fn edit(&self, draft: &Draft) -> Result<String> {
        if draft.values.len() != self.fields.len() || draft.grid.is_some() != self.grid.is_some() {
            return Err(INVALID);
        }
        let doc = xml(&self.source, self.section.root())?;
        let mut patches = Vec::new();
        let mut patch = |path: &str, new: &str| -> Result<()> {
            let root = doc.root_element();
            let old = scalar(root, path).ok_or(INVALID)?;
            let range = at(root, path)
                .and_then(|n| n.first_child())
                .ok_or(INVALID)?
                .range();
            // Restrict replacement to plain scalar text. Don't rewrite a
            // comment, entity, CDATA section, or any unrecognized XML.
            let raw = &self.source[range.clone()];
            if raw.trim() != old {
                return Err(INVALID);
            }
            let start = range.start + raw.len() - raw.trim_start().len();
            patches.push((start..start + old.len(), new.to_owned()));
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
        xml(&body, self.section.root())?;
        Ok(body)
    }

    fn readback(&self, draft: &Draft, after: &Self) -> Result<Readback> {
        let mut feedback = Readback::Verified;
        for (old, new) in self.fields.iter().zip(&draft.values) {
            let current = after.fields.iter().find(|field| field.key() == old.key());
            if current.is_none_or(|field| field.current() != new) {
                if old.current() != new {
                    return Err(UNCONFIRMED);
                }
                feedback = Readback::Adjusted;
            }
        }
        if draft.grid != after.grid {
            if self.grid != draft.grid {
                return Err(UNCONFIRMED);
            }
            if self.grid.is_some() {
                feedback = Readback::GridChanged;
            }
        }
        Ok(feedback)
    }
}
