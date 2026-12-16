# Camera recording

Choose a private recording folder and a default capture mode in **Recording setup**. In **Camera recording**, each camera can follow that default or have its own settings.

| Capture | What the recorder keeps |
| --- | --- |
| Default | The folder's capture and expiry settings. Motion defaults use 5 seconds before and 10 seconds after a trigger. |
| Motion | Whole MP4 clips overlapping a trigger window. Set 0–30 seconds before motion and 0–300 seconds after. |
| Continuous | All completed clips from the camera, including quiet periods. Motion controls are disabled for this camera. |

The recorder uses one connection per camera. A longer pre-trigger window needs more temporary memory. The encoder's keyframe spacing and fragment boundaries can give you extra seconds. No recording exists for time before a camera connects or while the stream is down.

Check **Delete** and set 1–8760 whole hours to expire eligible clips automatically. Leave it clear to keep clips without a deadline. Changing between Motion and Continuous clears the deletion choice. Choosing Default restores the folder policy. Review the folder path and confirm any newly enabled or shorter deletion period before saving. Kestrel checks the folder again at save time and records its identity in the same update. If a different folder later occupies that path, the recorder refuses to start.

**Save for next start** updates only the private camera file. You can reopen the editor to revise pending changes. Restart the existing recorder separately, then reopen the viewer and restart the web companion if used. Allow the old recorder to finish writing before starting it again. Closing the viewer leaves the recorder running. An active recorder keeps its old policy, including existing deletion deadlines, until it stops.

## Editing the file directly

Before adding a deadline by hand, make sure the profile has a top-level `store_identity` saved by Kestrel for the intended folder. A filesystem `store_uuid` alone cannot distinguish folders on the same disk. If the identity is missing, set the first deadline in **Camera recording** and confirm the folder there. Never copy an identity from another archive.

These top-level tables can follow the last `[[camera]]` section. Use the camera ID, independent of its display name.

```toml
[recording.gate]
mode = "motion"
pre_trigger_seconds = 8
post_trigger_seconds = 25
retention_hours = 72

[recording.garage]
mode = "continuous"
retention_hours = 48
```

An override replaces the entire default policy for that camera. Omitting `retention_hours` inside an override disables expiry even if the folder expires motion clips. Omitting the buffer values uses 5 and 10 seconds. Remove the override table to follow the folder default. Unrecognized camera IDs, invalid modes, unknown keys and out-of-range numbers prevent the recorder from starting.

## Expiry and storage

- Age is measured from the clip's end time. The recorder processes expired clips in batches. A clip can remain longer than its configured period.
- An override expires only media from the selected mode and camera ID. Switching capture modes leaves recordings of the other kind in place. Switching back with a deadline can make those older clips eligible immediately.
- Continuous expiry applies only to clips published with a verified identity by this version or newer. Legacy continuous files, imported media, protected clips and disputed files are preserved. A deletion that was already committed to the recovery journal can finish at the next start.
- A malformed continuous expiry entry or an unreadable clip is held for inspection. Other eligible clips can still expire. Fixing a read error can let a pending deletion finish on a later check. Check the disk if the recorder reports read failures. Losing the recording folder, catalog or ability to sync the folder still stops capture.
- If a protected bookmark overlaps an interrupted deletion, startup can restore the original to its indexed name after verifying its identity and contents. Kestrel never replaces an occupied name. A restored motion clip follows the current expiry policy after release. A continuous clip keeps its earlier deletion request until you release it.
- A motion buffer running out of free space pauses capture across the profile, including continuous cameras. The recorder discards the affected partial clip and keeps serving local controls. Free enough space to leave 257 MiB available on the runtime filesystem before capture can resume.
- With any camera override present, removed camera IDs have no automatic expiry. Removing the final override restores the original global motion policy, including its handling of older motion recordings for removed cameras.
- The storage budget applies to the entire recorder. Protected and retained files use space. The recorder expires eligible clips and checks space again. If cleanup cannot free enough space, capture can pause or stop. A paused recorder resumes after it verifies enough space is available. If the recorder stops, free space before restarting it. Allow room for the bitrate and duration of each continuous feed.

## Local check

Install the [test dependencies](../README.md#try-it-without-cameras). The fixture needs at least 257 MiB free in `/dev/shm` plus room for the active motion buffers.

Build the debug binaries, then run `/usr/bin/python3 tools/check_mixed.py`. The fixture creates disposable H.264 and H.265 sources on loopback. It checks that one quiet continuous camera produces clips while another quiet motion camera produces none, verifies recorded identities, and decodes every saved file.
