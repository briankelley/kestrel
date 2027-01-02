#!/usr/bin/env python3
"""Run the wall or exercise recording against local synthetic video."""
import argparse
from contextlib import closing, ExitStack
import hashlib
import json
import os
from pathlib import Path
import signal
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
import tomllib

import gi

gi.require_version("Gst", "1.0")
gi.require_version("GstRtspServer", "1.0")
from gi.repository import GLib, Gst, GstRtspServer

SAMPLES = [
    ("h264", "ball", "x264enc speed-preset=ultrafast tune=zerolatency threads=2 key-int-max=20"),
    ("h265", "smpte", "x265enc speed-preset=ultrafast tune=zerolatency option-string=pools=2 key-int-max=20"),
]
COUNT = 10


def route_for(i, zones):
    codec = SAMPLES[i % 2][0]
    source = codec + ("-still" if i >= COUNT - 2 else "")
    return f"/{source}/sim{i}" if zones else f"/{source}"


def serve(motion=False, zones=False, context=None):
    server = GstRtspServer.RTSPServer.new()
    server.set_address("127.0.0.1")
    server.set_service("0")
    mounts = server.get_mount_points()
    sources = [(c, p, e, c) for c, p, e in SAMPLES]
    if motion:
        sources = [(c, pattern, e, c + suffix) for c, _, e in SAMPLES
                   for pattern, suffix in (("ball", ""), ("black", "-still"))]
    for codec, pattern, encoder, route in sources:
        stream = GstRtspServer.RTSPMediaFactory.new()
        stream.set_shared(True)
        # In the zone fixture the right half of the picture is always black.
        frame = ("video/x-raw,width=320,height=360,framerate=10/1,format=I420 ! videobox right=-320"
                 if zones else "video/x-raw,width=640,height=360,framerate=10/1,format=I420")
        stream.set_launch(
            f"( videotestsrc is-live=true pattern={pattern} ! "
            f"{frame} ! "
            f"{encoder} ! {codec}parse ! rtp{codec}pay config-interval=1 name=pay0 pt=96 )"
        )
        if zones:
            for i in range(COUNT):
                if route_for(i, False) == "/" + route:
                    mounts.add_factory(route_for(i, True), stream)
        else:
            mounts.add_factory("/" + route, stream)
    if not server.attach(context):
        raise RuntimeError("Cannot bind a local RTSP port")
    return server


def write_config(root, port, motion=False, zones=False):
    cfg = root / "demo.toml"
    lines = [f'store = "{root}/store"']
    if motion:
        lines += ["motion_only = true", "retention_hours = 72"]
    for i in range(COUNT):
        codec = SAMPLES[i % 2][0]
        route = route_for(i, zones) if motion else "/" + codec
        lines.extend([
            "[[camera]]",
            f'id = "sim{i}"',
            f'name = "Test {i+1:02d}"',
            f'url = "rtsp://127.0.0.1:{port}{route}"',
            f'codec = "{codec}"',
        ])
    cfg.write_text("\n".join(lines) + "\n")
    return cfg


def zone_fixture(cfg, enable=False):
    directory = cfg.with_name(cfg.name + ".motion-zones")
    directory.mkdir(mode=0o700, exist_ok=True)
    cameras = tomllib.loads(cfg.read_text())["camera"]
    for i in range(4):
        # 0 and 1 watch only the still area until live reload. 2 and 3
        # permanently exclude all moving pixels. 4 to 7 use the default mask.
        key = hashlib.sha256(cameras[i]["url"].encode()).hexdigest()[:32]
        path = directory / f"sim{i}-{key}.toml"
        tmp = path.with_suffix(".tmp")
        x = "0.0" if enable or i >= 2 else "0.625"
        width = "0.625" if i >= 2 else "0.375"
        tmp.write_text('format = "kestrel-motion-zones-v1"\n[settings]\nsensitivity = 50\n'
                       '[[settings.zones]]\n' + f'x = {x}\ny = 0.0\nw = {width}\nh = 1.0\n'
                       + f'exclude = {str(i >= 2).lower()}\n')
        tmp.replace(path)
    return False


def schedule_fixture(cfg, minute, switched=False):
    directory = cfg.with_name(cfg.name + ".motion-zones")
    directory.mkdir(mode=0o700, exist_ok=True)

    def clock(offset):
        hour, mins = divmod((minute + offset) % 1440, 60)
        return f"{hour:02d}:{mins:02d}"

    def rule(section, watch_left):
        # Only the left half moves. Leave a margin around the video seam.
        x, width = ("0.0", "0.625") if watch_left else ("0.625", "0.375")
        return (f"[{section}]\nsensitivity = 50\n[[{section}.zones]]\n"
                f"x = {x}\ny = 0.0\nw = {width}\nh = 1.0\nexclude = false\n")

    for i, camera in enumerate(tomllib.loads(cfg.read_text())["camera"]):
        key = hashlib.sha256(camera["url"].encode()).hexdigest()[:32]
        path = directory / f"sim{i}-{key}.toml"
        # Adjacent H.264/H.265 pairs start in opposite phases. Shift only
        # the schedule, keeping the real clock hours from either boundary.
        night = (i % 4 >= 2) != switched
        center = 0 if night else 720
        day_left = i >= 4
        text = ('format = "kestrel-motion-zones-v2"\n'
                + rule("settings", day_left)
                + f'[night]\nstart = "{clock(center - 180)}"\nend = "{clock(center + 180)}"\n'
                + rule("night.settings", not day_left))
        tmp = path.with_suffix(".tmp")
        tmp.write_text(text)
        tmp.replace(path)


def weekly_fixture(cfg, now, switched=False):
    directory = cfg.with_name(cfg.name + ".motion-zones")
    directory.mkdir(mode=0o700, exist_ok=True)
    # Start three hours ago in local wall time. The selected weekday is
    # fixed across the live reload even when this run crosses midnight.
    day, minute = divmod(now.tm_hour * 60 + now.tm_min - 180, 1440)
    weekday = (now.tm_wday + day) % 7
    start = f"{minute // 60:02d}:{minute % 60:02d}"
    end = f"{(minute // 60 + 6) % 24:02d}:{minute % 60:02d}"
    for i, camera in enumerate(tomllib.loads(cfg.read_text())["camera"]):
        key = hashlib.sha256(camera["url"].encode()).hexdigest()[:32]
        path = directory / f"sim{i}-{key}.toml"
        # The regular rule sees only still pixels. For the first two pairs
        # shift the weekday. For the others keep the same window and only
        # change the minimum size to exclude the moving test pattern.
        enabled = (2 <= i < 6) != switched
        days = 1 << (weekday if enabled or i >= 4 else (weekday + 1) % 7)
        area = 2 if enabled or i < 4 else 4000
        tmp = path.with_suffix(".tmp")
        tmp.write_text(
            'format = "kestrel-motion-zones-v3"\n[settings]\nsensitivity = 50\n'
            '[[settings.zones]]\nx = 0.625\ny = 0.0\nw = 0.375\nh = 1.0\nexclude = false\n'
            f'[[windows]]\ndays = {days}\nstart = "{start}"\nend = "{end}"\n'
            '[windows.settings]\nsensitivity = 1\n'
            '[windows.settings.filters]\nminimum_ms = 200\nsuppress_flashes = true\n'
            f'minimum_area = {area}\n[[windows.settings.zones]]\nsensitivity = 100\n'
            'x = 0.0\ny = 0.0\nw = 0.625\nh = 1.0\nexclude = false\n')
        tmp.replace(path)


def verify_schedule(store, switched_at, weekly=False):
    # Buffered clips can straddle the switch by design. Use the recorder's
    # trigger offsets, allowing for decode latency and the 3 s reload poll.
    marks = {f"sim{i}": [] for i in range(COUNT - 2)}
    for row in published(store, final=True):
        _, camera, start, *_, packed = row
        marks[camera].extend(start + ms / 1000 - switched_at
                             for (ms,) in struct.iter_unpack("<I", packed))
    for camera, times in marks.items():
        assert times, f"No trigger offsets for {camera}"
        first, last = min(times), max(times)
        if camera in {"sim2", "sim3", "sim4", "sim5"}:
            assert first < -8 and last < 6, ("Expected early motion only", camera, first, last)
        else:
            assert first > -6 and last > 8, ("Expected late motion only", camera, first, last)
    detail = "weekly overrides, size filters" if weekly else "opposite day/night masks"
    print(f"Verified {detail} and live schedule changes on H.264 and H.265.")


def partial_fingerprints(paths):
    result = {}
    for path in paths:
        assert path.is_file() and not path.is_symlink()
        with path.open("rb") as clip:
            stamp = os.fstat(clip.fileno())
            result[path] = (stamp.st_dev, stamp.st_ino, stamp.st_mtime_ns,
                            hashlib.file_digest(clip, "sha256").digest())
    return result


def verify(store, motion=False, zones=False, preserved=None, checked=None):
    db = sqlite3.connect((store / "index.db").as_uri() + "?mode=ro", uri=True)
    media = db.execute(
        "SELECT camera,path,end_time-start_time,bytes FROM recordings ORDER BY camera,start_time"
    ).fetchall()
    triggered = {f"sim{i}" for i in range(COUNT - 2 if motion else COUNT)}
    if zones:
        triggered -= {"sim2", "sim3"}
        first = dict(db.execute("SELECT camera,MIN(start_time) FROM recordings GROUP BY camera"))
        for i in range(2):
            assert first[f"sim{i}"] - first[f"sim{i + 4}"] > 6, "Mask failed to suppress initial motion"
    if motion:
        if checked is None:
            checked = fingerprints(store, published(store, final=True))
        assert len(checked) == len(media), "Missing motion checksums"
        events = db.execute("SELECT camera FROM motion_events").fetchall()
        assert {e[0] for e in events} == triggered, events
        assert {r[0] for r in media} == triggered
        assert not list(store.glob("*-still*"))
        rows = db.execute("""
            SELECT camera,end_time-start_time,kestrel_trigger_ms
            FROM recordings JOIN motion_origins USING(path)
        """).fetchall()
        assert len(rows) == len(media)
        marked = set()
        for camera, seconds, packed in rows:
            assert isinstance(packed, bytes) and len(packed) <= 2048 * 4
            marks = [ms for (ms,) in struct.iter_unpack("<I", packed)]
            assert marks == sorted(set(marks))
            if marks:
                # Wall-clock subtraction can lose a fraction of a microsecond.
                assert marks[-1] < seconds * 1000 + 0.001
                marked.add(camera)
        assert marked == triggered, marked
    db.close()
    assert all(sum(cam == name for cam, *_ in media) >= 2 for name in triggered), len(media)
    assert partial_fingerprints(store.glob("*.part")) == (preserved or {}), "Unexpected or changed partial"
    assert {Path(row[1]) for row in media} == set(store.glob("*.mp4"))
    for camera, path, duration, size in media:
        assert size == Path(path).stat().st_size
        info = json.loads(subprocess.check_output([
            "ffprobe", "-v", "error", "-read_intervals", "%+#1",
            "-show_entries", "stream=codec_name,duration:packet=flags",
            "-of", "json", path,
        ]))
        [stream] = info["streams"]
        assert info["packets"][0]["flags"].startswith("K"), "Clip starts before a keyframe"
        assert stream["codec_name"] == ("hevc" if int(camera[3:]) % 2 else "h264")
        assert duration > 0 and abs(float(stream["duration"]) - duration) < 0.6
    detail = f"Preserved {len(preserved)} unclaimed partial(s)." if preserved else "No unfinished files."
    print(f"Verified {len(media)} MP4 clips from {len(triggered)} of {COUNT} cameras. {detail}")


def published(store, final=False):
    uri = (store / "index.db").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        rows = db.execute("""
            SELECT path,camera,start_time,end_time,bytes,inode,modified,source,kestrel_trigger_ms
            FROM recordings JOIN motion_clips USING(path,camera,start_time,end_time,bytes)
            JOIN motion_origins USING(path) WHERE state=1
        """).fetchall()
        if final:
            assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
            assert not db.execute("SELECT 1 FROM motion_disputes").fetchone()
            for table in ("recordings", "motion_clips", "motion_origins"):
                assert db.execute(f"SELECT COUNT(*) FROM {table}").fetchone()[0] == len(rows), table
        return rows


def fingerprints(store, rows):
    result = {}
    for row in rows:
        path = Path(row[0])
        assert path.resolve().parent == store.resolve() and not path.is_symlink()
        with path.open("rb") as clip:
            info = os.fstat(clip.fileno())
            seconds, nanos = divmod(info.st_mtime_ns, 1_000_000_000)
            digest = hashlib.file_digest(clip, "sha256").digest()
            assert row[4:6] == (info.st_size, info.st_ino), "Motion clip identity changed"
            assert row[6] == f"{seconds}-{nanos}:sha256:{digest.hex()}", "Motion checksum mismatch"
            result[row] = digest
    return result


def restart(binary, cfg):
    store = cfg.parent / "store"
    moving = {f"sim{i}" for i in range(COUNT - 2)}
    preserved = {}
    loop = GLib.MainLoop()
    streams = threading.Thread(target=loop.run, daemon=True)
    streams.start()
    try:
        with tempfile.TemporaryDirectory(prefix="kestrel-restart-", dir="/dev/shm") as runtime:
            # Keep GSettings from creating dconf/user in the private buffer directory.
            env = dict(os.environ, XDG_RUNTIME_DIR=runtime, GSETTINGS_BACKEND="memory")
            for crash in (True, False):
                started = time.time()
                deadline = time.monotonic() + 45
                child = subprocess.Popen([binary, cfg], env=env)
                try:
                    # Require a newly committed clip per moving input on each boot.
                    while time.monotonic() < deadline:
                        if child.poll() is not None:
                            raise RuntimeError(f"Test recorder exited early ({child.returncode})")
                        if any(store.glob("*.mp4")) and set(store.glob("*.part")) == preserved.keys():
                            rows = published(store)
                            if {r[1] for r in rows if r[2] >= started} == moving:
                                break
                        time.sleep(0.2)
                    else:
                        raise TimeoutError("Missing committed motion clips from test recorder")
                    if crash:
                        committed = fingerprints(store, rows)
                        child.kill()
                    else:
                        child.terminate()
                    status = child.wait(timeout=15)
                    if status != (-signal.SIGKILL if crash else 0):
                        raise RuntimeError(f"Unexpected test recorder exit ({status})")
                    if crash:
                        # Include commits that completed between readiness and SIGKILL.
                        before = fingerprints(store, published(store))
                        assert committed.items() <= before.items(), "Committed rows or clip bytes lost at forced exit"
                        # A kill between staging and journal commit leaves an
                        # unclaimed file. Exercise that edge even on fast disks.
                        with (store / "motion-test-orphan.part").open("xb") as orphan:
                            orphan.write(b"uncommitted")
                        uri = (store / "index.db").as_uri() + "?mode=ro"
                        with closing(sqlite3.connect(uri, uri=True)) as db:
                            claimed = {Path(r[0]).with_suffix(".part")
                                       for r in db.execute("SELECT path FROM motion_clips")}
                        # Journaled files must still be recovered, not ignored.
                        preserved = partial_fingerprints(set(store.glob("motion-*.part")) - claimed)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.wait(timeout=15)
                leftovers = [p.relative_to(runtime) for p in Path(runtime).rglob("*")]
                assert not leftovers, ("Files survived recorder exit", leftovers)
    finally:
        loop.quit()
        streams.join(timeout=5)
    after = fingerprints(store, published(store, final=True))
    assert before.items() < after.items(), "Committed rows or clip bytes changed across restart"
    verify(store, motion=True, preserved=preserved, checked=after)
    print(f"Restart preserved {len(before)} committed clips and added {len(after) - len(before)}. SQLite integrity OK.")
    return 0


def run(args, root, recorder_env=None):
    unique_routes = args.test_zones or args.test_schedule
    server = serve(args.test_motion, unique_routes)
    cfg = write_config(root, server.get_bound_port(), args.test_motion, unique_routes)
    clients = []
    played = []
    if unique_routes:
        def connected(_, client):
            clients.append(True)
            client.connect("play-request", lambda _, ctx: played.append(ctx.uri.abspath))
        server.connect("client-connected", connected)
    if args.test_zones:
        zone_fixture(cfg)
    if args.test_schedule:
        now = time.localtime()
        fixture = weekly_fixture if args.test_weekly else schedule_fixture
        clock = now if args.test_weekly else now.tm_hour * 60 + now.tm_min
        fixture(cfg, clock)
        changes = []

        def switch_schedule():
            fixture(cfg, clock, switched=True)
            changes.append(time.time())
            return False
    target = Path("target/release" if args.release else "target/debug")
    if args.test_restart:
        return restart(target / "kestrel-record", cfg)
    loop = GLib.MainLoop()
    launch = cfg
    if args.test_zones:
        launch = root / "active.toml"
        launch.symlink_to(cfg)
        # Simulate an operator switching to another deployment. Camera IDs
        # and streams match but the successor has no motion masks. A running
        # recorder must still follow updates to the original settings.
        successor = root / "successor.toml"
        successor.write_bytes(cfg.read_bytes())

        def retarget():
            link = root / "swap.toml"
            link.symlink_to(successor)
            link.replace(launch)
            return False

        GLib.timeout_add_seconds(8, retarget)
    program = "kestrel-record" if args.test_recorder else "kestrel"
    app = subprocess.Popen([target / program, launch], env=recorder_env)
    viewer = None

    stopping = None

    def stop():
        nonlocal stopping
        stopping = time.monotonic() + 15
        app.terminate()
        return False

    def watch():
        if stopping is not None and time.monotonic() >= stopping and app.poll() is None:
            # Do not wait for the outer CI timeout when a recorder ignores
            # shutdown. The failed exit status also prevents verification.
            app.kill()
            loop.quit()
            return False
        if app.poll() is not None:
            loop.quit()
            return False
        return True

    try:
        if args.test_recorder:
            duration = 17
            if args.test_zones:
                GLib.timeout_add_seconds(18, zone_fixture, cfg, True)
                duration = 36
            if args.test_schedule:
                GLib.timeout_add_seconds(20, switch_schedule)
                duration = 44
            GLib.timeout_add_seconds(duration, stop)
            if args.with_viewer:
                viewer = subprocess.Popen([target / "kestrel", cfg])
        GLib.timeout_add(200, watch)
        loop.run()
    except KeyboardInterrupt:
        pass
    finally:
        for process in (app, viewer):
            if process is not None and process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
                    raise
    if args.test_recorder and app.returncode == 0:
        verify(root / "store", args.test_motion, args.test_zones)
        if args.test_schedule:
            [switched_at] = changes
            verify_schedule(root / "store", switched_at, args.test_weekly)
        if unique_routes and not args.with_viewer:
            assert len(clients) == COUNT, "Unexpected reconnect or extra RTSP session"
            assert sorted(played) == sorted(route_for(i, True) for i in range(COUNT)), played
    return app.returncode


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-motion", action="store_true", help="Record moving sources and exclude still ones")
    parser.add_argument("--test-zones", action="store_true", help="Verify inclusion, exclusion and live reload")
    parser.add_argument("--test-schedule", action="store_true", help="Verify day/night masks and schedule reload without changing the clock")
    parser.add_argument("--test-weekly", action="store_true", help="Verify weekly overrides and motion filters on a running recorder")
    parser.add_argument("--test-recorder", action="store_true", help="Check saved segments and exit")
    parser.add_argument("--test-restart", action="store_true", help="Check motion clips across a forced recorder exit and restart")
    parser.add_argument("--with-viewer", action="store_true", help="Display the wall during recording")
    parser.add_argument("--release", action="store_true", help="Use optimized binaries")
    args = parser.parse_args()
    if args.test_weekly:
        if args.test_schedule:
            parser.error("Choose --test-weekly or --test-schedule")
        args.test_schedule = True
    if args.test_restart and (args.test_zones or args.with_viewer):
        parser.error("--test-restart runs headless with its own motion fixture")
    if args.test_schedule and (args.test_zones or args.test_restart or args.with_viewer):
        parser.error("--test-schedule runs headless with its own motion fixture")
    if args.test_zones or args.test_restart or args.test_schedule:
        args.test_motion = True
    if args.test_motion:
        args.test_recorder = True
    with ExitStack() as dirs:
        recorder_env = None
        if args.test_motion and not args.test_restart:
            # Only the recorder needs tmpfs. The viewer can need its session
            # runtime to find the Wayland display socket.
            runtime = dirs.enter_context(
                tempfile.TemporaryDirectory(prefix="kestrel-motion-", dir="/dev/shm"))
            os.environ["GSETTINGS_BACKEND"] = "memory"
            recorder_env = dict(os.environ, XDG_RUNTIME_DIR=runtime)
        Gst.init(None)
        session = dirs.enter_context(tempfile.TemporaryDirectory())
        raise SystemExit(run(args, Path(session), recorder_env))
