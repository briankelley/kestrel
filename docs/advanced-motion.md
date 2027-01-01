# Tune motion for a camera

Open **Motion zones** on a focused camera, or press **Z** while reviewing a recording to try the same controls against an event. The editor uses the full picture. A draft has no effect on the recorder until you choose **Save zones** or press **Ctrl+S**. Sample mode is for practice.

## Give an area its own sensitivity

Suppose a small gate is far from the camera and branches move near the driveway. Draw a **Watch** rectangle around each area. Select the gate, check **Own sensitivity**, then increase its value. A higher value needs fewer changed pixels. The gate's label shows its value, and **This Watch** shows the number of changed pixels needed in each of two consecutive comparisons. Draw **Ignore** over the branches.

- **Default sensitivity** applies to the combined Watch areas that have no override. With no Watch rectangles, it covers the entire picture outside Ignore areas.
- An independent Watch needs both checks inside its own area. A change at the gate followed by one in the driveway cannot satisfy the gate rule. An override also takes those pixels out of the shared default area. Two overlapping independent Watch areas can each use their overlap. Ignore always wins.
- Clear **Own sensitivity** to put that Watch back into the shared area. You can give up to 32 Watch rectangles their own sensitivity in each rule.
- **Undo** reverses changes to rectangles, sensitivity and motion filters within the selected rule. Each rule has its own undo history.

## Reduce unwanted triggers

Sensitivity runs from 1 to 100. At 1, more pixels must change to trigger motion. To reduce flicker from fine textures like gravel, Kestrel blends nearby pixels when building the 160 × 90 detection grid. This leaves the live picture and saved video unchanged. Very small or faint objects can be harder to detect, so try a recording with the smallest subject you want to catch.

The **Motion test** bar shows one comparison. A full bar can mean **Needs repeat**. For **Would trigger**, the same watched area must reach its threshold twice in a row and pass all enabled filters.

Open **Motion filters**. All three filters start off. They affect the selected rule, including its independent Watch areas.

| Control | Effect | What to check |
| --- | --- | --- |
| **Hold · seconds** | After the first qualifying pair, motion must continue in the same area for this much additional time, up to 10 seconds. A failed check or stream break restarts the timer. | Try a short hold for insects or very brief movement. A long hold can miss a fast crossing. |
| **Size · pixels** | In each comparison, at least this many changed pixels must touch, including diagonally. The detector uses a 160 × 90 grid. | Scattered noise can reach a sensitivity threshold and still fail this check. The size describes a moving patch, so a distant person may occupy very few pixels. |
| **Ignore lighting changes** | Reject a pair if either comparison changes at least 75% of the full frame, including pixels outside the Watch areas. | Useful when a lamp switches on or the camera changes night mode. It can also suppress real motion during a flash. With this filter enabled, choose a minimum patch below 10,800 pixels. |

Set either numeric filter to zero to disable it. The editor warns if no watched region is large enough for the size setting. Check smaller individual areas too, since a size that works for the driveway can be too large for the gate.

**Motion test** reports **Too short**, **Too small** or **Light change** when a filter blocks a candidate. Use **30 s trail** and **Hold** to compare saved and draft settings against the same recent observations. This Hold button freezes the trail for editing. The recorder keeps running.

Recorded tests use the current detector, so results can differ from what triggered an older recording. Use **Next trigger** to jump between qualifying checks. Scrubbing or changing playback speed leaves the measured intervals unchanged. The preview applies the selected rule to the whole test segment so you can compare rules. Live tests use the recorder’s stream timestamps for Hold. They restart the duration clock after a missed comparison. With older recorders that send only comparison numbers, Hold uses the time between polls as an estimate. Recorders without a per-camera sequence can show individual changes but cannot confirm a sustained run. Recorded tests start timing again at the segment boundary.

## Override regular hours

**Regular hours** uses your all-day rule or your existing **Day** and **Night** rules. To use a different setup during weekday deliveries, for example, follow these steps.

1. Select the rule you want to copy. Choose **+ Time**. Kestrel copies its zones, sensitivity and filters into a new window.
2. Select the days the window starts. Enter local start and end times in 24-hour format. The first window starts with Monday through Friday, 09:00 to 17:00. Arrow keys in a time field move by 15 minutes.
3. Adjust the copied rule. Use the menu at the top to move between regular hours and numbered windows. Choose **Remove** to drop the selected window from the draft.
4. Choose **Save zones** to save all rules for this camera together. To discard changes, close the editor without saving.

A Friday window from 22:00 to 06:00 lasts until Saturday morning. The start minute belongs to the window and the end minute belongs to the following rule. Use 00:00 to 00:00 for a full day. Up to eight windows can override regular hours. Windows may touch but cannot overlap, even across midnight. Both occurrences of a repeated local time use the same rule.

The live editor opens on the current rule. A recorded test opens on the rule for the selected frame. The editor stays on your selection while the recorder checks the workstation clock every few seconds. Switching to or from a different rule with a custom sensitivity or filters starts fresh comparisons. Existing confirmed hits remain valid. These settings control motion triggers independently of continuous recording, alert schedules and camera firmware.

## Compatibility

Use matching viewer and recorder versions. Advanced rules are edited on the desktop. The browser cannot overwrite them. Kestrel uses the v3 motion settings format only when a camera has a weekly window, an independent sensitivity or an enabled filter. Other cameras retain the all-day v1 or day/night v2 format.

Before downgrading, privately back up the camera's motion settings. Remove all weekly windows, clear the individual sensitivity overrides and turn off the filters in all remaining rules, then save. A build that predates day/night support also needs **Separate night settings** cleared.

Older formats have smaller limits. For example, an all-day v1 rule must fit in 64 KiB. If clearing the last advanced setting makes the profile too large to save, simplify the rules or remove unnecessary zones. Your saved profile stays intact until the smaller version saves successfully.

To exercise weekly windows and live filter changes with generated H.264 and H.265 streams on loopback, build the debug binaries and run `/usr/bin/python3 tools/demo.py --test-weekly`.
