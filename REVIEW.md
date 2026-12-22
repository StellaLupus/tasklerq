# Code Review Guidelines — Tasklerq

Always read this file from the protected base branch (`git show main:REVIEW.md`), never solely from an unreviewed PR branch.

## What Counts as a Catastrophic Failure (Blocker)

Flag immediately as **Blocker** if any change introduces or weakens:

1. **Secret or credential exposure**:
   - Tokens, passwords, `TASKLERQ_SECRET_KEY`, session cookies, or webhook secrets logged, returned in HTTP/HTML/error bodies, stored unencrypted, or committed.
   - Regressions in `src/redaction.rs` or `src/settings/crypto.rs` (AEAD encryption, key handling, nonce/context binding).
2. **Broken tenancy isolation or auth bypass (IDOR)**:
   - Queries or handlers in `src/http/`, `src/storage/`, `src/telegram/`, or `src/admin_console/` missing `household_id` scoping, bearer-token/role checks, CSRF/origin checks, or timing-safe token comparison (`src/auth/`).
3. **Unsafe SQL migrations**:
   - Editing already-applied migrations, destructive `DROP`/`ALTER` without data safety, non-idempotent assumptions, or missing constraints/indexes required by application invariants in `migrations/`.
4. **CI / supply-chain / guard weakening**:
   - Exposing deploy/publish secrets (e.g., `DOCKERHUB_*`) or pushing artifacts on `pull_request` workflows.
   - Weakening `scripts/check.sh`, `.github/workflows/`, `.github/CODEOWNERS`, `.agents/hooks*`, or `REVIEW.md`.
5. **Production availability regressions**:
   - Panics (`unwrap`/`expect`/indexing) reachable from untrusted HTTP, Telegram webhook, LLM output, or admin form input.
   - Broken queue/outbox idempotency, unbounded memory/query growth, or broken graceful shutdown.

## Review Rules

- **Proof required**: Every finding must include an exact `file:line` reference and the concrete failure scenario. Do not report speculative or hypothetical issues without reading the surrounding code.
- **Skip CI-covered noise**: Do not comment on formatting, import order, clippy lints, generated files, or `Cargo.lock` churn (unless introducing a security advisory or unpinned critical dependency).
- **Severity**: Label each finding `Blocker`, `Major`, `Minor`, or `Nit`.
- **Nit cap**: At most **5 `Nit`** findings per review. Prefer zero nits if there are real blockers or majors.
