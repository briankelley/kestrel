#!/usr/bin/env python3
"""Run the wall or exercise recording against local synthetic video."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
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


def serve(motion=False, zones=False):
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
        mounts.add_factory("/" + route, stream)
    if not server.attach(None):
        raise RuntimeError("Cannot bind a local RTSP port")
    return server


def write_config(root, port, motion=False):
    cfg = root / "demo.toml"
    lines = [f'store = "{root}/store"']
    if motion:
        lines += ["motion_only = true", "retention_hours = 72"]
    for i in range(COUNT):
        suffix = "-still" if motion and i >= COUNT - 2 else ""
        codec = SAMPLES[i % 2][0]
        lines.extend([
            "[[camera]]",
            f'id = "sim{i}"',
            f'name = "Test {i+1:02d}"',
            f'url = "rtsp://127.0.0.1:{port}/{codec}{suffix}"',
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


def verify(store, motion=False, zones=False):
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
        events = db.execute("SELECT camera FROM motion_events").fetchall()
        assert {e[0] for e in events} == triggered, events
        assert {r[0] for r in media} == triggered
        assert not list(store.glob("*-still*"))
    db.close()
    assert all(sum(cam == name for cam, *_ in media) >= 2 for name in triggered), len(media)
    assert not list(store.glob("*.part"))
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
    print(f"Verified {len(media)} MP4 clips from {len(triggered)} of {COUNT} cameras. No unfinished files.")


def run(args, root):
    server = serve(args.test_motion, args.test_zones)
    cfg = write_config(root, server.get_bound_port(), args.test_motion)
    clients = []
    if args.test_zones:
        server.connect("client-connected", lambda *_: clients.append(True))
        zone_fixture(cfg)
    target = Path("target/release" if args.release else "target/debug")
    loop = GLib.MainLoop()
    app = subprocess.Popen([target / ("kestrel-record" if args.test_recorder else "kestrel"), cfg])
    viewer = None

    def stop():
        app.terminate()
        return False

    def watch():
        if app.poll() is not None:
            loop.quit()
            return False
        return True

    try:
        if args.test_recorder:
            if args.test_zones:
                GLib.timeout_add_seconds(18, zone_fixture, cfg, True)
            GLib.timeout_add_seconds(36 if args.test_zones else 17, stop)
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
                process.wait(timeout=15)
    if args.test_recorder and app.returncode == 0:
        verify(root / "store", args.test_motion, args.test_zones)
        if args.test_zones and not args.with_viewer:
            assert len(clients) == COUNT, "Unexpected reconnect or extra RTSP session"
    return app.returncode


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-motion", action="store_true", help="Record moving sources and exclude still ones")
    parser.add_argument("--test-zones", action="store_true", help="Verify inclusion, exclusion and live reload")
    parser.add_argument("--test-recorder", action="store_true", help="Check saved segments and exit")
    parser.add_argument("--with-viewer", action="store_true", help="Display the wall during recording")
    parser.add_argument("--release", action="store_true", help="Use optimized binaries")
    args = parser.parse_args()
    if args.test_zones:
        args.test_motion = True
    if args.test_motion:
        args.test_recorder = True
        os.environ.setdefault("XDG_RUNTIME_DIR", "/dev/shm")
    Gst.init(None)
    with tempfile.TemporaryDirectory() as session:
        raise SystemExit(run(args, Path(session)))
