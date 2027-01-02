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

Kestrel is a native Linux camera wall and recorder written in Rust. Click a tile to see that camera full screen. Scroll over a detail to zoom in, or click again to return to the wall. Switch to Recordings to find footage by camera and time. The timeline has its own space below the video. **Esc** leaves full screen, and the exit button stays visible.

The viewer and recorder run independently. Closing the window leaves a running recorder alone. Starting the viewer never starts recording. An optional [local web companion](docs/web.md) provides browser viewing, per-camera access and motion zone editing. For temporary viewing from another computer, use [Away with PuTTY or OpenSSH](docs/away.md).

Press **Ctrl+,** for Settings. The six sections cover the camera wall, cameras, recording, motion zones, object labels, and alerts and access. Press **F1** or **?** for the mouse and keyboard guide.

## Try it without cameras

Use a current stable Rust toolchain. On Ubuntu 24.04 or Linux Mint 22, install the build and playback dependencies plus the local test server.

```sh
sudo apt install build-essential pkg-config libgtk-3-dev libgstreamer1.0-dev \
  libgstreamer-plugins-base1.0-dev gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav \
  gstreamer1.0-gtk3 gstreamer1.0-gl gstreamer1.0-x gstreamer1.0-tools librsvg2-common webp-pixbuf-loader \
  python3-gi gir1.2-gst-rtsp-server-1.0 ffmpeg
cargo build --locked
/usr/bin/python3 tools/demo.py
```

The demo connects ten tiles to two local test sources. It binds only to loopback and removes its temporary files on exit. Use `tools/install-desktop.sh` to build an optimized version, install `kestrel`, `kestrel-record` and `kestrel-web` in `~/.local/bin` and add Kestrel to the desktop menu. It adds no startup services.

## Connect cameras

Use **Settings → Cameras → Camera controls** to [adjust picture and stream settings or draw the camera’s own motion grid](docs/camera-controls.md) over live video. Each write needs confirmation.

On first launch, enter a camera name and RTSP stream address and choose H.264 or H.265. **Add camera** lets you set up more than one. **Save and open** creates a private file at `~/.config/kestrel/cameras.toml` and connects the viewer. Setup makes no camera connections while you edit. Recording stays off until you configure storage and launch the recorder.

Choose **Settings → Cameras → Camera setup** to add cameras, rename them, correct their video format or adjust pixel shape. When the profile uses a shared login, only add trusted addresses. The new cameras will receive that login. Existing stream addresses, IDs and credentials stay private and unchanged. Changes apply the next time each program starts. Saving a camera profile never restarts the recorder or changes settings on a camera.

You can also run `kestrel --setup [CONFIG]`, or copy [the example](cameras.example.toml) to `~/.config/kestrel/cameras.toml` and edit it directly. Use a private directory and file mode 600. The graphical editor requires a separate `[[camera]]` table per camera. Open the file directly to edit it if the default path is a symbolic link. The default viewer and setup accept files up to 1 MiB.

- Give each camera a unique ID using letters, digits, hyphens or underscores. The file sets the initial grid order and number shortcuts.
- Set the RTSP URL and codec (`h264` or `h265`) for each camera. Use the stream you want to see and record.
- If a camera reports the wrong pixel shape and its picture looks squeezed or stretched, set `force_square_pixels = true` in that camera's section. This uses the frame's width and height for live viewing and playback. Recordings keep their original video.
- Set the shared username and literal password in the top-level fields. Keep credentials out of URLs. If authentication fails, correct the config and restart the affected program.
- Prefer `rtsps://` for authenticated streams. With plain `rtsp://`, Basic authentication can expose the password to anyone who can observe the connection. If a camera only supports plain RTSP on a trusted network, explicitly set `allow_insecure_rtsp = true` above the first camera. This setting applies to the whole configuration.

```sh
kestrel                         # Live wall with the default config
kestrel /path/to/cameras.toml   # Use another config
```

GStreamer uses NVDEC and OpenGL when the corresponding plugins are available. The footer reports the decoder in use. Check NVIDIA support with `gst-inspect-1.0 nvh264dec` and `gst-inspect-1.0 nvh265dec`. GPU zoom needs `gltransformation`. Without that plugin the GPU still shows the full picture. With software decoding, GTK can zoom the displayed frame even when playback is paused or the stream stalls.

For a wall using software decoding, check the **Version** line from `gst-inspect-1.0 avdec_h264`. The upstream gst-libav 1.24.0 and 1.24.1 video decoders retain memory with each frame. [GStreamer fixed packet cleanup in 1.24.2](https://github.com/GStreamer/gstreamer/blob/1.24.2/subprojects/gst-libav/ext/libav/gstavviddec.c#L2240-L2290). Use a distribution package with the fix. **Cameras** flags affected version numbers when a tile uses software decoding. A distribution may already have applied the fix under an older version number.

Zoom follows the pointer in both the grid and full screen. Drag a magnified picture to pan, including when a recording is paused. Each camera keeps its own zoom while you switch views. Scroll down to return to the whole frame. Zoom only changes the picture in the viewer. Recordings keep the entire frame.

| Control | Action |
| --- | --- |
| Click a tile | Open the camera full screen from the window, or switch between focus and the grid in full screen |
| Scroll up / down | Zoom the camera under the pointer in or out (1× to 8×) |
| Drag a zoomed picture | Pan without switching views or interrupting playback |
| + / − / Backspace on a focused live camera | Zoom in, zoom out or reset to the full picture |
| Shift + arrows on a zoomed live camera | Pan in the direction of the arrow |
| Right-click a tile, or Z on the wall | Draw zones on that camera. Z uses the focused or first camera |
| Z during review | Test zones on the current recording segment |
| 1–9, 0 | Focus cameras 1–10 |
| G | Switch between two ten-camera layouts |
| M | Arrange the camera wall |
| H | Show or hide camera labels |
| L, R, E | Wall, Recordings, Events |
| A | Open recorder status and choose motion alerts |
| I | Check live frame size, decoder, frame rate and [saved device details](docs/devices.md) |
| W | Manage browser accounts, camera permissions and the local web companion |
| C | Compare cameras at the current playback time |
| D | See indexed video for the day across all cameras |
| T | Jump to a date and time in the current archive |
| F5 | Refresh Events or Recordings |
| B | Open bookmarks, protection and incident export during playback |
| Ctrl+S | Save a copy of the selected result, or save zones in the editor |
| Left / Right | Change focused camera or seek ten seconds |
| Comma / period | Pause and step back or forward one recorded frame |
| Shift + Left / Right | Jump back or forward between motion marks |
| Click the recording or press Space | Pause or resume playback |
| `[` / `]` / Backspace | Slow down, speed up or return to normal playback |
| Scroll on a recording | Zoom into the video, even while paused. Click the zoom level to reset |
| F11, Esc | Toggle full screen, exit full screen or go back |
| Ctrl+, | Open Settings |
| F1 or ? | Open the keyboard shortcut guide |
| Ctrl+Q | Close the viewer |

To put a camera in a large tile, choose **Arrange** or press **M** on the wall. Click the camera, then click the tile you want it to occupy. You can swap any pair, including cameras that are offline. **Undo** or **Ctrl+Z** reverses a change. **Restore order** returns to the camera file order. Choose **Done** or press **Enter** to keep the arrangement. **Cancel** or **Esc** discards the changes.

The arrow keys follow the visible order. Number shortcuts stay with the cameras in the configuration file. With the default configuration, Kestrel saves the layout, confirmed camera order, labels and alert settings to `view.toml` in the background as you work. Kestrel retries temporary save failures every three seconds and at close. If another viewer has changed the file, **View not saved** appears in the footer. Reopen the viewer before making further changes. Sample mode leaves your preferences alone. Each launch starts on the wall with the desktop accessible.

Choose **Settings** in the footer or press **Ctrl+,** to change the grid and camera labels. To bring back the wall after a restart, open the installed viewer with the default camera file and select **Open the wall when I sign in**. This adds a desktop login item for this user. It opens only the viewer, once the graphical session starts. On a desktop with a session bus, launching the default live profile again brings its existing window forward. Custom configurations and sample sessions open separately. The recorder has its own startup configuration. Clear the checkbox to remove the login item. If another program has edited the item, manage it through your desktop’s Startup Applications instead.

## Record

Keep each native recording under a single filename. Playback skips files with extra hard links because another name could be under dispute. When restoring a catalog, keep only one journal path per file. Conflicting names such as `clip.mp4` and `./clip.mp4` block playback even if both entries are published. Keep a single stream binding per file as well. A second binding under another path blocks stream-specific access even when its journal entry is missing. Use independent copies for backups. Imported Frigate archives retain their own link handling.

Use **Settings → Recording → Per-camera recording** to [mix continuous and motion recording](docs/recording-settings.md), set each camera’s retention and choose pre- and post-trigger buffers.

Choose **Settings → Recording → Storage and defaults** to check the recording disk or prepare a change for the next launch. Start the recorder separately. Saving a profile leaves the running wall, recorder, web companion and existing files alone. Reopen the viewer after saving. Each program uses the new profile when it next starts.

1. Choose a dedicated private folder. To change locations, choose an existing empty folder you own with mode 700. Kestrel checks the folder, disk identity and 10 GiB free-space threshold. It leaves footage in the old location. Check web access before switching archives.
2. Choose **Motion only** or **Continuous**. For motion, you can opt into automatic deletion after 1 to 8,760 hours. The editor defaults to motion with deletion off for a new store.
3. Choose **Check folder** to review the policy. A new location uses the detected filesystem UUID when available. An existing disk check stays in place. Even without a UUID, setup pins the selected folder with a saved directory identity.
4. Choose **Save for next launch** to update the camera file. Enabling or shortening retention requires explicit confirmation. When the recorder next starts, it can permanently remove eligible motion clips across the folder. Continuous recording has no default deletion period. A per-camera override can enable one. A deletion already committed to the recovery journal can still finish at startup.

For manual setup, set `store` to a dedicated absolute directory on a disk with space for video. Before running `--check-store`, create the directory on the intended disk. It must be owned by the recorder user with mode 700. Run the recorder separately and stop it with Ctrl+C to finalize open segments.

```sh
kestrel-record --check-store
KESTREL_LIMIT_GIB=30 kestrel-record
```

For a dedicated Linux disk, set `store_uuid` to the filesystem UUID shown by `findmnt -no UUID -T /path/to/store`. Use a direct path to a pre-created private directory on that disk. Keep the underlying mount point root-owned and unwritable by the recorder. The recorder checks the device before creating files and monitors the mount while running. Media writes use an open directory handle. If the mount disappears, the recorder stops. Only a manual profile with neither `store_uuid` nor `store_identity` allows a normal launch to create the directory on another filesystem if the drive is missing.

Recording setup saves a `store_identity` when you select a new folder or set an expiry on a legacy profile. It identifies the directory by inode and creation time. On Btrfs the identity also includes the filesystem and subvolume. If an earlier preview saved a Btrfs identity without these fields, keep the old archive intact and choose a new empty destination in Recording setup before restarting the recorder. If you replace that directory, restore the checked folder or choose a new empty one in Recording setup. This prevents the recorder from applying a saved deletion schedule to an unrelated archive. A new destination needs a filesystem that reports creation time.

`--check-store` verifies the existing directory, mount and free-space reserve without recording, creating files or opening cameras. Install the viewer and recorder together before adding new configuration keys. Older builds reject unknown settings.

By default the recorder continuously copies compressed H.264 or H.265 video into MP4 segments of roughly ten seconds, split at keyframes. It indexes finished files in SQLite. Set the budget in GiB. The default is 30 GiB. The recorder stops when the indexed size reaches the budget or free space falls below 10 GiB. Checks are periodic and in-progress segments can take it over the budget. Choose **Refresh** or press **F5** to update the list while keeping your place.

If video arrives but no segment closes for a minute, Kestrel drains and reconnects that camera. If the recorder cannot establish a start time or length for a segment, it also reconnects that camera. It drops the untimed motion segment or leaves an unfinished continuous file for inspection. Other cameras continue independently. Check the camera's keyframe interval and the recording disk if this happens repeatedly. A camera that intentionally sends keyframes more than a minute apart can hit this limit.

### Motion events

[Advanced motion controls](docs/advanced-motion.md) include weekly schedules, independent sensitivity for each Watch area, minimum movement duration, minimum patch size and lighting suppression. [Optional GPU object labels](docs/object-labels.md) add person, vehicle and animal filters to **Events**.

To keep only motion clips, put this setting before the first camera.

```toml
motion_only = true
```

The recorder samples three small grayscale frames per second from the same RTSP connection. Repeated pixel changes trigger recording. It keeps the complete segments that overlap five seconds before and ten seconds after detected motion. Adjacent segments appear as one result in **Events**. The list loads in the background and builds previews for visible rows. Press **F5** to refresh. If a Frigate snapshot is also configured, use the source selector to switch archives.

Open **Events** or **Recordings** from a focused live camera to see that camera’s latest footage. Return with **Live** or **Esc** to keep the camera and zoom. If the history view is full screen, **Esc** first exits full screen. The recorder panel also has a **Clips** button for each camera. Kestrel applies camera, date, hour and event type filters before the 5,000-result limit. A plus sign on the count means there are more matches. Narrow the search to see older results. The selectors list up to 400 recent dates and 256 event types.

Use **↑** and **↓** to move between results, including across pages. Use **Refresh** or **F5** to pick up new clips in a growing recording. The player keeps your position, zoom and pause state while that part of the recording remains available. Switching to Live and back remembers the selected result for this session.

For motion events longer than ten minutes, **Full event** lets you jump anywhere in the event. The lower timeline shows the loaded clips around your position. Playback loads the next section automatically. Motion markers and **Save a copy** apply to the clips on the lower timeline. Check the times in the copy dialog before saving.

An event spanning midnight or an hour boundary appears on both sides of it. When a filter lands partway through an event, the list shows the matching time in green. Hover over the time to check the original start. The timeline shows the local playback time. Hover to inspect any moment. The green marker shows the event start. Amber lines mark gaps with no recording. Playback skips gaps and avoids replaying sections where segments overlap.

Use the speed menu next to Play to review at 0.25×, 0.5×, 1×, 2× or 4×. You can change speed while paused. Events and Recordings each keep their own speed until you close the viewer. Changing speed leaves the live wall, recording and saved copies alone.

Press **comma** or **period** to pause and step one frame backward or forward. The clock shows milliseconds while you step. Kestrel reads the actual picture timestamps on demand, including on variable-rate cameras. Steps cross segment boundaries and skip gaps within the current selection. If a timestamp table is unavailable, ordinary playback and seeking still work.

On new Kestrel motion recordings, blue lines under the timeline show when the detector fired. Choose **Next motion** or use **Shift + Left / Right** to move between bursts. If there is just one burst, **Motion** takes you to its start. Adjacent hits up to a second apart share a mark. The list wraps at either end.

Kestrel saves the detector times available when it publishes each segment. Late detections can be missing. Earlier recordings, imports and continuous recordings have no marks. A segment kept for lead-in or tail footage can also have none.

### Check a day at a glance

From **Recordings** or **Events**, choose **Day** or press **D**. Each row shows one camera. Brighter squares mean more recorded time in that local hour. Totals count overlapping footage only once. The chart covers the selected archive across all cameras, even with filters applied. An empty hour can mean there was no motion.

Hover or focus a colored square for the duration and first time. Select it to open that moment paused. Kestrel checks the file before playback. If a recording expired, choose **Refresh** to update the index. Use **Page Up** and **Page Down** to change dates. If an hour repeats, hover over the hour labels to see their UTC offsets.

### Compare cameras

Choose **Jump to time** or press **T** to look up a recording for a camera on a specific date. Enter local time as `HH:MM:SS`. If the clock repeats an hour, pick the UTC offset. The search checks the selected archive regardless of your list filters. A match opens paused. For a gap, you can choose an earlier or later recording without guessing its time.

During playback, choose **Compare** or press **C**. Kestrel pins that recording time and shows which other cameras have footage. Select a camera, press **1–9** or **0** for the tenth camera, or use **↑** and **↓** to skip gaps. Comparisons use recording timestamps. Stream delays and differences between camera clocks can affect alignment.

Kestrel checks the same archive even if the other camera had no event of its own. The second camera opens paused. Its **Nearby clips** include whole segments touching the 30 seconds on either side of the pinned moment, stopping at gaps longer than one second. **Save a copy** saves the displayed selection. Press **F5** to check for new footage, or **C** or **Results** to return to the original selection at the pinned time.

### Bookmark and protect recordings

In **Recordings** or **Events**, open a result and choose **Bookmarks** or press **B**. Choose the whole event, recording window or playing clip, give it a name, and choose **Add bookmark**. Check **Protect clips from cleanup** to keep the full overlapping clips. A plain bookmark is a pointer and can outlive the footage.

The bookmark list counts overlapping index entries and shows protection pins separately. A file can be missing even while its entry remains. Choose **Review** to check the files and open the first available recording in that range. Retrying without editing the search keeps the bookmark’s precise interval. Changing a search field starts an ordinary time search.

**Protect** adds a hold. **Release** removes that bookmark’s hold, so overdue clips can expire immediately unless another bookmark still protects them. **Remove** deletes only the bookmark. The recorder must be running to make these changes. Imported archives support export only.

Release applies only to the protection you reviewed. If someone releases and protects the same bookmark again, Kestrel keeps the new hold and refreshes the list. Check the updated bookmark and confirm **Release** again only if you still want to remove that hold.

Update the viewer and recorder together. The recorder preserves existing holds and gives each one an identity during startup. Viewers and recorders with incompatible bookmark protocols keep the list read-only. You can still review available footage and export it.

If the recorder restarts or the recording disk changes while **Bookmarks** is open, Kestrel rejects changes to the old list and loads it again. Check the refreshed bookmark before protecting, releasing or removing it. If **Add bookmark** is unavailable after the archive changes, close Bookmarks, refresh playback and select the recording again.

Choose **Export incident** beside playback or a saved bookmark to [create a multi-camera incident](docs/incident.md) with a chronological video, offline review page, checksums, and complete original clips. Edge clips can extend beyond the selected time. Save a copy on another disk for long-term safekeeping.

### Keep a recording

Choose **Save a copy** or press **Ctrl+S** in **Events** or **Recordings**. Pick a local folder you own outside the recording and configuration directories. Other users must not be able to rename your files there. With a recording folder configured, Kestrel keeps 10 GiB free on the export drive, even when the recorder currently uses a separate disk. This leaves room if the recorder changes disks during the copy. Other writers can still use that space. Export to a separate disk to isolate recording capacity.

By default Kestrel saves the entire selection in a new private folder. For long events you can narrow the copy to 30 seconds or two minutes on either side of the moment you chose **Save a copy**. Shorter options appear when they reduce the number of clips. Kestrel copies whole original MP4s, so the first and last clips can include extra footage. Zoom has no effect on the copy. The accompanying `index.txt` lists the camera ID, UTC times, gaps, overlaps and SHA-256 checksums.

Choose **Frame** for one JPEG of the full recorded picture at the playhead, without controls or digital zoom. Use comma and period first to select a precise frame. Kestrel keeps that moment fixed while you choose a folder. The new folder contains `frame.jpg` and a private `index.txt` with the camera ID, UTC time and checksum. This option uses a software decoder and supports H.264 and H.265 pictures up to 4096 pixels per side.

Choose **Show location** to see and copy the destination path. Check the folder before sharing any files. The copy runs in the background. You can return to the wall and watch progress or cancel at the bottom of the window. Quitting cancels unfinished copies. If a disk is slow, you can hide the cleanup window while Kestrel removes the incomplete copy. If cleanup fails, Kestrel warns you and shows the hidden partial folder when it can verify the location. If the folder already exists, choose another destination. Save to a filesystem with Linux permissions and atomic rename support. Keep these copies private and remove them yourself when you no longer need them. Recorder retention only applies to the originals.

### Draw motion zones

Right-click a camera or choose **Motion zones** on a focused camera. The editor temporarily restores the full picture on the existing video feed. After GPU zoom, drawing becomes available when a fresh full frame arrives. Drag to draw a green **Watch** rectangle. Add as many as needed to cover a driveway or walkway. Choose **Ignore** and draw over trees or traffic. Ignored areas take priority. With no Watch rectangles, Kestrel monitors the whole frame except the areas you ignore.

To draw with the keyboard, use **Tab** to reach **Watch** or **Ignore**. Press **Enter** to choose the tool and return focus to the picture. Press **Enter** on the picture to place a rectangle in the center. In the live editor, use **F11** or the full screen button to change window size while keeping your draft.

Click a rectangle or choose **Edit** to move it. Drag a white corner to resize. With the picture selected, use the arrow keys to nudge, **Shift + arrows** to resize and **Page Up** or **Page Down** to select another rectangle. Right-click or press **Delete** to remove one. **Ctrl+Z** undoes the last rectangle or sensitivity change. Dragging the slider counts as one change. **Esc** cancels a drag or clears the selection before leaving the editor.

When a camera ID would make its zone filename too long, Kestrel uses a digest in the filename.

Higher sensitivity requires fewer changed pixels. **Save zones** or **Ctrl+S** applies the settings to Kestrel's motion recorder within a few seconds. **Esc** cancels and restores the previous zoom. Sample mode lets you practice without saving. Zones only affect motion triggers. They never crop or obscure saved video or change camera settings.

**Motion test** checks the current draft against the two most recent comparisons from the running recorder, including while you drag. **Would trigger** means both comparisons detected enough change. **Ignored** means movement fell outside the watched area. Choose **Latest** to see movement in green inside watched areas and orange elsewhere. Movement marks can trail the live video slightly. **No marks** hides the overlay.

Choose **30 s trail** to see where motion recurs while the editor is open. Each new detector comparison counts once. With an older recorder that lacks comparison IDs, the viewer can count only the samples it requests. Brighter areas moved more often. **Hold** keeps those observations in place while you redraw zones or adjust sensitivity. Compare **Saved** and **Draft** to see how many of the same checks would trigger. One event can include many checks. **Resume** starts a new trail. Closing the editor clears its history. The test needs a matching motion recorder. The live picture and recorder keep running throughout.

The recorder and viewer follow the configuration file selected at startup, even if a symbolic link changes later. Restart both to switch configurations. Each camera has its own file in the directory named after the configuration, such as `cameras.toml.motion-zones/`. An ID and a digest of the stream URL identify the camera. Changing the URL starts with a fresh mask. If a second editor changes the zones, reopen them before saving your changes. Install the matching viewer and recorder under the same account. Keep this directory private. A running recorder retains its previous settings if a file becomes unreadable. A missing file uses the full frame at sensitivity 50.

### Use different motion settings at night

1. Open **Motion zones** for one camera. Set up the areas and sensitivity you want during the day.
2. Select **Separate night settings**. Kestrel copies the current draft into **Night** the first time you turn this on. Set the night hours in local 24-hour time. The initial interval runs from 18:00 until 06:00. The first time starts Night and the second starts Day. Use the up and down arrows in a time field to adjust it by 15 minutes.
3. Switch between **Day** and **Night** to edit each picture. Each has its own undo history. The pixel count under Sensitivity is the minimum number of watched pixels that must change in each of two consecutive comparisons of a 160 × 90 image. A small watched area can lower that minimum.
4. Choose **Save zones** to save both rules together. Clearing **Separate night settings** and saving removes the night rule and uses Day at all hours.

At the scheduled switch, Kestrel counts the last comparison only if it met both rules. The next comparison must meet the new rule. Movement entirely outside the previously watched area needs two comparisons under the new rule.

The live editor opens on the current period. Testing a recording opens on the period for the selected frame. The editor stays on your selection until you switch. The recorder follows the workstation clock and rechecks rules every few seconds. These settings affect motion triggers. They leave the alert schedule, continuous recording and the camera itself alone.

Use a matching viewer and recorder before saving a night rule. An all-day file keeps its existing format. Earlier versions cannot read the two-rule format. Before downgrading, back up the rules privately and return each scheduled camera to all-day detection or restore its earlier file.

### Test zones on a recording

Choose **Test zones** or press **Z** during review. Kestrel pauses playback and samples the current MP4 segment in memory. **Clip trail** shows where movement occurred. **Frame** shows the changes at the selected sample. Drag the slider, play the samples, or step with comma and period. **Next trigger** moves to the next sample that meets your draft settings.

Draw a Watch or Ignore area and compare how many checks would trigger before and after the edit. The totals describe checks in this segment. They can differ from the live detector because sampling starts over at the segment boundary. If nothing moves in a lead-in segment, return to playback and choose a later moment.

**Save zones** is available on motion recordings that match the current camera ID and stream address. Sample mode, imports, continuous recordings and older clips without a stream identity let you practice with defaults. **Esc** returns to playback after canceling any active edit. Testing leaves the recording intact.

The test uses one software decoder and accepts H.264 or H.265 segments up to 30 seconds, 512 MiB and 4096 pixels per side. The viewer reports a timeout after 12 seconds and limits preview images to 32 MiB. A blocked disk read or decoder shutdown can continue in the background.

### Pause motion recording

On **Live**, click **Pause all** to stop new motion triggers across the wall. If some cameras record continuously, the button reads **Pause motion**. Use the arrow beside it to pause for **15 minutes**, **1 hour** or **4 hours** instead. The amber **Resume** button shows any time remaining. Click it to resume early.

Live video, motion tests and continuous recording keep running. An event already in progress can finish saving. A new event after you resume can include buffered video from just before it. Pausing leaves camera settings unchanged.

The recorder keeps the pause even if you close the viewer. A manual pause ends when you click **Resume** or restart the recorder. A recorder restart also cancels a timer. The button needs a matching recorder reporting its current state. For a quiet wall that still records motion, use **Quiet for 15 min** under **Alerts**.

### Check recorder health

The bottom bar separates live video from recorder health. Select the recorder count to inspect a warning or pending work. Select the latest camera and time to review that motion. The storage meter shows budget use alongside free space on wider windows.

Click the bell or press **A** to check each camera independently of the live viewer. **Watching** means the motion detector is receiving frames. **Recording** means continuous capture is receiving video. The panel reports reconnects, rejected credentials, missing frames and unreadable zones. It also shows the last movement seen during the recorder session. A motion indication can precede the appearance of a playable clip.

Choose **Health history** to see up to 60 problems observed since you opened this viewer. Unresolved problems appear first. **Cleared** shows the next healthy report for that camera, the recorder or the disk. Choose **Refresh** to update the list. A missing status report alone cannot tell you whether any video was lost. Check **Recordings** for that time.

The recorder also reports how much of its recording budget it has used and the free space on the disk. Disk figures stay on the desktop. Press **I** or choose **Cameras** to check the wall’s video format, frame dimensions, decoder, displayed frames per second and frames skipped by the player. Use the button at the end of a row to open that camera. The panel reads the existing streams. Choose **Device → Refresh details** for a [read-only camera survey](docs/devices.md) on supported cameras. **Camera page** opens the camera’s home page in your browser without passing the stream login.

Select **Alert** next to a camera to highlight its label and the bell for eight seconds after movement. This is a silent, local indicator. **Wall alerts** defaults to **Always**. Choose **Scheduled** to limit highlights to a daily window in local time. Enter start and end as 24-hour times, such as `22:00` to `07:00` for overnight alerts. Use the arrows to adjust by 15 minutes. Recording and camera health warnings continue at all hours. The default desktop configuration saves selections automatically. Custom camera configurations keep selections for that session. Recorder status needs both programs running under the same Linux user with matching configurations.

Use **Alerts → Desktop notifications** for optional [motion notices and sound](docs/alerts.md). Click a notice to review the event on desktops that support notification actions. The browser has separate, tab-local [motion alerts and data saver](docs/web.md).

Open **Alerts** in the bell panel for up to 60 recent highlights seen by this viewer. Movement less than eight seconds apart on one camera stays together for up to five minutes. The list holds still while you read it. Choose **Refresh** to see changes. **Quiet for 15 min** pauses highlights and new entries until you choose **Resume** or the timer ends. **Clear list** and quitting the viewer clear this history. Neither affects the recordings.

Choose **Review** beside an alert to open the first observed second paused. For recent alerts Kestrel checks again up to ten times, waiting three seconds after each unsuccessful lookup while the recorder finishes saving. You can edit the time or press **Esc** to cancel. The alert clock reflects when the recorder detected movement. Use the blue motion marks to find the exact recorded burst.

### Storage and recovery

Keep the viewer and recorder on the same version when cameras share a login. The viewer checks that motion previews and status come from the same camera profile. After an upgrade, restart both programs to reconnect.

Continuous recording writes a small hidden `.kestrel-close-v1-…` receipt when a segment closes. Leave these files with the archive and its unfinished clips. On restart Kestrel verifies the completed segments and restores their index entries. Files it cannot verify stay on disk for inspection.

Motion mode requires a private runtime directory on tmpfs with enough space for the active segments and pre-roll. The recorder uses anonymous files for the rolling buffer and a bounded queue for publishing selected clips. Keep at least 256 MiB free beyond the video buffer. If the storage limit is reached, Kestrel pauses while protected footage or an interrupted deletion can still free space. It retries unreadable claims and resumes only after confirming enough space is available. Otherwise it stops and needs a restart after space is freed. Closing a stream or restarting the recorder can shorten the pre-roll or tail. After a crash, the recorder resumes verified journaled writes and deletions on the same store, even if you switch to continuous recording. Continuous recording selects new clips for expiration only under a per-camera policy with a deletion deadline. Unclaimed motion partials count toward the budget and stay on disk for inspection. In-memory footage and unfinished copies may be lost.

If an archive moves, the recorder leaves motion entries that still reference the old directory intact. They still count toward the budget. They may appear in the list even though the viewer cannot open them. Restore the original store path to resume recovery and retention for those clips.

Automatic deletion is opt-in. The folder default expires only motion clips. For a three-day limit, set `motion_only = true` and `retention_hours = 72` before the first camera. The allowed range is 1 to 8,760 hours. Each per-camera override replaces that default and can also expire eligible continuous recordings. Omit `retention_hours` in a policy to disable automatic deletion for that policy. Omitting it at the top level leaves explicit camera deadlines in effect. Kestrel verifies file identity and protection before deleting. Imported media, unverified continuous files and protected clips are excluded.

Turning off automatic deletion stops new claims. Kestrel finishes an interrupted motion deletion only when the recording still matches the clip version and cutoff saved in `kestrel_motion_expiry`. It holds corrected entries, malformed rows and older deletion requests without that evidence for inspection. Indexed clips still count toward the budget.

New recordings carry a SHA-256 checksum in the recorder journal. For interrupted motion writes, Kestrel also checks the original recording times, camera and stream binding before publishing the clip. Kestrel checks the file contents before recovery or automatic deletion, even when the filename, size and modification time all match. If a checksum is missing or differs, Kestrel holds the file for inspection. Older indexed motion clips without checksums remain playable and count toward the storage limit. Automatic retention cannot free that space. Check the recorder log for held entries and verify available storage before upgrading. Interrupted writes from an earlier version should finish on that version before upgrading.

For continuous capture, Kestrel tracks a finished segment in `kestrel_continuous_pending` before renaming the file. On restart it finishes publication only if the directory, file and index still match the pending entry. New pending entries also bind the recording times and camera to the file checksum. Older sealed entries can still finish recovery, but their original timing cannot be independently verified. Conflicting entries stay in the table for inspection. Unfinished continuous files outside the index can use disk space beyond the configured budget.

### Upgrades and rollback

Update the viewer and recorder together. Motion pause, bookmark and classifier changes use a local socket in the recording folder’s private `.kestrel-control` directory. Keep the directory private and run both programs as the same user.

Use a single recorder service. Never remove or replace `recorder.lock` while capture is running. Before upgrading, keep a private backup of the working camera profile and its matching binaries outside the archive. The profile can contain credentials.

An older recorder may ignore protected bookmarks or lack the checks that preserved disputed files. Keep independent copies of important footage. Avoid downgrading while newer profiles, holds, pending writes or unresolved deletions are present.

After running an older recorder, start the current recorder before resuming normal use. If the older version released a bookmark but left its hold identity, startup restores protection for the entire saved interval and pins the surviving recordings before expiry can run. Review protected bookmarks in the current viewer and release any unwanted holds again. Recovery cannot bring back deleted video. If the bookmark is missing or its interval cannot be recovered, keep the recorder stopped and restore a consistent archive backup. Never delete hold records to force startup.

If you also plan to downgrade the desktop viewer, back up `view.toml` and follow the [notification rollback instructions](docs/alerts.md#returning-to-an-older-viewer). This applies even when the current profile no longer shows motion controls.

Follow these steps to roll back.

1. Stop capture cleanly. If a write or deletion was interrupted, run the newer recorder on the original store first, verify recovery and stop it cleanly. A successful `--check-store` only confirms the storage location and free space. Older versions can miss pending files or underestimate disk usage.
2. Restore a profile compatible with the older release. It may reject `motion_only`, `retention_hours` or `store_uuid`. Check the camera list, mounted disk, destination and recording limits before starting. If the old version cannot enforce the disk check or motion policy you need, stay on the newer version.
3. Start only the matching older recorder. Verify a new clip from each expected camera plays and appears in the index. Footage missed while recording was stopped cannot be recovered.

Use a local Linux filesystem with atomic no-overwrite renames. Leave the recorder’s private `.kestrel-expiring` directory in place. It holds files while the recorder verifies them before deletion. The recorder preserves disputed files. Look for motion conflicts in `motion_disputes` and unresolved continuous publications in `kestrel_continuous_pending`. Persistent I/O failures can still lose clips waiting in memory.

This is an early build. Test on your cameras before relying on it for coverage. Motion detection can miss activity or react to weather and lighting. Audio recording is unavailable. Optional object labels require local GPU setup and start disabled. A viewer and recorder running together each open a connection per camera.

## Review a Frigate archive

Use a cleanly stopped Frigate database or an offline SQLite backup. Run the import as a user who can read the source. It copies metadata into a separate snapshot and leaves media in place.

```sh
python3 tools/import-frigate.py /path/to/frigate.db /path/to/archive.db
```

Set `archive_db` to that snapshot, `recordings` to the original recordings directory, and optionally `thumbnails` to the clips/thumbs directory. Match the camera IDs and codecs to the archive. IDs must match exactly, including case and leading zeros. Restart Kestrel after refreshing the snapshot.

For thumbnails, use regular files under `<camera ID>/<event ID>.webp`. Kestrel skips links inside the thumbnail directory and images larger than 4 MiB or 4,194,304 pixels. An unavailable thumbnail leaves the event in the list.

If the database names recordings through another absolute path, such as a symlink to your recordings folder, supply both paths at import. You can also use an existing snapshot as the source and write a new one.

```sh
python3 tools/import-frigate.py /path/to/archive.db /path/to/refreshed.db \
  --recordings /mnt/archive --alias /srv/old
```

The alias must still resolve to the same folder during import. Kestrel stores relative paths for existing MP4 files that resolve inside it. Missing files and paths outside the folder are left unchanged. Point `archive_db` at the new snapshot and restart Kestrel.

**Recordings** groups segments by camera in five-minute windows. **Events** shows imported detections with thumbnails and playback around the event. Each list includes up to 5,000 recent items and uses local time. Run `kestrel --sample` to loop an archived clip per camera with no live connections.

## Development

Install the `curl` package for the camera survey and its loopback tests. Both use `/usr/bin/curl`.

Pull requests are welcome. Describe what changed and how you checked it. Keep real footage, credentials, and local configurations out of the repository.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
/usr/bin/python3 tools/demo.py --test-recorder
/usr/bin/python3 tools/demo.py --test-motion
/usr/bin/python3 tools/demo.py --test-zones
/usr/bin/python3 tools/demo.py --test-schedule
/usr/bin/python3 tools/demo.py --test-restart
```

The recording check runs without a display. It verifies all ten camera IDs, codecs, clip durations and finalization after a graceful stop. The motion check uses eight moving and two still sources and verifies that the still sources leave no recordings. The zone check isolates moving pixels to one half of each frame and verifies that saved settings take effect without reconnecting.

The restart check kills its own test recorder after the first motion clips are published. It restarts against the same temporary store and verifies the original checksums, new recordings, SQLite integrity and cleanup of the in-memory buffer.

Run `/usr/bin/python3 -I tools/check_pause.py` after a debug build to exercise Pause and Resume with motion and continuous feeds on a private Xvfb display. The test checks trigger times across a viewer restart, camera settings and the recording index.

For an optional desktop check, run `/usr/bin/python3 tools/check_viewer.py` after a debug build. It creates a disposable Xvfb display and a two-clip sample archive. It checks timeline hover, seeking over a gap and dismissing the Save a copy chooser. See the script for the additional test packages.

[MIT license](LICENSE)
