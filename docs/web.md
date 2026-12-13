# Kestrel in a browser

The optional Rust companion serves a camera wall, motion events and a zone editor at [127.0.0.1:8976](http://127.0.0.1:8976/). Start it on the recorder workstation when needed. No service is installed automatically. The desktop viewer, recorder and browser companion can each run independently.

## Give someone access

Use the same private camera configuration as the recorder. Give each person a separate account and keep all keys outside the repository.

### From the desktop

Press **W** in the viewer or open the recorder panel and choose **Web access**. Choose **New account**, enter a name, then check the cameras that person can use. **Live** grants previews and current activity. **Events** includes downloads. **Zones** allows changes to motion detection and requires Live for the same camera. Every box starts unchecked.

Choose **Create account**. The viewer displays the path of a new private key file. **Open key folder** takes you to the directory beside your configuration, such as `cameras.toml.web-keys/`. Share the key privately. The viewer does not display its contents. Start or restart `kestrel-web` separately to load the new account.

Select an existing account to see its grants. Use **Revoke…** and confirm with **Revoke access** to stop new requests. Revocation leaves key files in place. Remove your saved copy when you no longer need it. To change permissions, revoke and create a new key. The desktop account manager is unavailable in sample mode.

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

An omitted permission grants nothing. A quoted `'*'` expands to the cameras in the configuration when the account is issued. Newly added cameras stay private. Each grant is tied to its camera ID and a digest of its stream URL. Revoke and reissue affected accounts when changing a URL, removing a camera or reusing an ID. The companion refuses startup with a mismatched or outdated profile.

Sign in using the account name and the contents of its key file. Each key is a reusable secret. Transfer it privately and keep it out of URLs, screenshots, shell arguments and logs. Access profiles live in a private directory beside the camera configuration, such as `cameras.toml.web-access/`. Profiles store key digests. Keep the actual key separately. Use **Sign out** on shared computers. Sessions expire after eight hours and end on server restart. Each account can use two to eight sessions depending on the number of accounts. Signing in at the limit replaces that account’s oldest session. The companion allows four active video transfers in total. With multiple accounts, each can use up to two transfers at a time.

Restart just the companion after adding accounts. To revoke one, use the command below. New requests from that account are rejected. Playback already in progress may have buffered data. Revocation cannot recall a downloaded clip. Remove saved copies of the retired key.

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

- Click a tile to focus it. Scroll to zoom, click the magnification to reset and use **Back** or **Esc** to return. The full-screen control is available where the browser supports it.
- On a wall taller than the screen, use **Shift + wheel**, the paging buttons or touch scrolling to reach the other cameras.
- Open **Events** from a focused camera with event access or press **E**. The up and down arrows move between events and the left and right arrows change clips. **Live** or **Esc** returns to your camera and zoom. Exit browser full screen first if needed.
- Choose the clock beside Refresh to **Jump to time**. Use the local time of the device running the browser. If a clock change repeats an hour, select its UTC offset. Kestrel looks 30 minutes before and after the requested time and pauses at the closest available footage. Switch cameras to check that same moment elsewhere. **Latest** returns to the newest events.
- For an event with multiple clips, drag the timeline to any recorded moment. Amber marks show gaps. Release to seek. With the timeline focused, use the arrow keys for one second, **Page Up** and **Page Down** for ten seconds or **Home** and **End** for either end. Playback skips gaps and avoids replaying overlaps.
- While watching or paused, scroll over the recording or use **+** and **−** to zoom. Drag the picture to pan and click the magnification or press **0** to see the full frame again. Zoom follows you between clips in the same event. Some browsers show the full picture in their native full-screen player and restore your zoom on exit. Downloads always contain the original frame.
- Turn on **Motion** to highlight current recorder activity, then choose which cameras should light up. The choices reset when you reload the page or sign out. Continuous mode labels this control **Recorder**. It produces no external notifications.
- With zone permission, focus a camera to edit the full frame. **Motion test** checks the draft against recent movement using the recorder’s detection threshold. Only counts and the result go to the browser. Saving affects detection on the running motion recorder. If another editor has saved a change, reload the zones and redraw the pending edits.
- Tap an existing rectangle to select it, then drag to move it or pull a corner to resize. **Edit** cycles through overlapping rectangles. **Delete** removes the selection and **Undo** reverses the last change. With the drawing area selected, use the arrow keys to move, **Shift + arrows** to resize and **Page Up** or **Page Down** to select a different rectangle.
- Each request lists up to 50 events and 512 clips for the selected camera. **Latest** shows up to the final hour of each event. **Jump to time** gives priority to events and clips near your chosen moment. Use the desktop viewer for the full event. Browser access is limited to motion clips recorded from the granted stream URL. Earlier builds did not store that association. Their clips remain available on the desktop.

The browser displays JPEG previews up to 960 pixels per side, typically one update per second on the grid and four when focused. The first viewer of a camera opens a separate RTSP stream. Other web clients share it. The decoder stops after about ten idle seconds. Cameras with limited connection slots may need a smaller live grant.

Playback first tries the original MP4. If the browser cannot decode it, Kestrel can produce an H.264 copy in memory, one conversion at a time. Input clips are limited to 30 seconds and 128 MiB for conversion, and the output limit is 16 MiB. Hardware codecs are preferred when available. A small cache supports seeking. **Download** keeps the original file. Nothing is transcoded in the recording store.

For offline practice, run `kestrel-web --sample` with an imported archive and issued accounts. This mode uses archived previews and events. Camera connections, recorder status and zone edits are disabled.
