#!/usr/bin/env bash
# .claude/hooks/guard-git.sh のテスト。
# 使い方: bash tests/hooks/guard-git.test.sh
# Git Bash(Windows)・macOS・Linux で動くよう、jq などの外部ツールに頼らない。
set -u

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
hook="$root/.claude/hooks/guard-git.sh"
pass=0
fail=0

# 一時リポジトリ: feature ブランチ上と main ブランチ上の 2 つ
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
for b in main feature; do
  git init -q -b "$b" "$tmp/$b"
done

# $1=期待(block|allow) $2=現在ブランチ(main|feature) $3=コマンド文字列
check() {
  local expect="$1" branch="$2" cmd="$3" escaped input code
  escaped="${cmd//\\/\\\\}"
  escaped="${escaped//\"/\\\"}"
  input="{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"$escaped\"},\"cwd\":\"$tmp/$branch\"}"
  (cd "$tmp/$branch" && printf '%s' "$input" | bash "$hook" >/dev/null 2>&1)
  code=$?
  if { [ "$expect" = block ] && [ "$code" -eq 2 ]; } || { [ "$expect" = allow ] && [ "$code" -eq 0 ]; }; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    echo "FAIL: expected $expect (branch=$branch) got exit $code: $cmd"
  fi
}

# --- main への push は禁止 ---
check block feature 'git push origin main'
check block feature 'git push -u origin HEAD:main'
check block feature 'git push origin feature:refs/heads/main'
check block main    'git push'
check block main    'git push -u origin HEAD'
check block feature 'cd sub && git push origin main'

# --- 履歴の書き換え・フックの回避は禁止 ---
check block feature 'git push --force origin feature'
check block feature 'git push -f origin feature'
check block feature 'git push origin +feature'
check block feature 'git push -uf origin feature'
check block feature 'git commit --no-verify -m "x"'

# --- 保護の回避は禁止 ---
check block feature 'gh pr merge 3 --admin --squash'
check block feature 'gh api -X DELETE repos/o/r/branches/main/protection'
check block feature 'gh api --method PUT repos/o/r/branches/main/protection --input p.json'

# --- 通常の作業は許可 ---
check allow feature 'git push -u origin feature'
check allow feature 'git push origin maintenance'
check allow feature 'git push --force-with-lease origin feature'
check allow feature 'git push --follow-tags -u origin feature'
check allow feature 'git status'
check allow main    'git pull origin main'
check allow main    'git checkout -b claude/new-work'
check allow feature 'cargo test --all'
check allow feature 'gh api repos/o/r/branches/main/protection'
check allow feature 'git commit -m "fix: handle -f flag in parser"'

echo "guard-git: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
