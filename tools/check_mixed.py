#!/usr/bin/env python3
"""Ten generated RTSP streams, one writer, one mixed-mode archive."""
from contextlib import closing
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile

import demo


def verify(store):
    continuous = {"sim0", "sim1", "sim8"}
    moving = {f"sim{i}" for i in range(2, 8)}
    with closing(sqlite3.connect((store / "index.db").as_uri() + "?mode=ro", uri=True)) as db:
        assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        rows = db.execute("""
            SELECT path,camera,start_time,end_time,bytes,inode,modified
              FROM recordings JOIN kestrel_continuous_clips
                USING(path,camera,start_time,end_time,bytes) WHERE state=1
        """).fetchall()
        assert {r[1] for r in rows} == continuous
        assert not db.execute("SELECT 1 FROM kestrel_continuous_pending").fetchone()
        assert not db.execute("SELECT 1 FROM motion_disputes").fetchone()
        assert {r[0] for r in db.execute("SELECT camera FROM motion_events")} == moving
        assert not db.execute("SELECT 1 FROM motion_clips WHERE state<>1").fetchone()
        motion = demo.published(store)
        assert {r[1] for r in motion if r[-1]} == moving
        assert db.execute("SELECT COUNT(*) FROM recordings").fetchone()[0] == len(rows) + len(motion)
    # sim8 and sim9 both see a black frame, only sim8 should have clips.
    assert not list(store.glob("*.part"))
    media = rows + motion
    assert set(store.glob("*.mp4")) == {Path(r[0]) for r in media}
    assert len(demo.fingerprints(store, media)) == len(media)
    for camera in continuous | moving:
        clips = [r for r in media if r[1] == camera]
        assert len(clips) >= 2, camera
        for clip in clips:
            subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-threads", "2",
                            "-i", clip[0], "-map", "0:v:0", "-f", "null", "-"],
                           check=True, timeout=20)
    print(f"Verified {len(rows)} continuous and {len(motion)} motion clips. "
          "Still cameras respected independent modes. All checksums and decodes passed.")


def run(root, runtime):
    demo.Gst.init(None)
    server = demo.serve(motion=True, zones=True)
    cfg = demo.write_config(root, server.get_bound_port(), motion=True, zones=True)
    source = cfg.read_text().replace("motion_only = true\nretention_hours = 72\n", "")
    for i in range(2, 10):
        mode = "continuous" if i == 8 else "motion"
        source += (f"[recording.sim{i}]\nmode = '{mode}'\nretention_hours = {i}\n"
                   f"pre_trigger_seconds = {i}\npost_trigger_seconds = {i * 2}\n")
    cfg.write_text(source)
    clients = []
    server.connect("client-connected", lambda *_: clients.append(True))
    loop = demo.GLib.MainLoop()
    binary = Path("target/debug/kestrel-record")
    with subprocess.Popen([binary, cfg], env=dict(os.environ, XDG_RUNTIME_DIR=runtime)) as writer:
        try:
            demo.GLib.timeout_add_seconds(18, lambda: loop.quit())
            loop.run()
        finally:
            if writer.poll() is None:
                writer.terminate()
                try:
                    writer.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    writer.kill()
                    raise
        assert writer.returncode == 0, writer.returncode
    assert len(clients) == demo.COUNT, len(clients)
    verify(root / "store")


if __name__ == "__main__":
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as root, tempfile.TemporaryDirectory(dir="/dev/shm") as ram:
        run(Path(root), ram)
