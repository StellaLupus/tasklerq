# Tasklerq — project memory

This repository has its own isolated Mnemosyne bank: `tasklerq`.

- The `mnemosyne` MCP server in `opencode.json` is pinned to `--bank tasklerq`
  through `mnemosyne-guard` (`tools/mnemosyne-guard`), a stdio proxy that forces
  `bank=tasklerq` on every tool call and hides `mnemosyne_shared_*` /
  `mnemosyne_sync_*`. Install it with
  `cargo install --path tools/mnemosyne-guard --root ~/.local`.
- Project memory is injected automatically at the start of a session.
- Use `mnemosyne_recall` for additional lookups during the session.
- Store durable project facts, decisions, conventions, and gotchas with
  `mnemosyne_remember` using `scope=global` and a `source` such as `project`,
  `decision`, or `convention`.
- Never read from or write to another project's bank. Do not use `default`,
  `ds`, or any other bank for this repository.
- Do not store ephemeral task state, secrets, tokens, or raw logs.
- Update or invalidate outdated memories instead of creating duplicates.

# Code navigation — Token Savior

Prefer the `token-savior` MCP tools over reading whole files and grepping:

- `find_symbol` / `get_function_source` — locate and read one function or type
  instead of the entire file.
- `get_full_context` / `get_call_chain` — a symbol with its dependencies and
  callers.
- `search_codebase` — search across the indexed project.
- `replace_symbol_source` — edit a single symbol in place.
- `get_git_status` — compact git status.

Use plain `Read` / `Grep` for non-code files (Markdown, TOML, YAML, SQL
migrations).

# Verification

- Full check (matches CI, requires Docker for `testcontainers`):
  `bash scripts/check.sh`
- Sandbox-only check without Docker (`fmt`, `clippy`, `mnemosyne-guard`, unit tests):
  `bash scripts/check.sh --unit-only`
- Targeted integration test module (shared DB/HTTP suite):
  `cargo test --all-features --locked --test integration <mod>::`
- End-to-end runtime verification from a fresh clone:
  `.agents/skills/verify/SKILL.md`
- Code review checklist: always read from the protected base branch
  (`git show main:REVIEW.md`).

# Orchestration

- **Single thread**: focused fixes, debugging, or small scoped edits.
- **`/goal`**: autonomous work on a single branch until `bash scripts/check.sh`
  and `.agents/skills/verify/SKILL.md` pass.
- **`/swarm`**: parallel independent tracks (e.g., separate modules or review angles).
- **`llm-loop` / `llm-loop-epic`**: multi-task autonomous backlog with
  cross-model review (local config in gitignored `.llm-loop.toml`).
- **Hosted Remote Agents**: cloud PRs on GitHub using `.agents/environment.json`.
  Remote Agents default to `Turbo` permissions, so GitHub CI (`check`, `audit`,
  `build`), `.github/CODEOWNERS`, and `main` branch protection remain the hard
  merge gate.
