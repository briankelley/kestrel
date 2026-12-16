# Camera controls

Press **I** on the live wall, choose **Device** beside a camera, then **Camera controls**. Kestrel opens **Image** first. The temporary full-frame preview starts only after a settings page loads successfully. If Image is unavailable, try **Video** or **Motion**. A camera can lack Image controls while its RTSP stream works normally. The wall keeps its zoom and layout. **Close** or **Esc** returns to the wall.

## Edit a page

- **Image** offers brightness, contrast, saturation, sharpness, exposure, shutter, gain, day and night switching, Smart IR, dynamic range, white balance and noise reduction where supported. Scroll the controls beside the preview to see the full list. Smart IR adjusts overexposure suppression. Direct lamp control is separate and unavailable here.
- **Video** offers supported resolution pairs, H.264 or H.265 encoding, frame rate, rate control, bitrate, quality and keyframe interval. Use **CBR** for constant bitrate or **VBR limit** for the variable bitrate ceiling. The camera may ignore a setting that belongs to an inactive mode.
- **Motion** edits the camera’s built-in detector, sensitivity, highlight setting and grid. Kestrel’s recording triggers and zones stay separate. To edit those, right-click a tile on the live wall.

Controls depend on the camera’s reported settings and capabilities. A field with a single option that matches its current value is read-only. When a camera reports its current settings but stops advertising controls, **Reload** still shows recognized values as read-only. Check these after an interrupted save before attempting another change.

**Reset edits** restores the values read when you opened the page. **Reload** fetches them again. Switching pages or closing asks before discarding unsaved changes.

## Draw a camera motion grid

Green cells mark the area the camera watches. Wait for the live preview, choose **Watch**, then click a cell or drag a rectangle. Choose **Erase** or drag with the right mouse button to remove cells. The grid follows the visible picture, excluding letterbox bars.

- **All** selects every cell. **Clear** empties the grid. **Undo** reverses the most recent grid operation.
- For keyboard editing, focus the grid, use the arrow keys to move and press **Space** to toggle a cell.
- Turn on **Motion detection** if the camera should use the grid. Existing camera schedules and notification links remain under the camera’s control.

A preview requires an available stream connection. If the camera refuses another connection, close an unused viewer and choose **Reload**. Drawing stays disabled without a live picture. Some firmware uses regions or proprietary layouts that cannot be edited as a grid.

If the camera reports a grid but withholds editing or the live picture is unavailable, a read-only map shows the last layout reported by the camera. Unsaved edits stay separate. If the picture changes shape or disappears during a drag, wait for the live grid and draw the rectangle again.

## Apply and verify

The preview shows what the camera currently sends. Moving controls only changes a draft. Choose **Apply…**, check the camera name and changes, then **Apply to camera**. This changes the device for everyone using it.

**Apply only as the sole administrator while the camera stays at this address.** Close other camera editors and pause any automated changes. Kestrel reserves the camera address across local Kestrel processes in the same Linux network namespace during a save. Other software, older versions and other computers can still write. The camera receives a whole page, so an intervening edit can be lost.

Kestrel checks the serial number just before sending the page and includes an HTTP `If-Match` condition when the camera supplies a usable strong ETag. Firmware can omit or ignore this condition. The device serial check and the write are separate requests. Replacing or reassigning the device between them can direct the change to the replacement. If you cannot keep the device and editor stable, cancel the change.

Kestrel holds a shared profile lock during the last identity check and the write. If Camera setup reports a busy profile, wait for Apply to finish before saving again. External editors can ignore that lock. Keep the profile unchanged until the result arrives.

Before writing, Kestrel checks the local camera entry, the device identity and the current settings and capabilities. If they have changed, reload and review the new values. Kestrel preserves unknown XML fields, submits only the selected page, then reads the camera again to check the requested changes. Kestrel can verify a value even if the camera no longer offers it for editing. For example, a camera may report H265 after you select H.265.

**One Apply can reach the camera twice.** If the camera keeps its Digest login connection open and then closes it without replying to the settings request, curl can resend the entire page, including any `If-Match` condition. The first write may have taken effect even if the second reports a stale revision or denies the change. If the reply is a rejection, missing, truncated or unreadable, or the camera returns an ambiguous HTTP error, Kestrel tries to read the same camera again. A refreshed page shows what the camera now reports, and the save stays unconfirmed. Check those settings and any recording warning before trying again. If the page is unavailable, choose **Reload**. Kestrel does not roll back camera changes.

Even a frame rate change can switch the encoding on some devices. If Kestrel cannot confirm the encoding after a Video change, it stops the preview. Reload **Video** before using the preview on another page. A successful Image or Motion refresh cannot confirm the encoding.

If the camera accepts a change but reports different values, Kestrel shows the settings it read back and flags the mismatch. Check the actual codec, keyframe interval and motion grid before applying more changes.

**Refresh details** updates the separate [device survey](devices.md) when you want a new snapshot.

### Closing while a save is pending

**Close** or **Esc** returns to the wall while the save continues. Use **Ctrl+Q** to quit Kestrel. If the save is still pending after five seconds, **Exit viewer** cancels a change that is still being checked. If sending has already started, Kestrel closes the window and allows up to 24 seconds in the background for the request and readback to finish.

A camera can still process an earlier request after a timeout or forced exit. A quick reload can show the old settings before the change takes effect. Keep the device at the same address, wait for it to finish processing and verify its settings before editing again.

## Changing video settings

**A stream change can interrupt live viewing and recording.** Camera readback only checks the device settings. Kestrel leaves the running recorder and local profile alone.

1. For an encoding change, save the same codec in **Camera setup**. Restart the recorder and viewer using that profile.
2. Restart any [web companion](web.md), including an independently launched `kestrel-web`. A changed profile invalidates [Away](away.md) access. Relaunch Away and pair again if you use it.
3. Check the live tile and any web preview. For motion recording, trigger an event. Wait for a new clip to finish and verify playback. Check an older clip as well.

The keyframe interval is a frame count. Divide it by the frame rate to get seconds between keyframes. At 15 fps, 30 frames gives two seconds. Kestrel warns when an edited pair exceeds the ten-second recording target or timing information is unavailable. It rejects edits to these fields that would put keyframes 30 seconds or more apart, allowing two groups of frames within the recorder’s 60-second timeout. Kestrel checks the reported timing after any Video edit and on each **Reload**, including when the page is read-only. Firmware may change the timing along with another setting. Actual frame rates can fall below the configured maximum. If live video works but clips stop finishing, restore a shorter interval and verify a fresh clip. Restarting alone leaves the camera setting unchanged.

When the camera reports an unsafe interval after a save, check the refreshed Video page. Kestrel offers a replacement field only when the camera advertises a usable range or list of choices. If the current interval falls outside those limits, the field starts empty beside the reported value. Enter or select an allowed interval, then choose **Apply…**. Clearing the entry keeps the reported value.

If there is no replacement field, choose **Reload** when the camera can report its capabilities again, or change the interval in the camera’s own settings. Verify that a new clip finishes and plays back.

## Compatibility and privacy

Use a supported ISAPI stream such as `/Streaming/Channels/101` on a private IPv4 address. The configured stream login must have access to the camera settings. Kestrel needs `/usr/bin/curl`, HTTP Digest support, a device serial number and a usable settings document. Editing also requires a matching capability document. Camera controls start with certificate-verified HTTPS on port 443 for all reads, changes and readback. The preview uses the configured RTSP or RTSPS stream. Allowing plain RTSP in the profile does not authorize HTTP settings access.

Controls opened from **Settings** require verified HTTPS for every ISAPI request. The preview can still use plain RTSP if the profile allows it. Check the camera’s HTTPS service and the desktop certificate trust store if a connection fails. For missing credentials, edit the top-level `username` and `password` fields of the private camera profile and restart Kestrel.

**Legacy cameras in Devices only.** If the HTTPS connection fails for a camera with a plain RTSP stream, check the certificate and camera service first. On an isolated camera network, **Use legacy HTTP…** lets you explicitly allow HTTP on port 80 for this editor. HTTP Digest does not authenticate the camera or protect the contents. Others on the network could read or alter settings and fake a successful save. Kestrel keeps a warning visible and requires **Apply over HTTP** for each write. Closing the editor clears the exception. There is no automatic fallback or HTTP option for RTSPS cameras.

Camera settings and credentials stay out of command arguments. The editor keeps the documents and grid in memory. It follows no redirects and supplies no camera settings to the browser. The [ISAPI motion layout](https://vcentri.com/load/131/teach/1_01bcb27c9c5b05dc9d2d8e5ff801cf9b9b4e965a.pdf#page=170) uses a hexadecimal bitmap with byte-aligned rows. Kestrel preserves padding bits when editing it.
