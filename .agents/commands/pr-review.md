---
description: Review a GitHub pull request without checking out its branch
argument-hint: "<pr-number-or-url> [instructions]"
---
Review pull request(s): $ARGUMENTS

Do not run `gh pr checkout`, `git switch`, or move the worktree to the PR branch. Read the PR with `gh pr view`, `gh pr diff`, `gh api`, and `git show <ref>:<path>` or temporary files.

For each PR:

1. Read the PR page in full: description, comments, commits, and linked issues.
2. Read the diff and every related file it depends on in full; include code paths that are not in the diff when they are needed to judge behavior.
3. Check the change against `AGENTS.md` Architectural North Star (microkernel minimalism, plugin-first extensibility, owning layer, secondary-host enable/replace/disable, no coding-agent or single-app assumptions in harness crates), architecture red lines, conventions, and testing policy.
4. Report with these sections:
   - What it does: one short paragraph on the change and its intent.
   - Good: solid choices or improvements.
   - Bad: concrete defects, regressions, missing tests, or risks.
   - Ugly: subtle or high-impact problems.
   - Tests: what is covered, what is missing, and whether existing tests are adequate.
   - Open questions for the user: only merge-blocking decisions that need the user's input; omit the section if there are none.

If no issues are found, say so under Bad and Ugly. Do not post comments, labels, or reviews unless the user asks.
