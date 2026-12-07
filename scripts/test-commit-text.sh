#!/bin/bash
# Self-test for the commit-message attribution check: only AI attribution is blocked,
# ordinary mentions of "Claude" (CLAUDE.md, .claude/, Claude Code features) are fine.
# Run: scripts/test-commit-text.sh
set -u
cd "$(dirname "$0")/.."
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
fails=0

run_hook() { # $1 = message file
  scripts/check-commit-text.sh --file "$1"
}

expect() { # expect pass|fail <message>
  printf '%b' "$2" > "$tmp"
  if run_hook "$tmp" >/dev/null 2>&1; then got=pass; else got=fail; fi
  if [ "$got" = "$1" ]; then
    echo "ok    $1: $(printf '%b' "$2" | tr '\n' '|')"
  else
    echo "FAIL  expected $1, got $got: $(printf '%b' "$2" | tr '\n' '|')"
    fails=$((fails + 1))
  fi
}

# Must pass
expect pass 'docs: update CLAUDE.md\n'
expect pass 'feat: add Claude Code agent support\n'
expect pass 'chore: .claude/skills cleanup\n'
expect pass 'fix: handle Co-Authored-By trailers from humans\n\nCo-Authored-By: Jane Doe <jane@example.com>\n'
expect pass 'fix: x\n\n# Co-Authored-By: Claude <noreply@anthropic.com>\n# Generated with Claude Code\n'
expect pass 'fix: x\n\n# ------------------------ >8 ------------------------\ndiff --git a/f b/f\n+Co-Authored-By: Claude <noreply@anthropic.com>\n'
# Must fail
expect fail 'feat: x\n\nCo-Authored-By: Claude <noreply@anthropic.com>\n'
expect fail 'feat: x\n\nco-authored-by: Claude Sonnet 5.5 <someone@example.com>\n'
expect fail 'feat: x\n\nCo-Authored-By: Some Bot <noreply@anthropic.com>\n'
expect fail 'feat: x\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n'
expect fail 'feat: x\n\ngenerated with claude code\n'
expect fail 'feat: x\n\nhttps://claude.ai/code/session_01abc\n'
expect fail 'feat: x\n\nClaude-Session: https://example.com/s/1\n'
expect fail 'feat: x\n\nwritten with help from Anthropic\n'
expect fail 'feat: x\n\nANTHROPIC.\n'

# --text (PR title/body): every line is checked, comment lines included
printf 'docs: update CLAUDE.md\n\nAdds Claude Code agent support.\n' > "$tmp"
if scripts/check-commit-text.sh --text "$tmp" >/dev/null 2>&1; then echo "ok    pass: --text plain mention"; else echo "FAIL  --text plain mention"; fails=$((fails + 1)); fi
printf 'feat: x\n\nGenerated with [Claude Code](https://claude.com/claude-code)\n' > "$tmp"
if scripts/check-commit-text.sh --text "$tmp" >/dev/null 2>&1; then echo "FAIL  --text attribution accepted"; fails=$((fails + 1)); else echo "ok    fail: --text attribution"; fi

# --range: commits in a throwaway repo
repo=$(mktemp -d)
script="$PWD/scripts/check-commit-text.sh"
(
  cd "$repo" && git init -q . && git config user.email t@example.com && git config user.name t
  git commit -q --allow-empty -m "base"
  git commit -q --allow-empty -m "docs: update CLAUDE.md"
  git commit -q --allow-empty -m "feat: add Claude Code agent support"
) 
if (cd "$repo" && "$script" --range HEAD~2..HEAD >/dev/null 2>&1); then echo "ok    pass: --range plain mentions"; else echo "FAIL  --range plain mentions"; fails=$((fails + 1)); fi
(cd "$repo" && git commit -q --allow-empty -m "feat: x" -m "Co-Authored-By: Claude <noreply@anthropic.com>")
if (cd "$repo" && "$script" --range HEAD~1..HEAD >/dev/null 2>&1); then echo "FAIL  --range attribution accepted"; fails=$((fails + 1)); else echo "ok    fail: --range attribution"; fi
rm -rf "$repo"

if [ "$fails" -ne 0 ]; then echo "$fails case(s) failed" >&2; exit 1; fi
echo "all cases passed"
