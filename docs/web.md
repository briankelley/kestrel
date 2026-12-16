# Kestrel in a browser

The optional Rust companion serves a camera wall, motion events and a zone editor at [127.0.0.1:8976](http://127.0.0.1:8976/). Start it on the recorder workstation when needed. No service is installed automatically. The desktop viewer, recorder and browser companion can each run independently.

For a single viewing session over your own SSH connection, choose [Away with PuTTY or OpenSSH](away.md). The temporary viewer uses a one-use key and leaves permanent accounts alone.

## Give someone access

Use the same private camera configuration as the recorder. Give each person a separate account and keep all keys outside the repository.

### From the desktop

Press **W** in the viewer or open the recorder panel and choose **Web access**. Choose **New account**, enter a name, then check the cameras that person can use. **Live** grants previews and current activity. **Events** includes downloads. **Zones** allows changes to motion detection and requires Live for the same camera. Every box starts unchecked.

Choose **Create account**. The viewer displays the path of a new private key file. **Open key folder** takes you to the directory beside your configuration, such as `cameras.toml.web-keys/`. Share the key privately. The viewer does not display its contents. A running companion usually picks up new keys within a second.

If Kestrel times out while verifying a new key, the account stays unchanged. An unused key file may remain. Keep it private, check the destination and retry with a new filename.

Choose **Start local web** to make the companion available on this computer. Copy the address shown into a browser. You can close the Web access panel and keep watching the wall. **Stop local web** or quitting the viewer ends that browser session for everyone using it. The companion stays off the next time the viewer opens. Starting or stopping it leaves the recorder alone.

The viewer uses the `kestrel-web` program installed beside it. If an account changed, refresh the list and review the permissions before starting. Reopen the viewer after camera changes. If another program uses port 8976, the viewer leaves it alone. Use a terminal to run the companion independently or to choose another port.

Select an existing account, choose **Edit permissions** and change the checked cameras. **Save with new key** replaces the permissions and issues a fresh key. Give the new key to that person privately. The old key and existing sessions can no longer make requests. **Cancel** or **Esc** discards the edit. If someone else changed the account, refresh before trying again.

To remove all permissions, use **Revoke…** and confirm with **Revoke access**. Revocation and permission changes leave previous key files in place. Remove saved copies when you no longer need them. Previously downloaded or buffered video remains accessible. A stale account whose cameras have changed must be revoked and recreated. The desktop account manager is unavailable in sample mode.

### From a terminal

In these examples, `gate` and `garage` are camera IDs. Replace them with the IDs from your configuration.

```sh
install -d -m 700 "$HOME/.config/kestrel/keys"
kestrel-web --issue guest --live gate \
  --key-out "$HOME/.config/kestrel/keys/guest.key"
kestrel-web --issue operator --live '*' --events gate,garage --zones gate \
  --key-out "$HOME/.config/kestrel/keys/operator.key"
kestrel-web
```

If your camera file is in a different location, pass it as the first argument to **every** command. Use the original absolute path without symbolic links or `..` for revocation. This prevents removing an account from a different configuration after a link changes. If the companion detects that its launch path has moved or disappeared, it refuses further access until restarted. For a foreground test without installing, use `target/release/kestrel-web` after `cargo build --locked --release`.

| Option | Grants |
| --- | --- |
| `--live` | On-demand previews and current recorder activity for those cameras |
| `--events` | Review and download motion clips for those cameras |
| `--zones` | Change Kestrel motion zones and sensitivity for cameras also granted live access |

An omitted permission grants nothing. A quoted `'*'` expands to the cameras in the configuration when the account is issued. Newly added cameras stay private. Each grant is tied to its camera ID and a digest of its stream URL. Revoke and reissue affected accounts when changing a URL, removing a camera or reusing an ID. **Restart the companion after editing the camera configuration.**

The regular companion requires at least one valid account to start. It checks the complete set of grants before accepting new keys. If an account file is damaged, the access directory moves or the camera configuration no longer matches, correct the files and restart the companion. If the companion reports that account notifications are unavailable, restart it to load new keys. Revocation still takes effect on the next request. Restoring an old account file cannot revive its sessions. Create a fresh key instead.

Sign in using the account name and the contents of its key file. Each key is a reusable secret. Transfer it privately and keep it out of URLs, screenshots, shell arguments and logs. Access profiles live in a private directory beside the camera configuration, such as `cameras.toml.web-access/`. Profiles store key digests. Keep the actual key separately. Use **Sign out** on shared computers. Sessions expire after eight hours and end on server restart.

Each of up to 64 accounts can use two to eight sessions. Signing in at the limit replaces that account’s oldest session. If adding accounts lowers the limit, the oldest excess sessions end first. The companion allows four active video transfers in total. With multiple accounts, each can start up to two transfers at a time. Existing transfers keep their slots until they finish. Archive reads have a separate four-slot limit with the same split. Restart the companion after 4,096 distinct keys to clear its history of retired keys.

Keep watching in the tab you signed into. Kestrel keeps a second sign-in check in that tab’s session storage. If the browser disables storage, refreshing can require another sign-in. Each browser session receives different playback links for the same video. Keep those links private. Up to eight tabs sharing a login can browse imported events independently. Opening more may require an older tab to return to **Latest**.

When another tab signs in, Kestrel covers the pictures and checks whether your current sign-in still works. If the account or access changed, sign in again. Signing out also clears duplicate tabs that share that login. A visible tab checks access about every 20 seconds, even on a paused event or comparison. It hides pictures when you switch away or a check fails. On return it verifies access before showing them again.

If Kestrel cannot verify access when you first open or reload the page, choose **Retry** after reconnecting or **Sign out** to end the session. During playback you can also wait for an automatic retry. Playback resumes paused. Close all tabs on shared machines.

To revoke an account, use the command below. If you supplied a config path, use the original concrete path for revocation even if the config file is now missing. New requests from that account are rejected. Playback already in progress may have buffered data. Revocation cannot recall a downloaded clip. Remove saved copies of the retired key.

```sh
kestrel-web --revoke guest
```

## Watch from another computer

The listener uses IPv4 loopback only. Use a trusted client with existing SSH access to the workstation. Forward the same port at both ends so the browser's Host and Origin match what Kestrel expects.

```sh
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:8976:127.0.0.1:8976 user@workstation
```

Leave that session open and visit [127.0.0.1:8976](http://127.0.0.1:8976/) on the client. Ctrl+C closes the tunnel. For another port, start the companion with `--port` and use that number throughout. Keep HTTP local to the endpoints. Do not expose the port through a router or a public proxy. Use a dedicated browser profile on a trusted machine. Cookies on a host can be sent to other ports on that host.

## Use the wall

- Click or tap a tile to focus it. Scroll to zoom on the wall or in focus. On a phone, pinch the focused picture to zoom. Drag a magnified picture to pan, or press **Shift + arrows** in focus. Click the magnification or press **0** in focus to reset. Click the picture again, choose **Back** or press **Esc** to return. In full screen choose **Exit full screen** or press **Esc** first. Small screens show **Exit**.
- On a wall taller than the screen, use **Shift + wheel**, the paging buttons or touch scrolling to reach the other cameras.
- Open **Events** from a focused camera with event access or press **E**. The up and down arrows move between events and the left and right arrows change clips. **Live** or **Esc** returns to your camera and zoom. Exit browser full screen first if needed.
- Choose **Older events** below the list or **Newer events** above it. The up and down arrows also cross page boundaries. Tab stops once on the selected event. **Refresh** checks the current page and tries to keep your clip and playhead if new events push it off the list. **Latest** returns to the newest events.
- With event access to two or more cameras, choose **Compare** or press **C** to pause and see both full frames. On a phone, look for the split-panel icon. Pick the second camera or use the arrows. A gap stays blank. **Open event** follows the second camera at that instant. **Back to event** or **Esc** returns to the paused original with its zoom. The comparison uses recording timestamps, so differences in camera clocks and stream delays can still matter.
- Choose the clock beside Refresh to **Jump to time**. Use the local time of the device running the browser. If a clock change repeats an hour, select its UTC offset. Kestrel looks 30 minutes before and after the requested time and pauses at the closest available footage. Switch cameras to check that same moment elsewhere. Even in a gap, you can choose **Older events** or **Newer events** to leave the time search and browse either side.
- Use the playback speed menu or **[** and **]** to slow down or speed up. **Backspace** returns to 1×. Signing out resets the speed.
- For an event with multiple clips, drag the timeline to any recorded moment. Amber marks show gaps. Release to seek. With the timeline focused, use the arrow keys for one second, **Page Up** and **Page Down** for ten seconds or **Home** and **End** for either end. Playback skips gaps and avoids replaying overlaps.
- On Kestrel recordings with detector times, blue lines below the timeline show motion. Choose **Motion** to jump to the next burst or use the arrow beside it to go back. **Shift + Left / Right** also moves between bursts and wraps at either end. Hits up to one second apart share a mark unless there’s a recording gap. Older recordings and imports have no marks. The browser omits marks for any individual clip with more than 32 separate bursts.
- While watching or paused, scroll over the recording or use **+** and **−** to zoom. Drag the picture to pan and click the magnification or press **0** to see the full frame again. Zoom follows you between clips in the same event. Some browsers show the full picture in their native full-screen player and restore your zoom on exit. Downloads always contain the original frame.
- Turn on **Motion** for live alerts. Use the sliders button beside it to choose cameras. Continuous recording shows **Recorder** instead, with connection status only.
- Cameras with separate day and night settings use the desktop zone editor. The browser keeps both rules intact, including when a schedule changes while a browser draft is open.
- With zone permission, focus a camera to edit the full frame. **Motion test** checks the draft against recent movement using the recorder’s detection threshold. Only counts and the result go to the browser. Saving affects detection on the running motion recorder. If another editor saves first, **Reload zones** replaces your draft once the new settings arrive. Reapply your edits before saving.
- To add a zone with the keyboard, choose **Watch** or **Ignore** and press **Enter** or **Space** on the picture. The new rectangle starts in the center. **Esc** finishes the selection.
- Tap an existing rectangle to select it, then drag to move it or pull a corner to resize. If the picture shifts during a drag, Kestrel cancels that drag and keeps your earlier changes. **Edit** cycles through overlapping rectangles. **Delete** removes the selection. **Undo** reverses one rectangle change or sensitivity adjustment. With the drawing area selected, use the arrow keys to move, **Shift + arrows** to resize and **Page Up** or **Page Down** to select a different rectangle.
- Each request lists up to 50 events and 512 clips for the selected camera. Browsing shows up to the final hour of each event. If the hour spans multiple pages, **Older events** and **Newer events** also move between parts of that event. **Jump to time** gives priority to events and clips near your chosen moment. Use the desktop viewer for the full event. Browser access is limited to motion clips recorded from the granted stream URL. Earlier builds did not store that association. Their clips remain available on the desktop.
- If a search takes too long or too many indexed files are unavailable, the browser reports a failed request. Check the recording disk and try again. A failed search cannot establish whether video exists for that time.

### Live alerts

The motion bar lists selected cameras with motion in the last eight seconds, including cameras outside the visible grid. Tap a name to go straight to its live picture. Swipe across the names when several cameras trigger together. The same bar works while watching one camera in full screen. Uncheck **Show motion bar** to keep just the tile highlights.

The speaker starts muted. Tap it to hear a short chime when a quiet camera detects motion. The tab plays at most one chime every 15 seconds, even when multiple cameras trigger. Returning from an outage shows current alerts silently. Leaving the wall, hiding the tab or closing the bar turns sound off. Alerts stay in this tab and require live permission. They never change the recorder's detection settings. Reloading or signing out resets the choices.

### Data saver

On a slow or metered connection, choose **Data saver** below the grid. On small screens look for the down arrow with signal bars. Tap again to restore normal previews. Reloading or signing out resets this choice.

| View | Normal | Data saver |
| --- | --- | --- |
| Grid | Once a second | Every three seconds |
| One camera | Four times a second | Once a second |
| Zone editor | Four times a second | Four times a second |

These are target refresh rates for connected cameras. Data saver requests JPEG previews up to 512 pixels per side. Zoom or edit zones to request more detail, up to 960 pixels per side. Motion updates, event playback and downloads are unchanged.

By default, small tiles use compact previews and larger tiles and focused cameras use detailed previews. Identical pictures can reuse the previous image while Kestrel checks for a fresh frame. On a scrolling wall the connection count covers the cameras in view. The first viewer of a camera opens a separate RTSP stream. Other web clients share it. The decoder stops after about ten idle seconds. Cameras with limited connection slots may need a smaller live grant.

### Recorded video

When the profile has a recording store, **Live** previews wait for the matching recorder to report that camera is watching for motion or recording. If that camera stalls, reconnects, rejects the login or loses recorder status, Kestrel closes its browser stream and waits at least ten seconds before another attempt. Stopping the recorder or pausing capture also pauses the affected previews. Other healthy cameras keep streaming.

For these profiles each active camera has its own preview process. The companion checks the recorder again before every new camera connection. If a preview stops responding for eight seconds, the companion stops that process and waits for it to exit before allowing another attempt. An unknown result can delay reconnecting for five minutes to avoid repeated login failures. Other browser sessions and the recorder stay open. Each active camera can use its own GPU context. A camera may take longer to free a connection at its end.

Muting alerts has no effect. The check gives recording priority during recovery, but a camera that evicts its existing connection when another opens can still interrupt capture. Leave Live off for cameras with no spare connection. Profiles without a recording store do not require a recorder.

Playback first tries the original MP4. If the browser cannot decode it, Kestrel can produce an H.264 copy in memory, one conversion at a time. Input clips are limited to 30 seconds and 128 MiB for conversion, and the output limit is 16 MiB. Hardware codecs are preferred when available. A small cache supports seeking. **Download** keeps the original file. Nothing is transcoded in the recording store.

For offline practice, run `kestrel-web --sample` with an imported archive and issued accounts. This mode uses archived previews and events. For imported footage, **Compare** and **Open event** follow the player across the full browser date range. The **Jump to time** picker accepts local times that fall between January 1, 1970 at 00:00:00 UTC and December 31, 9999 at 23:59:59 UTC, inclusive. The first and last local times depend on your device’s time zone. Camera connections, recorder status and zone edits are disabled.

At startup the companion copies one preview clip per camera into private, read-only memory. It checks cameras in profile order and allows up to 128 MiB per clip and 256 MiB in total. A clip that changes during copying or exceeds the remaining space leaves that preview unavailable. Events remain available with the appropriate permission. Restart sample mode to pick up changes to the preview clips.
