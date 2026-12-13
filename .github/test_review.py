"""Offline regression checks for the maintainer's merge tool."""
from pathlib import Path
import runpy
import unittest

gate = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools/review.py"))
pr = {"changed_files": 1, "user": {"id": 2}, "head": {"repo": {"id": 2}, "sha": "new"},
      "base": {"repo": {"id": 1, "owner": {"id": 1}}}}


class Review(unittest.TestCase):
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
