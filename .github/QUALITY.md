# Deciding on a pull request

A human maintainer makes the final decision. Check the revision again after
every push and after changes to the base branch.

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
unfinished implementations, explicit production panic macros, ignored tests
without reasons and certain unsafe or error-prone operations. Prefer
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

GitHub runs CodeQL separately. Review its findings along with the dependency
report. If a check changes, verify both a passing case and a case that should
fail before relying on it.
