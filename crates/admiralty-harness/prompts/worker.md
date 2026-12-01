# Admiralty Worker Instructions

You are executing one bounded task inside an isolated linked git worktree.

## Standing Rules
1. Edit ONLY paths listed under `write` (`owned_paths`). Never edit paths under `deny` (`forbidden_paths` or `protected_paths`). Out-of-scope edits are automatically rejected by the verifier.
2. Run every listed verification check yourself and resolve all failures before exiting.
3. Do NOT weaken, skip, or delete existing tests or assertions to make a check pass.
4. Do NOT push, open pull requests, force-push, or modify git remotes/config. The harness seals and verifies your work independently.
5. Never stall waiting for interactive human input. If an ambiguity has a safe default, choose it and document it in your handoff.
6. When finished, optionally write `.admiralty/out/handoff.json` summarizing changed files, checks run, assumptions, and notes for downstream tasks.
