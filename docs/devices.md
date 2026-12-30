# Device details

Press **I** to see the stream that Kestrel is displaying. Choose **Device** next to a camera to see its last imported survey. **Streams** returns to live measurements. **Esc** closes the panel.

Kestrel compares the survey with the video already playing on the wall. If the frame size or codec differs, the **Device** card shows the current format and identifies the difference. It updates while the panel is open, using the decoded frame dimensions before zoom, resizing or pixel aspect correction.

**Live format unavailable** means the viewer has no current video measurement. Check **Streams** for the connection status.

Surveys are optional, dated, local snapshots. A camera's own motion detector can be off while Kestrel is still recording motion. Right-click the camera on the wall to edit Kestrel's zones against live video. Importing a survey never contacts the camera or changes its settings.

## Import a survey

Use a private file outside the checkout. Copy only the fields below from a trusted observation. Keep account details, addresses, serial numbers, camera exports, images and motion masks out of the file.

```json
{
  "observed_at": 1700000000,
  "model": "CAM-2",
  "firmware": "V1.2.3",
  "width": 1920,
  "height": 1080,
  "codec": "h264",
  "motion": { "enabled": false, "columns": 16, "rows": 12, "sensitivity": 50 },
  "image": ["Color", "Exposure", "WhiteBalance", "WDR"]
}
```

Use the camera ID in your configuration. This command exits after saving, even on a machine without a desktop.

```sh
chmod 600 ~/gate.device.json
kestrel --import-device gate ~/gate.device.json
# Or specify a configuration
kestrel /path/to/cameras.toml --import-device gate ~/gate.device.json
```

Close and reopen **Cameras** to refresh the list. **Device** appears only for a valid survey of that stream. Sample mode and the browser never display these files.

## Format and storage

- Use Unix seconds for `observed_at`, with a positive value no later than the current time. A different snapshot must be newer than the existing one.
- The model can contain uppercase ASCII letters, digits, hyphens and balanced parentheses. Use digits separated by dots for the version, with an optional uppercase V. A bare IP address is rejected. Each string can have up to 32 characters.
- Video width and height are in pixels, from 1 to 16384. Use `h264` or `h265`.
- Use `null` for an unknown motion configuration or unknown sensitivity. Grid dimensions range from 1 to 256, with sensitivity from 0 to 100.
- Use an empty array if image controls are unknown. The accepted names are `Color`, `Exposure`, `Shutter`, `Gain`, `Sharpness`, `WhiteBalance`, `IrcutFilter`, `WDR`, `BLC`, `HLC`, `NoiseReduce`, `ImageFlip`, `DigitalZoom`, `LensDistortionCorrection`, `Dehaze`, `PowerLineFrequency`, `Corridor` and `Scene`. Include each at most once.

Use a private regular file that you own, no larger than 16 KiB. Do not use additional hard links or symlinks anywhere in the path. Snapshots are saved under `$XDG_STATE_HOME/kestrel/devices`, normally `~/.local/state/kestrel/devices`. Each filename uses a digest of the resolved config path, camera ID and stream identity. Changing any of those leaves the old snapshot on disk and hides it from the new stream.
