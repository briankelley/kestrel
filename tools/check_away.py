"""Exercise temporary web access on loopback with a disposable terminal and profile."""
import http.client
import json
import os
from pathlib import Path
import pty
import re
import select
import socket
import sqlite3
import subprocess
import tempfile
import time

BINARY = Path(__file__).resolve().parents[1] / "target/debug/kestrel-web"


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def read_pair(fd):
    data = b""
    until = time.monotonic() + 12
    while len(data) < 8192 and select.select([fd], [], [], max(0, until - time.monotonic()))[0]:
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        data += chunk
        port = re.search(rb"on http://127\.0\.0\.1:([0-9]+)/", data)
        key = re.search(rb"Key +([0-9a-f]{64})\r?\n", data)
        if port and key:
            return int(port[1]), key[1].decode()
    raise RuntimeError("No terminal pairing instructions")


def request(port, method, path, cookie=None, payload=None):
    target = f"127.0.0.1:{port}"
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        headers = {"Origin": "http://" + target, "Content-Type": "application/json"}
        if cookie:
            headers.update({"Cookie": cookie[0], "X-Kestrel-Session": cookie[1]})
        conn.request(method, "/api/" + path, None if payload is None else json.dumps(payload), headers)
        res = conn.getresponse()
        proof = res.getheader("X-Kestrel-Session", "")
        return res.status, res.read(), (res.getheader("Set-Cookie", "").split(";")[0], proof)
    finally:
        conn.close()


def trial(config, mode):
    live, events = ("-entry", "-yard") if mode == "enter" else ("a", "b")
    permissions = ([f"--live={live}", f"--events={events}"] if mode == "enter"
                   else ["--live", live, "--events", events])
    command = [BINARY, config, "--away", "--port", "0", *permissions]
    master, slave = pty.openpty()
    try:
        child = subprocess.Popen(command, stdin=slave, stdout=slave)
        try:
            port, key = read_pair(master)
            credentials = {"username": "away", "key": key}
            status, _, cookie = request(port, "POST", "login", payload=credentials)
            check(status == 204 and all(cookie), "Terminal sign-in failed")
            check(request(port, "GET", "cameras", (cookie[0], ""))[0] == 401, "Cookie accepted alone")
            check(request(port, "POST", "login", payload=credentials)[0] == 401, "Key reused")
            status, data, _ = request(port, "GET", "cameras", cookie)
            check(status == 200, "Could not list cameras")
            grants = [(c["id"], c["live"], c["events"], c["zones"]) for c in json.loads(data)["cameras"]]
            check(grants == [(live, True, False, False), (events, False, True, False)], "Wrong grants")
            for endpoint in [f"{live}/events", f"{events}/preview.jpg", "c/preview.jpg", f"{live}/zones"]:
                check(request(port, "GET", "cameras/" + endpoint, cookie)[0] == 404, "Scope leak")
            if mode == "logout":
                check(request(port, "POST", "logout", cookie)[0] == 204, "Sign out failed")
            elif mode == "replace":
                updated = config.with_suffix(".new")
                updated.write_bytes(config.read_bytes())
                updated.replace(config)
                check(request(port, "GET", "cameras", cookie)[0] == 401, "Stale config")
            else:
                os.write(master, b"\n")
            check(child.wait(timeout=6) == 0, "Companion did not exit cleanly")
            with socket.socket() as probe:
                check(probe.connect_ex(("127.0.0.1", port)) != 0, "Listener still running")
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
    finally:
        os.close(master)
        os.close(slave)


def stalled_startup(config, catalog, key):
    # SQLite's busy wait during sample lookup comes before the key is
    # displayed. Synchronize with the actual open, not a startup delay.
    master, slave = pty.openpty()
    try:
        command = [BINARY, config, "--sample", "--away", "--port", "0"]
        child = subprocess.Popen(command, stdin=slave, stdout=slave)
        try:
            descriptors = Path(f"/proc/{child.pid}/fd")
            until = time.monotonic() + 10
            while time.monotonic() < until:
                check(child.poll() is None, "Exited before opening the locked catalog")
                if any(file.resolve() == catalog for file in descriptors.iterdir()):
                    break
                time.sleep(.02)
            else:
                raise RuntimeError("Did not reach the locked sample archive")
            os.write(master, key)
            check(child.wait(timeout=5) == 0, "Did not stop during archive setup")
            if select.select([master], [], [], 0)[0]:
                check(b"Key " not in os.read(master, 4096), "Printed key during stalled setup")
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
    finally:
        os.close(master)
        os.close(slave)


def main():
    with tempfile.TemporaryDirectory() as tmp:
        profile = Path(tmp) / "test.toml"
        profile.write_text("".join(
            f"[[camera]]\nid='{c}'\nname='{c}'\ncodec='h264'\nurl='rtsps://127.0.0.1:1/{c}'\n"
            for c in ["a", "b", "c", "-entry", "-yard"]))
        blocked = subprocess.run([BINARY, profile, "--away", "--port", "0"],
                                 capture_output=True, stdin=subprocess.DEVNULL, timeout=10)
        check(blocked.returncode and not blocked.stdout, "Noninteractive key output")
        for mode in ["logout", "replace", "enter"]:
            trial(profile, mode)
        check(list(profile.parent.iterdir()) == [profile], "Unexpected persistent data")
        catalog = Path(tmp) / "sample.db"
        profile.write_text(f"archive_db='{catalog}'\nrecordings='{tmp}'\n" + profile.read_text())
        db = sqlite3.connect(catalog)
        try:
            db.execute("CREATE TABLE recordings(camera,path,start_time,end_time)")
            db.execute("BEGIN EXCLUSIVE")
            for key in [b"\n", b"\x04"]:  # Enter and terminal EOF
                stalled_startup(profile, catalog, key)
        finally:
            db.close()
    print("Verified terminal pairing, key reuse denial, camera scope, sign-out, profile changes and exit.")


if __name__ == "__main__":
    main()
