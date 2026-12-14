#!/usr/bin/env python3
"""Take a small read-only index of a stopped Frigate installation. Media stays in place."""
from pathlib import Path
import argparse
import os
import sqlite3
import tempfile

def snapshot(src, dest):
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
                db.executemany(f"INSERT INTO {table} VALUES ({placeholders})",
                               source.execute(f"SELECT {cols} FROM {table}"))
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
    args=parser.parse_args()
    snapshot(args.source.resolve(strict=True),args.destination.resolve())
