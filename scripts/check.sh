#!/usr/bin/env bash
set -euo pipefail

# Unified deterministic verification gate for Tasklerq (local, hooks, and CI).
# Usage:
#   bash scripts/check.sh              # Full suite (requires Docker for testcontainers)
#   bash scripts/check.sh --unit-only  # Sandbox-safe mode without Docker (lib + bin tests)

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

UNIT_ONLY="${TASKLERQ_CHECK_UNIT_ONLY:-0}"
for arg in "$@"; do
  case "$arg" in
    --unit-only)
      UNIT_ONLY=1
      ;;
    -h|--help)
      echo "Usage: bash scripts/check.sh [--unit-only]"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

export RUST_BACKTRACE="${RUST_BACKTRACE:-1}"

FAILURES=()

run_step() {
  local label="$1"
  shift
  echo "==> ${label}"
  if "$@"; then
    echo "    PASS: ${label}"
  else
    echo "    FAIL: ${label}" >&2
    FAILURES+=("${label}")
  fi
}

run_step "rustfmt (workspace)" cargo fmt --all -- --check
run_step "clippy (workspace)" cargo clippy --all-targets --all-features --locked -- -D warnings

run_step "rustfmt (mnemosyne-guard)" cargo fmt --manifest-path tools/mnemosyne-guard/Cargo.toml --all -- --check
run_step "clippy (mnemosyne-guard)" cargo clippy --manifest-path tools/mnemosyne-guard/Cargo.toml --all-targets --locked -- -D warnings
run_step "test (mnemosyne-guard)" cargo test --manifest-path tools/mnemosyne-guard/Cargo.toml --locked

if [[ "$UNIT_ONLY" == "1" ]]; then
  run_step "unit tests (--lib --bins)" cargo test --lib --bins --all-features --locked
else
  if ! command -v docker >/dev/null 2>&1 || ! docker info >/dev/null 2>&1; then
    echo "    FAIL: docker daemon unavailable (integration tests require Docker for testcontainers; use --unit-only inside a no-Docker sandbox)" >&2
    FAILURES+=("docker daemon check")
  else
    run_step "full test suite (unit + integration)" cargo test --all-features --locked
  fi
fi

echo ""
if (( ${#FAILURES[@]} > 0 )); then
  echo "check.sh FAILED (${#FAILURES[@]} step(s)):" >&2
  for item in "${FAILURES[@]}"; do
    echo "  - ${item}" >&2
  done
  exit 1
fi

echo "check.sh PASSED"
