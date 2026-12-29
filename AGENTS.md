# DeskDive Fork & PR Guardrails (Local Instructions)

This repository is Ben Chandler's personal fork (`origin`: `benpchandler/DeskDive`) of upstream `lymvista/DeskDive` (`upstream`).

## Hard Rules for Agents

1. **Never commit custom features to `main` or push directly to `main`.**
   - `main` (`origin/main`) is a clean mirror of `upstream/main`.
   - It is server-side protected by a GitHub ruleset.

2. **Never push to `upstream` or open PRs against `lymvista/DeskDive` without explicit user approval.**
   - `gh repo set-default` is pinned to `benpchandler/DeskDive` and `upstream`'s push URL is disabled (`no_push`).
   - Do **not** pass `--repo lymvista/DeskDive` to `gh pr create` unless the user explicitly asks to open an upstream PR in the current turn.
   - Upstream enforces a **3 open PRs** limit and a **two-track model** (see `CONTRIBUTING.md`): only small, isolated Track-1 fixes branched cleanly off `upstream/main` may be proposed upstream.

3. **Keep daily-driver fork work on worktree branches off the fork integration stack.**
   - Do not open upstream PRs from combined fork branches (`feat/macos-control-hud-combined`, worktree branches, etc.).
   - Never include this `AGENTS.md` file in a Track-1 upstream PR.
