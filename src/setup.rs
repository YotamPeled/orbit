//! Turns an Ubuntu server into an Orbit server. Every step looks first and changes only what differs, so it can be
//! run again at any time; `--check` only looks.
use crate::serve::Role;
use anyhow::{Context, Result, bail};
use std::{path::Path, process::Command};

pub const AGENT_USER: &str = "orbit-agent";
/// version, checksum for Intel/AMD, checksum for ARM
const COLLECTOR: (&str, &str, &str) = ("0.167.0", "d18d46290e760f6bdd3bed1a5d867e3431609532f429976d70082f37418872b8", "2d5c09d39b8bfb3d5d86c6d5646388ffbd59c08262129e1efa0e24a969ee14ad");
const LIB: &str = "/usr/local/lib/orbit";
/// Servers set up by an earlier Orbit have it from a package.
pub fn collector() -> String { let l = format!("{LIB}/otelcol"); if Path::new(&l).exists() { l } else { "/usr/bin/otelcol-contrib".into() } }

/// What this machine is. A server is Orbit's alone and gets a firewall and updates; anything else keeps all its own settings.
pub struct Kind { pub shared: bool, pub owner: Option<String>, pub public: bool }
/// Where the program itself lives. On somebody's computer the word `orbit` is theirs, for talking to it.
fn program(k: &Kind) -> String { if k.owner.is_some() { format!("{LIB}/orbit") } else { "/usr/local/bin/orbit".into() } }

/// (what, how to see that it is so, how to make it so)
fn steps(k: &Kind) -> Vec<(&'static str, String, String)> {
    let s = |a: &'static str, b: &str, c: &str| (a, b.to_string(), c.to_string());
    let file = |what: &'static str, path: &str, text: &str, then: &str| (what, format!("[ \"$(cat {path} 2>/dev/null)\" = '{text}' ]"), format!("mkdir -p $(dirname {path}); printf '%s\\n' '{text}' > {path}; {then}"));
    let mut v = vec![];
    if !k.shared { v.push(s("Ubuntu 24.04 or 26.04", ". /etc/os-release; [ \"$ID\" = ubuntu ] && case $VERSION_ID in 24.04|26.04) case $(uname -m) in x86_64|aarch64) ;; *) false;; esac;; *) false;; esac", "echo 'this server runs something else; Orbit is only proven on Ubuntu 24.04 and 26.04, on Intel/AMD and ARM. At a hosting provider, choosing Ubuntu and reinstalling is the easy way; it empties the server' >&2; exit 1")); }
    else { v.push(s("Linux with systemd, on Intel/AMD or ARM", "[ -d /run/systemd/system ] && case $(uname -m) in x86_64|aarch64) ;; *) false;; esac", "echo 'Orbit needs a Linux with systemd on a 64-bit Intel, AMD or ARM processor. In Windows, use WSL with systemd turned on' >&2; exit 1")) }
    if !k.shared { v.push(s("basic tools", "command -v curl ufw jq openssl >/dev/null && dpkg -s unattended-upgrades ca-certificates >/dev/null 2>&1", "apt-get update -qq; apt-get install -y -qq curl ufw jq openssl ca-certificates unattended-upgrades")) }
    else { v.push(s("curl", "command -v curl >/dev/null", "if command -v apt-get >/dev/null; then apt-get install -y -qq curl; elif command -v dnf >/dev/null; then dnf -q -y install curl; else pacman -S --noconfirm curl; fi")) }
    v.push(s("Docker", &format!("command -v docker >/dev/null && docker version -f '{{{{.Server.Version}}}}' 2>/dev/null | grep -qE '^({}|[3-9][0-9])\\.' && docker buildx version >/dev/null 2>&1", if k.shared { "2[6-9]" } else { "29" }),
            "if command -v docker >/dev/null && ! docker version >/dev/null 2>&1; then systemctl enable --now docker; docker version >/dev/null; elif command -v apt-get >/dev/null; then apt-get update -qq; apt-get install -y -qq curl ca-certificates; . /etc/os-release; install -m 0755 -d /etc/apt/keyrings; curl -fsSL https://download.docker.com/linux/$ID/gpg -o /etc/apt/keyrings/docker.asc; echo \"deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/$ID $VERSION_CODENAME stable\" > /etc/apt/sources.list.d/docker.list; apt-get update -qq; apt-get install -y -qq docker-ce docker-ce-cli containerd.io docker-buildx-plugin; elif command -v pacman >/dev/null; then pacman -S --noconfirm --needed docker docker-buildx; systemctl enable --now docker; elif command -v dnf >/dev/null; then curl -fsSL https://get.docker.com | sh; systemctl enable --now docker; else echo 'install Docker 26 or newer first, then run this again' >&2; exit 1; fi"));
    if !k.shared { v.extend([
        // containers outlive a restart of Docker; a port published without an address stays on the server itself
        s("Docker settings", "jq -e '.\"live-restore\" == true and .ip == \"127.0.0.1\" and .\"log-driver\" == \"journald\"' /etc/docker/daemon.json >/dev/null 2>&1",
            "f=/etc/docker/daemon.json; [ -s $f ] || echo '{}' > $f; jq '. + {\"live-restore\": true, \"ip\": \"127.0.0.1\", \"log-driver\": \"journald\"}' $f > $f.new; dockerd --validate --config-file $f.new; mv $f.new $f; systemctl reload docker; sleep 1; systemctl restart docker"),
        file("system log keeps 30 days, at most 2 GB", "/etc/systemd/journald.conf.d/orbit.conf", "[Journal]\nStorage=persistent\nSystemMaxUse=2G\nMaxRetentionSec=30day\nRateLimitBurst=100000", "systemctl restart systemd-journald"),
        s("1 GB swap for the server's own programs", "[ $(awk '/SwapTotal/{print $2}' /proc/meminfo) -gt 900000 ]", "fallocate -l 1G /swapfile; chmod 600 /swapfile; mkswap /swapfile; swapon /swapfile; grep -q '^/swapfile' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab"),
        file("swap only under pressure", "/etc/sysctl.d/90-orbit.conf", "vm.swappiness=10", "sysctl -q --system"),
        file("security updates by themselves", "/etc/apt/apt.conf.d/52orbit", "APT::Periodic::Update-Package-Lists \"1\";\nAPT::Periodic::Unattended-Upgrade \"1\";\nAPT::Periodic::AutocleanInterval \"7\";", "systemctl enable --now unattended-upgrades"),
        { let web = if k.public { " 80 443" } else { "" }; (if k.public { "firewall: SSH, 80 and 443 only" } else { "firewall: SSH only; visitors come through the tunnel" }, format!("ufw status | grep -q '^Status: active' && ufw status verbose | grep -q 'deny (incoming)' && for p in $(sshd -T | awk '/^port /{{print $2}}'){web}; do ufw status | grep -qE \"^$p(/tcp)? +(ALLOW|LIMIT)\" || exit 1; done"),
            format!("for p in $(sshd -T | awk '/^port /{{print $2}}'){web}; do ufw allow $p/tcp; done; ufw default deny incoming; ufw default allow outgoing; ufw --force enable")) },
        // never lock the door without a key inside: needs a key that is already there
        s("SSH by key only", "sshd -T | grep -qx 'passwordauthentication no' && sshd -T | grep -qx 'kbdinteractiveauthentication no'",
            "h=$(getent passwd \"${SUDO_USER:-root}\" | cut -d: -f6); [ -s /root/.ssh/authorized_keys ] || [ -s \"$h/.ssh/authorized_keys\" ] || { echo 'nobody who may administer this server has an SSH key yet; put one there first' >&2; exit 1; }; printf 'PasswordAuthentication no\\nKbdInteractiveAuthentication no\\n' > /etc/ssh/sshd_config.d/00-orbit.conf; sshd -t || { rm /etc/ssh/sshd_config.d/00-orbit.conf; exit 1; }; systemctl reload ssh")]) }
    let ver = format!("'otelcol-contrib version {}'", COLLECTOR.0);
    v.push(s("collector program", &format!("[ \"$({LIB}/otelcol --version 2>/dev/null)\" = {ver} ] || [ \"$(otelcol-contrib --version 2>/dev/null)\" = {ver} ]"),
            &format!("case $(uname -m) in x86_64) a=amd64 h={1};; *) a=arm64 h={2};; esac; d=$(mktemp -d); cd $d; curl -fsSL -o o.tgz https://github.com/open-telemetry/opentelemetry-collector-releases/releases/download/v{0}/otelcol-contrib_{0}_linux_$a.tar.gz; echo \"$h  o.tgz\" | sha256sum -c --quiet; tar -xzf o.tgz otelcol-contrib; install -D -m 755 otelcol-contrib {LIB}/otelcol; cd /; rm -r $d", COLLECTOR.0, COLLECTOR.1, COLLECTOR.2)));
    match &k.owner {
        Some(o) => v.push(s("this computer's owner may use Orbit", &format!("[ \"$(cat /var/lib/orbit/owner 2>/dev/null)\" = \"$(id -u {o})\" ] && [ \"$(stat -c %a:%U /var/lib/orbit/incoming 2>/dev/null)\" = 700:{o} ]"), &format!("install -d -m 711 /var/lib/orbit; id -u {o} > /var/lib/orbit/owner; install -d -m 700 -o {o} /var/lib/orbit/incoming"))),
        None => v.extend([
        s("account for agents, without a password", &format!("id {AGENT_USER} >/dev/null 2>&1 && [ -d /home/{AGENT_USER}/.ssh ]"),
            &format!("id {AGENT_USER} >/dev/null 2>&1 || useradd -m -s /bin/sh {AGENT_USER}; passwd -l {AGENT_USER}; install -d -m 755 -o root -g root /home/{AGENT_USER}/.ssh; [ -f /home/{AGENT_USER}/.ssh/authorized_keys ] || install -m 644 /dev/null /home/{AGENT_USER}/.ssh/authorized_keys")),
        s("folder for incoming images", "[ \"$(stat -c %a:%G /var/lib/orbit/incoming 2>/dev/null)\" = 730:orbit-agent ]", "install -d -m 711 /var/lib/orbit; install -d -m 730 -o root -g orbit-agent /var/lib/orbit/incoming")]) }
    v.push(file("Orbit runs always", "/etc/systemd/system/orbit.service", &format!("[Unit]\nDescription=Orbit\nAfter=docker.service network-online.target\nWants=network-online.target\nRequires=docker.service\n[Service]\nExecStart={} serve --public\nRestart=always\nRestartSec=2\nUMask=0077\nOOMScoreAdjust=-800\n[Install]\nWantedBy=multi-user.target", program(k)), "systemctl daemon-reload; systemctl enable orbit"));
    v
}
/// `pipefail` only while changing: in a check, `grep -q` stops reading early and the program before it would count as failed.
fn sh(script: &str) -> Result<(bool, String)> { bash("set -e", script) }
fn make_so(script: &str) -> Result<(bool, String)> { bash("set -eo pipefail", script) }
fn bash(set: &str, script: &str) -> Result<(bool, String)> {
    let o = Command::new("bash").args(["-c", &format!("{set}; export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a; {script}")]).output()?;
    Ok((o.status.success(), String::from_utf8_lossy(&o.stderr).trim().chars().rev().take(600).collect::<String>().chars().rev().collect()))
}
/// Things here that Orbit did not bring. Then it is not Orbit's place to set up a firewall, SSH or updates.
fn used_for_other_things() -> Option<String> {
    let known = |c: &str| ["orbit-", "orbit."].iter().any(|p| c.starts_with(p)); let o = Command::new("docker").args(["ps", "--format", "{{.Names}} {{.Labels}}"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    if let Some(c) = o.lines().find(|l| !known(l) && !l.contains("orbit.")) { return Some(format!("the container {}", c.split(' ').next().unwrap_or_default())) }
    ["k3s", "kubelet", "nginx", "apache2", "caddy", "display-manager"].iter().find(|s| Command::new("systemctl").args(["is-active", "-q", s]).status().is_ok_and(|x| x.success())).map(|s| (*s).to_string())
}
pub fn run(check: bool, shared: bool, owner: Option<String>, reach: Option<crate::address::Reach>) -> Result<()> {
    use crate::address::Reach; if std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).unwrap_or(1) != 0 { bail!("run this as root") } if let Some(o) = &owner { check_name(o).or_else(|_| if o.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) { Ok(()) } else { bail!("that is not an account") })? }
    let dir = Path::new("/var/lib/orbit"); let mark = dir.join("shared"); let mut shared = shared || owner.is_some() || mark.exists(); if !shared && let Some(w) = used_for_other_things() { println!("note     this machine also runs {w}, so its firewall, SSH and system settings are left alone"); shared = true }
    let reach = reach.or_else(|| std::fs::read_to_string(dir.join("reach")).ok().and_then(|t| Reach::of(t.split(' ').next()?))); let public = reach.map_or_else(|| crate::address::own_address().is_some(), |r| r == Reach::Public); let k = Kind { shared, owner, public };
    let mut off = 0;
    for (what, test, make) in steps(&k) {
        if sh(&test)?.0 { println!("ok       {what}"); continue }
        if check { println!("DIFFERS  {what}"); off += 1; continue }
        let (_, err) = make_so(&make)?; if !sh(&test)?.0 { bail!("could not do: {what}\n{err}\nThe steps above are done; run setup again after fixing this") } println!("changed  {what}");
    }
    let me = std::env::current_exe()?; let to = program(&k); let to = Path::new(&to); let same = std::fs::read(&me)? == std::fs::read(to).unwrap_or_default();
    if check { if !same { println!("DIFFERS  this program is not the installed one"); off += 1 } if off > 0 { bail!("{off} things differ; nothing was changed") } return Ok(()) }
    if shared { std::fs::write(&mark, "")? }
    if let Some(r) = reach && !dir.join("reach").exists() { let free = |p: &u16| std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok() && std::net::TcpListener::bind(("0.0.0.0", *p)).is_ok(); let l = match r { Reach::Local => format!("local {}", [80, 8080, 8081, 8088, 8880].iter().find(|p| free(p)).context("no usual port is free for the web proxy")?), Reach::Tunnel => "tunnel".into(), Reach::Public => "public".into() }; std::fs::write(dir.join("reach"), l)? }
    if !same { std::fs::create_dir_all(LIB)?; if to.exists() { keep_before(to)? } std::fs::copy(&me, to.with_extension("new"))?; std::fs::rename(to.with_extension("new"), to)?; println!("changed  the Orbit program") } else { println!("ok       the Orbit program") }
    let (up, err) = sh(&format!("{} systemctl is-active -q orbit || systemctl start orbit; for i in $(seq 180); do [ -S /var/lib/orbit/orbit.sock ] && exit 0; sleep 1; done; exit 1", if same { "" } else { "rm -f /var/lib/orbit/orbit.sock; systemctl restart orbit;" }))?;
    if !up { bail!("Orbit does not start: {err}\nsee: journalctl -u orbit") } println!("ok       Orbit is running"); Ok(())
}

const BEFORE: &str = "/var/lib/orbit/before";
/// The program and its records as they were, for going back after an upgrade. Orbit stops for this; the projects do not.
fn keep_before(to: &Path) -> Result<()> {
    let (up, err) = sh(&format!("systemctl stop orbit 2>/dev/null || true; rm -rf {BEFORE}; install -d -m 700 {BEFORE}; cp -p {} {BEFORE}/orbit; for f in /var/lib/orbit/orbit.db*; do [ -e $f ] && cp -p $f {BEFORE}/; done; rm -f {BEFORE}/*.before", to.display()))?; if !up { bail!("the present version could not be kept for going back: {err}") } Ok(())
}
/// Back to the version before the last upgrade, with its records as they were then.
pub fn back() -> Result<()> {
    let (up, err) = sh(&format!("[ -x {BEFORE}/orbit ] || {{ echo 'there is no earlier version here' >&2; exit 1; }}; to=/usr/local/bin/orbit; [ ! -e /var/lib/orbit/owner ] || to={LIB}/orbit; systemctl stop orbit; rm -f /var/lib/orbit/orbit.db /var/lib/orbit/orbit.db-wal /var/lib/orbit/orbit.db-shm; for f in {BEFORE}/orbit.db*; do cp -p $f /var/lib/orbit/; done; cp -p {BEFORE}/orbit $to.new; mv $to.new $to; systemctl start orbit; for i in $(seq 90); do [ -S /var/lib/orbit/orbit.sock ] && exit 0; sleep 1; done; exit 1"))?;
    if !up { bail!("{err}") } println!("the earlier version runs again, with its records of before the upgrade"); Ok(())
}

/// One key per agent, tied to a role. The key can do nothing but talk to Orbit.
pub fn agent_key(name: &str, role: Role, key: &str) -> Result<()> {
    check_name(name)?; let mut f = key.split_whitespace(); let (Some(kind), Some(data)) = (f.next(), f.next()) else { bail!("expected a public key such as `ssh-ed25519 AAAA...`") };
    if !["ssh-ed25519", "ecdsa-sha2-nistp256", "sk-ssh-ed25519@openssh.com"].contains(&kind) || data.len() < 60 || !data.chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)) { bail!("this is not a public ed25519 or ecdsa key") }
    let mut l = keys()?; if l.iter().any(|x| x.contains(data) && !x.ends_with(&format!(" {name}"))) { bail!("this key already belongs to another agent") } l.retain(|x| !x.ends_with(&format!(" {name}")));
    l.push(format!("restrict,command=\"/usr/local/bin/orbit gate --role {} --name {name}\" {kind} {data} {name}", match role { Role::Investigate => "investigate", Role::Operate => "operate" })); save(&l)
}
pub fn remove_key(name: &str) -> Result<()> { check_name(name)?; let mut l = keys()?; let n = l.len(); l.retain(|x| !x.ends_with(&format!(" {name}"))); if l.len() == n { bail!("there is no agent `{name}`") } save(&l)?; let _ = Command::new("pkill").args(["-f", &format!("orbit gate --role [a-z]+ --name {name}$")]).status(); Ok(()) }
/// (name, role)
pub fn agents() -> Result<Vec<(String, String)>> { Ok(keys()?.iter().filter_map(|l| Some((l.rsplit(' ').next()?.to_string(), l.split("--role ").nth(1)?.split(' ').next()?.to_string()))).collect()) }
fn check_name(n: &str) -> Result<()> { if n.is_empty() || n.len() > 40 || n.starts_with('-') || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') { bail!("the agent's name may hold letters, digits and -") } Ok(()) }
fn path() -> String { format!("/home/{AGENT_USER}/.ssh/authorized_keys") }
fn keys() -> Result<Vec<String>> { Ok(std::fs::read_to_string(path()).context("this server is not set up yet: run orbit setup")?.lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect()) }
fn save(l: &[String]) -> Result<()> { use std::os::unix::fs::PermissionsExt; let t = format!("{}.new", path()); std::fs::write(&t, l.iter().map(|x| format!("{x}\n")).collect::<String>())?; std::fs::set_permissions(&t, std::fs::Permissions::from_mode(0o644))?; Ok(std::fs::rename(&t, path())?) }

#[cfg(test)]
mod tests {
    #[test] fn a_key_cannot_carry_options() {
        for k in ["command=\"sh\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "ssh-ed25519 short", "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABgQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", ""] { assert!(super::agent_key("a", crate::serve::Role::Operate, k).unwrap_err().to_string().contains("public"), "{k}") }
        for n in ["", "a b", "x\"", "-a", "a\nb"] { assert!(super::check_name(n).is_err(), "{n}") }
    }
}
