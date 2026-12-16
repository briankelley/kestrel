# Deciding on a pull request

A human maintainer makes the final merge decision for outside contributions,
including dependency bots and changes of uncertain origin. Moving those
changes to an owner branch leaves that requirement in place.

For work produced directly for the owner, the owner may explicitly delegate
the merge decision through a trusted channel outside the proposed changes.
Verify that the entire change is covered. An author's name or access to the
repository alone is insufficient. The same checks apply in either case.
Check the revision again after every push and after changes to the base branch.

- **Wait** if checks are missing, skipped, pending or failing, a review is
  rate-limited, or a discussion is unresolved. A green CodeRabbit check
  confirms completion and can accompany actionable findings.
- **Investigate** any finding affecting camera access, recording loss, data
  deletion, dependencies, build scripts, permissions or the checks themselves.
  Ask for evidence and a regression test. Use an isolated runner for outside
  changes. Never hand a contributor workflow keys or production access.
- **Decide** when the summary describes the intended behavior, risks and
  verification, the current revision passes review and every material finding
  has a demonstrated resolution. A successful run cannot prove correctness.

## What the checks cover

The **test** job checks formatting, Clippy on all targets and features, Rustdoc,
tests, builds and synthetic recording on loopback. The manifest rejects
`todo!`, `unimplemented!`, `unreachable!`, production `panic!`, ignored
tests without reasons and certain unsafe or error-prone operations. Prefer
`#[expect(specific_lint, reason = "...")]` at the smallest scope. An obsolete
expectation is an error. Avoid broad suppressions. A direct panic check does
not cover all possible runtime panics.

The **quality** job checks tracked files for private material and runs
`cargo audit` against the lockfile outside the project directory on every PR,
on main and weekly. Vulnerabilities fail. Known warnings are visible in the
job summary and matched by kind, advisory, crate and version. Changes in either
direction require attention. Remove retired entries from
[the list](verify_audit.py) as part of an upgrade. Never regenerate the list
blindly. A proposed exception needs a concrete impact assessment and removal
plan. Dependabot proposes weekly Cargo updates.

The GTK 3 and GStreamer bindings share one patched GLib crate. When
upgrading either binding, run `cargo tree --locked -i glib` and check
that both resolve to the same version. An upgrade to a direct dependency
alone can leave a second, affected copy in the lockfile. The audit fails
if [RUSTSEC-2024-0429](https://rustsec.org/advisories/RUSTSEC-2024-0429.html)
or either retired build dependency warning returns. Keep the Clippy
checks on borrowed variant string iteration as a precaution.

The required quality result is feedback from the proposed revision. The PR
can change the workflow itself. Before giving a go-ahead, independently check
the exact head with a trusted installation of the policy outside the PR.
Run the following from a reviewed copy with Git, Python 3 and cargo-audit
0.23.0 on PATH. Substitute the public repository, PR number and full head SHA.

```sh
python3 -I .github/verify_revision.py OWNER/REPO NUMBER HEAD_SHA
```

This fetches Git objects into an empty bare repository. It checks the head
against the requested SHA, scans tracked blobs and audits the lockfile. It
never checks out or runs the proposed code. Hold the PR if either scan fails.
A change to policy requires a separate review before updating the trusted copy.

GitHub runs CodeQL separately. Review its findings along with the dependency
report. If a check changes, verify both a passing case and a case that should
fail before relying on it.
