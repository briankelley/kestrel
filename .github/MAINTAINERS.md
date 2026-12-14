# Reviewing pull requests

Use a trusted copy of the review tool outside the pull request checkout. It queries GitHub without building or importing contributor code. Review outside contributions in a disposable environment with no access to the workstation, cameras or credentials. Keep the workstation out of the runner pool.

Run `python3 -I tools/review.py OWNER/REPO NUMBER` to check a revision. The tool checks the exact base and head, check providers, workflows, review threads and approvals. It rejects stale branches, incomplete comparisons and changes over 100 files. A successful CodeRabbit check can still contain findings. Resolve those before merging. A passing result cannot establish that an implementation is safe.

An outside contribution needs the owner's approval on the current revision and active protection on GitHub. Allow only Rust or CSS under src and tests, Markdown under docs and the top-level README. Handle build, dependency, workflow and other sensitive changes in a separate maintainer PR. Treat changes proposed by automation as outside contributions too.

This tool is read-only. It requires the trusted policy result on the exact base and head for every author. Follow the [independent verification steps](QUALITY.md) from a trusted installation, review the security assessment and check the revision again before using GitHub to squash and merge. A human maintainer makes that decision for all outside contributions. For work produced directly for the owner, follow the explicit delegation limits in the [review guide](QUALITY.md).

## Sensitive changes

GitHub shares a commit status across all PRs with the same head. The server applies the same path policy to every author, branch and fork. A change touching a sensitive path, including either side of a rename, needs explicit authorization from the personal repository owner. This applies to owner-authored PRs too. The local helper still rejects outside contributions that touch those paths.

Review the full comparison against current main first. Only the owner should run the following command, from a trusted shell, with the two full hashes they reviewed. Never give the owner's token to a workflow or a PR checkout.

```sh
base=FULL_REVIEWED_MAIN_SHA
head=FULL_REVIEWED_HEAD_SHA
gh api -X POST "repos/OWNER/REPO/statuses/$head" \
  -f state=success -f context="Kestrel owner authorization" \
  -f description="base=$base head=$head"
```

Rerun **Trusted change policy** on that exact revision. The workflow verifies the latest authorization status, its creator's numeric ID and both hashes. It rechecks the open PR, current main and the authorization's status ID before reporting success. Replacing a decision during a run requires a fresh run. Authorization covers every PR for this exact comparison. A new base or head needs fresh authorization. If the status has fallen outside the most recent 100 statuses, repeat the review and authorization. Organization repositories need a different owner policy.

### Withdrawing authorization

1. Hold merges and dismiss existing approvals on all PRs sharing this head. Post the owner status above with `state=failure` and the same two hashes.
2. Rerun **Trusted change policy** for the current comparison. Posting an owner status does not itself trigger the workflow or replace its previous result. [GitHub Actions concurrency](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency) queues policy runs by head SHA, including runs on other PRs. An in-flight run can finish before the withdrawal rerun starts.
3. Keep merges on hold until the queue drains and the latest `Kestrel change policy` status from GitHub Actions on this head shows `failure` for the expected hashes. A cancelled run or a workflow error before posting can leave a previous success visible. In that case, rerun the policy on the current comparison and verify again.

The owner status and required policy status are separate writes. GitHub checks the required status at merge time. The final authorization read and policy update cannot be atomic.

## Repository settings

Keep build jobs read-only, pin allowed actions by full commit and deny fork secrets and write tokens. Review new checkout revisions before updating both the allowlist and workflows. Keep auto-merge off. Enable Dependabot alerts.

The separate `pull_request_target` workflow inspects only GitHub metadata. It checks out two policy files from the trusted default branch and posts the `Kestrel change policy` status on the exact head. Its only write permission is commit statuses. Never check out or execute a proposed revision, interpolate PR text into commands, or load artifacts or caches in this job. Keep write access limited to trusted maintainers.

The checked-in `main-ruleset.json` is a **disabled** template. An Actions app ID and check name alone do not identify the workflow that produced a result. Restrict writes to trusted maintainers. Keep the active CodeQL rule and the required `quality` check in place when adding rules. Do not use a green web merge button to approve an outside contribution.

Land the policy on main first. Before enabling enforcement, bind required checks to trusted producers, arrange an independent reviewer and verify the effective rules on main. The template requires one approval, including for owner-authored PRs. It has no bypass actors. See [GitHub ruleset options](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets).

Run the trusted review tool separately. It checks the actual policy commit status, the Actions runs and their workflow paths for every pull request. When protection or provenance cannot be verified, leave the contribution unmerged.

Before accepting outside contributions, require approval for all outside workflow runs, enable secret scanning and push protection where available, and test a failing PR, a workflow change from a fork and a dismissed approval. Keep fork builds on GitHub-hosted runners.
