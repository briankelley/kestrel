"""Offline regression checks for the trusted policy and read-only review tool."""
import json
from pathlib import Path
import runpy
import subprocess
import unittest
from unittest.mock import patch

gate = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools/review.py"))
policy = runpy.run_path(str(Path(__file__).with_name("policy.py")))
pr = {"changed_files": 1, "user": {"id": 2}, "head": {"repo": {"id": 2}, "sha": "new"},
      "base": {"repo": {"id": 1, "owner": {"id": 1}}}}


class Review(unittest.TestCase):
    def setUp(self):
        self.base, self.head = "a" * 40, "b" * 40
        self.request = dict(pr, number=7, state="open", head=dict(pr["head"], sha=self.head),
                            base=dict(pr["base"], sha=self.base, ref="main",
                                      repo=dict(pr["base"]["repo"], full_name="org/test")))
        self.diff = dict(base_commit={"sha": self.base}, merge_base_commit={"sha": self.base},
                         commits=[{"sha": self.head}], status="ahead", total_commits=1,
                         files=[{"filename": "src/zoom.rs"}])
        self.owner_pr = dict(self.request, number=18, user={"id": 1},
                             head=dict(self.request["head"], repo={"id": 1}, ref="owner-branch"))
        self.description = f"base={self.base} head={self.head}"
        self.auth = dict(id=91, context=policy["AUTHORIZATION"], state="success", creator={"id": 1},
                         description=self.description)
        self.statuses = []

    def test_private_survey_filenames_are_rejected(self):
        tree = runpy.run_path(str(Path(__file__).with_name("check_tree.py")))
        for path in ("camera.device.json", "other/a.DEVICE.JSON"):
            self.assertFalse(tree["allowed_path"](path))
        self.assertTrue(tree["allowed_path"]("docs/devices.md"))

    def test_squashed_stack_comparison_requires_every_page(self):
        commits = [dict(sha=f"{i:040x}") for i in range(250)] + [dict(sha=self.head)]
        pages = [dict(self.diff, total_commits=251, commits=commits[i:i+100])
                 for i in range(0, 251, 100)]
        for page in pages[1:]:
            del page["files"]

        def fetch(middle):
            responses = iter((pages[0], middle, pages[2]))
            paths = []

            def api(path):
                paths.append(path)
                return next(responses)

            diff = gate["fetch_comparison"]("comparison", api)
            self.assertEqual(paths, [f"comparison?per_page=100&page={n}" for n in range(1, 4)])
            gate["check_comparison"](self.owner_pr, diff)
            return diff

        self.assertEqual(fetch(pages[1])["commits"], commits)
        for change in (dict(total_commits=2001), dict(commits=[]), dict(commits=pages[0]["commits"]),
                       dict(merge_base_commit={"sha": self.head})):
            self.assertRaises(ValueError, fetch, dict(pages[1], **change))
        pages[2]["commits"][-1] = dict(sha="d" * 40)
        self.assertRaises(ValueError, fetch, pages[1])

    def test_revision_binding(self):
        gate["check_comparison"](self.request, self.diff)
        for change in (dict(merge_base_commit={"sha": self.head}), dict(base_commit={"sha": self.head}),
                       dict(commits=[{"sha": self.base}]), dict(commits=[]), dict(status="diverged"),
                       dict(total_commits=251), dict(files=[])):
            self.assertRaises(ValueError, gate["check_comparison"], self.request, dict(self.diff, **change))
        for sha in ("main", self.head[:8], "../ref"):
            self.assertRaises(ValueError, gate["revisions"], dict(self.request, head={"sha": sha}))
        self.assertRaises(ValueError, gate["check_comparison"], dict(self.request, changed_files=101),
                          dict(self.diff, files=self.diff["files"] * 101))

    def inspect(self, request, approvals=None, trusted=None, event_request=None, updated=None, main=None):
        event = dict(number=request["number"], repository={"full_name": "org/test", "owner": {"id": 1}},
                     pull_request=event_request or request)
        snapshots = iter((request, updated or request))

        def api(path, *args):
            if path == f"repos/org/test/pulls/{request['number']}":
                return next(snapshots)
            if path == "repos/org/test/git/ref/heads/main":
                return {"object": {"sha": main or self.base}}
            if path == f"repos/org/test/compare/{self.base}...{self.head}?per_page=100&page=1":
                return self.diff
            if path == f"repos/org/test/commits/{self.head}/statuses?per_page=100":
                self.assertIsNotNone(approvals, "Ordinary changes must not need owner authorization")
                result = approvals() if callable(approvals) else approvals
                if isinstance(result, Exception):
                    raise result
                return result
            self.assertEqual(path, "repos/org/test/statuses/" + self.head)
            self.assertIn("context=" + gate["POLICY"], args)
            self.assertIn("description=" + self.description, args)
            self.statuses.append(args[3])

        policy["inspect"](event, "org/test", trusted or self.base, api)

    def test_metadata_only_policy(self):
        self.assertRaises(ValueError, self.inspect, self.request, trusted=self.head)
        stale = dict(self.request, head={"sha": "c" * 40})
        self.assertRaises(ValueError, self.inspect, self.request, event_request=stale)
        self.assertEqual(self.statuses, [])
        self.inspect(self.request)
        self.assertEqual(self.statuses, ["state=pending", "state=success"])

    def test_policy_writers_serialize_by_head_across_prs(self):
        workflow = Path(__file__).with_name("workflows").joinpath("policy.yml").read_text()
        before_jobs = workflow.split("\njobs:", 1)[0]
        block = before_jobs.split("\nconcurrency:\n", 1)[1].split("\n\n", 1)[0].splitlines()
        self.assertIn("  group: trusted-change-policy-${{ github.event.pull_request.head.sha }}", block)
        self.assertIn("  cancel-in-progress: false", block)
        self.assertIn("  queue: max", block)

    def test_policy_ref_change_while_in_flight_fails_the_original_head(self):
        for update in (dict(head={"sha": "c" * 40}), dict(state="closed"),
                       dict(base=dict(self.request["base"], sha="c" * 40))):
            self.assertRaises(SystemExit, self.inspect, self.request, updated=dict(self.request, **update))
            self.assertEqual(self.statuses[-2:], ["state=pending", "state=failure"])
        self.assertRaises(SystemExit, self.inspect, self.request, main="c" * 40)
        self.assertEqual(self.statuses[-2:], ["state=pending", "state=failure"])

    def test_withdrawal_or_replacement_during_inspection(self):
        self.diff["files"] = [{"filename": ".github/policy.py"}]
        withdrawn = dict(self.auth, id=92, state="failure")
        for latest in ([withdrawn, self.auth], [dict(self.auth, id=93), withdrawn, self.auth],
                       [], subprocess.CalledProcessError(1, "gh")):
            reads = iter(([self.auth], latest))
            self.assertRaises(SystemExit, self.inspect, self.owner_pr, lambda: next(reads))
            self.assertEqual(self.statuses[-2:], ["state=pending", "state=failure"])
        # A later rerun for a different PR on this head must see the withdrawal too.
        self.assertRaises(SystemExit, self.inspect, self.request, [withdrawn, self.auth])
        self.assertEqual(self.statuses[-2:], ["state=pending", "state=failure"])

    def test_signed_workstation_report(self):
        import base64
        import tempfile
        self.diff["files"] = [{"filename": ".github/workflows/ci.yml"}]
        project = dict(self.owner_pr["base"]["repo"])
        request = dict(self.owner_pr, draft=False, user={"id": 1, "type": "User"})
        with tempfile.TemporaryDirectory() as folder:
            key = Path(folder) / "test"
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key], check=True)
            public = " ".join(key.with_suffix(".pub").read_text().split()[:2])
            globals_ = policy["inspect"].__globals__
            with patch.dict(globals_, PROJECT=(project["full_name"], 1, 1), PUBLIC_KEY=public):
                digest = "9" * 64
                payload = policy["report_payload"](request, digest)
                signature = subprocess.check_output(["ssh-keygen", "-Y", "sign", "-q", "-n",
                                                     policy["NAMESPACE"], "-f", key], input=payload)
                token = base64.b64encode(signature).decode()
                body = f'Notes\r\n{policy["MARKER"]}{digest} {token} -->\r\n'
                signed = dict(request, body=body)
                self.inspect(request, [])
                self.assertEqual(self.statuses, ["state=pending"])
                self.inspect(signed, [])
                self.assertEqual(self.statuses[-2:], ["state=pending", "state=success"])
                for change in (dict(number=19), dict(draft=True), dict(user={"id": 2, "type": "User"}),
                               dict(user={"id": 1, "type": "Bot"}),
                               dict(head=dict(signed["head"], ref="other")),
                               dict(head=dict(signed["head"], repo={"id": 2})),
                               dict(body=body * 2), dict(body=body.replace(token, "a")),
                               dict(body=body.replace(digest, "8" * 64))):
                    self.assertRaises(SystemExit, self.inspect, dict(signed, **change), [])
                    self.assertEqual(self.statuses[-2:], ["state=pending", "state=failure"])
                for change in (dict(head=dict(signed["head"], sha="d" * 40)),
                               dict(base=dict(signed["base"], sha="e" * 40)),
                               dict(base=dict(signed["base"], repo=dict(project, full_name="org/other")))):
                    with self.assertRaises((ValueError, subprocess.CalledProcessError)):
                        policy["workstation_report"](dict(signed, **change))
                self.assertRaises(SystemExit, self.inspect, signed, [], updated=request)
                self.assertRaises(SystemExit, self.inspect, signed, [dict(self.auth, state="failure")])
                self.assertRaises(SystemExit, self.inspect, signed, [dict(self.auth, context="other")] * 100)
                for later in (self.auth, dict(self.auth, state="failure")):
                    decisions = iter(([], [later]))
                    self.assertRaises(SystemExit, self.inspect, signed, lambda: next(decisions))
            with patch.dict(globals_, PROJECT=("org/test", 1, 1)):
                self.assertRaises(SystemExit, self.inspect, signed, [])

    def test_shared_head_never_inherits_author_privileges(self):
        self.diff["files"][0]["previous_filename"] = ".github/workflows/ci.yml"
        for request in (self.owner_pr, self.request):
            self.assertRaises(SystemExit, self.inspect, request, [])
            self.assertEqual(self.statuses[-2:], ["state=pending", "state=failure"])
            self.inspect(request, [self.auth])
            self.assertEqual(self.statuses[-2:], ["state=pending", "state=success"])
        # Even with a shared approval the local helper requires a maintainer PR.
        gate["check_comparison"](self.owner_pr, self.diff)
        self.assertRaises(ValueError, gate["check_comparison"], self.request, self.diff)

    def test_sensitive_changes_need_exact_current_owner_authorization(self):
        self.diff["files"] = [{"filename": "Cargo.toml"}]
        for change in (dict(creator={"id": 2}), dict(creator=None), dict(state="pending"),
                       dict(state="failure", context=policy["AUTHORIZATION"].lower()),
                       dict(description=self.description.replace(self.head, self.base)),
                       dict(description=self.description.replace(self.base, self.head))):
            self.assertRaises(SystemExit, self.inspect, self.owner_pr, [dict(self.auth, **change), self.auth])
            self.assertEqual(self.statuses[-1], "state=failure")
        for missing in ([dict(self.auth, context=gate["POLICY"])], subprocess.CalledProcessError(1, "gh")):
            self.assertRaises(SystemExit, self.inspect, self.owner_pr, missing)
            self.assertEqual(self.statuses[-1], "state=failure")
        # No approval can override incomplete comparisons.
        self.diff["files"] = [{"filename": "src/x.rs", "status": "renamed"}]
        self.assertRaises(SystemExit, self.inspect, self.owner_pr, [self.auth])
        self.assertEqual(self.statuses[-1], "state=failure")

    def test_active_rules_required(self):
        template = json.loads(Path(__file__).with_name("main-ruleset.json").read_text())
        self.assertEqual(template["enforcement"], "disabled")
        rules = template["rules"]
        checks = next(r["parameters"]["required_status_checks"] for r in rules
                      if r["type"] == "required_status_checks")
        self.assertCountEqual([(c["context"], c["integration_id"]) for c in checks],
                              [(name, 15368) for name in ("test", "repository", "quality", "Kestrel change policy")])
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
        gate["check_comparison"](self.request, self.diff)
        for name in ("Cargo.lock", ".github/workflows/ci.yml", "build.rs", "tools/demo.py", ".cargo/config.toml"):
            for file in ({"filename": name}, {"filename": "src/zoom.rs", "previous_filename": name}):
                self.assertRaises(ValueError, gate["check_comparison"], self.request, dict(self.diff, files=[file]))

    def test_owner_requires_the_same_policy_result(self):
        request = dict(self.owner_pr, draft=False, mergeable=True)
        replies = iter([request, self.diff, []])
        calls = []

        def api(path, *args):
            calls.append((path, args))
            return next(replies)

        with patch.dict(gate["main"].__globals__, api=api), patch("sys.argv", ["review.py", "org/test", "18"]):
            with self.assertRaisesRegex(ValueError, "change policy"):
                gate["main"]()
        self.assertEqual(calls[-1], (f"repos/org/test/commits/{self.head}/statuses?per_page=100", ()))

    def test_no_merge_command(self):
        result = subprocess.run(
            ["/usr/bin/python3", "-I", gate["__file__"], "org/test", "18", "--merge", self.head],
            capture_output=True, text=True, timeout=5, env={"GH_PROMPT_DISABLED": "1", "HOME": "/nonexistent"})
        self.assertEqual(result.returncode, 2)
        self.assertIn("unrecognized arguments", result.stderr)

    def test_checks(self):
        suites = {"ci.yml": 1, "quality.yml": 2}
        jobs = [dict(name=n, head_sha="new", app={"id": gate["ACTIONS"]}, check_suite={"id": suites[path]},
                     status="completed", conclusion="success") for n, path in gate["WORKFLOWS"].items()]
        codeql = dict(jobs[0], name="CodeQL", app={"id": gate["CODEQL"]})
        checks = [*jobs, codeql]
        self.assertEqual(gate["check_runs"](checks, "new"), suites)
        for item in checks:
            others = [r for r in checks if r != item]
            with self.subTest(check=item["name"]):
                self.assertRaises(ValueError, gate["check_runs"], others, "new")
                self.assertRaises(ValueError, gate["check_runs"], checks + [item], "new")
                for change in (dict(head_sha="old"), dict(app={"id": 0}), dict(conclusion="skipped"),
                               dict(conclusion="failure"), dict(status="in_progress")):
                    self.assertRaises(ValueError, gate["check_runs"], others + [dict(item, **change)], "new")
        self.assertRaises(ValueError, gate["check_runs"], [dict(jobs[0], check_suite={"id": 4}),
                                                          *checks[1:]], "new")

    def test_fork_run_requires_exact_pr_base_and_source(self):
        request = dict(pr, number=7, head=dict(pr["head"], ref="topic"), base=dict(pr["base"], sha="base"))
        run = dict(check_suite_id=4, conclusion="success", event="pull_request", path=".github/workflows/ci.yml",
                   head_sha="new", head_repository={"id": 2}, head_branch="topic", pull_requests=[],
                   display_title="Kestrel PR 7 on base")
        gate["check_workflow"](request, [run], 4, "ci.yml")
        self.assertRaises(ValueError, gate["check_workflow"], request, [run], 4, "quality.yml")
        for change in (dict(display_title="Kestrel PR 7 on old"), dict(head_sha="old"),
                       dict(head_repository={"id": 1}), dict(head_branch="different"),
                       dict(event="push"), dict(path=".github/workflows/other.yml"),
                       dict(pull_requests=[dict(number=8)])):
            self.assertRaises(ValueError, gate["check_workflow"], request, [dict(run, **change)], 4, "ci.yml")

    def test_approvals(self):
        ok = dict(state="APPROVED", user={"id": 1, "login": "owner"}, commit_id="new")
        gate["check_reviews"](pr, [ok])
        for reviews in [[], [dict(ok, commit_id="old")], [ok, dict(ok, state="DISMISSED")],
                        [ok, dict(ok, state="CHANGES_REQUESTED")],
                        [ok, dict(ok, user={"id": 3, "login": "coderabbitai[bot]"},
                                  state="COMMENTED", body="actionable-architecture-row:start")]]:
            self.assertRaises(ValueError, gate["check_reviews"], pr, reviews)

    def test_review_summaries(self):
        bot = dict(user={"id": 3, "login": "coderabbitai[bot]"}, state="COMMENTED", commit_id=self.head)
        for body in ("**4 actionable comments inline**", "**1 actionable comment inline**",
                     "### Additional findings (1)", "Additional comments: 2",
                     "### Architecture review (1)", "**Actionable comments posted: 12**"):
            self.assertRaises(ValueError, gate["check_reviews"], self.owner_pr, [dict(bot, body=body)])
            gate["check_reviews"](self.owner_pr, [dict(bot, body=body, commit_id=self.base)])
        gate["check_reviews"](self.owner_pr, [dict(bot, body="**0 actionable comments inline**")])

    def test_only_a_new_clean_report_for_the_same_revision_clears_findings(self):
        bot = dict(user={"id": 3, "login": "coderabbitai[bot]"}, state="COMMENTED", commit_id=self.head)
        finding = dict(bot, body="**1 actionable comment inline**")
        clean = dict(bot, body="<!-- coderabbit-ai-generated:v1 -->\n**0 actionable comments inline**")
        gate["check_reviews"](self.owner_pr, [finding, clean])
        for reviews in ([clean, finding], [finding, dict(clean, commit_id=self.base)],
                        [finding, dict(clean, user={"id": 2, "login": "someone"})],
                        [finding, dict(bot, body="Other update\n**0 actionable comments inline**")],
                        [dict(bot, body="### Additional findings (1)"), clean],
                        [dict(bot, body="actionable-architecture-row:start"), clean]):
            self.assertRaises(ValueError, gate["check_reviews"], self.owner_pr, reviews)


if __name__ == "__main__":
    unittest.main()
