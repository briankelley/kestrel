# Reviewing pull requests

Use a trusted copy of the review tool outside the pull request checkout. It queries GitHub without building or importing contributor code. Review outside contributions in a disposable environment with no access to the workstation, cameras or credentials. Keep the workstation out of the runner pool.

Run `python3 -I tools/review.py OWNER/REPO NUMBER` to check a revision. The tool checks the exact base and head, check providers, workflow, review threads and approvals. It rejects stale branches, incomplete comparisons and changes over 100 files. A successful CodeRabbit check can still contain findings. Resolve those before merging. A passing result cannot establish that an implementation is safe.

An outside contribution needs the owner's approval on the current revision and active protection on GitHub. Allow only Rust or CSS under src and tests, Markdown under docs and the top-level README. Handle build, dependency, workflow and other sensitive changes in a separate maintainer PR. Treat changes proposed by automation as outside contributions too.

Use `--merge FULL_HEAD_SHA` only for a deliberate squash merge. The tool repeats its checks and supplies that exact SHA to GitHub. It cannot prevent a direct push or a merge in the web interface. GitHub enforces the minimum approval count at merge time. With multiple trusted reviewers, any eligible approval can satisfy that count. The helper additionally checks the owner's approval just before requesting a merge.

## Repository settings

Keep build jobs read-only, pin allowed actions by full commit and deny fork secrets and write tokens. Review new checkout revisions before updating both the allowlist and workflows. Keep auto-merge off. Enable Dependabot alerts.

The separate `pull_request_target` workflow inspects only GitHub metadata. It checks out two policy files from the trusted default branch and posts the `Kestrel change policy` status on the exact head. Its only write permission is commit statuses. Never check out or execute a proposed revision, interpolate PR text into commands, or load artifacts or caches in this job. Keep write access limited to trusted maintainers.

The file `main-ruleset.json` is a template. It has no effect until installed on GitHub. Land the trusted policy on main first. Check for existing rulesets, confirm that all five checks run on a fresh PR to main and verify the providers. The ruleset requires one independent approval, including for owner-authored PRs. Arrange a second trusted reviewer before enabling it. There are no bypass actors.

```sh
gh api repos/OWNER/REPO/rulesets
gh api -X POST repos/OWNER/REPO/rulesets --input .github/main-ruleset.json
gh api repos/OWNER/REPO/rules/branches/main
```

Before accepting outside contributions, require approval for all outside workflow runs, enable secret scanning and push protection where available, and test a failing PR, a workflow change from a fork and a dismissed approval. Keep fork builds on GitHub-hosted runners.
