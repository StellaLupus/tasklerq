#!/usr/bin/env python3
"""Fail-closed Antigravity PreToolUse guard for Tasklerq governance & check files.

Contract (Antigravity):
  - Always exits 0 and prints strict camelCase JSON on stdout.
  - Because non-zero exit / invalid JSON fails open in Antigravity workspace hooks,
    every unexpected error prints {"decision": "deny", "reason": "..."} and exits 0.
"""

import json
import os
import re
import sys

PROTECTED_EXACT = {
    ".github/CODEOWNERS",
    ".agents/hooks.json",
    "scripts/check.sh",
    "REVIEW.md",
}

PROTECTED_PREFIXES = (
    ".github/workflows/",
    ".agents/hooks/",
)

# Path regex fragments (without leading boundary) for shell command checks.
PROTECTED_PATH_FRAGMENTS = (
    r"\.github/workflows(?:/|\b)",
    r"\.github/CODEOWNERS\b",
    r"\.agents/hooks\.json\b",
    r"\.agents/hooks(?:/|\b)",
    r"scripts/check\.sh\b",
    r"REVIEW\.md\b",
)

# Regexes matching any protected path reference inside a shell command.
PROTECTED_CMD_PATTERNS = [
    r"(?:^|[\s'\"=/>])(?:\./)?" + frag for frag in PROTECTED_PATH_FRAGMENTS
]

# Shell commands/operators that mutate files in place or overwrite/delete them.
MUTATING_CMD_PATTERNS = [
    r"\b(rm|mv|cp|tee|truncate|chmod|chown|install|patch|dd)\b",
    r"\bsed\s+[^\n]*-i",
    r"\bperl\s+[^\n]*-i",
    r"\bgit\s+(rm|mv|checkout|restore|apply|reset)\b",
    r"\b(python3?|ruby|node)\s+[^\n]*-[ce]\b",
]


def allow() -> None:
    print(json.dumps({"decision": "allow"}))
    sys.exit(0)


def deny(reason: str) -> None:
    print(json.dumps({"decision": "deny", "reason": reason}))
    sys.exit(0)


def is_protected_relpath(relpath: str) -> bool:
    norm = relpath.replace("\\", "/")
    while norm.startswith("./"):
        norm = norm[2:]
    if norm in PROTECTED_EXACT:
        return True
    return any(norm == p.rstrip("/") or norm.startswith(p) for p in PROTECTED_PREFIXES)


def check_file_path(raw_path: str, cwd: str) -> str | None:
    if not isinstance(raw_path, str) or not raw_path.strip():
        return None
    root_real = os.path.realpath(cwd)
    root_norm = os.path.normpath(os.path.abspath(cwd))

    candidate_abs = (
        raw_path if os.path.isabs(raw_path) else os.path.join(root_norm, raw_path)
    )
    candidates = {
        os.path.normpath(candidate_abs),
        os.path.realpath(candidate_abs),
    }

    for cand in candidates:
        for base in (root_norm, root_real):
            try:
                rel = os.path.relpath(cand, base)
            except ValueError:
                continue
            if rel.startswith(".."):
                continue
            if is_protected_relpath(rel):
                return rel.replace("\\", "/")
    return None


def check_shell_command(cmd: str) -> str | None:
    if not isinstance(cmd, str) or not cmd.strip():
        return None

    matched_protected = [
        pat for pat in PROTECTED_CMD_PATTERNS if re.search(pat, cmd)
    ]
    if not matched_protected:
        return None

    # Check direct output redirection targeting a protected path (e.g. > REVIEW.md, >>scripts/check.sh).
    for frag in PROTECTED_PATH_FRAGMENTS:
        if re.search(r">{1,2}\s*['\"]?[^\s;|&]*" + frag, cmd):
            return "shell redirection into protected check/governance file"

    # Check mutating commands combined with a protected path mention.
    for mut in MUTATING_CMD_PATTERNS:
        if re.search(mut, cmd):
            return "mutating shell command referencing protected check/governance file"

    return None


def main() -> None:
    payload = json.load(sys.stdin)
    if not isinstance(payload, dict):
        deny("Safety hook error (fail-closed): stdin payload must be a JSON object")

    tool = payload.get("toolCall")
    if not isinstance(tool, dict):
        deny("Safety hook error (fail-closed): missing toolCall object")

    name = tool.get("name", "")
    args = tool.get("args")
    if args is None:
        args = {}
    if not isinstance(args, dict):
        deny("Safety hook error (fail-closed): toolCall.args must be an object")

    cwd = payload.get("cwd") or os.getcwd()
    if not isinstance(cwd, str) or not cwd:
        deny("Safety hook error (fail-closed): invalid cwd")

    if name in ("edit_file", "write_file"):
        target = (
            args.get("Path")
            or args.get("path")
            or args.get("TargetFile")
            or args.get("target_file")
        )
        if not isinstance(target, str) or not target.strip():
            deny(f"Safety hook error (fail-closed): missing file path for {name}")
        hit = check_file_path(target, cwd)
        if hit:
            deny(
                f"Blocked edit to protected governance/check file '{hit}'. "
                "Fix the code or tests instead; ask the repo owner to modify CI, hooks, check.sh, CODEOWNERS, or REVIEW.md."
            )
        allow()

    if name == "run_command":
        cmd = args.get("CommandLine") or args.get("command") or ""
        reason = check_shell_command(cmd)
        if reason:
            deny(
                f"Blocked {reason}. "
                "Read-only access and running `bash scripts/check.sh` are allowed; modifying guarded files is blocked."
            )
        allow()

    allow()


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        deny(f"Safety hook error (fail-closed): {exc}")
