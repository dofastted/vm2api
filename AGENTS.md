# AGENTS.md — HeyRoute `vm2api` Downstream Workflow

This repository (`heyroute-ai/vm2api`) is HeyRoute's private downstream deployment fork of `dofastted/vm2api` for AFO production (`afo.claudify.top`).

## Hard Rules

1. **Single production trunk (`deploy/afo-prod`)**:
   - `deploy/afo-prod` is the only production trunk and default branch. Keep the main checkout (`/Users/panjinhe/developer/heyroute-ai/vm2api`) clean on `deploy/afo-prod`.
   - Every production image build must come from a clean, pushed commit on `deploy/afo-prod`. Never stitch multiple unmerged branches into an ad-hoc image (e.g., `*-blockedby`) or deploy unpushed local commits.
2. **Parallel worktrees, cleaned up immediately**:
   - Branch every feature, fix, or chore from the latest `origin/deploy/afo-prod` in a sibling `git worktree` (e.g., `../vm2api-<topic>`), named `feat/<topic>`, `fix/<topic>`, or `chore/<topic>`.
   - Do not create worktrees under `/tmp` or temporary scratch directories.
   - Immediately after merging into `deploy/afo-prod` and pushing, run `git worktree remove <path>` and delete both local and remote topic branches (`git branch -d` / `git push origin --delete`).
3. **No unversioned host-side patches**:
   - All host scripts, systemd units, and override templates live under `deploy/ops/` (see `deploy/ops/README.md`). Never hand-edit scripts or drop ad-hoc timers on the server without committing them to the repo first.
   - Secrets, tokens, and server-specific addresses must never be committed; keep them in `/opt/vm2api/config/*.env` or `/opt/vm2api/.env` and document keys in `.example` files.
4. **Release traceability & archiving**:
   - Tag production releases on `deploy/afo-prod` as `prod/v<upstream>-YYYYMMDD` (e.g., `prod/v2.0.253-20261224`) and stamp `org.opencontainers.image.revision` with the exact git commit SHA.
   - When retiring historical version-pinned branches (e.g., `patch/*`), create an annotated/lightweight tag `archive/<name>` before deleting the branch.
5. **Upstream sync (`upstream/feat-afo-runway`)**:
   - Fetch `upstream` and merge/rebase onto `deploy/afo-prod` in a dedicated `chore/sync-upstream-v<version>` worktree, verify migrations and tests, merge to `deploy/afo-prod`, push, then build and deploy.
