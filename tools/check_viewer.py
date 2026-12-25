#!/usr/bin/python3
"""Optional Linux viewer smoke test. Run from the repository root with

    cargo build --locked --target-dir target --bin kestrel
    /usr/bin/python3 tools/check_viewer.py

Use the distro GTK/GStreamer packages for Kestrel, python3-gi, pkg-config,
gstreamer1.0-tools, xvfb, xauth, x11-utils and xdotool. No running desktop,
recorder, network or camera configuration is needed. The test creates a
private X server and a temporary sample archive and keeps no screenshots.
"""
from contextlib import closing
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time


def fixture():
    # Use software playback even on machines with GPU plugins. There are
    # deliberately no network sources in this private GStreamer registry.
    distro = Path(subprocess.check_output(
        ["pkg-config", "--variable=pluginsdir", "gstreamer-1.0"], text=True).strip())
    plugins = Path.cwd() / "plugins"
    plugins.mkdir()
    for name in ("coreelements", "gtk", "isomp4", "libav", "videoparsersbad",
                 "videoconvertscale", "videotestsrc", "videobox", "videorate", "jpeg", "x264"):
        library = distro / f"libgst{name}.so"
        (plugins / library.name).symlink_to(library.resolve(strict=True))
    os.environ["GST_PLUGIN_SYSTEM_PATH_1_0"] = str(plugins)

    media = Path.cwd() / "media"
    media.mkdir()
    config = Path("sample.toml")
    config.write_text(f"""recordings = "{media}"
archive_db = "{media}/index.db"
[[camera]]
id = "test"
name = "Test camera"
url = "rtsp://127.0.0.1:1/unused"
codec = "h264"
[[camera]]
id = "alternate"
name = "Another camera"
url = "rtsp://127.0.0.1:1/alternate"
codec = "h264"
""")
    with closing(sqlite3.connect(media / "index.db")) as db:
        db.execute("CREATE TABLE recordings(camera, path, start_time REAL, end_time REAL)")
        db.execute("CREATE TABLE event(id, camera, label, start_time, end_time)")
        # Green starts in the preceding five-minute group. It overlaps
        # red by nine seconds and has no footage at the time of blue.
        for camera, color, start in (("test", "red", 1_800_000_000),
                                     ("test", "blue", 1_800_000_020),
                                     ("alternate", "green", 1_799_999_999)):
            clip = media / f"{color}.mp4"
            # The center of the test bars is green. Dragging left at 2×
            # should bring the red band into the center of the paused frame.
            source = ["videotestsrc", "num-buffers=100", f"pattern={color}"]
            parts = []
            if color == "green":
                # Only frames 10..24 carry a white stripe at the top. The
                # center and side bands remain available for panning checks.
                source = ["concat", "name=bars"]
                for frames, stripe in ((10, 0), (15, 44), (75, 0)):
                    parts.extend([
                        "videotestsrc", "pattern=smpte", f"num-buffers={frames}",
                        "!", f"video/x-raw,width=320,height={180-stripe},format=I420,framerate=10/1",
                        "!", "videobox", f"top={-stripe}", "fill=white", "!", "bars.",
                    ])
            subprocess.run([
                "gst-launch-1.0", "-q", *source,
                "!", "video/x-raw,width=320,height=180,format=I420,framerate=10/1",
                "!", "x264enc", "speed-preset=ultrafast", "tune=zerolatency", "threads=1",
                "!", "h264parse", "!", "mp4mux", "!", "filesink", f"location={clip}", *parts,
            ], check=True, timeout=15)
            db.execute("INSERT INTO recordings VALUES (?, ?, ?, ?)",
                       (camera, clip.name, start, start + 10))
        db.commit()
    return config


def exercise(viewer):
    from gi.repository import Gdk
    root = Gdk.get_default_root_window()

    def wait(description, probe):
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            if viewer.poll() is not None:
                raise RuntimeError(f"Viewer exited while waiting for {description}")
            if value := probe():
                return value
            time.sleep(0.05)
        raise TimeoutError(f"Missing {description}")

    def window(title):
        result = subprocess.run(["xdotool", "search", "--all", "--onlyvisible",
                                 "--pid", str(viewer.pid), "--name", f"^{title}$"],
                                capture_output=True, text=True, timeout=3)
        return result.stdout.strip()

    def send(*args):
        subprocess.run(["xdotool", *map(str, args)], check=True, timeout=3)

    def pixels(x, y, width, height):
        image = Gdk.pixbuf_get_from_window(root, x, y, width, height)
        data = image.get_pixels()
        stride, channels = image.get_rowstride(), image.get_n_channels()
        for row in range(height):
            for col in range(width):
                i = row * stride + col * channels
                yield col, row, data[i:i+3]

    def frame(channel):
        return band(x, channel)

    def band(column, channel):
        _, _, rgb = next(pixels(column, 400, 1, 1))
        return rgb[channel] > 210 and all(rgb[i] < 50 for i in range(3) if i != channel)

    def amber(rgb):
        r, g, b = rgb
        return r > 185 and 125 < g < 205 and b < 145

    # At this display size the center of the recording is near x=880.
    # Find the actual timeline height from the amber stripe below its trough.
    x = 880

    def gap():
        return next((710 + dy - 9 for _, dy, rgb in pixels(x, 710, 1, 120) if amber(rgb)), None)

    def caption():
        ink = [dx for dx, _, rgb in pixels(x - 160, y - 34, 320, 22) if amber(rgb)]
        return len(ink) > 60 and max(ink) - min(ink) > 160

    main = wait("sample viewer", lambda: window("Kestrel"))
    send("windowmove", main, 0, 0, "windowsize", main, 1440, 900, "windowfocus", main)
    wait("two wall samples", lambda: band(360, 2) and band(1080, 1))
    send("key", "2")
    wait("focused camera", lambda: band(720, 1))
    send("key", "equal", "equal", "equal", "equal")
    send("key", *["shift+Right"] * 4)
    wait("keyboard pan on the live wall", lambda: band(720, 0))
    send("key", "BackSpace")
    wait("live zoom reset", lambda: band(720, 1))
    send("key", "Escape")
    wait("return to wall", lambda: band(1080, 1))

    def footer():
        return next(pixels(420, 896, 1, 1))[2] == bytes((21, 25, 31))

    def watch_edges():
        # Two green vertical strokes cross the otherwise solid blue image.
        marks = [dx for dx, _, (r, g, b) in pixels(300, 440, 570, 1)
                 if g > 195 and g > b and r < 100]
        return marks and max(marks) - min(marks) > 200

    # Clicking tile 2 must transfer keyboard focus. Right wraps to
    # tile 1, and Space then swaps them instead of deselecting tile 2.
    send("key", "m")
    send("mousemove", 1080, 400, "click", 1, "key", "Right", "space")
    wait("mouse and keyboard tile swap", lambda: band(360, 1) and band(1080, 2))
    # Move focus away and back to the visible header button. Return must
    # exit fullscreen while preserving the uncommitted arrangement.
    send("mousemove", 1280, 28, "click", 1)
    wait("full-screen arrangement", lambda: not footer())
    send("key", "Tab", "shift+Tab", "Return")
    wait("keyboard exit during Arrange", footer)
    send("key", "Escape")
    wait("cancel the arrangement", lambda: band(360, 2) and band(1080, 1))

    # Only a click from the desktop enters the temporary camera fullscreen
    # mode. Its exit used to silently throw away the live zone draft.
    for exit_method in ("F11", "button"):
        send("mousemove", 360, 400, "click", 1)
        wait("full-screen blue camera", lambda: band(1080, 2) and not footer())
        # Use the picture that's already playing. Waiting for the controls to
        # paint first can hide a missed Enter before the next wall refresh.
        send("key", "--delay", 1, "z", "Return")
        wait("zone tools", lambda: band(500, 2) and
             next(pixels(1400, 450, 1, 1))[2] == bytes((21, 25, 31)))

        wait("new Watch rectangle", watch_edges)
        if exit_method == "F11":
            send("key", "F11")
        else:
            send("mousemove", 1260, 21, "click", 1)
        wait(f"draft intact after {exit_method}", lambda: footer() and watch_edges())
        send("key", "Escape", "Escape", "Escape")
        wait("wall after cancelling draft", lambda: band(360, 2) and band(1080, 1))

    send("key", "r")
    y = wait("recording gap", gap)
    wait("first red recording", lambda: frame(0))
    # Selecting the target immediately, before an asynchronous scan has
    # time to finish, should pin exactly the same instant on that camera.
    send("key", "space", "c", "2")

    def marked():
        return min(next(pixels(x, 200, 1, 1))[2]) > 220

    wait("alternate camera at the pinned instant", lambda: frame(1) and marked())
    send("mousemove", x, 400, "click", "--repeat", 4, "--delay", 30, 4)
    send("mousemove", 1170, 400, "mousedown", 1, "mousemove", 625, 400, "mouseup", 1)
    wait("pan to red band", lambda: frame(0))
    send("mousemove", 625, 400, "mousedown", 1, "mousemove", 1170, 400, "mouseup", 1)
    wait("pan back to green band", lambda: frame(1))
    send("mousemove", x, 400, "click", "--repeat", 4, "--delay", 30, 5)
    send("key", "Escape")
    wait("original camera after comparison", lambda: frame(0))

    # The alternate camera spans 07:59:59 to 08:00:09 UTC. Its first
    # cell opens the unmarked frame at zero, unlike the comparison above.
    title = "Kestrel · Day view"
    send("key", "d")
    dialog = wait("day view", lambda: window(title))
    send("windowmove", dialog, 20, 20, "windowfocus", dialog)

    def alternate_hour():
        # Both rows contain less than one minute of indexed footage.
        starts = [x for x, _, rgb in pixels(170, 20 + 134, 700, 1)
                  if rgb == bytes((40, 98, 95))]
        return 170 + starts[0] + 10 if len(starts) >= 40 else None

    target = wait("second camera's recording", alternate_hour)
    send("mousemove", target, 20 + 134, "click", 1)
    wait("day selection", lambda: not window(title))
    wait("unmarked start of the alternate clip", lambda: frame(1) and not marked())
    send("windowfocus", main, "key", "Escape")
    wait("original selection after day view", lambda: frame(0))

    title = "Kestrel · Test zones"
    send("key", "z")
    dialog = wait("recorded zone practice", lambda: window(title))
    send("windowmove", dialog, 0, 0, "windowfocus", dialog)

    def red_preview():
        _, _, rgb = next(pixels(500, 400, 1, 1))
        return rgb[0] > 210 and max(rgb[1:]) < 50

    wait("full red frame in the clip editor", red_preview)
    send("mousemove", 300, 300, "mousedown", 1, "mousemove", 550, 450, "mouseup", 1)
    send("key", "ctrl+z", "period")
    send("key", "ctrl+s")
    # Keep checking through dispatch and repaint. The first visible
    # result alone could have preceded delivery of the shortcut.
    until = time.monotonic() + 0.25
    while time.monotonic() < until:
        if window(title) != dialog:
            raise AssertionError("Ctrl+S closed the practice editor")
        time.sleep(0.05)
    send("key", "Escape")
    wait("close practice", lambda: not window(title))
    if list(Path.cwd().glob("*.motion-zones")):
        raise AssertionError("Practice changed camera settings")
    send("windowfocus", main)
    wait("return to recording after practice", lambda: frame(0))

    title = "Kestrel · Jump to time"
    send("key", "t")
    dialog = wait("Jump to time dialog", lambda: window(title))
    send("windowfocus", dialog, "key", "ctrl+a")
    send("type", time.strftime("%H:%M:%S", time.localtime(1_800_000_021)))
    send("key", "Return")
    wait("Jump to time acceptance", lambda: not window(title))
    wait("blue clip at the requested time", lambda: frame(2))
    send("windowfocus", main, "key", "Escape")
    wait("original time after Jump to time", lambda: frame(0))
    send("mousemove", x, y)
    wait("timestamp and gap caption", caption)
    send("click", 1)
    wait("seek across gap to blue recording", lambda: frame(2))
    # Send the whole drag in one batch. A delayed preview must not take
    # precedence over the final release, even across multiple files.
    send("mousemove", 1280, y, "mousedown", 1, "mousemove", x, y,
         "mousemove", 380, y, "mouseup", 1)
    wait("release on red recording", lambda: frame(0))
    send("mousemove", 440, y, "mousedown", 1, "mousemove", x, y, "mouseup", 1)
    wait("drag into the gap advances to blue", lambda: frame(2))
    send("key", "comma")
    wait("step back to last red frame across the gap", lambda: frame(0))
    send("key", "period")
    wait("step forward to first blue frame", lambda: frame(2))
    send("mousemove", x, 400)
    wait("hover caption dismissal", lambda: not caption())

    # Set 4x while paused and seek back to the beginning of the first clip.
    # At normal speed the ten-second clip would exceed wait's six seconds.
    send("key", "bracketright", "bracketright")
    send("mousemove", 380, y, "click", 1, "mousemove", x, 400)
    wait("paused red recording after a speed change", lambda: frame(0))
    send("key", "space")
    wait("fast playback across the gap", lambda: frame(2))
    send("key", "space", "BackSpace")

    title = "Choose where to save the recording"
    send("key", "ctrl+s")
    dialog = wait("Save a copy dialog", lambda: window(title))
    send("windowfocus", dialog, "key", "Escape")
    wait("Save a copy chooser dismissal", lambda: not window(title))
    send("windowfocus", main, "key", "ctrl+q")
    if viewer.wait(timeout=5):
        raise RuntimeError("Viewer failed to close cleanly")


def check():
    # This function is called only by xvfb-run. Inspect its private cookie and
    # empty screen before importing GDK or sending any simulated input.
    if (not Path(os.environ["XAUTHORITY"]).resolve(strict=True).is_relative_to(Path.cwd())
            or int(os.environ["DISPLAY"].removeprefix(":")) < 100
            or not any(line.strip() == "0 children." for line in subprocess.check_output(
                ["xwininfo", "-root", "-tree"], text=True, timeout=3).splitlines())):
        raise RuntimeError("Expected a fresh private Xvfb display")
    import gi
    gi.require_version("Gdk", "3.0")

    binary = Path(__file__).resolve().parents[1] / "target/debug/kestrel"
    # GTK may log missing desktop services in the isolated chooser. Keep
    # diagnostics for failures without requiring access to a session bus.
    with tempfile.TemporaryFile(mode="w+") as log:
        viewer = subprocess.Popen([binary, "--sample", fixture()], stderr=log)
        try:
            exercise(viewer)
        except BaseException:
            if viewer.poll() is None:
                viewer.kill()
                viewer.wait()
            log.seek(0)
            sys.stderr.write(log.read())
            raise
    print("Verified live keyboard pan, tile focus, keyboard and mouse fullscreen exits, "
          "zone drafts, sample playback, paused zoom and pan, pinned camera comparison, "
          "day view, read-only zone practice, time search, timeline hover, "
          "frame stepping across gaps, 4x playback and dismissal of the Save a copy chooser.")


if __name__ == "__main__":
    server = shutil.which("Xvfb")
    if not server:
        sys.exit("Install xvfb to run this optional check.")
    with tempfile.TemporaryDirectory(prefix="kestrel-viewer-") as tmp:
        env = dict(PATH=f"{Path(server).parent}:/usr/bin:/bin", HOME=tmp, TMPDIR=tmp,
                   XDG_RUNTIME_DIR=tmp, GDK_BACKEND="x11", GTK_THEME="Adwaita",
                   GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix", GTK_USE_PORTAL="0",
                   NO_AT_BRIDGE="1", GSETTINGS_BACKEND="memory", LANG="C.UTF-8", TZ="UTC",
                   DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent")
        subprocess.run([
            "xvfb-run", "-a", "-n", "100", "-s", "-screen 0 1440x900x24 -nolisten tcp",
            sys.executable, "-I", "-c", 'import runpy,sys; runpy.run_path(sys.argv[1])["check"]()',
            Path(__file__).resolve(),
        ], cwd=tmp, env=env, check=True)
