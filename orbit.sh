#!/bin/sh
# orbit: talks to an Orbit machine. Everything it can do is said by `orbit help`. Installed by install.sh.
set -eu
die() { echo "$*" >&2; exit 1; }
name=${ORBIT:-orbit}; case ${1:-} in @*) name=${1#@}; shift;; esac
how=$(cat "${XDG_CONFIG_HOME:-$HOME/.config}/orbit/$name" 2>/dev/null) || die "This computer knows no Orbit machine called $name. install.sh connects one."
# words travel as they are: no shell on the other side reads them
send() { case $how in local) SSH_ORIGINAL_COMMAND="$*" /usr/local/lib/orbit/orbit gate --role operate --name "$(id -un | tr -cd 'A-Za-z0-9-')";; *) ssh -T -o BatchMode=yes "$name" "$*";; esac; }
file() { [ -f "$1" ] || die "there is no $1 in $(pwd)"; }
# what git would keep, or everything; never .git, and never files with private values
source_of() ( cd "$1"; export COPYFILE_DISABLE=1
  if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then git ls-files -co --exclude-standard | while IFS= read -r f; do if [ -e "$f" ] || [ -L "$f" ]; then printf '%s\n' "$f"; fi; done; else find . \( -name .git -o -name node_modules -o -name target -o -name .venv -o -name __pycache__ \) -prune -o ! -type d -print | sed 's|^\./||'; fi |
  grep -vE '(^|/)\.env($|\.)' | sort -u > "$2"; grep -q . "$2" || die "there is nothing to send in $1"; tar -czf - -T "$2" )
[ $# -gt 0 ] || set -- help
word=$1; shift
case $word in
  build) [ $# -ge 1 ] || die "orbit build NAME:VERSION [FOLDER] [DOCKERFILE]"; d=${2:-.}; f=${3:-Dockerfile}; file "$d/$f"; l=$(mktemp); trap 'rm -f "$l"' EXIT; source_of "$d" "$l" | send build "$1" "$f";;
  deploy) [ $# -ge 2 ] || die "orbit deploy ENVIRONMENT VERSION [PLAN_ID], in the folder with orbit.yaml"; file orbit.yaml; send deploy "$@" < orbit.yaml;;
  secrets) [ $# -ge 2 ] && [ ! -t 0 ] || die "orbit secrets PROJECT ENVIRONMENT < .env"; send secrets "$@";;
  import) [ $# -eq 2 ] || die "orbit import ENVIRONMENT DUMPFILE, in the folder with orbit.yaml. Make the dump with: pg_dump -Fc"; file orbit.yaml; file "$2"; d=$(mktemp -d); trap 'rm -rf "$d"' EXIT; cp orbit.yaml "$d/"; ln "$2" "$d/dump" 2>/dev/null || cp "$2" "$d/dump"; tar -czf - -C "$d" orbit.yaml dump | send import "$1";;
  put-files) [ $# -ge 4 ] && [ -d "$4" ] || die "orbit put-files PROJECT ENVIRONMENT NAME FOLDER [--replace]"; COPYFILE_DISABLE=1 tar -czf - -C "$4" . | send put-files "$1" "$2" "$3" ${5:+"$5"};;
  send-image) [ $# -eq 1 ] || die "orbit send-image NAME:VERSION"; docker save "$1" | send send-image;;
  call) [ $# -ge 1 ] || die "orbit call TOOL 'JSON'"; if [ $# -gt 1 ] || [ -t 0 ]; then send call "$@" < /dev/null; else send call "$1"; fi;;
  help|-h|--help) cat <<'H'
orbit status [PROJECT ENVIRONMENT]         what runs, and what is in trouble
orbit tools                                every tool with its arguments
orbit call TOOL 'JSON'                     use one; without JSON it is read from standard input
orbit build NAME:VERSION [FOLDER]          make an image on the machine from a folder with a Dockerfile
orbit secrets PROJECT ENVIRONMENT < .env   store private values; only their names come back
orbit deploy ENVIRONMENT VERSION           show what would change, with a plan id; reads ./orbit.yaml
orbit deploy ENVIRONMENT VERSION PLAN_ID   do it, and stay until it is live or has failed
orbit import ENVIRONMENT DUMPFILE          bring an existing database in, before the first deploy
orbit put-files PROJECT ENVIRONMENT NAME FOLDER    bring existing files in, after the first deploy; --replace also over ones that are there
orbit send-image NAME:VERSION              send an image built here instead
orbit @NAME ...                            the same on another Orbit machine
H
  ;;
  *) send "$word" "$@" < /dev/null;;
esac
