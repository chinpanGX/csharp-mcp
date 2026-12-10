#!/usr/bin/env bash
# PreToolUse(Bash) フック: main への push、履歴の書き換え、保護の回避を止める。
# 本当の歯止めは GitHub のブランチ保護。これはその手前で早めに止めるための補助で、
# あらゆる書き方を止められるわけではない。
# Windows の Git Bash と macOS の bash 3.2 で動くよう、jq などの外部ツールは使わない。
# 止めるときは理由を stderr に書いて exit 2、それ以外は exit 0(通常の権限確認に進む)。

input="$(cat)"

# JSON から文字列フィールドを取り出し、エスケープを戻す。
# \\ を先に退避してから \n \t \" を戻すので、\\n(バックスラッシュ + n)は壊れない。
json_field() {
  local v nl=$'\n' tab=$'\t' bs=$'\001'
  v="$(printf '%s' "$input" | tr '\n' ' ' | sed -nE "s/.*\"$1\"[[:space:]]*:[[:space:]]*\"((\\\\.|[^\"\\\\])*)\".*/\\1/p")"
  v="${v//\\\\/$bs}"
  v="${v//\\n/$nl}"
  v="${v//\\t/$tab}"
  v="${v//\\\"/\"}"
  printf '%s' "${v//$bs/\\}"
}

command="$(json_field command)"
cwd="$(json_field cwd)"
[ -n "$cwd" ] && [ -d "$cwd" ] || cwd="$PWD"

block() {
  echo "Blocked by .claude/hooks/guard-git.sh: $1 (CLAUDE.md の「禁止事項」を参照)" >&2
  exit 2
}

check_git() {
  # $@ = git の後ろのトークン
  local dir="$cwd" sub="" branch t
  while [ $# -gt 0 ]; do
    case "$1" in
      -C) dir="$2"; [[ "$dir" == /* || "$dir" == [A-Za-z]:* ]] || dir="$cwd/$dir"; shift 2 ;;
      -c | --git-dir | --work-tree | --namespace) shift 2 ;;
      -*) shift ;;
      *) sub="$1"; shift; break ;;
    esac
  done

  for t in "$@"; do
    [ "$t" = --no-verify ] && block "--no-verify でフックを飛ばすことは禁止"
  done

  case "$sub" in
    commit)
      for t in "$@"; do
        case "$t" in
          --*) ;;
          -*n*) [[ "$t" =~ ^-[a-zA-Z]+$ ]] && block "git commit -n(--no-verify)は禁止" ;;
        esac
      done
      ;;
    push)
      branch="$(git -C "$dir" symbolic-ref --short HEAD 2>/dev/null || true)"
      [ "$branch" = main ] && block "main ブランチ上での push は禁止。作業ブランチを切ること"
      for t in "$@"; do
        case "$t" in
          --force-with-lease*) ;;
          --force | --force=*) block "force push は禁止(必要なら --force-with-lease を自分のブランチにだけ使う)" ;;
          --all | --mirror) block "--all / --mirror は main も push するので禁止" ;;
          --*) ;;
          -*f*) block "force push(-f)は禁止" ;;
          +*) block "+refspec による force push は禁止" ;;
          main | refs/heads/main | *:main | *:refs/heads/main) block "main への push は禁止。PR を作って CI を通すこと" ;;
        esac
      done
      ;;
  esac
}

check_gh() {
  local seg_lower t write=""
  if [ "${1:-}" = pr ] && [ "${2:-}" = merge ]; then
    for t in "$@"; do
      [ "$t" = --admin ] && block "gh pr merge --admin でブランチ保護を飛ばすことは禁止"
    done
  fi
  [ "${1:-}" = api ] || return 0

  seg_lower="$(printf '%s' "$*" | tr '[:upper:]' '[:lower:]')"
  if [ "${2:-}" = graphql ]; then
    if [[ "$seg_lower" == *mutation* ]] && [[ "$seg_lower" == *branchprotectionrule* || "$seg_lower" == *ruleset* ]]; then
      block "GraphQL でのブランチ保護・ルールセットの変更は禁止"
    fi
    return 0
  fi
  [[ "$seg_lower" == *protection* || "$seg_lower" == *rulesets* ]] || return 0

  # -X/--method が GET 以外、または -f/-F/--input があれば書き込み(gh は暗黙に POST にする)
  [[ "$seg_lower" =~ (-x|--method)[[:space:]=]*(put|post|patch|delete) ]] && write=1
  for t in "$@"; do
    case "$t" in
      -f | -F | --field | --field=* | --raw-field | --raw-field=* | --input | --input=*) write=1 ;;
    esac
  done
  [[ "$seg_lower" =~ (-x|--method)[[:space:]=]*get ]] && write=""
  [ -n "$write" ] && block "ブランチ保護・ルールセットの変更は人が GitHub の設定画面で行う"
  return 0
}

# 改行 && || ; | & で区切った各コマンドを順に調べる
# (BSD sed は置換の \n を解釈しないので bash で分ける)
nl=$'\n'
segments="${command//&&/$nl}"
segments="${segments//||/$nl}"
segments="${segments//;/$nl}"
segments="${segments//|/$nl}"
segments="${segments//&/$nl}"

while IFS= read -r seg; do
  # ( { を除き、トークンに分けて前後の引用符と ) } を外す
  seg="${seg//(/ }"
  seg="${seg//)/ }"
  seg="${seg//\{/ }"
  seg="${seg//\}/ }"
  read -r -a raw <<<"$seg"
  tok=()
  for t in ${raw[@]+"${raw[@]}"}; do
    t="${t#[\"\']}"
    t="${t%[\"\']}"
    tok+=("$t")
  done

  # 先頭の VAR=val や command / env / exec / time / sudo / ! を読み飛ばす
  i=0
  while [ "$i" -lt "${#tok[@]}" ]; do
    case "${tok[$i]}" in
      command | env | exec | time | sudo | '!') i=$((i + 1)) ;;
      [A-Za-z_]*=*) i=$((i + 1)) ;;
      *) break ;;
    esac
  done
  [ "$i" -lt "${#tok[@]}" ] || continue

  rest=("${tok[@]:$((i + 1))}")
  case "${tok[$i]}" in
    git) check_git ${rest[@]+"${rest[@]}"} ;;
    gh) check_gh ${rest[@]+"${rest[@]}"} ;;
  esac
done <<<"$segments"

exit 0
