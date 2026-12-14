# Motion alerts on the desktop

The wall can highlight selected cameras, keep a short list of motion hits, and optionally notify you while another window is in front. Open the viewer and use a profile configured for motion recording. Leave the viewer running to receive desktop alerts.

1. Press **A** and select **Alert** beside each camera you want to follow.
2. In **Wall alerts**, choose **Always** or **Scheduled**. A window such as `22:00` to `07:00` continues past midnight. Times follow the local clock.
3. Open the **Alerts** tab. Enable **Desktop notifications** and choose a minimum interval under **Per camera**. The default is one minute. Movement on a second camera can still notify you immediately.
4. For an audible alert, enable **Sound**. Use **Test** during active hours to try the current desktop settings. A test leaves your history and repeat limits alone.

Desktop notifications and sound start off. The default profile saves changes automatically. Custom profiles keep these choices for the session. **Quiet for 15 min** pauses highlights, new alerts and desktop notifications together. **Resume** ends the pause early. Recording continues in either case.

## Review motion

Click a motion notification while it is visible to open **Events** at that moment. Desktop environments vary in their support for notification actions. Kestrel leaves open editors and modal dialogs in place. You can always open **Alerts** and choose **Review** beside a group to check its first hit. If the recorder is still saving the clip, give it a few seconds.

The list holds up to 60 recent groups from this session. **Refresh** shows new entries without moving rows while you read. **Clear list** leaves the recordings intact.

## Privacy and delivery

The desktop receives a generic motion message without camera names, addresses, images or recording paths. The message can still reveal when motion occurred. Check your desktop’s lock screen settings before turning on notifications. Kestrel sends no email or network messages for this feature.

The desktop notification service controls display, sound, and Do Not Disturb. **Test sent** means the service accepted the message. If the desktop service is unavailable, highlights and the in-app list keep working.

## Returning to an older viewer

Older viewers may reject the entire `view.toml` file if it contains a `[notifications]` section. They then start without your saved alert cameras and hours, and changes last only for that session. Keep a private backup of the default profile’s `view.toml` beside your other backups. The file is normally at `~/.config/kestrel/view.toml`, or `$XDG_CONFIG_HOME/kestrel/view.toml` if you set that variable.

If the newer viewer shows the motion controls, set **Per camera** to **1 min**, uncheck **Sound** and turn off **Desktop notifications**. Close the viewer normally and check that `[notifications]` is gone.

Without motion controls, closing the newer viewer preserves the notification settings. Close all viewers, back up the current file, then restore a compatible copy or remove only the `[notifications]` heading and its `enabled`, `sound` and `repeat_seconds` entries. Keep the other settings, including `alerts` and `alert_hours`. Leave the camera configuration and recorder alone.

Open the older viewer and verify the selected cameras and alert hours before relying on alerts. Restoring preferences cannot recover missed alerts.
