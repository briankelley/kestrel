"""Post a status from trusted main using only GitHub metadata."""
import json
import os
import runpy
import subprocess
from pathlib import Path

gate = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools/review.py"))
AUTHORIZATION = "Kestrel owner authorization"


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

    def authorization_id():
        statuses = api(f"{root}/commits/{head}/statuses?per_page=100")
        approval = gate["latest_status"](statuses, AUTHORIZATION)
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
        # GitHub shares this status across every PR with the same head. Never
        # use PR authorship, head repository or branch name to grant access.
        files = gate["comparison_files"](pr, api(f"{root}/compare/{base}...{head}"))
        authorization = None if gate["ordinary_paths"](files) else authorization_id()
        # A queued run can be old. Check the live refs and the exact owner
        # decision again immediately before publishing for this commit.
        current_pr()
        if api(f"{root}/git/ref/heads/main")["object"]["sha"] != base:
            raise ValueError("Main changed during inspection")
        if authorization is not None and authorization_id() != authorization:
            raise ValueError("Owner authorization changed during inspection")
    except (ValueError, KeyError, TypeError, subprocess.SubprocessError):
        post("failure")
        raise SystemExit("Change policy failed. Check the base, size, paths and owner authorization.") from None
    post("success")


if __name__ == "__main__":
    if os.environ["GITHUB_EVENT_NAME"] != "pull_request_target" or os.environ["GITHUB_REF"] != "refs/heads/main":
        raise SystemExit("Trusted main workflow required")
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    inspect(event, os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_SHA"], gate["api"])
