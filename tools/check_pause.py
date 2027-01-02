#!/usr/bin/python3
"""Run /usr/bin/python3 -I tools/check_pause.py [--release] after building both binaries.

Click the motion pause and resume controls on a private Xvfb wall with generated loopback video.
"""
import argparse
from contextlib import closing, contextmanager
import os
from pathlib import Path
import runpy
import shutil
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace


READY = bytes.fromhex("88dfce")
PAUSED = bytes.fromhex("ffbd58")
MOVING = {"sim0", "sim1"}


def xdo(*args):
    return subprocess.check_output(["xdotool", *map(str, args)], text=True, timeout=10).strip()


@contextmanager
def running(binary, profile):
    viewer = binary.name == "kestrel"
    with subprocess.Popen([binary, profile]) as child:
        try:
            if viewer:
                window = xdo("search", "--sync", "--onlyvisible", "--all",
                             "--pid", child.pid, "--name", "^Kestrel$")
                assert window.isdecimal(), "Expected one test window"
                xdo("windowmove", window, 0, 0, "windowsize", window, 1440, 900,
                    "windowfocus", window, "mousemove", 5, 200)
            yield child
            assert child.poll() is None, f"{binary.name} exited early"
            if viewer:
                xdo("key", "ctrl+q")
            else:
                child.terminate()
            if child.wait(timeout=20) != 0:
                raise RuntimeError(f"{binary.name} failed to shut down")
        finally:
            if child.poll() is None:
                child.kill()


def wait(description, probe, *children):
    deadline = time.monotonic() + 35
    while time.monotonic() < deadline:
        if any(child.poll() is not None for child in children):
            raise RuntimeError(f"Process exited while waiting for {description}")
        if result := probe():
            return result
        time.sleep(0.15)
    raise TimeoutError(f"Missing {description}")


def marks(rows):
    # Pre-roll and a previous trigger's tail can both overlap the pause.
    return [(camera, start + ms / 1000) for _, camera, start, *_, packed in rows
            for (ms,) in struct.iter_unpack("<I", packed)]


def continuous(store):
    with closing(sqlite3.connect((store / "index.db").as_uri() + "?mode=ro", uri=True)) as db:
        return db.execute("""
            SELECT path,camera,start_time,end_time,bytes,inode,modified
            FROM recordings JOIN kestrel_continuous_clips USING(path,camera,start_time,end_time,bytes)
            WHERE state=1 ORDER BY start_time
        """).fetchall()


def exercise(demo, binaries, profile, Gdk):
    store = profile.parent / "store"
    zones = profile.with_name(profile.name + ".motion-zones")

    def settings():
        return demo.partial_fingerprints([profile, *zones.glob("*.toml")])

    def button(colour, right=False):
        # Look for the unique text/icon colour in the header, independent
        # of font metrics and the width change between Pause all and Resume.
        image = Gdk.pixbuf_get_from_window(Gdk.get_default_root_window(), 0, 8, 1440, 44)
        data, channels = image.get_pixels(), image.get_n_channels()
        xs = [(i % image.get_rowstride()) // channels for i in range(0, len(data), channels)
              if data[i:i + 3] == colour]
        if xs:
            return max(xs) if right else (min(xs) + max(xs)) // 2
        return None

    def click(viewer, label, colour, changed):
        x = wait(label, lambda: button(colour), writer, viewer)
        xdo("mousemove", x, 30, "click", 1, "mousemove", 5, 200)
        wait(f"confirmation of {label}", lambda: button(changed), writer, viewer)

    def triggering(after):
        if not any(store.glob("*.mp4")):
            return False
        hits = marks(demo.published(store))
        return {camera for camera, at in hits if at > after} == MOVING

    original = settings()
    with running(binaries / "kestrel-record", profile) as writer:
        with running(binaries / "kestrel", profile) as viewer:
            wait("initial clips", lambda: triggering(0) and continuous(store), writer, viewer)
            before = demo.fingerprints(store, demo.published(store) + continuous(store))
            # The split button puts its timer arrow immediately after
            # the label. Activate the focused 15 minute option, then resume early.
            right = wait("timer menu", lambda: button(READY, right=True), writer, viewer)
            xdo("mousemove", right + 28, 30, "click", 1, "key", "Return", "mousemove", 5, 200)
            wait("timed pause", lambda: button(PAUSED), writer, viewer)
            click(viewer, "early resume", PAUSED, READY)
            click(viewer, "manual pause", READY, PAUSED)
        # Keep the viewer closed for more than a whole ten-second segment.
        # Require the same writer to make progress throughout this interval.
        start = time.time() + 1
        wait("continuous video during pause",
             lambda: any(row[3] >= start + 12 for row in continuous(store)), writer)
        assert settings() == original, "Pause changed camera settings"
        with running(binaries / "kestrel", profile) as viewer:
            wait("paused wall after reopening", lambda: button(PAUSED), writer, viewer)
            end = time.time() - 1
            click(viewer, "Resume", PAUSED, READY)
            resumed = time.time()
            wait("new triggers on both cameras", lambda: triggering(resumed + 2), writer, viewer)

    motion, saved = demo.published(store), continuous(store)
    assert end - start >= 10, "Pause interval too short"
    assert not any(start < at < end for _, at in marks(motion)), "New motion triggers during pause"
    assert {row[1] for row in motion} == MOVING, "Excluded camera recorded motion"
    assert {row[1] for row in saved} == {"sim3"}
    assert saved[0][2] < start and saved[-1][3] > resumed
    assert all(b[2] - a[3] < 1 for a, b in zip(saved, saved[1:])), "Continuous recording gap"
    assert settings() == original, "Resume changed camera settings"
    media = motion + saved
    assert before.items() <= demo.fingerprints(store, media).items(), "Earlier clips changed"
    assert not list(store.glob("*.part"))
    assert {Path(row[0]) for row in media} == set(store.glob("*.mp4"))
    with closing(sqlite3.connect((store / "index.db").as_uri() + "?mode=ro", uri=True)) as db:
        assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert not db.execute("SELECT 1 FROM motion_disputes").fetchone()
        assert not db.execute("SELECT 1 FROM kestrel_continuous_pending").fetchone()
        for table, count in [("recordings", len(media)), ("motion_clips", len(motion)),
                             ("motion_origins", len(motion)), ("kestrel_continuous_clips", len(saved))]:
            assert db.execute(f"SELECT count(*) FROM {table}").fetchone()[0] == count, table
    print(f"Verified {end - start:.1f}s without triggers across wall restart, resume, "
          f"continuous coverage, unchanged settings and {len(media)} clip identities.")


def check(build):
    root = Path.cwd()
    # Never send input to a desktop outside this invocation's private server.
    display = os.environ["DISPLAY"]
    if (not display.startswith(":") or int(display[1:]) < 100
            or not Path(os.environ["XAUTHORITY"]).resolve(strict=True).is_relative_to(root)):
        raise RuntimeError("Expected the private Xvfb display")
    tree = subprocess.check_output(["xwininfo", "-root", "-tree"], text=True, timeout=3)
    if not any(line.strip() == "0 children." for line in tree.splitlines()):
        raise RuntimeError("Test display already in use")
    plugins = root / "plugins"
    plugins.mkdir()
    distro = Path(subprocess.check_output(
        ["pkg-config", "--variable=pluginsdir", "gstreamer-1.0"], text=True).strip())
    for lib in distro.glob("libgst*.so"):
        if not lib.name.startswith(("libgstnv", "libgstcuda")):
            (plugins / lib.name).symlink_to(lib)
    os.environ["GST_PLUGIN_SYSTEM_PATH_1_0"] = str(plugins)
    import gi
    gi.require_version("Gdk", "3.0")
    from gi.repository import Gdk

    tools = Path(__file__).resolve().parent
    demo = SimpleNamespace(**runpy.run_path(str(tools / "demo.py")))
    demo.Gst.init(None)
    # Keep the RTSP worker off the default context used by GDK.
    context = demo.GLib.MainContext.new()
    server = demo.serve(motion=True, zones=True, context=context)
    profile = demo.write_config(root, server.get_bound_port(), motion=True, zones=True)
    # Two moving inputs, one excluded by a zone, and one continuous.
    sections = profile.read_text().split("[[camera]]")
    profile.write_text("[[camera]]".join(sections[:5]) + "\n[recording.sim3]\nmode = 'continuous'\n")
    demo.zone_fixture(profile, enable=True)
    loop = demo.GLib.MainLoop.new(context, False)
    thread = threading.Thread(target=loop.run, daemon=True)
    thread.start()
    try:
        exercise(demo, tools.parent / "target" / build, profile, Gdk)
    finally:
        loop.quit()
        thread.join(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    build = "release" if parser.parse_args().release else "debug"
    server = shutil.which("Xvfb")
    if not server:
        sys.exit("Install xvfb to run this optional check.")
    with tempfile.TemporaryDirectory(prefix="kestrel-pause-") as tmp, \
            tempfile.TemporaryDirectory(dir="/dev/shm") as runtime:
        env = dict(PATH=f"{Path(server).parent}:/usr/bin:/bin", HOME=tmp, TMPDIR=tmp,
                   XDG_RUNTIME_DIR=runtime,
                   GDK_BACKEND="x11", GTK_THEME="Adwaita", GSETTINGS_BACKEND="memory",
                   NO_AT_BRIDGE="1", LANG="C.UTF-8", TZ="UTC", G_DEBUG="fatal-criticals",
                   GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix", GTK_USE_PORTAL="0",
                   DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent")
        subprocess.run([
            "xvfb-run", "-a", "-n", "100", "-s", "-screen 0 1440x900x24 -nolisten tcp",
            sys.executable, "-I", "-c", 'import runpy,sys; runpy.run_path(sys.argv[1])["check"](sys.argv[2])',
            Path(__file__).resolve(), build,
        ], cwd=tmp, env=env, check=True)
