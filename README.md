# Kestrel

Kestrel is a native Linux camera wall and recorder written in Rust. Click a tile to see that camera full screen. Scroll over a detail to zoom in, or click again to return to the wall. Switch to Recordings to find footage by camera and time. The timeline has its own space below the video. **Esc** leaves full screen, and the exit button stays visible.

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

- Give each camera a unique ID using letters, digits, hyphens or underscores. The order in the file determines the grid order.
- Set the RTSP URL and codec (`h264` or `h265`) for each camera. Use the stream you want to see and record.
- If a camera reports the wrong pixel shape and its picture looks squeezed or stretched, set `force_square_pixels = true` in that camera's section. This uses the frame's width and height for live viewing and playback. Recordings keep their original video.
- Set the shared username and literal password in the top-level fields. Keep credentials out of URLs. If authentication fails, correct the config and restart the affected program.
- Prefer `rtsps://` for authenticated streams. With plain `rtsp://`, Basic authentication can expose the password to anyone who can observe the connection. If a camera only supports plain RTSP on a trusted network, explicitly set `allow_insecure_rtsp = true` above the first camera. This setting applies to the whole configuration.

```sh
kestrel                         # Live wall with the default config
kestrel /path/to/cameras.toml   # Use another config
```

GStreamer uses NVDEC and OpenGL when the corresponding plugins are available. The footer reports the decoder in use. Check NVIDIA support with `gst-inspect-1.0 nvh264dec` and `gst-inspect-1.0 nvh265dec`. The wall also uses `gltransformation` for GPU zoom. Software decoding and cropping are available when the plugins are absent.

Zoom follows the pointer in both the grid and full screen. Each camera keeps its own zoom while you switch views. Scroll down to return to the whole frame. Zoom only changes the picture in the viewer. Recordings keep the entire frame.

| Control | Action |
| --- | --- |
| Click a tile | Open that camera full screen or return to the grid |
| Scroll up / down | Zoom the camera under the pointer in or out (1× to 8×) |
| 1–9, 0 | Focus cameras 1–10 |
| G | Switch between two ten-camera layouts |
| H | Show or hide camera labels |
| L, R, E | Wall, Recordings, Events |
| Left / Right | Change focused camera or seek ten seconds |
| Space | Pause or resume playback |
| F11, Esc | Toggle full screen, exit full screen or go back |
| Ctrl+Q | Close the viewer |

The default configuration remembers layout and label choices in `view.toml`. Each launch starts on the wall with the desktop accessible.

## Record

Set `store` to a dedicated absolute directory on a disk with space for video. Let Kestrel create it, or use an existing directory owned by the recorder user with mode 700. Run the recorder separately and stop it with Ctrl+C to finalize open segments.

```sh
kestrel-record --check-store
KESTREL_LIMIT_GIB=30 kestrel-record
```

For a dedicated Linux disk, set `store_uuid` to the filesystem UUID shown by `findmnt -no UUID -T /path/to/store`. Use a direct path to a pre-created private directory on that disk. Keep the underlying mount point root-owned and unwritable by the recorder. The recorder checks the device before creating files and monitors the mount while running. Media writes use an open directory handle. If the mount disappears, the recorder stops. Without a UUID, a normal launch can create the directory on any filesystem.

`--check-store` verifies the existing directory, mount and free-space reserve without recording, creating files or opening cameras. Install the viewer and recorder together before adding new configuration keys. Older builds reject unknown settings.

The recorder copies compressed H.264 or H.265 video into MP4 segments of roughly ten seconds, split at keyframes. It indexes finished files in SQLite. Set the budget in GiB. The default is 30 GiB. The recorder stops when the indexed size reaches the budget or free space falls below 10 GiB. Checks are periodic and in-progress segments can take it over the budget. It never deletes older footage. Reopen Recordings to refresh the list.

This is an early build. Test on your cameras before relying on it for coverage. There is no automatic retention, audio recording, or native event detection yet. A viewer and recorder running together each open a connection per camera.

## Review a Frigate archive

Use a cleanly stopped Frigate database or an offline SQLite backup. Run the import as a user who can read the source. It copies metadata into a separate snapshot and leaves media in place.

```sh
python3 tools/import-frigate.py /path/to/frigate.db /path/to/archive.db
```

Set `archive_db` to that snapshot, `recordings` to the original recordings directory, and optionally `thumbnails` to the clips/thumbs directory. Match the camera IDs and codecs to the archive. Restart Kestrel after refreshing the snapshot.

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
