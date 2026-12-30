#!/usr/bin/env python3
"""Take a small read-only index of a stopped Frigate installation. Media stays in place."""
from pathlib import Path
import argparse
import os
import sqlite3
import tempfile


def remap(rows, root, alias):
    # Only the explicitly named alias is eligible. Leave unusable entries
    # unchanged so a missing file cannot acquire a different interpretation.
    for camera, start, end, indexed in rows:
        if isinstance(indexed, str):
            try:
                suffix = Path(indexed).relative_to(alias)
                if ".." not in suffix.parts:
                    resolved = (root / suffix).resolve(strict=True)
                    relative = resolved.relative_to(root)
                    if resolved.suffix == ".mp4" and resolved.is_file():
                        indexed = str(relative)
            except (ValueError, OSError, RuntimeError):
                # Outside the alias or root, missing, unreadable or a link loop.
                pass
        yield camera, start, end, indexed


def snapshot(src, dest, recordings=None, alias=None):
    if (alias is None) != (recordings is None):
        raise ValueError("Supply both --recordings and --alias")
    if recordings is not None:
        recordings = recordings.resolve(strict=True)
        if (not recordings.is_dir() or not alias.is_absolute() or ".." in alias.parts
                or alias.resolve(strict=True) != recordings):
            raise ValueError("Use an absolute alias for the same recordings directory")
    if src == dest or dest.exists() and dest.samefile(src):
        raise ValueError("Source and output must be different")
    if any(Path(str(src)+suffix).exists() for suffix in ("-wal","-journal")):
        raise ValueError("Use a cleanly stopped database or a SQLite backup")
    source = sqlite3.connect(src.as_uri()+"?mode=ro&immutable=1", uri=True)
    dest.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dest.parent) as tmp:
        new = Path(tmp) / "archive.db"
        db = sqlite3.connect(new)
        with db:
            for table,cols in (
                ("recordings","camera,start_time,end_time,path"),
                ("event","id,camera,start_time,end_time,label")
            ):
                db.execute(f"CREATE TABLE {table} ({cols})")
                placeholders = ",".join("?" for _ in cols.split(","))
                rows = source.execute(f"SELECT {cols} FROM {table}")
                if table == "recordings" and alias is not None:
                    rows = remap(rows, recordings, alias)
                db.executemany(f"INSERT INTO {table} VALUES ({placeholders})", rows)
                count = db.execute(f"SELECT count(*) FROM {table}").fetchone()[0]
                print(f"{table} rows: {count}")
            db.execute("CREATE INDEX camera_time ON recordings(camera,start_time)")
        db.close()
        source.close()
        new.chmod(0o600)
        os.replace(new,dest)

if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source",type=Path)
    parser.add_argument("destination",type=Path)
    parser.add_argument("--recordings", type=Path, help="Recording folder for alias conversion")
    parser.add_argument("--alias", type=Path, help="Absolute alias pointing to that folder")
    args=parser.parse_args()
    try:
        snapshot(args.source.resolve(strict=True), args.destination.resolve(),
                 args.recordings, args.alias)
    except (OSError, ValueError) as error:
        parser.error(str(error))
