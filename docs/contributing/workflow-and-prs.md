# Workflow, PRs, and TODOs

## Branch and Git Worktree Workflow

Start each independent task in a dedicated branch and Git worktree based on the
latest `origin/main`. Make and validate the task's changes in that worktree,
preserving unrelated work in other worktrees.

- Do not commit or push task changes directly to `main` or directly to an
  existing `feature/*` integration branch.
- Push the task branch and open one PR per coherent unit of work against `main`
  (or against `feature/<name>` for a multi-PR feature sub-task).
- Follow the PR's CI checks through completion and fix failures before declaring
  it ready for review. Report any checks that remain pending or blocked explicitly.
- Hand off the PR URL with validation results and any limitations, and leave the
  PR open for review unless the user requests a merge.
- After completing a task, remove its local build artifacts, temporary files, and
  dedicated worktree once any needed outputs and changes are safely preserved.
  Leave shared build caches and worktrees for other tasks intact.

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
3. Sub-PRs automatically run lightweight CI (**Checks / Basics**). Run relevant
   local tests and lints before opening, and dispatch component workflows
   manually on `feature/<name>` via `workflow_dispatch` if needed.
4. Merge sub-PRs into `feature/<name>` using **squash merge** so each sub-task
   lands as one focused commit on `feature/<name>`.
5. When incorporating newer `main` changes into `feature/<name>`, use a
   **merge commit** (`git merge origin/main`, GitHub's "Update branch", or a
   sync PR). Never rebase or force-push `feature/<name>`.
6. When the feature is complete, open a PR from `feature/<name>` to `main`,
   follow all matching component CI checks (and any needed UI, WSL, or release
   checks) to completion, and merge using a **merge commit** so the squashed
   sub-PR commit history is preserved on `main`.
7. Remove local task worktrees and artifacts once finished; GitHub deletes the
   merged `feature/<name>` branch automatically via `delete_branch_on_merge`.

`refs/heads/feature/**` is protected by the `feature-branches` repository
ruleset, which blocks force-pushes, requires PRs with resolved review threads
and a passing `PR basics` status check, allows `merge` and `squash` merges, and
permits creating and deleting `feature/*` branches.

## Commit and Pull Request Conventions

- History uses `docs:`. Use concise, imperative subjects and appropriate prefixes
  such as `feat:` or `fix:` for implementation.
- Keep commits focused.
- PRs should explain the problem, resulting behavior, validation, and
  limitations. Link relevant issues and acceptance IDs; include screenshots for
  visible UI changes.

## Task Scope and TODO-to-Issue Format

Keep changes focused on the current task's objective. When you discover problems
or improvements outside that objective, leave an actionable TODO comment near
the relevant code and defer implementation to a follow-up task. Complete any
changes required for the current task to work correctly as part of the current
task.

The [TODO to Issue workflow](../../.github/workflows/todo-to-issue.yml) uses
[alstr/todo-to-issue-action](https://github.com/alstr/todo-to-issue-action) to
create GitHub issues from TODO comments added by pushes to `main` (including
merged PRs; TODOs added across sub-PRs on a `feature/<name>` branch are synced
when `feature/<name>` merges to `main`):

- Use the file's comment syntax with `TODO: <unique, specific title>`.
- Keep the complete title on the same physical line as `TODO:` (shorten a long
  title instead of wrapping it).
- Put the context and next steps in the comment lines immediately below the
  title, with one physical line per paragraph. The workflow turns each
  description line into a separate paragraph in the issue body.
- TODO titles and descriptions are exempt from line-length limits.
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
