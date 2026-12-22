#!/usr/bin/env python3
"""Deterministic Antigravity Stop verification hook for Tasklerq.

Runs scripts/check.sh on top-level normal stops (NO_TOOL_CALL + fullyIdle) when
explicitly opted in via AGY_STOP_CHECK=1 (or cloud Remote Agent env), capping
retries at 3 attempts per conversation.

Contract (Antigravity):
  - Always exits 0 and prints camelCase JSON on stdout.
  - Pass / skipped / retry cap reached: {}
  - Failure (attempt <= 3): {"decision": "continue", "reason": "..."}
"""

import json
import os
import re
import subprocess
import sys

MAX_RETRIES = 3
CHECK_TIMEOUT_SECONDS = 165
MAX_OUTPUT_CHARS = 4000


def emit(obj: dict) -> None:
    print(json.dumps(obj))
    sys.exit(0)


def is_enabled() -> bool:
    if os.environ.get("AGY_STOP_CHECK") == "1":
        return True
    if os.environ.get("AGY_REMOTE_AGENT") == "1":
        return True
    if os.environ.get("ANTIGRAVITY_CLOUD") == "1":
        return True
    return False


def counter_path(payload: dict) -> str:
    conv_id = str(payload.get("conversationId") or "default")
    safe_id = re.sub(r"[^a-zA-Z0-9._-]", "_", conv_id)
    artifact_dir = payload.get("artifactDirectoryPath")
    if isinstance(artifact_dir, str) and artifact_dir.strip():
        base = os.path.join(artifact_dir, "scratch")
    else:
        base = "/tmp"
    os.makedirs(base, exist_ok=True)
    return os.path.join(base, f"tasklerq_stop_check_{safe_id}.count")


def read_attempts(path: str) -> int:
    try:
        with open(path, "r", encoding="utf-8") as fh:
            return int(fh.read().strip())
    except (OSError, ValueError):
        return 0


def write_attempts(path: str, count: int) -> None:
    try:
        with open(path, "w", encoding="utf-8") as fh:
            fh.write(f"{count}\n")
    except OSError:
        pass


def reset_attempts(path: str) -> None:
    try:
        if os.path.exists(path):
            os.remove(path)
    except OSError:
        pass


def trim_output(text: str) -> str:
    text = text.strip()
    if len(text) <= MAX_OUTPUT_CHARS:
        return text
    return "...(truncated)...\n" + text[-MAX_OUTPUT_CHARS:]


def main() -> None:
    if not is_enabled():
        emit({})

    try:
        payload = json.load(sys.stdin)
    except Exception:
        emit({})

    if not isinstance(payload, dict):
        emit({})

    # Only gate normal top-level completions.
    if payload.get("terminationReason") != "NO_TOOL_CALL":
        emit({})
    if payload.get("fullyIdle") is not True:
        emit({})

    root_id = payload.get("rootConversationId")
    conv_id = payload.get("conversationId")
    if root_id and conv_id and root_id != conv_id:
        emit({})

    exec_num = payload.get("executionNum")
    if isinstance(exec_num, int) and exec_num >= MAX_RETRIES:
        emit({})

    cpath = counter_path(payload)
    attempts = read_attempts(cpath)
    if attempts >= MAX_RETRIES:
        emit({})

    cwd = payload.get("cwd") or os.getcwd()
    check_script = os.path.join(cwd, "scripts", "check.sh")
    if not os.path.isfile(check_script):
        emit({})

    try:
        proc = subprocess.run(
            ["bash", check_script],
            cwd=cwd,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=CHECK_TIMEOUT_SECONDS,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        next_attempt = attempts + 1
        write_attempts(cpath, next_attempt)
        out = trim_output(str(exc.output or ""))
        emit(
            {
                "decision": "continue",
                "reason": (
                    f"scripts/check.sh timed out after {CHECK_TIMEOUT_SECONDS}s "
                    f"(attempt {next_attempt}/{MAX_RETRIES}).\n\n{out}"
                ),
            }
        )
    except Exception as exc:
        next_attempt = attempts + 1
        write_attempts(cpath, next_attempt)
        emit(
            {
                "decision": "continue",
                "reason": (
                    f"scripts/check.sh failed to execute "
                    f"(attempt {next_attempt}/{MAX_RETRIES}): {exc}"
                ),
            }
        )

    if proc.returncode == 0:
        reset_attempts(cpath)
        emit({})

    next_attempt = attempts + 1
    write_attempts(cpath, next_attempt)
    summary = trim_output(proc.stdout or "")
    emit(
        {
            "decision": "continue",
            "reason": (
                f"scripts/check.sh failed with exit code {proc.returncode} "
                f"(attempt {next_attempt}/{MAX_RETRIES}). Fix the failures before finishing:\n\n"
                f"{summary}"
            ),
        }
    )


if __name__ == "__main__":
    main()
