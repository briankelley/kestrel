//! Read only the visible page of imported event pictures. Keep filesystem
//! work and decoding off the GTK thread, including on an offline archive.
use gtk::{gdk_pixbuf::Pixbuf, prelude::*};
use nix::{
    fcntl::{openat, OFlag},
    sys::stat::Mode,
};
use std::{
    cell::RefCell,
    fs::File,
    io::Read,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Semaphore;

pub(crate) struct Thumbnails {
    source: Arc<ImportedThumbnails>,
    slots: Arc<Semaphore>,
    task: RefCell<Option<glib::JoinHandle<()>>>,
}

impl Thumbnails {
    pub(crate) fn open(root: &Path) -> Option<Self> {
        Some(Self {
            source: Arc::new(ImportedThumbnails::open(root)?),
            slots: Arc::new(Semaphore::new(2)),
            task: RefCell::new(None),
        })
    }

    pub(super) fn show(&self, rows: Vec<(PathBuf, gtk::Image)>) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let source = self.source.clone();
        let slots = self.slots.clone();
        let task = glib::MainContext::ref_thread_default().spawn_local(async move {
            for (path, image) in rows {
                // A canceled page may still have an outstanding read. Hold
                // the permit until the actual worker finishes.
                let Ok(slot) = slots.clone().acquire_owned().await else {
                    return;
                };
                let reader = source.clone();
                let loaded = gtk::gio::spawn_blocking(move || {
                    let _slot = slot;
                    reader.load(&path)
                })
                .await;
                if let Ok(Some(thumbnail)) = loaded {
                    image.set_from_pixbuf(Some(&thumbnail.pixbuf()));
                    image.show();
                }
            }
        });
        self.task.replace(Some(task));
    }
}

impl Drop for Thumbnails {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

const IMPORT_SIZE: i32 = 56;
const MAX_ENCODED: u64 = 4 << 20;
const MAX_PIXELS: u64 = 4 << 20;

// Sniff only static formats with known header dimensions. Asking a loader
// to scale down does not bound the source raster it may allocate first.
fn image_header(data: &[u8]) -> Option<(&'static str, u32, u32)> {
    let (kind, w, h) = if data.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        (
            "png",
            u32::from_be_bytes(data.get(16..20)?.try_into().ok()?),
            u32::from_be_bytes(data.get(20..24)?.try_into().ok()?),
        )
    } else if data.starts_with(b"RIFF") && data.get(8..12)? == b"WEBP" {
        let (w, h) = webp_size(data)?;
        ("webp", w, h)
    } else {
        let mut cursor = data.strip_prefix(&[0xff, 0xd8])?;
        loop {
            cursor = cursor.strip_prefix(&[0xff])?;
            while cursor.first() == Some(&0xff) {
                cursor = &cursor[1..];
            }
            let marker = *cursor.first()?;
            let len = usize::from(u16::from_be_bytes([*cursor.get(1)?, *cursor.get(2)?]));
            if len < 2 {
                return None;
            }
            let segment = cursor.get(1..=len)?;
            match marker {
                0xc0..=0xc2 if len >= 8 => {
                    break (
                        "jpeg",
                        u32::from(u16::from_be_bytes([segment[5], segment[6]])),
                        u32::from(u16::from_be_bytes([segment[3], segment[4]])),
                    )
                }
                0xe0..=0xef | 0xfe | 0xdb | 0xc4 | 0xdd => cursor = &cursor[1 + len..],
                _ => return None,
            }
        }
    };
    ((1..=8192).contains(&w)
        && (1..=8192).contains(&h)
        && u64::from(w) * u64::from(h) <= MAX_PIXELS)
        .then_some((kind, w, h))
}

// An extended WebP declares a canvas separate from the compressed
// picture. Validate both, and reject animations and additional frames.
fn webp_size(data: &[u8]) -> Option<(u32, u32)> {
    let mut chunks = data.get(12..)?;
    let mut canvas = None;
    let mut picture = None;
    while !chunks.is_empty() {
        let tag = chunks.get(..4)?;
        let size = u32::from_le_bytes(chunks.get(4..8)?.try_into().ok()?) as usize;
        let bytes = chunks.get(8..)?.get(..size)?;
        chunks = chunks.get(8 + size + (size & 1)..)?;
        let dims = match tag {
            b"VP8X" if canvas.is_none() && picture.is_none() && size == 10 && bytes[0] & 2 == 0 => {
                let dim =
                    |i: usize| 1 + u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], 0]);
                canvas = Some((dim(4), dim(7)));
                continue;
            }
            b"VP8 " if bytes.get(3..6)? == [0x9d, 0x01, 0x2a] && size >= 10 => {
                let dim =
                    |i: usize| u32::from(u16::from_le_bytes([bytes[i], bytes[i + 1]]) & 0x3fff);
                (dim(6), dim(8))
            }
            b"VP8L" if bytes.first() == Some(&0x2f) => {
                let packed = u32::from_le_bytes(bytes.get(1..5)?.try_into().ok()?);
                (1 + (packed & 0x3fff), 1 + ((packed >> 14) & 0x3fff))
            }
            b"ALPH" | b"ICCP" | b"EXIF" | b"XMP " => continue,
            _ => return None,
        };
        if picture.replace(dims).is_some() || canvas.is_some_and(|c| c != dims) {
            return None;
        }
    }
    picture
}

// Only immutable pixel storage crosses threads. Imported images can have
// transparency, arbitrary aspect ratios and padding at the end of each row.
struct Thumbnail {
    pixels: glib::Bytes,
    alpha: bool,
    width: i32,
    height: i32,
    stride: i32,
}

struct ImportedThumbnails {
    root: PathBuf,
    directory: File,
}

impl ImportedThumbnails {
    fn open(path: &Path) -> Option<Self> {
        let root = path.canonicalize().ok()?;
        let directory = File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_PATH).bits())
            .open(&root)
            .ok()?;
        Some(Self {
            root: path.to_owned(),
            directory,
        })
    }

    fn load(&self, path: &Path) -> Option<Thumbnail> {
        // Neither a replacement root nor a symlink can supply an image
        // for a row from the previous archive.
        let pinned = self.directory.metadata().ok()?;
        let current = || {
            self.root
                .metadata()
                .is_ok_and(|m| (m.dev(), m.ino()) == (pinned.dev(), pinned.ino()))
        };
        if !current() {
            return None;
        }
        let relative = path.strip_prefix(&self.root).ok()?;
        // An event has exactly two normal components. Resolve each
        // against its pinned parent, without following links or opening
        // devices and pipes for reading.
        use std::path::Component::Normal;
        let mut parts = relative.components();
        let (Some(Normal(camera)), Some(Normal(name)), None) =
            (parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let dir = openat(
            &self.directory,
            camera,
            flags | OFlag::O_DIRECTORY,
            Mode::empty(),
        )
        .ok()?;
        let file = File::from(openat(&dir, name, flags, Mode::empty()).ok()?);
        let info = file.metadata().ok()?;
        if !info.is_file() || !(1..=MAX_ENCODED).contains(&info.len()) {
            return None;
        }
        let name = format!("/proc/self/fd/{}", file.as_raw_fd());
        let mut data = Vec::with_capacity(info.len() as usize);
        File::open(name)
            .ok()?
            .take(MAX_ENCODED + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() as u64 != info.len()
            || !kestrel_wall::seal::unchanged(&info, &file.metadata().ok()?)
        {
            return None;
        }
        let (kind, w, h) = image_header(&data)?;
        let loader = gtk::gdk_pixbuf::PixbufLoader::with_type(kind).ok()?;
        let result = loader.write(&data);
        loader.close().ok()?;
        result.ok()?;
        let source = loader.pixbuf()?;
        if (source.width(), source.height()) != (w as i32, h as i32) || !current() {
            return None;
        }
        let large = w.max(h) as i32;
        let fit = |n: i32| ((n * IMPORT_SIZE + large / 2) / large).max(1);
        let buf = source.scale_simple(
            fit(source.width()),
            fit(source.height()),
            gtk::gdk_pixbuf::InterpType::Bilinear,
        )?;
        Some(Thumbnail {
            pixels: buf.read_pixel_bytes(),
            alpha: buf.has_alpha(),
            width: buf.width(),
            height: buf.height(),
            stride: buf.rowstride(),
        })
    }
}

impl Thumbnail {
    fn pixbuf(&self) -> Pixbuf {
        Pixbuf::from_bytes(
            &self.pixels,
            gtk::gdk_pixbuf::Colorspace::Rgb,
            self.alpha,
            8,
            self.width,
            self.height,
            self.stride,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{ensure, Result};
    use std::{fs, os::unix::fs::symlink, time::Duration};

    #[test]
    fn event_images_require_a_real_camera_directory_and_regular_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("thumbs");
        let camera = root.join("gate");
        fs::create_dir_all(&camera)?;
        let outside = temp.path().join("image.webp");
        let source = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 112, 56).unwrap();
        source.fill(0x112233aa);
        source.savev(&outside, "png", &[])?;
        let reader = ImportedThumbnails::open(&root).unwrap();
        let path = camera.join("image.webp");
        symlink(&outside, &path)?;
        assert!(reader.load(&path).is_none());
        assert!(reader.load(&root.join("../image.webp")).is_none());
        symlink(temp.path(), root.join("other"))?;
        assert!(reader.load(&root.join("other/image.webp")).is_none());
        fs::remove_file(&path)?;
        nix::unistd::mkfifo(&path, Mode::S_IRWXU)?;
        assert!(reader.load(&path).is_none());
        fs::remove_file(&path)?;
        fs::copy(&outside, &path)?;
        let picture = reader.load(&path).unwrap().pixbuf();
        assert_eq!(
            (picture.width(), picture.height(), picture.has_alpha()),
            (56, 28, true)
        );
        Ok(())
    }

    #[test]
    fn thumbnail_roots_cannot_block_a_scan_on_a_pipe() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("previews");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU)?;
        let (finished, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = finished.send(ImportedThumbnails::open(&path).is_none());
        });
        ensure!(result.recv_timeout(Duration::from_secs(2))?);
        Ok(())
    }

    #[test]
    fn oversized_rasters_and_disagreeing_webp_headers_are_rejected_before_decode() -> Result<()> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(4096u32.to_be_bytes());
        png.extend(4096u32.to_be_bytes());
        assert_eq!(image_header(&png), None);
        let source = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 112, 56).unwrap();
        source.fill(0x405060ff);
        assert_eq!(
            image_header(&source.save_to_bufferv("jpeg", &[])?),
            Some(("jpeg", 112, 56))
        );
        let mut webp=b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x0f\0\0\x0f\0\0VP8 \x0a\0\0\0\0\0\0\x9d\x01\x2a\x10\0\x10\0".to_vec();
        assert_eq!(image_header(&webp), Some(("webp", 16, 16)));
        webp[44] = 17;
        assert_eq!(image_header(&webp), None);
        Ok(())
    }

    #[test]
    fn imported_thumbnail_checks_encoded_length_and_scan_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("thumbs");
        fs::create_dir(&root)?;
        let file = root.join("gate/thumb.webp");
        fs::create_dir(root.join("gate"))?;
        let pinned = ImportedThumbnails::open(&root).unwrap();
        let source = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 16, 16).unwrap();
        source.fill(0xff0000ff);
        source.savev(&file, "png", &[])?;
        assert!(pinned.load(&file).is_some());
        let normal = fs::metadata(&file)?.len();
        let descriptor = File::options().write(true).open(&file)?;
        descriptor.set_len((4 << 20) + 1)?;
        assert!(pinned.load(&file).is_none());
        descriptor.set_len(normal)?;
        fs::rename(&root, temp.path().join("old"))?;
        fs::create_dir(&root)?;
        fs::create_dir(root.join("gate"))?;
        source.fill(0xffff00ff);
        source.savev(&file, "png", &[])?;
        assert!(pinned.load(&file).is_none());
        let fresh = ImportedThumbnails::open(&root)
            .unwrap()
            .load(&file)
            .unwrap();
        assert_eq!(&fresh.pixels[..3], &[255, 255, 0]);
        Ok(())
    }
}
