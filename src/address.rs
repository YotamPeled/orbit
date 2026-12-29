//! How visitors reach this machine, and the addresses projects get by themselves.
//! public: the machine has an address of its own. tunnel: it sits behind a router and Cloudflare brings visitors in.
//! local: somebody's own computer, reachable only from itself.
use crate::{engine::{Engine, PROXY, gone}, monitor::{form, http, secs}, spec::Plan, state::Release};
use anyhow::{Context, Result, bail};
use bollard::{models::*, query_parameters::*};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Mutex, time::Duration};
use tokio::{process::Command, time::sleep};

#[derive(Debug, Clone, Copy, PartialEq, clap::ValueEnum)] pub enum Reach { Public, Tunnel, Local }
const CLOUDFLARED: &str = "cloudflare/cloudflared:2026.12.2";
pub const TUNNEL_PORT: u16 = 8000;
/// Both turn 1-2-3-4.NAME into the address 1.2.3.4, free and without an account.
const NAMES: [&str; 2] = ["sslip.io", "nip.io"];
/// Asked over the web and not through this machine's own name service: that one would remember "no such name" for a long time after a name exists.
const DNS: &str = "https://1.1.1.1/dns-query";
const USED_UP: &str = "the certificate authority gives no more certificates for this shared name now";

/// What one typed token gives: names in this zone, and a tunnel when the machine needs one.
#[derive(Clone, Serialize, Deserialize)] pub struct Cloud { pub token: String, pub zone: String, pub zone_id: String, pub account: String, #[serde(default)] pub tunnel: Option<(String, String)> }

const SPARE: &str = "orbit-tunnel-quick-spare";
const REFUSED: &str = "NO ADDRESS YET: Cloudflare refuses this connection new temporary addresses for now, because many were asked for in a short time. It can take an hour or more. The project itself runs, and Orbit asks again every minute by itself. Do not wait for it and do not restart anything: tell the person, and look at `status` later. With a domain of their own (`settings` ask domain) this does not happen";
impl Engine {
    pub fn reach(&self) -> Result<Reach> { Ok(match self.setting(".reach")?.as_deref() { Some("tunnel") => Reach::Tunnel, Some("local") => Reach::Local, _ => Reach::Public }) }
    pub fn cloud(&self) -> Result<Option<Cloud>> { self.setting(".cloudflare")?.map(|s| Ok(serde_json::from_str(&s)?)).transpose() }
    pub fn local_port(&self) -> Result<u16> { Ok(self.setting(".port")?.and_then(|p| p.parse().ok()).unwrap_or(80)) }
    /// Names end in this. None while a home machine has only temporary addresses.
    pub fn base(&self) -> Result<Option<String>> {
        if let Some(b) = self.setting(".base")?.filter(|b| !b.is_empty()) { return Ok(Some(b)) }
        Ok(match self.reach()? { Reach::Local => Some("localhost".into()), Reach::Public => match self.setting(".address")? { Some(a) => Some(format!("{}.{}", a.replace(['.', ':'], "-"), self.setting(".names")?.unwrap_or(NAMES[0].into()))), None => None }, Reach::Tunnel => None })
    }
    pub fn url(&self, d: &str) -> Result<String> { Ok(match self.reach()? { Reach::Local => { let p = self.local_port()?; if p == 80 { format!("http://{d}") } else { format!("http://{d}:{p}") } } _ => format!("https://{d}") }) }
    /// The name Orbit's own pages have.
    pub fn home_name(&self) -> Result<Option<String>> { if let Some(d) = self.setting(".dashboards")?.filter(|d| !d.is_empty()) { return Ok(Some(d)) } Ok(self.base()?.map(|b| format!("orbit.{b}"))) }
    pub fn home(&self) -> Result<Option<String>> { self.home_name()?.map(|d| self.url(&d)).transpose() }
    /// The end of every line in the proxy's files: which door, and whether the proxy holds the certificate.
    pub fn door(&self) -> Result<&'static str> { Ok(match self.reach()? { Reach::Public => "entryPoints: [https], tls: {certResolver: main}", Reach::Tunnel => "entryPoints: [tunnel]", Reach::Local => "entryPoints: [http]" }) }

    /// An environment that names no domain gets one.
    pub fn give_address(&self, p: &mut Plan) -> Result<()> {
        // real domains lead to real servers; on somebody's own computer every environment gets a name that works there
        if self.reach()? == Reach::Local && !p.auto && !p.domains.is_empty() { p.auto = true; p.redirects.clear(); let b = name(&p.project, &p.env, "localhost"); p.own_domains = std::mem::take(&mut p.own_domains).into_values().map(|o| (format!("{}.{b}", o.service), o)).collect() }
        // a temporary address stays until the new release has its own
        if p.auto { p.domains = match self.base()? { Some(b) => vec![name(&p.project, &p.env, &b)], None => self.state.live(&p.project, &p.env)?.filter(|r| r.plan.auto).map(|r| r.plan.domains).unwrap_or_default() } } Ok(())
    }
    /// Once, at the first start: does this machine have an address of its own?
    pub async fn find_reach(&self) -> Result<()> {
        if self.setting(".reach")?.is_some() && self.reach()? != Reach::Public { return Ok(()) }
        // what the installer was told
        if let Some(f) = self.routes_dir.parent().map(|d| d.join("reach")).and_then(|f| std::fs::read_to_string(f).ok()) && self.setting(".reach")?.is_none() { let mut w = f.split_whitespace(); if let Some(r) = w.next().and_then(Reach::of) { if let Some(p) = w.next() { self.set(".port", p)? } self.set(".reach", r.word())?; if r != Reach::Public { return Ok(()) } } }
        let found = match own_address() { Some(a) => Some(a), None if self.setting(".reach")?.as_deref() == Some("public") => seen_address(), None => None };
        // the same after a move or a rebuild elsewhere: names that follow the address, or that Orbit made, change with it
        match found { Some(a) if self.setting(".address")?.as_deref() == Some(&a.to_string()) => Ok(()), Some(a) => { self.set(".address", &a.to_string())?; self.set(".reach", "public")?; for r in self.state.all_live()? { if let Err(x) = self.make_names(&r.plan).await { eprintln!("{}/{}: {x:#}", r.project, r.env) } } if let (Some(c), Some(b)) = (self.cloud()?, self.setting(".base")?.filter(|b| !b.is_empty())) && let Err(x) = self.name_one(&c, &format!("orbit.{b}")).await { eprintln!("orbit.{b}: {x:#}") } self.move_addresses().await } None if self.setting(".reach")?.is_none() => self.set(".reach", "tunnel"), None => Ok(()) }
    }
    pub async fn proxy_address(&self) -> Result<String> { self.docker.inspect_container(PROXY, None).await?.network_settings.and_then(|s| s.networks).and_then(|s| s.get(crate::monitor::NET).and_then(|e| e.ip_address.as_ref().map(|a| a.to_string()))).context("the web proxy is not connected") }


    /// Called when names changed: every live environment without a domain of its own moves to the new ones.
    pub async fn move_addresses(&self) -> Result<()> {
        for mut r in self.state.all_live()?.into_iter().filter(|r| r.plan.auto) { let old = r.plan.domains.clone(); self.give_address(&mut r.plan)?; if r.plan.domains.is_empty() || r.plan.domains == old { continue } self.make_names(&r.plan).await?; self.state.set_plan(r.id, &r.plan)?; self.write_routes(&r)? } Ok(())
    }

    // ---- Cloudflare: names, and a tunnel for a machine without an address of its own
    async fn cf(&self, token: &str, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        let base = std::env::var("ORBIT_CLOUDFLARE_API").unwrap_or("https://api.cloudflare.com/client/v4".into()); let q = |x: &str| x.replace('\\', "\\\\").replace('"', "\\\"");
        // through curl's input, where no list of programs shows the token
        let mut conf = format!("url = \"{base}{}\"\nrequest = \"{method}\"\nheader = \"Authorization: Bearer {}\"\n", q(path), q(token)); if let Some(b) = body { conf.push_str(&format!("header = \"content-type: application/json\"\ndata-raw = \"{}\"\n", q(&b.to_string()))) }
        let v: Value = serde_json::from_slice(&crate::web::curl(&conf, &["-m", "30"]).await.map_err(|_| anyhow::anyhow!("this machine cannot reach Cloudflare right now"))?).context("Cloudflare gave no readable answer")?;
        if v["success"] != json!(true) { bail!("Cloudflare said no: {}", v["errors"].as_array().into_iter().flatten().filter_map(|x| x["message"].as_str()).collect::<Vec<_>>().join("; ")) } Ok(v["result"].clone())
    }
    /// Zones this token may use: what the person can choose from.
    pub async fn zones(&self, token: &str) -> Result<Vec<(String, String, String)>> { Ok(self.cf(token, "GET", "/zones?per_page=50&status=active", None).await?.as_array().into_iter().flatten().filter_map(|z| Some((z["name"].as_str()?.into(), z["id"].as_str()?.into(), z["account"]["id"].as_str()?.into()))).collect()) }
    /// Checks the token by using it, then keeps it. Everything Orbit serves moves to names under `base`.
    pub async fn use_cloudflare(&self, token: &str, base: &str) -> Result<String> {
        let z = self.zones(token).await?; if z.is_empty() { bail!("this token sees no domain. In Cloudflare, add your domain first, and give the token access to it") }
        let (zone, zone_id, account) = z.iter().filter(|(n, ..)| base == n || base.ends_with(&format!(".{n}"))).max_by_key(|(n, ..)| n.len()).cloned().with_context(|| format!("`{base}` is not under a domain this token can use; it can use: {}", z.iter().map(|x| x.0.as_str()).collect::<Vec<_>>().join(", ")))?;
        let mut c = Cloud { token: token.into(), zone, zone_id, account, tunnel: self.cloud()?.and_then(|c| c.tunnel) };
        if self.reach()? == Reach::Tunnel {
            if c.tunnel.is_none() { let t = self.cf(token, "POST", &format!("/accounts/{}/cfd_tunnel", c.account), Some(json!({"name": format!("orbit-{}", &crate::secrets::random()[..8]), "config_src": "cloudflare"}))).await.context("the token also needs the permission Cloudflare Tunnel: Edit")?; let id = t["id"].as_str().context("no tunnel id")?.to_string();
                let key = self.cf(token, "GET", &format!("/accounts/{}/cfd_tunnel/{id}/token", c.account), None).await?.as_str().context("no tunnel token")?.to_string(); c.tunnel = Some((id, key)) }
            let id = &c.tunnel.as_ref().context("no tunnel")?.0; self.cf(token, "PUT", &format!("/accounts/{}/cfd_tunnel/{id}/configurations", c.account), Some(json!({"config": {"ingress": [{"service": format!("http://{PROXY}:{TUNNEL_PORT}")}]}}))).await?;
        }
        self.set(".cloudflare", &serde_json::to_string(&c)?)?; self.name_one(&c, &format!("orbit.{base}")).await?; self.set(".base", base)?; self.set(".dashboards", "")?;
        self.ensure_tunnels().await?; self.move_addresses().await?; Ok(format!("orbit.{base}"))
    }
    /// Never takes a name that already leads somewhere else.
    async fn name_one(&self, c: &Cloud, d: &str) -> Result<()> {
        let (kind, to) = match (&c.tunnel, self.reach()?) { (Some((id, _)), Reach::Tunnel) => ("CNAME", format!("{id}.cfargotunnel.com")), _ => { let a = self.setting(".address")?.context("this machine's own address is unknown")?; (if a.contains(':') { "AAAA" } else { "A" }, a) } };
        let have = self.cf(&c.token, "GET", &format!("/zones/{}/dns_records?name={d}", c.zone_id), None).await?; let have: Vec<&Value> = have.as_array().into_iter().flatten().filter(|r| ["A", "AAAA", "CNAME"].contains(&r["type"].as_str().unwrap_or_default())).collect();
        if have.iter().any(|r| r["content"] == json!(to)) { return Ok(()) } let b = json!({"type": kind, "name": d, "content": to, "proxied": kind == "CNAME", "ttl": 1, "comment": "made by Orbit"});
        match have.first() { None => { self.cf(&c.token, "POST", &format!("/zones/{}/dns_records", c.zone_id), Some(b)).await?; }
            Some(r) if r["comment"] == "made by Orbit" => { self.cf(&c.token, "PUT", &format!("/zones/{}/dns_records/{}", c.zone_id, r["id"].as_str().unwrap_or_default()), Some(b)).await?; }
            Some(r) => bail!("`{d}` already leads to {} in Cloudflare, and Orbit did not make that record. Remove it there if this project should take the name over", r["content"].as_str().unwrap_or("something else")) } Ok(())
    }
    /// Names of a release that lie in the person's Cloudflare domain. Others are theirs to make; status says when one is missing.
    pub async fn make_names(&self, p: &Plan) -> Result<()> { let Some(c) = self.cloud()? else { return Ok(()) }; for d in p.all_domains().chain(p.redirects.keys()).filter(|d| **d == c.zone || d.ends_with(&format!(".{}", c.zone))) { self.name_one(&c, d).await.with_context(|| format!("the address {d}"))? } Ok(()) }

    /// Tunnel programs that should run: the person's own, or a temporary one for each thing that has no address.
    pub async fn ensure_tunnels(&self) -> Result<()> {
        let want: HashMap<String, Vec<String>> = if self.reach()? != Reach::Tunnel { HashMap::new() } else if let Some((_, key)) = self.cloud()?.and_then(|c| c.tunnel) { HashMap::from([("orbit-tunnel".into(), vec!["tunnel".into(), "--no-autoupdate".into(), "run".into(), "--token".into(), key])]) }
            else { ["orbit-tunnel-quick", SPARE].map(str::to_string).into_iter().chain(self.state.all_live()?.iter().filter(|r| r.plan.auto).map(|r| format!("orbit-tunnel-quick.{}.{}", r.project, r.env))).map(|n| (n, ["tunnel", "--no-autoupdate", "--metrics", "0.0.0.0:2000", "--url", &format!("http://{PROXY}:{TUNNEL_PORT}")].map(str::to_string).to_vec())).collect() };
        // while Cloudflare refuses, the one made ahead must not compete with those somebody waits for
        let mut want = want; for n in want.keys().filter(|n| n.starts_with("orbit-tunnel-quick") && *n != SPARE).cloned().collect::<Vec<_>>() { if self.refused(&n).await { want.remove(SPARE); break } }
        let o = ListContainersOptions { all: true, filters: Some(HashMap::from([("label".into(), vec!["orbit.tunnel".into()])])), ..Default::default() };
        for c in self.docker.list_containers(Some(o)).await?.into_iter().filter_map(|c| Some(c.names?.first()?.trim_start_matches('/').to_string())).filter(|c| !want.contains_key(c)) { self.remove(&c).await? }
        // the world learns a new temporary name only after minutes, so one is always made ahead: a project takes it over, name and all, and the next one is made
        let mut want: Vec<_> = want.into_iter().collect(); want.sort_by_key(|(n, _)| n == SPARE);
        for (n, cmd) in want { if n.starts_with("orbit-tunnel-quick.") && matches!(self.docker.inspect_container(&n, None).await, Err(x) if gone(&x)) { let _ = self.docker.rename_container(SPARE, RenameContainerOptions { name: n.clone() }).await; } self.tunnel(&n, cmd).await? } Ok(())
    }
    async fn tunnel(&self, n: &str, cmd: Vec<String>) -> Result<()> {
        // the key goes in as a variable, not on the command line that any program can list
        let (cmd, env) = match cmd.iter().position(|x| x == "--token") { Some(i) => (cmd[..i].to_vec(), Some(vec![format!("TUNNEL_TOKEN={}", cmd[i + 1])])), None => (cmd, None) }; let shape = crate::monitor::hash(&format!("{CLOUDFLARED}{cmd:?}{env:?}"));
        match self.docker.inspect_container(n, None).await { Ok(i) if i.config.as_ref().and_then(|c| c.labels.as_ref()).and_then(|l| l.get("orbit.tunnel")) == Some(&shape) => { if i.state.and_then(|s| s.running) != Some(true) { self.docker.start_container(n, None).await?; } return Ok(()) } Ok(_) => self.remove(n).await?, Err(x) if gone(&x) => {} Err(x) => return Err(x.into()) }
        self.pull(CLOUDFLARED).await?;
        let body = ContainerCreateBody { image: Some(CLOUDFLARED.into()), cmd: Some(cmd), env, labels: Some(HashMap::from([("orbit.tunnel".into(), shape)])), host_config: Some(HostConfig { memory: Some(128 << 20), memory_swap: Some(128 << 20), pids_limit: Some(128), network_mode: Some(crate::monitor::NET.into()), security_opt: Some(vec!["no-new-privileges".into()]),
            restart_policy: Some(RestartPolicy { name: Some(RestartPolicyNameEnum::UNLESS_STOPPED), maximum_retry_count: None }), log_config: Some(HostConfigLogConfig { typ: Some("journald".into()), config: None }), ..Default::default() }), ..Default::default() };
        self.docker.create_container(Some(CreateContainerOptions { name: Some(n.into()), ..Default::default() }), body).await.with_context(|| format!("create {n}"))?; self.docker.start_container(n, None).await?; Ok(())
    }
    /// Cloudflare gives a connection only so many temporary names in a while; the tunnel program then ends and Docker starts it again every minute.
    async fn refused(&self, n: &str) -> bool { Command::new("docker").args(["logs", "--tail", "3", n]).output().await.is_ok_and(|o| [o.stdout, o.stderr].iter().any(|t| String::from_utf8_lossy(t).contains("status 429"))) }
    pub async fn no_address(&self, r: &Release) -> Option<&'static str> { if r.plan.domains.is_empty() && self.refused(&format!("orbit-tunnel-quick.{}.{}", r.project, r.env)).await { Some(REFUSED) } else { None } }
    /// The temporary name Cloudflare gave this tunnel; it changes whenever the tunnel starts again.
    async fn quick_name(&self, n: &str) -> Result<Option<String>> {
        let ip = self.docker.inspect_container(n, None).await?.network_settings.and_then(|s| s.networks).and_then(|s| s.get(crate::monitor::NET).and_then(|e| e.ip_address.as_ref().map(|a| a.to_string()))).unwrap_or_default(); if ip.is_empty() { return Ok(None) }
        let Ok(r) = http().get(format!("http://{ip}:2000/quicktunnel")).timeout(Duration::from_secs(3)).send().await else { return Ok(None) }; let v: Value = r.json().await.unwrap_or_default(); Ok(v["hostname"].as_str().filter(|h| h.contains('.')).map(str::to_string))
    }
    /// Waits for the temporary address of a project that was just put live.
    /// The name, and whether the world knows it already. Cloudflare can take minutes for that.
    pub async fn quick_address(&self, r: &Release, wait: u64) -> Result<Option<(String, bool)>> {
        if !r.plan.auto || self.reach()? != Reach::Tunnel || self.base()?.is_some() { return Ok(None) } self.ensure_tunnels().await?; let end = secs() + wait as i64;
        loop { if let Some(h) = self.quick_name(&format!("orbit-tunnel-quick.{}.{}", r.project, r.env)).await? { let mut r = self.state.live(&r.project, &r.env)?.context("not live")?; if r.plan.domains != [h.clone()] { r.plan.domains = vec![h.clone()]; self.state.set_plan(r.id, &r.plan)?; self.write_routes(&r)? }
            // told only once it exists for the world: whoever asks too early keeps getting "no such name"
            let mut good = 0; while wait > 0 && good < 3 && secs() < end + 215 { let o = Command::new("curl").args(["-qsk", "-m", "5", "--doh-url", DNS, "-o", "/dev/null", &format!("https://{h}/_orbit/here")]).status().await?; good = if o.success() { good + 1 } else { 0 }; sleep(Duration::from_secs(if good > 0 { 1 } else { 4 })).await } return Ok(Some((h, good > 2))) } if secs() >= end { return Ok(None) } sleep(Duration::from_millis(500)).await }
    }
    /// Every half minute: tunnels up, temporary names current.
    pub async fn watch_addresses(&self) -> Result<()> {
        if self.reach()? == Reach::Public { return self.watch_names().await } if self.reach()? != Reach::Tunnel { return Ok(()) } self.ensure_tunnels().await?; if self.base()?.is_some() { return Ok(()) }
        if let Some(h) = self.quick_name("orbit-tunnel-quick").await? && self.setting(".dashboards")?.as_deref() != Some(&h) { self.set(".dashboards", &h)? } for r in self.state.all_live()? { self.quick_address(&r, 0).await?; } Ok(())
    }

    /// Everybody without a domain shares the certificate limit of these name services. When one is used up, the other is taken.
    async fn watch_names(&self) -> Result<()> {
        if self.setting(".base")?.is_some_and(|b| !b.is_empty()) || self.setting(".staging")?.is_some() { return Ok(()) } let Some(h) = self.home_name()? else { return Ok(()) }; let Some(i) = NAMES.iter().position(|n| h.ends_with(n)) else { return Ok(()) };
        if i + 1 < NAMES.len() && self.leads_here(&h).await?.is_some_and(|x| x.contains(USED_UP)) { eprintln!("no certificate left for {h}; moving to {}", NAMES[i + 1]); self.set(".names", NAMES[i + 1])?; self.move_addresses().await? } Ok(())
    }
    /// Does the name really lead to this machine? Asked the way a visitor would, at most every ten minutes per name while all is well.
    pub async fn leads_here(&self, d: &str) -> Result<Option<String>> {
        static SEEN: Mutex<Option<HashMap<String, (i64, Option<String>)>>> = Mutex::new(None); if self.reach()? == Reach::Local || d.ends_with(".test") { return Ok(None) }
        if let Some((t, r)) = SEEN.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(d)) && secs() - t < if r.is_none() { 600 } else { 20 } { return Ok(r.clone()) }
        let me = crate::people::sealed(&self.intake_key()?)[..16].to_string(); let ask = async |k: &str| Command::new("curl").args([k, "-m", "8", "--doh-url", DNS, "--proto", "=https", &format!("https://{d}/_orbit/here")]).kill_on_drop(true).output().await;
        let mut o = ask("-qs").await?; let trusted = o.status.success(); if o.status.code() == Some(60) { o = ask("-qsk").await? } let said = String::from_utf8_lossy(&o.stdout).trim().to_string(); let own = d.ends_with(NAMES[0]) || d.ends_with(NAMES[1]);
        let r = if said == me && (trusted || self.setting(".staging")?.is_some()) { None } else if said == me { let log = self.tail(PROXY).await; let why = log.lines().rev().find(|l| l.contains(d)).unwrap_or_default();
            Some(if why.contains("rateLimited") { format!("{d}: {USED_UP}. A domain of one's own avoids this") } else if why.is_empty() { format!("{d} has no certificate yet; it is being fetched") } else { format!("{d} has no certificate yet: {}", why.chars().rev().take(300).collect::<String>().chars().rev().collect::<String>()) }) }
          else if own || matches!(o.status.code(), Some(7 | 28)) { Some(format!("{d} cannot be reached from the internet: ports 80 and 443 of this machine must be open in the provider's firewall too")) } else { if d.ends_with(".trycloudflare.com") { return Ok(Some(format!("the temporary address {d} does not answer right now. If it is new, Cloudflare has not made its name known yet: at busy times that takes up to 15 minutes. Wait and do not restart anything, that starts the wait over; a lasting address needs a domain"))) } let to = match self.reach()? { Reach::Tunnel => "it must be in the Cloudflare domain this machine uses".to_string(), _ => format!("its DNS needs an A record to {}", self.setting(".address")?.unwrap_or("this server".into())) }; Some(match o.status.code() { Some(6) => format!("{d} does not exist yet: {to}"), _ => format!("{d} does not lead to this machine yet: {to}; a new record can take some minutes") }) };
        SEEN.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_default().insert(d.into(), (secs(), r.clone())); Ok(r)
    }
    pub fn set(&self, name: &str, v: &str) -> Result<()> { self.state.put_secret(".server", ".server", name, &self.vault.seal(v)?) }
}
impl Reach { pub fn of(s: &str) -> Option<Reach> { match s { "public" => Some(Reach::Public), "tunnel" => Some(Reach::Tunnel), "local" => Some(Reach::Local), _ => None } } pub fn word(self) -> &'static str { match self { Reach::Public => "public", Reach::Tunnel => "tunnel", Reach::Local => "local" } } }
/// The address under which the internet can reach this machine, when it has one.
pub fn own_address() -> Option<std::net::Ipv4Addr> {
    let o = std::process::Command::new("ip").args(["-j", "route", "get", "1.1.1.1"]).output().ok()?; let a: std::net::Ipv4Addr = serde_json::from_slice::<Value>(&o.stdout).ok()?[0]["prefsrc"].as_str()?.parse().ok()?;
    let o = a.octets(); if !(a.is_private() || a.is_loopback() || a.is_link_local() || a.is_unspecified() || o[0] == 100 && (64..128).contains(&o[1])) { return Some(a) }
    // these give the machine a private address and lead a public one to it
    let maker = std::fs::read_to_string("/sys/class/dmi/id/sys_vendor").unwrap_or_default(); if ["Amazon EC2", "Google", "Microsoft Corporation", "OpenStack Foundation", "Alibaba Cloud"].contains(&maker.trim()) || std::fs::read_to_string("/sys/class/dmi/id/chassis_asset_tag").is_ok_and(|t| t.contains("OracleCloud")) { seen_address() } else { None }
}
fn seen_address() -> Option<std::net::Ipv4Addr> { let o = std::process::Command::new("curl").args(["-qs4", "-m", "10", "https://icanhazip.com"]).output().ok()?; String::from_utf8_lossy(&o.stdout).trim().parse().ok() }
fn name(p: &str, e: &str, base: &str) -> String { if e == "prod" { format!("{p}.{base}") } else { format!("{p}-{e}.{base}") } }
/// Opens Cloudflare's own page with the right boxes already ticked.
pub fn token_page(tunnel: bool) -> String { let mut k = vec![json!({"key": "dns", "type": "edit"}), json!({"key": "zone", "type": "read"})]; if tunnel { k.push(json!({"key": "argotunnel", "type": "edit"})) } format!("https://dash.cloudflare.com/profile/api-tokens?{}", form(&[("permissionGroupKeys", json!(k).to_string()), ("accountId", "*".into()), ("zoneId", "all".into()), ("name", "Orbit".into())])) }

#[cfg(test)]
mod tests { use super::*; #[test] fn names() { assert_eq!(name("shop", "prod", "localhost"), "shop.localhost"); assert_eq!(name("shop", "dev", "a.b"), "shop-dev.a.b"); assert!(token_page(true).contains("argotunnel") && !token_page(false).contains("argotunnel")) } }
