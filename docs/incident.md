# Incident exports

Open **Bookmarks** from **Events** or **Recordings**. Choose **Export incident** for the current selection or a saved bookmark. If its camera has been removed, the saved range still opens. Select the current cameras you want to include.

Choose one or more cameras, a start and end within a 24-hour span, and a local folder. Kestrel finds the recordings that overlap the window and creates a private folder named for the start time in UTC. It can use the Kestrel recorder or an imported archive. The recorder can continue running while you export.

Use **Hide and finish in background** or **Esc** to keep the export running while you work. Closing **Bookmarks** also leaves the export running. Choose **Export incident** again to bring back the progress window. Kestrel shows the result when the job finishes. Choose **Cancel export** to stop the job.

**The numbered files are complete originals.** The first and last clips can include footage before or after the selected window. Original metadata and any other tracks in those files are preserved. Review the contents before sharing any part of an incident.

## Review the result

Open **index.html** in a local browser. Keep the whole folder together. The page works offline.

- **Play incident** starts the chronological review. Use **Previous**, **Next** or a camera clip to jump between excerpts. A button labeled **Overlapping original** plays the entire recording from its first frame, including any footage outside the selected window. Simultaneous views play in sequence. If the browser cannot play an original during **Play incident**, the player identifies the file and tries the next excerpt. Selecting a clip directly keeps it selected even if it cannot play. The camera selector filters the clip list.
- **Recording coverage** shows the indexed times for each selected camera. Expand a camera to see gaps. A camera with no accessible clips has a gap for the whole window.
- **MP4** beside a clip saves the complete original or opens it in a new tab. If the video opens, use the browser’s save command to keep a copy. Overlapping originals are available even when their entire time range is already in another clip.
- **Review video** opens the optional silent H.264 compilation. It uses a 960 × 540 frame, samples up to ten pictures per second and labels each excerpt with its camera ID and start in UTC. It skips gaps and repeated coverage of the same camera. The final sampled picture of each excerpt displays for one tenth of a second. Playback duration differs from the elapsed wall-clock time.
- **Manifest and checksums** opens `manifest.json`. It includes the selected range, per-camera coverage and gaps, original recording times, excerpt boundaries, playback order, file sizes and SHA-256 checksums. When a compilation is available, each chapter maps back to a numbered original with the first and last source frame times.

On Ubuntu and Linux Mint, install `gstreamer1.0-x` for the caption renderer. Run `gst-inspect-1.0 textoverlay` to check that the plugin is available.

The review video checks the codec of each original, so the same camera can switch between H.264 and H.265. The camera profile supplies the square-pixel correction and a fallback when metadata is inconclusive. If a source cannot be decoded, required plugins are missing, or a selection contains no frame from a required excerpt, the player uses original files instead. The optional video also needs a destination that supports unnamed temporary files. Kestrel gives the video a name only after it finishes encoding and verifies the file. The manifest records why the compilation is missing. Some browsers need a desktop player for H.265 originals.

## Selection and storage

Times include the selected start and exclude the end. Recordings touching only the outside of either boundary are excluded. Adjacent or overlapping intervals on one camera are combined for coverage. Missing or inaccessible files cannot establish coverage. An indexed interval does not guarantee that every frame was recorded or decoded.

The exporter accepts up to 100,000 matching index rows and camera IDs up to 128 characters. Choose fewer cameras or a shorter interval for especially large archives. Duplicate rows for the same camera, time and file produce one original. Conflicting assignments of one file to different cameras or intervals stop the export.

Kestrel checks that the recording folder and catalog match your selection before starting the export and again before publishing. If either changes, refresh playback or reopen Bookmarks and choose the range again. For ordinary imported SQLite tables, it uses the original row number to find each recording and verifies its camera, path, times and file identity. If a row moves, Kestrel checks the exact recording details again. For views, `WITHOUT ROWID` tables and tables with a custom `_rowid_` column, Kestrel verifies the selected recordings together on each pass. A catalog update triggers a fresh check.

Use a writable local folder that supports private permissions, outside the archive and configuration folders. Symbolic links are rejected. Kestrel stages all files privately, respects the recorder's free-space reserve and checks the source identities again before publishing the folder. Existing exports are never replaced. Cancel while the export is running to discard the partial copy. A cleanup warning means you should check the destination for a remaining partial folder.

Exports do not change the archive or protect recordings from the recorder's expiry policy. If a source is retired or replaced during the copy, refresh the archive and retry. The export folder and its contents are independent of the original store.
