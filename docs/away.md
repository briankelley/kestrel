# Watch from another computer

Use an existing SSH connection to the workstation. You can start a private viewer without creating a web account or leaving a server running. The computer you use to connect must already be able to reach your SSH server. Keep the browser on that computer. Leave router and firewall rules for Kestrel unchanged.

The temporary viewer is for the person who owns the camera profile. To share selected cameras with someone else, use [Web access](web.md) and a separate account. Never give someone your SSH login.

## PuTTY

1. Load your saved SSH session. Under **Connection → SSH → Tunnels**, choose **Local**. Leave **Local ports accept connections from other hosts** unchecked.
2. Use `127.0.0.1:8976` for both **Source port** and **Destination**. Choose **Add**. Return to **Session** and save. You only need to set this up once. The [PuTTY forwarding guide](https://the.earth.li/~sgtatham/putty/latest/htmldoc/Chapter3.html#using-port-forwarding) covers the tunnel settings.
3. Connect as usual. Use a private terminal without session logging. Leave **Start local web** off in the desktop viewer. Run `kestrel-web --away` in the SSH terminal.
4. Open [the temporary wall](http://127.0.0.1:8976/) in a dedicated browser profile on the computer running PuTTY. Enter `away` for the account and paste the key from the terminal. Decline password saving. Keep the SSH window open while watching.

You can also press **W → Away…** in Kestrel for these instructions. That button leaves the web server off.

## OpenSSH

Replace `user@workstation` with the SSH destination you already use. The terminal is required so the key cannot be written to a redirected output file.

```sh
ssh -t -o ExitOnForwardFailure=yes -L 127.0.0.1:8976:127.0.0.1:8976 user@workstation 'exec "$HOME/.local/bin/kestrel-web" --away'
```

Use the same browser sign-in as above. If either end reports that the port is busy, stop and use a different port throughout, including the browser address and the server option `--port`. Check the SSH forwarding result before entering the key.

## Choose the cameras

The default is live video and current activity on every configured camera. Supplying either permission replaces the default. A camera with event access also allows downloads. Temporary access never allows zone edits. Use camera IDs from your profile.

```sh
kestrel-web --away --live gate,garage
kestrel-web --away --live '*' --events gate
kestrel-web /path/to/profile.toml --away --events garage
```

If the first camera ID starts with a hyphen, use an equals sign as in `--live=-entry` or `--events=-entry,yard`.

## End the session

One key works for a single sign-in during the first five minutes. Sign out or press **Enter** in the terminal to stop the companion. Closing the terminal ends it when the server detects the disconnect. A dropped connection can take longer to detect. The viewer also stops after eight hours. Closing a browser tab alone leaves the session running.

A key never goes into a URL or a Kestrel account file. Terminal scrollback and the clipboard can retain a copy. Keep them private. If the browser loses its cookie, stop the process and run the command again. Changes to the camera file invalidate temporary access on the next protected request. Ending a session cannot recall video already buffered or downloaded. The desktop wall and recorder continue independently.
