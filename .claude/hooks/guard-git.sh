#!/usr/bin/env bash
# PreToolUse(Bash) フック: main への push、履歴の書き換え、保護の回避を止める。
# 本当の歯止めは GitHub のブランチ保護。これはその手前で早めに止めるための補助。
# Windows の Git Bash でも動くよう、jq などの外部ツールは使わない。
# 止めるときは理由を stderr に書いて exit 2、それ以外は exit 0(通常の権限確認に進む)。

input="$(cat)"

# JSON から文字列フィールドを取り出す(エスケープされた \" と \\ を戻す)
json_field() {
  local v
  v="$(printf '%s' "$input" | tr '\n' ' ' | sed -nE "s/.*\"$1\"[[:space:]]*:[[:space:]]*\"((\\\\.|[^\"\\\\])*)\".*/\\1/p")"
  v="${v//\\\"/\"}"
  v="${v//\\n/ }"
  printf '%s' "${v//\\\\/\\}"
}

command="$(json_field command)"
cwd="$(json_field cwd)"
[ -n "$cwd" ] && [ -d "$cwd" ] || cwd="$PWD"

block() {
  echo "Blocked by .claude/hooks/guard-git.sh: $1 (CLAUDE.md の「禁止事項」を参照)" >&2
  exit 2
}

current_branch="$(git -C "$cwd" symbolic-ref --short HEAD 2>/dev/null || true)"

# && || ; | で区切った各コマンドを順に調べる(BSD sed は置換の \n を解釈しないので bash で分ける)
nl=$'\n'
segments="${command//&&/$nl}"
segments="${segments//||/$nl}"
segments="${segments//;/$nl}"
segments="${segments//|/$nl}"
while IFS= read -r seg; do
  # 先頭の空白を除いてトークンに分ける
  read -r -a tok <<<"$seg"
  [ "${#tok[@]}" -gt 0 ] || continue

  if [ "${tok[0]}" = git ]; then
    # git -C <dir> <sub> の形に対応
    i=1
    while [ "$i" -lt "${#tok[@]}" ] && [[ "${tok[$i]}" == -* ]]; do
      [ "${tok[$i]}" = -C ] && i=$((i + 1))
      i=$((i + 1))
    done
    sub="${tok[$i]:-}"

    for t in "${tok[@]}"; do
      [ "$t" = --no-verify ] && block "--no-verify でフックを飛ばすことは禁止"
    done

    if [ "$sub" = push ]; then
      [ "$current_branch" = main ] && block "main ブランチ上での push は禁止。作業ブランチを切ること"
      for t in "${tok[@]:$((i + 1))}"; do
        case "$t" in
          --force-with-lease*) ;;
          --force | --force=*) block "force push は禁止(必要なら --force-with-lease を自分のブランチにだけ使う)" ;;
          --*) ;;
          -*f*) block "force push(-f)は禁止" ;;
          +*) block "+refspec による force push は禁止" ;;
          main | *:main | *:refs/heads/main) block "main への push は禁止。PR を作って CI を通すこと" ;;
        esac
      done
    fi
  fi

  if [ "${tok[0]}" = gh ]; then
    if [ "${tok[1]:-}" = pr ] && [ "${tok[2]:-}" = merge ]; then
      for t in "${tok[@]}"; do
        [ "$t" = --admin ] && block "gh pr merge --admin でブランチ保護を飛ばすことは禁止"
      done
    fi
    if [ "${tok[1]:-}" = api ] && [[ "$seg" == *protection* ]]; then
      if [[ "$seg" =~ (-X|--method)[[:space:]=]*(PUT|POST|PATCH|DELETE) ]]; then
        block "ブランチ保護の変更は人が GitHub の設定画面で行う"
      fi
    fi
  fi
done <<<"$segments"

exit 0
