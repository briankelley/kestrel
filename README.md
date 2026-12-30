# Kestrel

<p align="center">
  <a href="https://github.com/user-attachments/assets/20165a08-0579-4360-a79b-05711bb7b601" title="Live"><img src="https://github.com/user-attachments/assets/20165a08-0579-4360-a79b-05711bb7b601" width="100%" alt="Kestrel Live with four outdoor feeds at sunrise and a zoom level on each tile"></a>
  <br>
  <a href="https://github.com/user-attachments/assets/bb6243fb-d1cc-45a4-97bf-edec9c7010ca" title="Recordings"><img src="https://github.com/user-attachments/assets/bb6243fb-d1cc-45a4-97bf-edec9c7010ca" width="32%" alt="Recordings with clip thumbnails, motion markers and a time range selected for export"></a>
  <a href="https://github.com/user-attachments/assets/be0cc655-9b8d-4c47-8e30-d86802cb0e26" title="Events"><img src="https://github.com/user-attachments/assets/be0cc655-9b8d-4c47-8e30-d86802cb0e26" width="32%" alt="Events with six synchronized camera views on a shared timeline"></a>
  <a href="https://github.com/user-attachments/assets/a6dc4bb1-4125-447a-967e-8e41fb67e8e2" title="Day view"><img src="https://github.com/user-attachments/assets/a6dc4bb1-4125-447a-967e-8e41fb67e8e2" width="32%" alt="Day view showing hourly recording coverage for ten cameras"></a>
  <br>
  <a href="https://github.com/user-attachments/assets/78dd2aa5-f694-46bd-b127-e13c2cffeb58" title="Camera wall settings"><img src="https://github.com/user-attachments/assets/78dd2aa5-f694-46bd-b127-e13c2cffeb58" width="32%" alt="Camera wall settings for layout, labels and automatic launch at sign-in"></a>
  <a href="https://github.com/user-attachments/assets/43922ef1-f6af-4d1b-95ac-482afd30399d" title="Camera controls"><img src="https://github.com/user-attachments/assets/43922ef1-f6af-4d1b-95ac-482afd30399d" width="32%" alt="Camera menu with Disable triggers highlighted above Motion zones"></a>
  <a href="https://github.com/user-attachments/assets/621c5d54-9262-4a8d-8280-858361de11fe" title="Motion zones"><img src="https://github.com/user-attachments/assets/621c5d54-9262-4a8d-8280-858361de11fe" width="32%" alt="Motion zones with the driveway marked Watch and the street marked Ignore"></a>
  <br>
  Development build · <a href="https://github.com/briankelley/kestrel/issues/25">Full HD gallery</a>
</p>

Kestrel is a native Linux camera wall and recorder written in Rust. Open it to watch RTSP cameras, click a tile to focus, or switch to Recordings to find footage by camera and time. The timeline has its own space below the video. **Esc** leaves full screen, and the exit button stays visible.

The viewer and recorder run independently. Closing the window leaves a running recorder alone. Starting the viewer never starts recording.

## Try it without cameras

Use a current stable Rust toolchain. On Ubuntu 24.04 or Linux Mint 22, install the build and playback dependencies plus the local test server.

```sh
sudo apt install build-essential pkg-config libgtk-3-dev libgstreamer1.0-dev \
  libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav \
  gstreamer1.0-gtk3 gstreamer1.0-gl gstreamer1.0-tools webp-pixbuf-loader \
  python3-gi gir1.2-gst-rtsp-server-1.0 ffmpeg
cargo build --locked
/usr/bin/python3 tools/demo.py
```

The demo connects ten tiles to two local test sources. It binds only to loopback and removes its temporary files on exit. Use `tools/install-desktop.sh` to build an optimized version, install both programs in `~/.local/bin` and add Kestrel to the desktop menu. It adds no startup services.

## Connect cameras

Copy [the example](cameras.example.toml) to `~/.config/kestrel/cameras.toml` with file mode 600. Edit it before opening Kestrel.

- Give each camera a unique ID using letters, digits, hyphens or underscores. The grid starts in file order. Use Arrange to save a different order.
- Set the RTSP URL and codec (`h264` or `h265`) for each camera. Use the stream you want to see and record.
- Set the shared username and literal password in the top-level fields. Keep credentials out of URLs. If authentication fails, correct the config and restart the affected program.
- Prefer `rtsps://` for authenticated streams. With plain `rtsp://`, Basic authentication can expose the password to anyone who can observe the connection. If a camera only supports plain RTSP on a trusted network, explicitly set `allow_insecure_rtsp = true` above the first camera. This setting applies to the whole configuration.

```sh
kestrel                         # Live wall with the default config
kestrel /path/to/cameras.toml   # Use another config
```

GStreamer uses NVDEC and OpenGL when the corresponding plugins are available. The footer reports the decoder in use. Check NVIDIA support with `gst-inspect-1.0 nvh264dec` and `gst-inspect-1.0 nvh265dec`. Software decoding is available when the plugins are absent.

| Control | Action |
| --- | --- |
| Click a tile | Open the camera full screen from the window, or switch between focus and the grid in full screen |
| Right-click a tile | Edit motion zones |
| M | Arrange the grid. Select two tiles to swap, then choose Done or press Esc to cancel |
| Scroll, drag, Backspace | Zoom, pan while zoomed, reset zoom |
| 1–9, 0 | Focus cameras 1–10 |
| G | Switch between two ten-camera layouts |
| H | Show or hide camera labels |
| L, R, E | Wall, Recordings, Events |
| Left / Right | Change focused camera or seek ten seconds |
| Space | Pause or resume playback |
| F11, Esc | Toggle full screen, exit full screen or go back |
| Ctrl+Q | Close the viewer |

The default configuration remembers the grid order, layout and label choices in `view.toml`. Each launch starts on the wall with the desktop accessible.

## Record

Keep each native recording under a single filename. Playback skips files with extra hard links because another name could be under dispute. When restoring a catalog, keep only one journal path per file. Conflicting names such as `clip.mp4` and `./clip.mp4` block playback even if both entries are published. Keep a single stream binding per file as well. A second binding under another path blocks stream-specific access even when its journal entry is missing. Use independent copies for backups. Imported Frigate archives retain their own link handling.

Set `store` to a dedicated absolute directory on a disk with space for video. Let Kestrel create it, or use an existing directory owned by the recorder user with mode 700. Run the recorder separately and stop it with Ctrl+C to finalize open segments.

```sh
KESTREL_LIMIT_GIB=30 kestrel-record
```

The recorder copies compressed H.264 or H.265 video into MP4 segments of roughly ten seconds, split at keyframes. It indexes finished files in SQLite. Set the budget in GiB. The default is 30 GiB. The recorder stops when the indexed size reaches the budget or free space falls below 10 GiB. Checks are periodic and in-progress segments can take it over the budget. Reopen Recordings to refresh the list.

Automatic deletion is off by default. In motion mode (`motion_only = true`), setting `retention_hours` to a value from 1 to 8760 permanently deletes eligible motion clips older than that limit across the store. Continuous recordings and imported media are excluded. Omit `retention_hours` to stop scheduling deletions. On restart, the recorder can still finish deletions already committed to the journal, even after switching to continuous mode.

This is an early build. Test on your cameras before relying on it for coverage. Audio recording is unavailable. A viewer and recorder running together each open a connection per camera.

## Review a Frigate archive

Use a cleanly stopped Frigate database or an offline SQLite backup. Run the import as a user who can read the source. It copies metadata into a separate snapshot and leaves media in place.

```sh
python3 tools/import-frigate.py /path/to/frigate.db /path/to/archive.db
```

Set `archive_db` to that snapshot, `recordings` to the original recordings directory, and optionally `thumbnails` to the clips/thumbs directory. Match the camera IDs and codecs to the archive. IDs must match exactly, including case and leading zeros. Restart Kestrel after refreshing the snapshot.

For thumbnails, use regular files under `<camera ID>/<event ID>.webp`. Kestrel skips links inside the thumbnail directory and images larger than 4 MiB or 4,194,304 pixels. An unavailable thumbnail leaves the event in the list.

**Recordings** groups segments by camera in five-minute windows. **Events** shows imported detections with thumbnails and playback around the event. Each list includes up to 5,000 recent items and uses local time. Run `kestrel --sample` to loop an archived clip per camera with no live connections.

## Development

Pull requests are welcome. Describe what changed and how you checked it. Keep real footage, credentials, and local configurations out of the repository.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
/usr/bin/python3 tools/demo.py --test-recorder
```

The recording check runs without a display. It verifies all ten camera IDs, codecs, clip durations and finalization after a graceful stop.

[MIT license](LICENSE)
