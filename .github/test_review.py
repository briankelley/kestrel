"""Offline regression checks for the trusted policy and merge tool."""
import json
from pathlib import Path
import runpy
import unittest

gate = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools/review.py"))
policy = runpy.run_path(str(Path(__file__).with_name("policy.py")))
pr = {"changed_files": 1, "user": {"id": 2}, "head": {"repo": {"id": 2}, "sha": "new"},
      "base": {"repo": {"id": 1, "owner": {"id": 1}}}}


class Review(unittest.TestCase):
    def setUp(self):
        self.base, self.head = "a" * 40, "b" * 40
        self.request = dict(pr, number=7, head=dict(pr["head"], sha=self.head),
                            base=dict(pr["base"], sha=self.base, ref="main",
                                      repo=dict(pr["base"]["repo"], full_name="org/test")))
        self.diff = dict(base_commit={"sha": self.base}, merge_base_commit={"sha": self.base},
                         commits=[{"sha": self.head}], status="ahead", total_commits=1,
                         files=[{"filename": "src/zoom.rs"}])

    def test_revision_binding(self):
        gate["check_comparison"](self.request, self.diff)
        for change in (dict(merge_base_commit={"sha": self.head}), dict(base_commit={"sha": self.head}),
                       dict(commits=[{"sha": self.base}]), dict(commits=[]), dict(status="diverged"),
                       dict(total_commits=251), dict(files=[])):
            self.assertRaises(ValueError, gate["check_comparison"], self.request, dict(self.diff, **change))
        for sha in ("main", self.head[:8], "../ref"):
            self.assertRaises(ValueError, gate["revisions"], dict(self.request, head={"sha": sha}))
        self.assertRaises(ValueError, gate["check_paths"], dict(pr, changed_files=101), self.diff["files"] * 101)

    def test_metadata_only_policy(self):
        event = dict(number=7, repository={"full_name": "org/test"}, pull_request=self.request)
        statuses = []

        def api(path, *args):
            if path == "repos/org/test/pulls/7":
                return self.request
            if path == f"repos/org/test/compare/{self.base}...{self.head}":
                return self.diff
            self.assertEqual(path, "repos/org/test/statuses/" + self.head)
            self.assertIn("context=" + gate["POLICY"], args)
            self.assertIn("description=PR 7 on " + self.base, args)
            statuses.append(args[3])

        inspect = policy["inspect"]
        self.assertRaises(ValueError, inspect, event, "org/test", self.head, api)
        stale = dict(event, pull_request=dict(self.request, head={"sha": "c" * 40}))
        self.assertRaises(ValueError, inspect, stale, "org/test", self.base, api)
        self.assertEqual(statuses, [])
        inspect(event, "org/test", self.base, api)
        self.assertEqual(statuses, ["state=pending", "state=success"])
        self.diff["files"][0]["previous_filename"] = ".github/workflows/ci.yml"
        self.assertRaises(SystemExit, inspect, event, "org/test", self.base, api)
        self.assertEqual(statuses[-2:], ["state=pending", "state=failure"])

    def test_active_rules_required(self):
        rules = json.loads(Path(__file__).with_name("main-ruleset.json").read_text())["rules"]
        gate["check_protection"](rules)
        self.assertRaises(ValueError, gate["check_protection"], [])
        for rule in rules:
            if "parameters" not in rule:
                continue
            for key, value in list(rule["parameters"].items()):
                if key in ("allowed_merge_methods", "require_code_owner_review"):
                    continue
                rule["parameters"][key] = value[:-1] if isinstance(value, list) else 0
                self.assertRaises(ValueError, gate["check_protection"], rules)
                rule["parameters"][key] = value

    def test_latest_status_for_this_base(self):
        ok = dict(context=gate["POLICY"], creator={"login": "github-actions[bot]"},
                  state="success", description=gate["policy_description"](self.request))
        gate["check_policy"](self.request, [ok])
        for change in (dict(creator={"login": "unknown"}), dict(state="pending"), dict(description="stale")):
            self.assertRaises(ValueError, gate["check_policy"], self.request, [dict(ok, **change), ok])

    def test_forks(self):
        gate["check_paths"](pr, [{"filename": "src/zoom.rs"}])
        for name in ("Cargo.lock", ".github/workflows/ci.yml", "build.rs", "tools/demo.py", ".cargo/config.toml"):
            for file in ({"filename": name}, {"filename": "src/zoom.rs", "previous_filename": name}):
                self.assertRaises(ValueError, gate["check_paths"], pr, [file])
        self.assertRaises(ValueError, gate["check_paths"], pr, [])

    def test_checks(self):
        jobs = [dict(name=n, head_sha="new", app={"id": gate["ACTIONS"]}, check_suite={"id": 1},
                     status="completed", conclusion="success") for n in gate["REQUIRED"]]
        bot = dict(jobs[0], name="CodeRabbit", app={"id": gate["RABBIT"]})
        self.assertEqual(gate["check_runs"]([*jobs, bot], "new"), 1)
        for bad in [[], [bot, bot], [dict(bot, head_sha="old")], [dict(bot, app={"id": 0})],
                    [dict(bot, conclusion="skipped")], [dict(bot, status="in_progress")]]:
            self.assertRaises(ValueError, gate["check_runs"], jobs + bad, "new")

    def test_fork_run_requires_exact_pr_base_and_source(self):
        request = dict(pr, number=7, head=dict(pr["head"], ref="topic"), base=dict(pr["base"], sha="base"))
        run = dict(check_suite_id=4, conclusion="success", event="pull_request", path=".github/workflows/ci.yml",
                   head_sha="new", head_repository={"id": 2}, head_branch="topic", pull_requests=[],
                   display_title="Kestrel PR 7 on base")
        gate["check_workflow"](request, [run], 4)
        for change in (dict(display_title="Kestrel PR 7 on old"), dict(head_sha="old"),
                       dict(head_repository={"id": 1}), dict(head_branch="different"),
                       dict(event="push"), dict(path=".github/workflows/other.yml"),
                       dict(pull_requests=[dict(number=8)])):
            self.assertRaises(ValueError, gate["check_workflow"], request, [dict(run, **change)], 4)

    def test_approvals(self):
        ok = dict(state="APPROVED", user={"id": 1, "login": "owner"}, commit_id="new")
        gate["check_reviews"](pr, [ok])
        for reviews in [[], [dict(ok, commit_id="old")], [ok, dict(ok, state="DISMISSED")],
                        [ok, dict(ok, state="CHANGES_REQUESTED")],
                        [ok, dict(ok, user={"id": 3, "login": "coderabbitai[bot]"},
                                  state="COMMENTED", body="actionable-architecture-row:start")]]:
            self.assertRaises(ValueError, gate["check_reviews"], pr, reviews)


if __name__ == "__main__":
    unittest.main()
