# Kestrel

Kestrel is a native Linux camera wall and recorder written in Rust. Click a tile to see that camera full screen. Scroll over a detail to zoom in, or click again to return to the wall. Switch to Recordings to find footage by camera and time. The timeline has its own space below the video. **Esc** leaves full screen, and the exit button stays visible.

The viewer and recorder run independently. Closing the window leaves a running recorder alone. Starting the viewer never starts recording. An optional [local web companion](docs/web.md) provides browser viewing, per-camera access and motion zone editing.

## Try it without cameras

Use a current stable Rust toolchain. On Ubuntu 24.04 or Linux Mint 22, install the build and playback dependencies plus the local test server.

```sh
sudo apt install build-essential pkg-config libgtk-3-dev libgstreamer1.0-dev \
  libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav \
  gstreamer1.0-gtk3 gstreamer1.0-gl gstreamer1.0-tools librsvg2-common webp-pixbuf-loader \
  python3-gi gir1.2-gst-rtsp-server-1.0 ffmpeg
cargo build --locked
/usr/bin/python3 tools/demo.py
```

The demo connects ten tiles to two local test sources. It binds only to loopback and removes its temporary files on exit. Use `tools/install-desktop.sh` to build an optimized version, install all three programs in `~/.local/bin` and add Kestrel to the desktop menu. It adds no startup services.

## Connect cameras

Copy [the example](cameras.example.toml) to `~/.config/kestrel/cameras.toml` with file mode 600. Edit it before opening Kestrel.

- Give each camera a unique ID using letters, digits, hyphens or underscores. The file sets the initial grid order and number shortcuts.
- Set the RTSP URL and codec (`h264` or `h265`) for each camera. Use the stream you want to see and record.
- If a camera reports the wrong pixel shape and its picture looks squeezed or stretched, set `force_square_pixels = true` in that camera's section. This uses the frame's width and height for live viewing and playback. Recordings keep their original video.
- Set the shared username and literal password in the top-level fields. Keep credentials out of URLs. If authentication fails, correct the config and restart the affected program.
- Prefer `rtsps://` for authenticated streams. With plain `rtsp://`, Basic authentication can expose the password to anyone who can observe the connection. If a camera only supports plain RTSP on a trusted network, explicitly set `allow_insecure_rtsp = true` above the first camera. This setting applies to the whole configuration.

```sh
kestrel                         # Live wall with the default config
kestrel /path/to/cameras.toml   # Use another config
```

GStreamer uses NVDEC and OpenGL when the corresponding plugins are available. The footer reports the decoder in use. Check NVIDIA support with `gst-inspect-1.0 nvh264dec` and `gst-inspect-1.0 nvh265dec`. The wall also uses `gltransformation` for GPU zoom. Software decoding uses `videocrop`. If the zoom plugin is absent, the wall still shows the camera at its original scale.

Zoom follows the pointer in both the grid and full screen. Each camera keeps its own zoom while you switch views. Scroll down to return to the whole frame. Zoom only changes the picture in the viewer. Recordings keep the entire frame.

| Control | Action |
| --- | --- |
| Click a tile | Open that camera full screen or return to the grid |
| Scroll up / down | Zoom the camera under the pointer in or out (1× to 8×) |
| Right-click a tile, or Z | Draw motion zones on that camera (Z uses the focused or first camera) |
| 1–9, 0 | Focus cameras 1–10 |
| G | Switch between two ten-camera layouts |
| M | Arrange the camera wall |
| H | Show or hide camera labels |
| L, R, E | Wall, Recordings, Events |
| A | Open recorder status and choose motion alerts |
| I | Check live frame size, decoder and displayed frame rate |
| W | Manage local browser accounts and camera permissions |
| F5 | Refresh Events or Recordings |
| Ctrl+S | Save a copy of the selected result, or save zones in the editor |
| Left / Right | Change focused camera or seek ten seconds |
| Click the recording or press Space | Pause or resume playback |
| Scroll on a recording | Zoom into the video, even while paused. Click the zoom level to reset |
| F11, Esc | Toggle full screen, exit full screen or go back |
| F1 or ? | Open the keyboard shortcut guide |
| Ctrl+Q | Close the viewer |

To put a camera in a large tile, choose **Arrange** or press **M** on the wall. Click the camera, then click the tile you want it to occupy. You can swap any pair, including cameras that are offline. **Undo** or **Ctrl+Z** reverses a change. **Restore order** returns to the camera file order. Choose **Done** or press **Enter** to keep the arrangement. **Cancel** or **Esc** discards the changes.

The arrow keys follow the visible order. Number shortcuts stay with the cameras in the configuration file. With the default configuration, Kestrel remembers the layout, camera order and label choices in `view.toml` when you close the viewer. Each launch starts on the wall with the desktop accessible.

## Record

Set `store` to a dedicated absolute directory on a disk with space for video. Let Kestrel create it, or use an existing directory owned by the recorder user with mode 700. Run the recorder separately and stop it with Ctrl+C to finalize open segments.

```sh
kestrel-record --check-store
KESTREL_LIMIT_GIB=30 kestrel-record
```

For a dedicated Linux disk, set `store_uuid` to the filesystem UUID shown by `findmnt -no UUID -T /path/to/store`. Use a direct path to a pre-created private directory on that disk. Keep the underlying mount point root-owned and unwritable by the recorder. The recorder checks the device before creating files and monitors the mount while running. Media writes use an open directory handle. If the mount disappears, the recorder stops. Without a UUID, a normal launch can create the directory on any filesystem.

`--check-store` verifies the existing directory, mount and free-space reserve without recording, creating files or opening cameras. Install the viewer and recorder together before adding new configuration keys. Older builds reject unknown settings.

By default the recorder continuously copies compressed H.264 or H.265 video into MP4 segments of roughly ten seconds, split at keyframes. It indexes finished files in SQLite. Set the budget in GiB. The default is 30 GiB. The recorder stops when the indexed size reaches the budget or free space falls below 10 GiB. Checks are periodic and in-progress segments can take it over the budget. Choose **Refresh** or press **F5** to update the list while keeping your place.

If video arrives but no segment closes for a minute, Kestrel drains and reconnects that camera. If the recorder cannot establish a start time or length for a segment, it also reconnects that camera. It drops the untimed motion segment or leaves an unfinished continuous file for inspection. Other cameras continue independently. Check the camera's keyframe interval and the recording disk if this happens repeatedly. A camera that intentionally sends keyframes more than a minute apart can hit this limit.

### Motion events

To keep only motion clips, put these settings before the first camera.

```toml
motion_only = true
retention_hours = 72
```

The recorder samples three small grayscale frames per second from the same RTSP connection. Repeated pixel changes trigger recording. It keeps the complete segments that overlap five seconds before and ten seconds after detected motion. Adjacent segments appear as one result in **Events**. The list loads in the background and builds previews for visible rows. Press **F5** to refresh. If a Frigate snapshot is also configured, use the source selector to switch archives.

Open **Events** or **Recordings** from a focused live camera to see that camera’s latest footage. Return with **Live** or **Esc** to keep the camera and zoom. If the history view is full screen, **Esc** first exits full screen. The recorder panel also has a **Clips** button for each camera. A camera filter applies before the 5,000-result limit, so busier cameras cannot crowd out a quieter one.

Use **Refresh** or **F5** to pick up new clips in a growing recording. The player keeps your position, zoom and pause state while that part of the recording remains available. Switching to Live and back remembers the selected result for this session.

Hover over the timeline to see the local date and time. The green marker shows the event start. Amber lines mark gaps with no recording. Playback skips gaps and avoids replaying sections where segments overlap.

### Keep a recording

Choose **Save a copy** or press **Ctrl+S** in **Events** or **Recordings**. Pick a local folder you own outside the recording and configuration directories. Other users must not be able to rename your files there. Saving on the recording disk leaves the recorder’s 10 GiB reserve in place. Kestrel saves the entire selection as original MP4 clips in a new private folder, including any lead-in and tail footage. Zoom and playback position have no effect on the copy. The accompanying `index.txt` lists the camera ID, UTC times, gaps, overlaps and SHA-256 checksums.

The copy runs in the background. You can return to the wall and watch progress or cancel at the bottom of the window. Quitting cancels unfinished copies. If a disk is slow, you can hide the cleanup window while Kestrel removes the incomplete copy. If the folder already exists, choose another destination. Save to a filesystem with Linux permissions and atomic rename support. Keep these copies private and remove them yourself when you no longer need them. Recorder retention only applies to the originals.

### Draw motion zones

Right-click a camera or choose **Motion zones** on a focused camera. The editor temporarily restores the full picture on the existing video feed. Drag to draw a green **Watch** rectangle. Add as many as needed to cover a driveway or walkway. Choose **Ignore** and draw over trees or traffic. Ignored areas take priority. With no Watch rectangles, Kestrel monitors the whole frame except the areas you ignore.

Click a rectangle or choose **Edit** to move it. Drag a white corner to resize. With the picture selected, use the arrow keys to nudge, **Shift + arrows** to resize and **Page Up** or **Page Down** to select another rectangle. Right-click or press **Delete** to remove one. **Ctrl+Z** undoes the last zone edit. **Esc** cancels a drag or clears the selection before leaving the editor.

Higher sensitivity requires fewer changed pixels. **Save zones** or **Ctrl+S** applies the settings to Kestrel's motion recorder within a few seconds. **Esc** cancels and restores the previous zoom. Sample mode lets you practice without saving. Zones only affect motion triggers. They never crop or obscure saved video or change camera settings.

**Motion test** checks the current draft against the two most recent comparisons from the running recorder, including while you drag. **Would trigger** means both comparisons detected enough change. **Ignored** means movement fell outside the watched area. Select **Show recent movement** for green marks inside watched areas and orange marks elsewhere. These marks show the recent samples and can trail fast movement in the live picture. Testing leaves your saved zones and actual recording decisions alone. The test needs a matching motion recorder and a fresh feed.

The recorder and viewer follow the configuration file selected at startup, even if a symbolic link changes later. Restart both to switch configurations. Each camera has its own file in the directory named after the configuration, such as `cameras.toml.motion-zones/`. An ID and a digest of the stream URL identify the camera. Changing the URL starts with a fresh mask. If a second editor changes the zones, reopen them before saving your changes. Install the matching viewer and recorder under the same account. Keep this directory private. A running recorder retains its previous settings if a file becomes unreadable. A missing file uses the full frame at sensitivity 50.

### Check recorder health

Click the bell or press **A** to check each camera independently of the live viewer. **Watching** means the motion detector is receiving frames. **Recording** means continuous capture is receiving video. The panel reports reconnects, rejected credentials, missing frames and unreadable zones. It also shows the last movement seen during the recorder session. A motion indication can precede the appearance of a playable clip.

The recorder also reports how much of its recording budget it has used and the free space on the disk. Disk figures stay on the desktop. Press **I** or choose **Cameras** to check the wall’s video format, frame dimensions, decoder, displayed frames per second and frames skipped by the player. Use the button at the end of a row to open that camera. The panel reads the existing streams.

Select **Alert** next to a camera to highlight its label and the bell for eight seconds after movement. This is a silent, local indicator. **Wall alerts** defaults to **Always**. Choose **Scheduled** to limit highlights to a daily window in local time. Enter start and end as 24-hour times, such as `22:00` to `07:00` for overnight alerts. Use the arrows to adjust by 15 minutes. Recording and camera health warnings continue at all hours. The default desktop configuration remembers selections on exit. Custom camera configurations keep selections for that session. Recorder status needs both programs running under the same Linux user with matching configurations.

### Storage and recovery

Motion mode requires a private runtime directory on tmpfs with enough space for the active segments and pre-roll. The recorder uses anonymous files for the rolling buffer and a bounded queue for publishing selected clips. Keep at least 256 MiB free beyond the video buffer. The recorder stops on low space. Closing a stream or restarting the recorder can shorten the pre-roll or tail. After a crash, the recorder resumes previously journaled writes and deletions on the same store, even if you switch to continuous recording. Continuous recording never selects new clips for expiration. Unclaimed motion partials count toward the budget and stay on disk for inspection. In-memory footage and unfinished copies may be lost.

If an archive moves, the recorder leaves motion entries that still reference the old directory intact. They still count toward the budget. They may appear in the list even though the viewer cannot open them. Restore the original store path to resume recovery and retention for those clips.

Automatic deletion is opt-in. Omit `retention_hours` to keep all event clips until recording stops at the storage limit. With retention enabled, the recorder expires only its own motion clips after the configured age. It checks file identity before deleting. Continuous recordings and imported media are excluded.

Use a local Linux filesystem with atomic no-overwrite renames. Leave the recorder’s private `.kestrel-expiring` directory in place. It holds files while the recorder verifies them before deletion. If a file or index entry conflicts with the journal, the recorder preserves the disputed files and reports the conflict in the `motion_disputes` table. Persistent I/O failures can still lose clips waiting in memory.

This is an early build. Test on your cameras before relying on it for coverage. Motion detection can miss activity or react to weather and lighting. There is no audio recording or object classification. A viewer and recorder running together each open a connection per camera.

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
/usr/bin/python3 tools/demo.py --test-motion
/usr/bin/python3 tools/demo.py --test-zones
/usr/bin/python3 tools/demo.py --test-restart
```

The recording check runs without a display. It verifies all ten camera IDs, codecs, clip durations and finalization after a graceful stop. The motion check uses eight moving and two still sources and verifies that the still sources leave no recordings. The zone check isolates moving pixels to one half of each frame and verifies that saved settings take effect without reconnecting.

The restart check kills its own test recorder after the first motion clips are published. It restarts against the same temporary store and verifies the original checksums, new recordings, SQLite integrity and cleanup of the in-memory buffer.

For an optional desktop check, run `/usr/bin/python3 tools/check_viewer.py` after a debug build. It creates a disposable Xvfb display and a two-clip sample archive. It checks timeline hover, seeking over a gap and cancelling a copy. See the script for the additional test packages.

[MIT license](LICENSE)
