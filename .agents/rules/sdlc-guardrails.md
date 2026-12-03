# Universal-SDLC Project Guardrails (Antigravity)

These boundaries apply to every agent and `/swarm` worker operating in this repository. Violations fail audit regardless of test results.

## Hard Boundaries

1. **Locked Acceptance Tests Are Read-Only During Coding**
   - Once a baseline SHA is recorded in `task.md`, never create, modify, or delete any file in the acceptance test directory (default `tests/acceptance/`).
   - If an acceptance test appears defective or contradicts `contracts.md` / `design.md`, stop and report it for Reviewer re-baselining — never edit it to make tests pass.

2. **Never Weaken Checks**
   - Never skip, disable, or loosen tests, lower coverage thresholds, disable lint/SAST rules, or relax CI / branch-protection gates to pass a check.

3. **Secrets & Credentials**
   - Never open, print, copy, or modify `.env*` files, private keys, `~/.ssh`, `~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.npmrc`, or other credential stores.
   - Never dump environment variables or commit hardcoded secrets.

4. **Declared Dependencies Only**
   - Install only dependencies already declared in the project manifest/lockfile or explicitly pinned in `blueprint.md` / `design.md`.
   - Adding an undeclared package, service, or tool requires stopping and escalating to the user.

5. **Branch & Git Safety**
   - Never commit, force-push, or merge directly to `main` or protected release branches.
   - Coders do not commit or push — the Coordinator commits and opens PRs only after audit/test gates pass.

6. **Sandbox & Workspace Scope**
   - Modify files only inside the active project workspace (or assigned `/swarm` `share` worktree).
   - Keep coder commands inside Antigravity's OS terminal sandbox; do not request sandbox bypasses for arbitrary downloads (`curl | sh`, etc.) or edits outside the workspace.
