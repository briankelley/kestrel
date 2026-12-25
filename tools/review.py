#!/usr/bin/python3 -I
"""Review GitHub metadata from a trusted copy. Never check out a pull request."""
import argparse
import json
import re
import subprocess
from pathlib import Path

WORKFLOWS = {"test": "ci.yml", "repository": "ci.yml", "quality": "quality.yml"}
ACTIONS = 15368
RABBIT = 347564
POLICY = "Kestrel change policy"
PROVIDERS = {**dict.fromkeys(WORKFLOWS, ACTIONS), "CodeRabbit": RABBIT}
CODEQL = 57789


def require(ok, message):
    if not ok:
        raise ValueError(message)


def outside(pr):
    repo = pr["base"]["repo"]
    return pr["user"]["id"] != repo["owner"]["id"] or pr["head"]["repo"]["id"] != repo["id"]


def revisions(pr):
    pair = pr["base"]["sha"], pr["head"]["sha"]
    require(all(re.fullmatch("[0-9a-f]{40}", sha) for sha in pair), "Invalid commit ID")
    return pair


def fetch_comparison(endpoint, api):
    # Squashing each parent in a stack preserves its commits on the child
    # branch. GitHub returns files only on page one of a paged comparison.
    def page(number):
        return api(f"{endpoint}?per_page=100&page={number}")

    def identity(data):
        return (data["base_commit"]["sha"], data["merge_base_commit"]["sha"],
                data["status"], data["total_commits"])

    first = page(1)
    total = first["total_commits"]
    require(type(total) is int and 0 < total <= 1000, "Invalid or oversized comparison")
    commits = []
    for start in range(0, total, 100):
        current = first if not start else page(start // 100 + 1)
        require(identity(current) == identity(first)
                and len(current["commits"]) == min(100, total - start), "Incomplete or stale comparison page")
        commits.extend(current["commits"])
    ids = {commit["sha"] for commit in commits}
    require(len(ids) == total and all(re.fullmatch("[0-9a-f]{40}", sha) for sha in ids),
            "Duplicate or invalid comparison commits")
    return dict(first, commits=commits)


def comparison_files(pr, diff):
    base, head = revisions(pr)
    commits = diff["commits"]
    require(not outside(pr) or len(commits) <= 250, "Outside change requires separate scope review")
    require(diff["base_commit"]["sha"] == diff["merge_base_commit"]["sha"] == base
            and diff["status"] == "ahead", "Update the branch to include the latest main")
    require(0 < len(commits) == diff["total_commits"] and commits[-1]["sha"] == head,
            "Incomplete comparison or wrong head")
    files = diff["files"]
    require(0 < len(files) == pr["changed_files"] <= 100, "Incomplete or large change set")
    for file in files:
        require(file.get("status") != "renamed" or file.get("previous_filename"),
                "Incomplete rename information")
    return files


def ordinary_paths(files):
    allowed = r"(?:src|tests)/[a-zA-Z0-9_/-]+\.(?:rs|css)|README\.md|docs/[a-zA-Z0-9_/-]+\.md"
    return all(re.fullmatch(allowed, name) for file in files
               for name in (file["filename"], file.get("previous_filename", file["filename"])))


def check_comparison(pr, diff):
    # This extra PR-specific restriction belongs only to the local review tool.
    files = comparison_files(pr, diff)
    if outside(pr):
        require(ordinary_paths(files),
                "Separate maintainer review needed for build, dependency, policy or other sensitive paths")


def check_protection(rules):
    reviews = [r["parameters"] for r in rules if r["type"] == "pull_request"]
    require(any(p["required_approving_review_count"] >= 1 and p["dismiss_stale_reviews_on_push"]
                and p["require_last_push_approval"] and p["required_review_thread_resolution"]
                for p in reviews), "GitHub must enforce current approvals and resolved threads")
    checks = [r["parameters"] for r in rules if r["type"] == "required_status_checks"]
    expected = PROVIDERS | {POLICY: ACTIONS}
    require(any(p["strict_required_status_checks_policy"] and set(expected.items()) <= {
        (item["context"], item.get("integration_id")) for item in p["required_status_checks"]
    } for p in checks), "Missing strict GitHub checks or wrong providers")


def policy_description(pr):
    base, head = revisions(pr)
    return f"base={base} head={head}"


def latest_status(statuses, context):
    # The statuses endpoint returns newest first, including superseded results.
    return next((s for s in statuses if s["context"].casefold() == context.casefold()), None)


def check_policy(pr, statuses):
    result = latest_status(statuses, POLICY)
    require(result and result["creator"]["login"] == "github-actions[bot]"
            and result["state"] == "success" and result["description"] == policy_description(pr),
            "Missing or unsuccessful change policy for this base and head")


def check_runs(runs, sha):
    suites = {}
    for name, app in {**PROVIDERS, "CodeQL": CODEQL}.items():
        found = [r for r in runs if r["name"].casefold() == name.casefold()]
        require(len(found) == 1, f"Missing or ambiguous check {name}")
        run = found[0]
        require(run["name"] == name and run["head_sha"] == sha and run["app"]["id"] == app
                and run["status"] == "completed" and run["conclusion"] == "success",
                f"Unverified, pending, skipped or unsuccessful check {name}")
        if app == RABBIT:
            require((run["output"]["summary"] or "").startswith("Result: Success - Review completed\n"),
                    "CodeRabbit did not confirm a completed review")
        if app == ACTIONS:
            workflow, suite = WORKFLOWS[name], run["check_suite"]["id"]
            require(suites.setdefault(workflow, suite) == suite, "Jobs came from different workflow runs")
    return suites


def check_workflow(pr, runs, suite, workflow):
    matching = [r for r in runs if r["check_suite_id"] == suite]
    require(len(matching) == 1, "Cannot identify one CI run for these checks")
    run = matching[0]
    head, base, number = pr["head"], pr["base"]["sha"], pr["number"]
    require(run["conclusion"] == "success" and run["event"] == "pull_request"
            and run["path"] == f".github/workflows/{workflow}" and run["head_sha"] == head["sha"]
            and run["head_repository"]["id"] == head["repo"]["id"] and run["head_branch"] == head["ref"],
            "CI must cover this branch and the latest commit")
    # GitHub can omit the pull_requests association for forks. The workflow
    # run name uses only GitHub's PR number and base SHA, never a PR title.
    if run["pull_requests"]:
        require(any(p["number"] == number and p["base"]["sha"] == base and p["head"]["sha"] == head["sha"]
                    for p in run["pull_requests"]), "CI belongs to a different PR or base")
    else:
        require(head["repo"]["id"] != pr["base"]["repo"]["id"]
                and run["display_title"] == f"Kestrel PR {number} on {base}",
                "Unverified fork or stale base. Update the branch to rerun CI")


def check_reviews(pr, reviews):
    owner = pr["base"]["repo"]["owner"]["id"]
    sha = pr["head"]["sha"]
    decisions = {}
    inline = architecture = additional = False
    for r in reviews:
        if r["state"] in ("APPROVED", "CHANGES_REQUESTED", "DISMISSED"):
            decisions[r["user"]["id"]] = (r["state"], r["commit_id"])
        if (r["user"]["login"] == "coderabbitai[bot]" and r["commit_id"] == sha
                and r["state"] != "DISMISSED"):
            # Reviews arrive chronologically. Only a fresh, explicit zero
            # summary for the same category can supersede a positive report.
            # Comments and quoted material later in a review cannot clear it.
            body = r["body"] or ""
            header = re.sub(r"^(?:\s*<!--[^>]*-->)*\s*", "", body).lstrip("*")
            if re.search(r"actionable comments posted:\D*[1-9]|\b[1-9]\d*\s+actionable comments?\s+inline\b",
                         body, re.I):
                inline = True
            elif re.match(r"(?:0 actionable comments? inline\b|actionable comments posted:\s*0\b)", header, re.I):
                inline = False
            if "actionable-architecture-row:start" in body or re.search(r"### Architecture review \([1-9]", body):
                architecture = True
            elif re.match(r"### Architecture review \(0\)", header, re.I):
                architecture = False
            if re.search(r"### Additional findings \([1-9]|Additional comments:\s*[1-9]", body, re.I):
                additional = True
            elif re.match(r"### Additional findings \(0\)", header, re.I):
                additional = False
    require(not inline and not architecture and not additional,
            "CodeRabbit reported findings on this revision. Review or fix before merging")
    require(all(state != "CHANGES_REQUESTED" for state, _ in decisions.values()), "Changes requested")
    if outside(pr):
        require(decisions.get(owner) == ("APPROVED", sha), "Owner approval required on the latest commit")


def api(endpoint, *args):
    out = subprocess.check_output(["/usr/bin/gh", "api", "--hostname", "github.com", endpoint, *args],
                                  cwd=Path.home(), timeout=40)
    return json.loads(out)


def check_threads(owner, name, number):
    query = """query($owner:String!, $name:String!, $n:Int!) {
        repository(owner:$owner,name:$name) { pullRequest(number:$n) {
            reviewThreads(first:100) { nodes { isResolved } pageInfo { hasNextPage } }
        } } }"""
    reply = api("graphql", "-f", "query=" + query, "-f", "name=" + name, "-f", "owner=" + owner, "-F", f"n={number}")
    threads = reply["data"]["repository"]["pullRequest"]["reviewThreads"]
    require(not threads["pageInfo"]["hasNextPage"] and all(t["isResolved"] for t in threads["nodes"]),
            "Unresolved or incomplete review threads")


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("repo", help="OWNER/REPO")
    args.add_argument("number", type=int)
    opt = args.parse_args()
    require(re.fullmatch(r"[\w.-]+/[\w.-]+", opt.repo) and opt.number > 0, "Invalid repository or PR")
    owner, name = opt.repo.split("/")
    root = "repos/" + opt.repo
    path = f"{root}/pulls/{opt.number}"
    pr = api(path)
    base, sha = revisions(pr)
    print(f"Checking #{opt.number} at {sha}")
    require(pr["state"] == "open" and not pr["draft"] and pr["base"]["ref"] == "main"
            and pr["mergeable"] is True, "Need an open, mergeable PR to main")
    check_comparison(pr, fetch_comparison(f"{root}/compare/{base}...{sha}", api))
    if outside(pr):
        try:
            check_protection(api(root + "/rules/branches/main"))
        except subprocess.SubprocessError:
            raise ValueError("Cannot verify GitHub protection for this outside contribution") from None
    check_policy(pr, api(f"{root}/commits/{sha}/statuses?per_page=100"))
    result = api(f"{root}/commits/{sha}/check-runs?per_page=100")
    require(result["total_count"] == len(result["check_runs"]), "Incomplete check list")
    for workflow, suite in check_runs(result["check_runs"], sha).items():
        runs = api(f"{root}/actions/workflows/{workflow}/runs?event=pull_request&head_sha={sha}&per_page=100")
        check_workflow(pr, runs["workflow_runs"], suite, workflow)
    require(pr["mergeable_state"] == "clean", "GitHub reports pending checks or a merge restriction")
    reviews = api(path + "/reviews?per_page=100")
    require(len(reviews) < 100, "Review history needs a separate check")
    check_reviews(pr, reviews)
    check_threads(owner, name, opt.number)
    require(api(root + "/commits/main")["sha"] == base, "Base moved. Recheck after updating")
    current = api(path)
    require(revisions(current) == (base, sha) and current["base"]["ref"] == "main"
            and current["state"] == "open" and not current["draft"]
            and current["mergeable_state"] == "clean" and current["mergeable"] is True,
            "PR changed during review")
    check_policy(current, api(f"{root}/commits/{sha}/statuses?per_page=100"))
    print("Metadata checks passed. Verify the exact revision independently before a human decision.")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, TypeError, subprocess.SubprocessError) as problem:
        raise SystemExit(f"Stopped. {problem}") from None
