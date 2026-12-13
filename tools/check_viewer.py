#!/usr/bin/python3
"""Optional Linux viewer smoke test. Run from the repository root with

    cargo build --locked --bin kestrel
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
                 "videoconvertscale", "videocrop", "videotestsrc", "x264"):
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
""")
    with closing(sqlite3.connect(media / "index.db")) as db:
        db.execute("CREATE TABLE recordings(camera, path, start_time REAL, end_time REAL)")
        db.execute("CREATE TABLE event(id, camera, label, start_time, end_time)")
        for color, start in (("red", 1_800_000_000), ("blue", 1_800_000_020)):
            clip = media / f"{color}.mp4"
            subprocess.run([
                "gst-launch-1.0", "-q", "videotestsrc", "num-buffers=100", f"pattern={color}",
                "!", "video/x-raw,width=320,height=180,format=I420,framerate=10/1",
                "!", "x264enc", "speed-preset=ultrafast", "tune=zerolatency", "threads=1",
                "!", "h264parse", "!", "mp4mux", "!", "filesink", f"location={clip}",
            ], check=True, timeout=15)
            db.execute("INSERT INTO recordings VALUES ('test', ?, ?, ?)",
                       (clip.name, start, start + 10))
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
        _, _, rgb = next(pixels(x, 400, 1, 1))
        return rgb[channel] > 210 and rgb[2 - channel] < 50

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
    send("key", "r")
    y = wait("recording gap", gap)
    wait("first red recording", lambda: frame(0))
    send("key", "space")
    send("mousemove", x, y)
    wait("timestamp and gap caption", caption)
    send("click", 1)
    wait("seek across gap to blue recording", lambda: frame(2))
    send("mousemove", x, 400)
    wait("hover caption dismissal", lambda: not caption())

    title = "Choose where to save the recording"
    send("key", "ctrl+s")
    dialog = wait("Save a copy dialog", lambda: window(title))
    send("windowfocus", dialog, "key", "Escape")
    wait("Save a copy cancellation", lambda: not window(title))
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
    print("Verified sample playback, timeline hover, gap seeking and Save a copy cancellation.")


if __name__ == "__main__":
    server = shutil.which("Xvfb")
    if not server:
        sys.exit("Install xvfb to run this optional check.")
    with tempfile.TemporaryDirectory(prefix="kestrel-viewer-") as tmp:
        env = dict(PATH=f"{Path(server).parent}:/usr/bin:/bin", HOME=tmp, TMPDIR=tmp,
                   XDG_RUNTIME_DIR=tmp, GDK_BACKEND="x11", GTK_THEME="Adwaita",
                   GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix", GTK_USE_PORTAL="0",
                   NO_AT_BRIDGE="1", GSETTINGS_BACKEND="memory", LANG="C.UTF-8",
                   DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent")
        subprocess.run([
            "xvfb-run", "-a", "-n", "100", "-s", "-screen 0 1440x900x24 -nolisten tcp",
            sys.executable, "-I", "-c", 'import runpy,sys; runpy.run_path(sys.argv[1])["check"]()',
            Path(__file__).resolve(),
        ], cwd=tmp, env=env, check=True)
