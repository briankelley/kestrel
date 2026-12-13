# Reviewing pull requests

Use a trusted copy of the review tool outside the pull request checkout. It queries GitHub without building or importing contributor code. Review outside contributions in a disposable environment with no home directory, camera access or credentials. Keep the workstation out of the runner pool. Never give a pull request a token with write access.

Run `python3 -I tools/review.py OWNER/REPO NUMBER` to check a revision. The tool checks the base, head, check providers, workflow, review threads and approvals. An outside contribution needs the owner's approval on the current revision. Changes outside source, tests and documentation need a separate maintainer change. A successful CodeRabbit check can still contain findings. Resolve those before merging. A passing result cannot establish that an implementation is safe.

Use `--merge FULL_HEAD_SHA` only for a deliberate squash merge. The tool reruns its checks and supplies that exact SHA to GitHub. It does not prevent a direct push or a merge in the web interface. GitHub checks the head at merge time. Keeping the base current also requires strict branch protection.

## Repository settings

Keep Actions read-only, pin allowed actions by full commit and deny fork secrets and write tokens. Review any new checkout revision before updating both the allowlist and workflow. Keep auto-merge off. Enable Dependabot alerts.

The file `main-ruleset.json` is a template. It has no effect until installed on GitHub. Check for an existing ruleset and confirm that all four checks run on main-bound pull requests before activation. With a single owner, the template requires a PR and resolved threads while the merge tool checks outside approvals. Once a second trusted reviewer is available, require an approval on the server too.

```sh
gh api repos/OWNER/REPO/rulesets
gh api -X POST repos/OWNER/REPO/rulesets --input .github/main-ruleset.json
gh api repos/OWNER/REPO/rules/branches/main
```

Before opening the repository to public contributions, require approval for all outside workflow runs, enable secret scanning and push protection where available, and test the rules with a deliberately failing PR. Keep fork builds on GitHub-hosted runners. Never run fork code in a privileged workflow.
