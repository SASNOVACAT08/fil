# fil in your shell prompt, like git's: which workspace you're in and its state.
#
#   fil:alice→main ●3 ✖1 ⚠1 ↑1 ↓2
#   ●  changed files     ✖  conflicts to resolve     ⚠  files held back by the secrets firewall
#   ↑  committed, not landed yet     ↓  new on the trunk since your base (`fil land` in both cases)
#   fil:repo  at the root of a repository (no workspace: `fil workspace add <name>`)
#
# zsh + powerlevel10k: source this file in ~/.zshrc, then add `fil` to
#   POWERLEVEL9K_LEFT_PROMPT_ELEMENTS in ~/.p10k.zsh.
# Plain zsh:  setopt prompt_subst; PROMPT='$(fil_prompt_info) '$PROMPT
# bash:       PS1='$(fil_prompt_info) '$PS1
#
# The state comes from `fil status`, which records your files like every fil command.
# FIL_PROMPT_STATUS=0 shows the workspace and trunk only, without running fil.

# Sets _fil_dir and _fil_kind (workspace or repo) for the nearest .fil above $PWD.
_fil_find() {
  _fil_dir=$PWD
  while :; do
    if [ -f "$_fil_dir/.fil" ]; then _fil_kind=workspace; return 0; fi
    if [ -d "$_fil_dir/.fil" ]; then _fil_kind=repo; return 0; fi
    [ -z "$_fil_dir" ] || [ "$_fil_dir" = / ] && return 1
    _fil_dir=${_fil_dir%/*}
  done
}

fil_prompt_info() {
  _fil_find || return 0
  if [ "$_fil_kind" = repo ]; then
    printf 'fil:repo'
    return 0
  fi
  local root name trunk
  { read -r root; read -r name; read -r trunk; } < "$_fil_dir/.fil"
  local text="fil:${name}→${trunk:-main}"
  if [ "${FIL_PROMPT_STATUS:-1}" != 0 ] && command -v fil >/dev/null 2>&1; then
    local out k v rest changes=0 conflicts=0 secrets=0 ahead=0 behind=0
    if out=$(command fil status 2>/dev/null); then
      while IFS=$'\t' read -r k v rest; do
        case $k in
          A|M|D|T) changes=$((changes + 1)) ;;
          C) conflicts=$((conflicts + 1)) ;;
          X) secrets=$((secrets + 1)) ;;
          ahead) ahead=$v ;;
          behind) behind=$v ;;
        esac
      done <<EOF
$out
EOF
      [ "$changes" -gt 0 ] && text="$text ●$changes"
      [ "$conflicts" -gt 0 ] && text="$text ✖$conflicts"
      [ "$secrets" -gt 0 ] && text="$text ⚠$secrets"
      [ "$ahead" -gt 0 ] && text="$text ↑$ahead"
      [ "$behind" -gt 0 ] && text="$text ↓$behind"
    else
      text="$text ?" # fil failed here: run `fil status` to see why
    fi
  fi
  printf '%s' "$text"
}

# powerlevel10k segment: orange, red when something needs fixing (conflicts, secrets, fil error).
if [ -n "${ZSH_VERSION:-}" ]; then
  prompt_fil() {
    local t
    t=$(fil_prompt_info)
    [ -n "$t" ] || return
    local color=208
    case $t in *✖*|*⚠*|*' ?') color=1 ;; esac
    p10k segment -f $color -t "$t"
  }
fi
