#!/usr/bin/env bash
# Reject AI-vendor attribution in commit messages and PR text.
# Usage:
#   scripts/check-commit-text.sh --file <path>      # commit-msg hook: git comment lines ignored
#   scripts/check-commit-text.sh --text <path>      # PR title/body: every line checked
#   scripts/check-commit-text.sh --range <a>..<b>   # every commit in a git range
set -euo pipefail

# Blocks only AI attribution, not plain mentions of Claude (CLAUDE.md, .claude/, Claude Code features).
# Self-test: scripts/test-commit-text.sh
PATTERN='co-authored-by:.*(claude|@anthropic\.com)|generated with \[?claude code|claude\.ai/code|^[[:space:]]*claude-session:|(^|[^[:alnum:]_])anthropic([^[:alnum:]_]|$)'

clean() { # drop git comment lines and anything below the --verbose scissors line
  sed -e '/^# -* >8 -*$/,$d' -e '/^#/d' "$1"
}

case "${1:-}" in
  --file)
    if clean "$2" | grep -inE "$PATTERN"; then
      echo "error: message mentions a banned attribution term ($PATTERN)." >&2
      exit 1
    fi
    ;;
  --text)
    if grep -inE "$PATTERN" "$2"; then
      echo "error: text mentions a banned attribution term ($PATTERN)." >&2
      exit 1
    fi
    ;;
  --range)
    bad=0
    for sha in $(git rev-list "$2"); do
      if git log -1 --format='%B' "$sha" | grep -inE "$PATTERN" >/dev/null; then
        echo "error: commit $(git log -1 --format='%h %s' "$sha") mentions a banned attribution term." >&2
        bad=1
      fi
    done
    exit "$bad"
    ;;
  *)
    echo "usage: $0 --file <path> | --text <path> | --range <a>..<b>" >&2
    exit 2
    ;;
esac
