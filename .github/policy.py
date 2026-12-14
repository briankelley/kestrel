"""Post a status from trusted main using only GitHub metadata."""
import base64
import json
import os
import re
import runpy
import subprocess
import tempfile
from pathlib import Path

gate = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools/review.py"))
AUTHORIZATION = "Kestrel owner authorization"

PUBLIC_KEY = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICkaQYr31YOm+WBblgkokF6xbpPsm6nvII6HGh7iqIYq"
PROJECT = ("briankelley/kestrel", 1494278100, 941328)
MARKER = "<!-- kestrel-verification-v1 "
NAMESPACE = "kestrel-verified-owner-pr-v1"


def eligible(pr):
    repo = pr["base"]["repo"]
    return ((repo["full_name"], repo["id"], repo["owner"]["id"]) == PROJECT
            and not gate["outside"](pr) and pr["user"]["type"] == "User"
            and pr.get("draft") is False and pr["base"]["ref"] == "main")


def report_payload(pr, digest):
    base, head = gate["revisions"](pr)
    if not eligible(pr):
        raise ValueError("Ineligible verification report")
    return json.dumps(dict(project=PROJECT, number=pr["number"], ref=pr["head"]["ref"],
                           base=base, head=head, evidence=digest),
                      sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode("ascii")


def workstation_report(pr):
    body = pr.get("body") or ""
    match = re.search(r"^<!-- kestrel-verification-v1 ([0-9a-f]{64}) ([A-Za-z0-9+/=]{1,1024}) -->\r?$",
                      body, re.MULTILINE)
    if not match or body.count(MARKER) != 1:
        raise ValueError("Expected one verification report")
    digest, signature = match.groups()
    message = report_payload(pr, digest)
    with tempfile.TemporaryDirectory() as directory:
        allowed = Path(directory) / "allowed"
        signed = Path(directory) / "signature"
        allowed.write_text("kestrel-controller " + PUBLIC_KEY + "\n", encoding="ascii")
        signed.write_bytes(base64.b64decode(signature, validate=True))
        subprocess.run(["/usr/bin/ssh-keygen", "-Y", "verify", "-n", NAMESPACE, "-I",
                        "kestrel-controller", "-f", allowed, "-s", signed], input=message,
                       check=True, timeout=10, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return digest, signature


def inspect(event, repo, trusted_sha, api):
    root = "repos/" + repo
    number = event["number"]
    if type(number) is not int or number < 1 or event["repository"]["full_name"] != repo:
        raise ValueError("Unexpected repository or PR")
    base, head = gate["revisions"](event["pull_request"])

    def current_pr():
        pr = api(f"{root}/pulls/{number}")
        if (pr["number"] != number or pr["state"] != "open" or pr["base"]["ref"] != "main"
                or pr["base"]["repo"]["full_name"] != repo or base != trusted_sha
                or gate["revisions"](pr) != (base, head)):
            raise ValueError("Stale or mismatched PR event")
        return pr

    pr = current_pr()
    description = gate["policy_description"](pr)

    def authorization_id(snapshot):
        statuses = api(f"{root}/commits/{head}/statuses?per_page=100")
        approval = gate["latest_status"](statuses, AUTHORIZATION)
        # An explicit decision always takes precedence, including a withdrawal.
        # A full page could hide a previous withdrawal. Never fall back then.
        if approval is None and len(statuses) < 100:
            if eligible(snapshot) and MARKER not in (snapshot.get("body") or ""):
                return "waiting"
            return workstation_report(snapshot)
        owner = event["repository"]["owner"]["id"]
        if not (type(owner) is int and owner > 0 and approval and approval["state"] == "success"
                and approval["creator"]["id"] == owner and approval["description"] == description
                and type(approval["id"]) is int and approval["id"] > 0):
            raise ValueError("Missing owner authorization for sensitive changes")
        return approval["id"]

    def post(state):
        api(f"{root}/statuses/{head}", "-X", "POST", "-f", "state=" + state,
            "-f", "context=" + gate["POLICY"], "-f", "description=" + description)

    post("pending")
    try:
        # A shared head or matching login never grants signing authority.
        diff = gate["fetch_comparison"](f"{root}/compare/{base}...{head}", api)
        files = gate["comparison_files"](pr, diff)
        authorization = None if gate["ordinary_paths"](files) else authorization_id(pr)
        # A queued run can be old. Check the live refs and the exact owner
        # decision again immediately before publishing for this commit.
        latest = current_pr()
        if api(f"{root}/git/ref/heads/main")["object"]["sha"] != base:
            raise ValueError("Main changed during inspection")
        if authorization is not None and authorization_id(latest) != authorization:
            raise ValueError("Owner authorization changed during inspection")
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        post("failure")
        raise SystemExit("Change policy failed. Check the base, size, paths and owner authorization.") from None
    if authorization == "waiting":
        print("Waiting for verified evidence on this revision.")
        return
    post("success")


if __name__ == "__main__":
    if os.environ["GITHUB_EVENT_NAME"] != "pull_request_target" or os.environ["GITHUB_REF"] != "refs/heads/main":
        raise SystemExit("Trusted main workflow required")
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    inspect(event, os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_SHA"], gate["api"])
