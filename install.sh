#!/bin/sh
# Installs Orbit and connects this computer to it. Safe to repeat; also how an Orbit is upgraded.
#   sh install.sh --on root@SERVER      a server you can reach over SSH
#   sh install.sh                       this computer, for developing. On a Mac: in a small Linux machine of its own
#   sh install.sh --online              this computer, with projects open to the internet; works behind a home router
#   --name NAME   a second Orbit gets a name of its own; then: orbit @NAME ...
#   --back        return to the version before the last upgrade
set -eu
say() { echo "orbit: $*"; }; die() { echo "orbit: $*" >&2; exit 1; }
here=$(cd "$(dirname "$0")" && pwd); os=$(uname -s); on=; reach=; name=orbit; vm=; back=
while [ $# -gt 0 ]; do case $1 in --on) on=$2; shift;; --online) reach=tunnel;; --name) name=$2; shift;; --vm) vm=1;; --back) back=1;; -h|--help) sed -n '2,8s/^# \{0,1\}//p' "$0"; exit;; *) die "unknown option $1";; esac; shift; done
case $name in *[!A-Za-z0-9-]*|'') die "a name may hold letters, digits and -";; esac
[ -n "$on" ] || case $os in Darwin) vm=1;; Linux) ;; *) die "this works on Linux and macOS, or from them onto a server. In Windows, use WSL";; esac
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
conf=${XDG_CONFIG_HOME:-$HOME/.config}/orbit; key=$HOME/.ssh/orbit; lima=$HOME/.local/share/orbit/lima; box=$name; me=$(printf '%s-%s' "$(id -un)" "$(uname -n | cut -d. -f1)" | tr -c 'A-Za-z0-9\n' - | cut -c1-40)
release=${ORBIT_RELEASE:-https://github.com/YotamPeled/orbit/releases/latest/download}
sum() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
# the program for one kind of processor: from dist/ beside this file, else from the release
get() { f=orbit-linux-$1; if [ -f "$here/dist/$f" ]; then cp "$here/dist/$f" "$here/dist/SHA256SUMS" "$work/"; else say "downloading $f"; for x in $f SHA256SUMS; do curl -fsSL -o "$work/$x" "$release/$x" || die "the program could not be downloaded from $release"; done; fi
  [ "$(sum "$work/$f")" = "$(awk -v f="$f" '$2==f{print $1}' "$work/SHA256SUMS")" ] || die "$f is not what its checksum says; nothing was installed"; }
chip() { case $1 in x86_64|amd64) echo amd64;; aarch64|arm64) echo arm64;; *) die "this processor ($1) is not supported; Orbit runs on 64-bit Intel, AMD and ARM";; esac; }
# one line of shell as the administrator of the machine Orbit runs on
root() { if [ -n "$on" ]; then ssh -T -o BatchMode=yes "$on" "$sudo sh -c '$1'"; elif [ -n "$vm" ]; then "$lima/bin/limactl" shell --workdir / "$box" sudo sh -c "$1"; elif [ "$(id -u)" = 0 ]; then sh -c "$1"; elif sudo -n true 2>/dev/null; then sudo sh -c "$1"; elif [ -t 0 ]; then sudo sh -c "$1"
  elif command -v pkexec >/dev/null && [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then say "a window asks for this computer's password" >&2; pkexec sh -c "$1"; else die "this needs the administrator's password, and nobody can type it here. The person runs this in a terminal of their own: sh $here/install.sh"; fi; }
sudo=
if [ -n "$on" ]; then
  arch=$(ssh -T -o BatchMode=yes -o ConnectTimeout=15 -o StrictHostKeyChecking=accept-new "$on" uname -m 2>"$work/e") || { cat "$work/e" >&2; die "cannot sign in to $on with an SSH key. If the provider gave a password only, the person runs once: ssh-copy-id $on. If there is no key at all yet: ssh-keygen -t ed25519"; }
  case $(ssh -T -o BatchMode=yes "$on" 'id -u; sudo -n true 2>/dev/null && echo yes' | tr '\n' ' ') in "0 "*) ;; *yes*) sudo=sudo;; *) die "$on is not the administrator there and sudo asks for a password. Use root@..., or allow that account sudo without a password";; esac
elif [ -n "$vm" ]; then
  arch=$(uname -m); v=2.3.2; mkdir -p "$lima"
  if [ ! -x "$lima/bin/limactl" ]; then
    case $os-$arch in Darwin-arm64) f=Darwin-arm64 h=40fcf4757d218735382c25ac69b82eb6cff87e85f55eb476352372080d92cf51;; Darwin-x86_64) f=Darwin-x86_64 h=ee8fdd7001c04ae27056b212cef451a5453fa9533858a2d74773dc8a179f9f6f;; Linux-aarch64) f=Linux-aarch64 h=18cd5294b3433342c7063e953c3480f1cfbad1d623da190e4a6efacf8e8acac0;; *) f=Linux-x86_64 h=3abeb717581deae347d8ef0ae3e27483ece12b21416000774f6865008dafe399;; esac
    say "downloading Lima, which runs the Linux machine"; curl -fsSL -o "$work/lima.tgz" "https://github.com/lima-vm/lima/releases/download/v$v/lima-$v-$f.tar.gz"; [ "$(sum "$work/lima.tgz")" = "$h" ] || die "Lima is not what its checksum says"; tar -xzf "$work/lima.tgz" -C "$lima"; fi
  L=$lima/bin/limactl; export LIMA_HOME="${LIMA_HOME:-$HOME/.lima}"
  if ! "$L" list -q 2>/dev/null | grep -qx "$box"; then
    # ports of its own, so that SSH and pages are found at the same place after every restart
    n=$("$L" list -q 2>/dev/null | wc -l | tr -d ' '); port=$((60422 + n)); web=$((8080 + n)); say "making a Linux machine called $box: ${ORBIT_CPUS:-2} processors, up to ${ORBIT_MEMORY:-4} GB memory, up to 60 GB disk"
    "$L" create --tty=false --name "$box" --cpus "${ORBIT_CPUS:-2}" --memory "${ORBIT_MEMORY:-4}" --disk 60 --mount-none --containerd none --set ".ssh.localPort=$port | .portForwards=[{\"guestPort\":8080,\"hostPort\":$web},{\"guestPortRange\":[1,65535],\"proto\":\"any\",\"ignore\":true}]" template:ubuntu-26.04 >"$work/l" 2>&1 || { tail -5 "$work/l" >&2; die "the Linux machine could not be made"; }; fi
  [ "$("$L" list -f '{{.Status}}' "$box")" = Running ] || "$L" start --tty=false "$box" >"$work/l" 2>&1 || { tail -5 "$work/l" >&2; die "the Linux machine does not start"; }
  # also after a restart with nobody signed in
  if [ "$os" = Darwin ]; then if [ ! -e "/Library/LaunchDaemons/io.lima-vm.daemon.$box.plist" ]; then say "to start by itself after a restart, macOS asks for this Mac's password"
      if [ -t 0 ]; then "$L" autostart enable "$box" --condition=boot || say "NOT DONE: it will not start by itself"; else osascript -e "do shell script \"PATH=$PATH LIMA_HOME=$LIMA_HOME '$L' autostart enable '$box' --condition=boot --user '$(id -un)'\" with administrator privileges" >/dev/null || say "NOT DONE: Orbit will not start by itself after a restart. Run this again to finish"; fi; fi
  else "$L" autostart enable "$box" >/dev/null 2>&1 && loginctl enable-linger "$(id -un)" 2>/dev/null || say "NOT DONE: it will not start by itself after a restart; an administrator runs: loginctl enable-linger $(id -un)"; fi
else arch=$(uname -m); fi
if [ -n "$back" ]; then prog=/usr/local/bin/orbit; [ -n "$on$vm" ] || prog=/usr/local/lib/orbit/orbit; root "$prog setup --back"; exit; fi

c=$(chip "$arch"); get "$c"; f=$work/orbit-linux-$c; chmod 755 "$f"
if [ -n "$on$vm" ]; then
  if [ -n "$vm" ]; then "$L" copy "$f" "$box:/tmp/orbit-new"; opt="--reach ${reach:-local}"; else ssh -T -o BatchMode=yes "$on" 'cat > /tmp/orbit-new' < "$f"; opt=${reach:+--reach $reach}; fi
  root "chmod 755 /tmp/orbit-new && /tmp/orbit-new setup $opt && rm -f /tmp/orbit-new"
  mkdir -p "$HOME/.ssh"; chmod 700 "$HOME/.ssh"; [ -f "$key" ] || ssh-keygen -q -t ed25519 -N '' -C "$me" -f "$key"
  root "echo \"$(cat "$key.pub")\" | /usr/local/bin/orbit agent-key $me --role operate" >/dev/null
  # the address and port behind whatever name was given
  if [ -n "$vm" ]; then host=127.0.0.1; port=$("$L" list -f '{{.SSHLocalPort}}' "$box"); known=$conf/$name.known; mkdir -p "$conf"; k=$("$L" shell --workdir / "$box" cat /etc/ssh/ssh_host_ed25519_key.pub | cut -d' ' -f1,2); echo "[127.0.0.1]:$port $k" > "$known"; extra="  UserKnownHostsFile $known"
  else host=$(ssh -G "$on" | awk '$1=="hostname"{print $2}'); port=$(ssh -G "$on" | awk '$1=="port"{print $2}'); extra="  StrictHostKeyChecking accept-new"; fi
  touch "$HOME/.ssh/config"; chmod 600 "$HOME/.ssh/config"; awk -v n="$name" '$0=="# Orbit machine: " n{skip=1;next} skip&&$0=="# end of " n{skip=0;next} !skip' "$HOME/.ssh/config" > "$work/config"
  ! grep -qiE "^ *host +(.* )?$name( |\$)" "$work/config" || die "~/.ssh/config already has a machine called $name that is not Orbit's; choose another with --name"
  { printf '# Orbit machine: %s\nHost %s\n  HostName %s\n  Port %s\n  User orbit-agent\n  IdentityFile %s\n  IdentitiesOnly yes\n%s\n# end of %s\n' "$name" "$name" "$host" "$port" "$key" "$extra" "$name"; cat "$work/config"; } > "$work/new"; cat "$work/new" > "$HOME/.ssh/config"; how=ssh
else
  root "$f setup --owner $(id -un) --reach ${reach:-local}"; how=local
fi
mkdir -p "$conf" "$HOME/.local/bin"; echo $how > "$conf/$name"; install -m 755 "$here/orbit.sh" "$HOME/.local/bin/orbit"
for d in "$HOME/.agents/skills" "$HOME/.claude/skills"; do for s in "$here"/skills/*/; do s=$(basename "$s"); mkdir -p "$d/$s"; cp "$here/skills/$s/"* "$d/$s/"; done; done
"$HOME/.local/bin/orbit" @"$name" status >"$work/s" || { cat "$work/s" >&2; die "installed, but Orbit does not answer"; }
at=; [ "$name" = orbit ] || at="@$name "
case ":$PATH:" in *":$HOME/.local/bin:"*) cmd=orbit;; *) cmd="$HOME/.local/bin/orbit";; esac
say "ready. The command is: $cmd ${at}help"
say "for an agent: the skill \`orbit\` says how to go on (also in $here/skills/orbit/SKILL.md)"
