"""Check tracked files without running project code or printing potentially private data."""
import re
import subprocess
import sys
from pathlib import PurePosixPath


def git(*args):
    return subprocess.check_output(["git", *args])


def allowed_path(path):
    lower = path.lower()
    name = PurePosixPath(lower).name
    return not (
        lower.startswith(("screenshots/", "recordings/", ".secrets/"))
        or ".motion-zones/" in lower
        or ".web-access/" in lower
        or ".web-keys/" in lower
        or name.endswith(".device.json")
        or name in {"cameras.toml", "hosts.yml", "id_rsa", "id_ed25519", ".git-credentials"}
        or name.startswith(".env")
        or re.search(r"\.(mp4|mkv|webm|png|jpe?g|webp|gif|pcap|part|db|sqlite3?|pem|key|p12|env|log)([-.].*)?$", name)
    )


# Never include matched bytes or untrusted filenames in Actions log commands.
SENSITIVE = re.compile(
    rb"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----|gh[pousr]_[0-9A-Za-z]{30,}|github_pat_[0-9A-Za-z_]{40,}"
)


def main():
    issues = 0
    for entry in git("ls-tree", "-rz", "--full-tree", "HEAD").split(b"\0"):
        if not entry:
            continue
        meta, name = entry.split(b"\t", 1)
        mode, kind, sha = meta.split()
        if kind != b"blob" or mode not in (b"100644", b"100755") or not allowed_path(name.decode()):
            issues += 1
            continue
        if int(git("cat-file", "-s", sha)) > 2_000_000:
            issues += 1
            continue
        contents = git("cat-file", "blob", sha)
        if SENSITIVE.search(contents) or b"\0" in contents:
            issues += 1
    if issues:
        sys.exit(f"Review {issues} unexpected binary, private, linked, oversized or sensitive file(s)")
    print("Tracked file checks passed")


if __name__ == "__main__":
    main()
