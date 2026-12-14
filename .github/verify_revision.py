"""Independently check a public GitHub PR with policy from a trusted installation."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

POLICY = Path(__file__).resolve().parent


def check(repo, number, head):
    if not (re.fullmatch(r"[\w.-]+/[\w.-]+", repo, re.ASCII)
            and all(name not in {".", ".."} for name in repo.split("/"))
            and number > 0 and re.fullmatch("[0-9a-f]{40}", head)):
        raise ValueError("Invalid repository, PR number or revision")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        bare = root / "objects.git"
        # Use anonymous HTTPS. Never use local credential helpers or URL rewrites.
        env = {"PATH": os.environ["PATH"], "HOME": tmp, "GIT_CONFIG_NOSYSTEM": "1",
               "GIT_TERMINAL_PROMPT": "0", "GIT_ALLOW_PROTOCOL": "https"}

        def git(*args):
            return subprocess.check_output(["git", *args], cwd=root, env=env, timeout=90)

        git("init", "--quiet", "--bare", str(bare))
        git("-C", str(bare), "fetch", "--quiet", "--no-tags", "--no-recurse-submodules",
            "--depth=1", f"https://github.com/{repo}.git", f"refs/pull/{number}/head")
        actual = git("-C", str(bare), "rev-parse", "--verify", "FETCH_HEAD^{commit}").decode().strip()
        if actual != head:
            raise ValueError("PR revision changed")
        git("-C", str(bare), "update-ref", "--no-deref", "HEAD", head)
        subprocess.run([sys.executable, "-I", POLICY / "check_tree.py"], cwd=bare,
                       env=env, check=True, timeout=90)
        # check_tree has already rejected links and oversized files.
        (root / "Cargo.lock").write_bytes(git("-C", str(bare), "cat-file", "blob", "HEAD:Cargo.lock"))
        # The operator's Cargo home may contain audit filters. Start with
        # an empty one and fetch fresh advisory data for this check.
        audit_env = {**env, "CARGO_HOME": str(root / ".cargo")}
        # Cache only the advisory database. cargo-audit refreshes it on each run.
        cache = Path.home() / ".cache" / "kestrel-review"
        cache.mkdir(mode=0o700, parents=True, exist_ok=True)
        with (root / "report.json").open("wb") as report:
            subprocess.run(["cargo-audit", "audit", "--db", cache / "advisory-db",
                            "--file", "Cargo.lock", "--json"],
                           cwd=root, env=audit_env, stdout=report, check=True, timeout=900)
        subprocess.run([sys.executable, "-I", POLICY / "verify_audit.py", "report.json"],
                       cwd=root, check=True, timeout=15)
        print(f"Independent checks passed for {head}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repository")
    parser.add_argument("number", type=int)
    parser.add_argument("head")
    args = parser.parse_args()
    check(args.repository, args.number, args.head)
