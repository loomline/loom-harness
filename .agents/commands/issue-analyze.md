---
description: Analyze a GitHub issue and propose a fix without implementing it
argument-hint: "<issue-number-or-url> [instructions]"
---
Analyze GitHub issue(s): $ARGUMENTS

Follow `docs/agents/issue-tracker.md` for reading the issue.

For each issue:

1. Read the issue in full, including comments and linked issues and PRs.
2. Do not trust root-cause analysis or implementation proposals written in the issue. Verify the behavior and execution path in the code yourself.
3. Read the related files in full; do not rely on search snippets.
4. For a bug: state the actual root cause with a short trace and propose a concrete fix.
5. For a feature request: propose the smallest implementation approach and list the affected files.
6. Placement gate: name the owning layer (`loom-core`, capability crate / extension ABI, generic host/protocol, or `loom-coding-agent` / external secondary host); if proposing harness changes, justify why it cannot be a plugin or host wiring and state how a secondary host enables, replaces, or disables it.
7. Name the regression test (including harness-level or secondary-host coverage when touching harness crates) and the assertion that proves the fix or behavior.

Do not edit code, implement, comment on the issue, or change labels unless the user explicitly asks. Output the analysis and proposal only.
