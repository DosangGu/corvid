# Workflow, PRs, and TODOs

Always-on single-PR worktree, commit, PR handoff, and TODO formatting rules live in
[`AGENTS.md`](../../AGENTS.md#core-workflow-prs-and-scope). This guide covers detailed
`feature/*` and `release/*` branch procedures, TODO-to-issue automation details, and
GitHub Release titles.

## Branch and Git Worktree Workflow

Follow [`AGENTS.md`](../../AGENTS.md#core-workflow-prs-and-scope) for single-PR
worktree, CI follow-through, PR handoff, and cleanup rules. Use the workflows below
for multi-PR features and on-demand patch releases.

### Feature Integration Branches (`feature/<name>`)

Use a `feature/<name>` integration branch (kebab-case) only for large features
that span multiple reviewable PRs. Single-PR tasks continue targeting `main`
directly (`feat/<topic>`, `fix/<topic>`, `docs/<topic>`, `ci/<topic>`). Reserve
the `feature/` prefix exclusively for integration branches so branch protection
and CI triggers apply predictably.

1. Create `feature/<name>` from the latest `origin/main` and push it to
   `origin`.
2. Start each sub-task in a dedicated task branch and Git worktree based on
   `origin/feature/<name>`, then open a sub-PR targeting `feature/<name>`.
3. Sub-PRs automatically run lightweight CI (**Checks / Basics** plus matching
   **Checks / Feature** and **Checks / Advisories** checks). Run relevant local
   tests and lints before opening.
4. Merge sub-PRs into `feature/<name>` using **squash merge** so each sub-task
   lands as one focused commit on `feature/<name>`.
5. When incorporating newer `main` changes into `feature/<name>`, use a
   **merge commit** (`git merge origin/main`, GitHub's "Update branch", or a
   sync PR). Never rebase or force-push `feature/<name>`.
6. When the feature is complete, open a PR from `feature/<name>` to `main`,
   follow **Checks / Basics**, **Checks / Release** (cross-platform builds,
   runtime/workspace tests, UI suites, and WSL 2 qualification), and any
   matching **Checks / Advisories** checks to completion, and merge using a
   **merge commit** so the squashed sub-PR commit history is preserved on
   `main`.
7. Remove local task worktrees and artifacts once finished; GitHub deletes the
   merged `feature/<name>` branch automatically via `delete_branch_on_merge`.

`refs/heads/feature/**` is protected by the `feature-branches` repository
ruleset, which blocks force-pushes, requires PRs with resolved review threads
and a passing `PR basics` status check, allows `merge` and `squash` merges, and
permits creating and deleting `feature/*` branches.

### Release Maintenance Branches (`release/<major>.<minor>`)

Minor and major releases (`vX.Y.0`) are cut directly from `main`. Use an
on-demand `release/<major>.<minor>` maintenance branch (for example
`release/0.14`) only when patching the latest released minor line after `main`
has already moved on with newer work. Reserve the `release/` prefix exclusively
for these maintenance branches so branch protection and CI triggers apply
predictably. Only the latest released minor line receives patches; once the next
minor release ships, retire the previous `release/<major>.<minor>` branch.

1. Create `release/<major>.<minor>` from the released tag (for example
   `v0.14.0`; repository admin privileges are required because the
   `release-branches` ruleset restricts branch creation) and push it to
   `origin`.
2. Land patch-release fix PRs in dedicated task branches and Git worktrees
   targeting `origin/release/<major>.<minor>` by default, so fixes flow back to
   `main` through the single back-merge in step 5 without duplicate cherry-pick
   commits. Reserve fixing on `main` first and cherry-picking (or porting) for
   exceptions—such as when `main` has heavily refactored the affected area or
   the fix needs soak validation on `main` before patching. Bugs that do not
   need an immediate patch release still target `main` directly. Full
   `main`-equivalent PR CI (**Checks / Basics**, **Checks / Release**,
   and matching **Checks / Advisories** checks) runs
   automatically for non-documentation PRs; merge with **squash merge** (or a
   **merge commit**).
3. Open a release preparation PR targeting `release/<major>.<minor>` (for
   example `chore: prepare Corvid v0.14.1`) that updates `Cargo.toml`,
   `Cargo.lock`, and `deploy/release-notes.md`, which runs **Checks / Basics**,
   **Checks / Release**, and **Checks / Advisories**.
4. After merging the preparation PR, tag the merged commit `vX.Y.Z` on
   `release/<major>.<minor>` and push the tag. **Publish Corvid Release**
   qualifies the tag, publishes the GitHub Release (with SemVer-guarded
   `--latest`), and publishes crates to crates.io.
5. Back-merge `release/<major>.<minor>` into `main` via a **dedicated
   back-merge branch cut from `origin/main`** (for example
   `chore/backmerge-release-0.14` running `git merge --no-ff
   origin/release/0.14`). Resolve any `Cargo.toml`, `Cargo.lock`, and
   `deploy/release-notes.md` conflicts on that branch (keep `main`'s newer
   version and release notes if `main` has already moved to a newer minor;
   otherwise adopt the patch version while keeping `main`'s newer crates and
   lockfile via `cargo update --workspace`). Merge the back-merge PR into `main`
   using a **merge commit** (never squash merge) so Git preserves
   `release/<major>.<minor>` as an ancestor of `main`.
   - **Never** merge `main` into `release/<major>.<minor>`.
   - **Never** rebase or force-push `release/<major>.<minor>`.
6. TODO comments added on `release/<major>.<minor>` sync via the [TODO to Issue
   workflow](../../.github/workflows/todo-to-issue.yml) when the release branch
   is back-merged into `main`.

`refs/heads/release/**` is protected by the `release-branches` repository
ruleset, which blocks creation by non-admins, deletion, and force-pushes;
requires PRs with at least one approving review, code owner review, resolved
review threads, and a passing `PR basics` status check; and allows `merge` and
`squash` merges.

## TODO-to-Issue Automation

Complete any changes required for the current task to work correctly as part of the
current task, and follow [`AGENTS.md`](../../AGENTS.md#core-workflow-prs-and-scope)
for TODO comment formatting.

The [TODO to Issue workflow](../../.github/workflows/todo-to-issue.yml) uses
[alstr/todo-to-issue-action](https://github.com/alstr/todo-to-issue-action) to
create GitHub issues from TODO comments added by pushes to `main` (including
merged PRs; TODOs added across sub-PRs on a `feature/<name>` branch are synced
when `feature/<name>` merges to `main`):

- The workflow turns each comment line immediately below the `TODO:` title into a
  separate paragraph in the issue body.
- Removing a TODO attempts to close its matching issue. Without an explicit
  `Issue URL:` comment, the action matches issues by title, so use unique
  titles and preserve any `Issue URL:` line when editing a tracked TODO.
- The workflow does not insert URLs or commit changes, ignores Markdown files,
  and processes only the pushed diff.

Example:

```rust
// TODO: Isolate Desktop ANSI parsing from the UI lock
// Publish a completed screen snapshot so large frames cannot block UI/input reads.
```

## GitHub Release Titles

Use the exact version tag as the GitHub Release title, such as `v0.1.2` or
`v0.2.0-rc.1`. Do not add `Corvid`, a product name, or any other prefix or
suffix.
