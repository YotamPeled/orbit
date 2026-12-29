//! Measuring, alerts and dashboards. Orbit keeps the programs running; what they show is set at run time and never
//! touches a deploy. The stores are reachable only on the server itself and from their own network, not by projects.
use crate::{address::Reach, engine::{Engine, PROXY, gone}, serve::utc};
use anyhow::{Context, Result, bail};
use bollard::{models::*, query_parameters::*};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::{BTreeMap, HashMap}, sync::{Arc, Mutex, OnceLock}, time::Duration};
use tokio::{process::Command, time::sleep};

pub const NET: &str = "orbit.platform";
const METRICS: &str = "http://127.0.0.1:8428";
static STATE: Mutex<Option<String>> = Mutex::new(None);

pub fn http() -> &'static reqwest::Client { static C: OnceLock<reqwest::Client> = OnceLock::new(); C.get_or_init(|| reqwest::Client::builder().timeout(Duration::from_secs(30)).no_proxy().build().unwrap_or_default()) }
pub fn hash(s: &str) -> String { hex::encode(&Sha256::digest(s.as_bytes())[..6]) }
fn sel(p: &str, e: &str) -> String { format!("project=\"{p}\",environment=\"{e}\"") }

struct Prog<'a> { name: &'static str, image: &'static str, cmd: Vec<&'a str>, env: Vec<String>, ports: Vec<(&'static str, u16, u16)>, data: &'static str, mounts: Vec<(String, &'static str)>, mem_mb: i64 }

impl Engine {
    async fn program(&self, p: &Prog<'_>) -> Result<()> {
        let shape = hash(&format!("{}{:?}{:?}{}{:?}{:?}", p.image, p.cmd, p.env, p.mem_mb, p.ports, p.mounts));
        match self.docker.inspect_container(p.name, None).await {
            Ok(i) if i.config.as_ref().and_then(|c| c.labels.as_ref()).and_then(|l| l.get("orbit.shape")) == Some(&shape) => { if i.state.and_then(|s| s.running) != Some(true) { self.docker.start_container(p.name, None).await?; } return Ok(()) }
            Ok(_) => { self.stop(p.name).await?; self.remove(p.name).await? } Err(x) if gone(&x) => {} Err(x) => return Err(x.into()),
        }
        self.pull(p.image).await?;
        let mut mounts = vec![Mount { typ: Some(MountType::VOLUME), source: Some(format!("orbit.platform.{}", p.name)), target: Some(p.data.into()), ..Default::default() }];
        for (from, to) in &p.mounts { mounts.push(Mount { typ: Some(MountType::BIND), source: Some(from.clone()), target: Some(to.to_string()), read_only: Some(true), ..Default::default() }) }
        let mem = p.mem_mb << 20;
        let body = ContainerCreateBody {
            image: Some(p.image.into()), cmd: Some(p.cmd.iter().map(|s| s.to_string()).collect()), env: Some(p.env.clone()), labels: Some(HashMap::from([("orbit.platform".into(), "1".into()), ("orbit.shape".into(), shape)])),
            host_config: Some(HostConfig { memory: Some(mem), memory_swap: Some(mem), pids_limit: Some(512), oom_score_adj: Some(if p.name == PROXY { -500 } else { 300 }), network_mode: Some(NET.into()), security_opt: Some(vec!["no-new-privileges".into()]),
                port_bindings: Some(p.ports.iter().map(|(ip, n, inside)| (format!("{inside}/tcp"), Some(vec![PortBinding { host_ip: Some(ip.to_string()), host_port: Some(n.to_string()) }]))).collect()),
                mounts: Some(mounts),
                restart_policy: Some(RestartPolicy { name: Some(RestartPolicyNameEnum::UNLESS_STOPPED), maximum_retry_count: None }),
                log_config: Some(HostConfigLogConfig { typ: Some("journald".into()), config: None }), ..Default::default() }),
            exposed_ports: Some(p.ports.iter().map(|(_, _, n)| format!("{n}/tcp")).collect()), ..Default::default()
        };
        self.docker.create_container(Some(CreateContainerOptions { name: Some(p.name.into()), ..Default::default() }), body).await.with_context(|| format!("create {}", p.name))?; self.docker.start_container(p.name, None).await?; Ok(())
    }

    /// Known to the proxy and to Orbit only.
    pub fn intake_key(&self) -> Result<String> { static K: OnceLock<String> = OnceLock::new(); if let Some(k) = K.get() { return Ok(k.clone()) } let k = match self.setting(".intake")? { Some(k) => k, None => { let k = crate::secrets::random(); self.state.put_secret(".server", ".server", ".intake", &self.vault.seal(&k)?)?; k } }; Ok(K.get_or_init(|| k).clone()) }
    /// This server as the platform's own network sees it; not reachable from outside.
    pub async fn platform_address(&self) -> Result<std::net::IpAddr> { self.platform_net().await?; self.docker.inspect_network(NET, None).await?.ipam.and_then(|i| i.config).into_iter().flatten().find_map(|c| c.gateway).and_then(|g| g.split('/').next().and_then(|g| g.parse().ok())).context("the platform network has no address") }
    /// The firewall keeps containers away from the server. Only the proxy's own network gets through, to these two ports.
    /// Then the way is tried from the proxy itself: a closed one would look like a site without visitors.
    pub async fn open_door(&self) -> Result<()> {
        static SEEN: Mutex<i64> = Mutex::new(0); if secs() - *SEEN.lock().unwrap_or_else(|p| p.into_inner()) < 600 { return Ok(()) }
        let at = self.platform_address().await?; let net = self.docker.inspect_network(NET, None).await?.ipam.and_then(|i| i.config).into_iter().flatten().find_map(|c| c.subnet).context("the platform network has no range")?; let (to, ports) = (at.to_string(), format!("{}:{}", crate::web::INTAKE, crate::web::PEOPLE));
        let ufw = async |a: &[&str]| -> Option<String> { Command::new("ufw").args(a).output().await.ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()) };
        if ufw(&["status"]).await.is_some_and(|s| s.starts_with("Status: active")) && ufw(&["allow", "proto", "tcp", "from", &net, "to", &to, "port", &ports, "comment", "orbit proxy"]).await.is_none() { bail!("the firewall rule for the proxy could not be set") }
        self.exec(PROXY, "root", &["wget", "-q", "-T", "5", "-O", "/dev/null", &format!("http://{at}:{}/ping", crate::web::INTAKE)]).await.context("the web proxy cannot reach Orbit, so page entries and events are lost")?;
        *SEEN.lock().unwrap_or_else(|p| p.into_inner()) = secs(); Ok(())
    }
    pub async fn platform_net(&self) -> Result<()> { if let Err(x) = self.docker.inspect_network(NET, None).await { if gone(&x) { self.docker.create_network(NetworkCreateRequest { name: NET.into(), driver: Some("bridge".into()), ..Default::default() }).await?; } else { return Err(x.into()) } } Ok(()) }
    /// The web proxy: the only program that listens to the world. Certificates come by themselves for every domain a release names.
    pub async fn ensure_proxy(&self) -> Result<()> {
        self.platform_net().await?;
        let (at, key) = (self.platform_address().await?, self.intake_key()?);
        let log = [format!("--accesslog.otlp.http.endpoint=http://{at}:{}/v1/logs", crate::web::INTAKE), format!("--accesslog.otlp.http.headers.X-Orbit-Key={key}")];
        let reach = self.reach()?; let near = format!("--entrypoints.tunnel.forwardedHeaders.trustedIPs={}", self.docker.inspect_network(NET, None).await?.ipam.and_then(|i| i.config).into_iter().flatten().find_map(|c| c.subnet).context("the platform network has no range")?);
        let mut cmd = match reach {
            Reach::Public => vec!["--entrypoints.http.address=:80", "--entrypoints.http.http.redirections.entrypoint.to=https", "--entrypoints.https.address=:443", "--entrypoints.https.transport.respondingTimeouts.readTimeout=0"],
            // Cloudflare's program brings visitors here over Orbit's own network and says how they came
            Reach::Tunnel => vec!["--entrypoints.tunnel.address=:8000", &near, "--entrypoints.tunnel.transport.respondingTimeouts.readTimeout=0"],
            Reach::Local => vec!["--entrypoints.http.address=:80", "--entrypoints.http.transport.respondingTimeouts.readTimeout=0"] };
        cmd.extend(["--entrypoints.metrics.address=:8082", "--entrypoints.telemetry.address=:4318", "--providers.file.directory=/routes", "--providers.file.watch=true", "--providers.providersThrottleDuration=100ms",
            "--metrics.prometheus=true", "--metrics.prometheus.entrypoint=metrics", "--metrics.prometheus.buckets=0.01,0.05,0.1,0.25,0.5,1,2.5,5,10", "--global.checknewversion=false", "--global.sendanonymoususage=false", "--log.level=ERROR",
            // opened pages go straight to Orbit, never to a file; without addresses of visitors
            "--experimental.otlpLogs=true", "--accesslog=true", "--accesslog.fields.defaultmode=drop", "--accesslog.fields.names.RequestPath=keep", "--accesslog.fields.names.RequestMethod=keep", "--accesslog.fields.names.DownstreamStatus=keep", "--accesslog.fields.names.ServiceName=keep", "--accesslog.fields.headers.defaultmode=drop", "--accesslog.fields.headers.names.Sec-Fetch-Dest=keep", "--accesslog.fields.headers.names.Sec-Purpose=keep", "--accesslog.fields.headers.names.User-Agent=keep", "--accesslog.fields.headers.names.Content-Type=keep"]);
        if reach == Reach::Public { cmd.extend(["--certificatesresolvers.main.acme.httpchallenge.entrypoint=http", "--certificatesresolvers.main.acme.storage=/acme/acme.json"]) }
        cmd.extend(log.iter().map(String::as_str));
        if reach == Reach::Public && self.setting(".staging")?.is_some() { cmd.push("--certificatesresolvers.main.acme.caserver=https://acme-staging-v02.api.letsencrypt.org/directory") }
        let mut ports = vec![("127.0.0.1", 8082, 8082)]; match reach { Reach::Public => ports.extend([("0.0.0.0", 80, 80), ("0.0.0.0", 443, 443)]), Reach::Local => ports.push(("127.0.0.1", self.local_port()?, 80)), Reach::Tunnel => {} }
        let routes = self.routes_dir.canonicalize()?.display().to_string();
        self.program(&Prog { name: PROXY, image: "traefik:v3.8.3", cmd, env: vec![], ports, mounts: vec![(routes, "/routes")], data: "/acme", mem_mb: 256 }).await
    }

    /// Everything monitoring needs, brought to where it should be. Runs at start and every minute; does nothing when all is well.
    pub async fn ensure_monitoring(&self) -> Result<()> {
        self.platform_net().await?;
        let dir = self.routes_dir.parent().context("no state folder")?.canonicalize()?.join("alerts"); self.write_rules(&dir)?; let rules = dir.display().to_string();
        for p in [Prog { name: "orbit-metrics", image: "victoriametrics/victoria-metrics:v1.159.0", cmd: vec!["-storageDataPath=/data", "-retentionPeriod=400d", "-inmemoryDataFlushInterval=1s", "-opentelemetry.usePrometheusNaming", "-opentelemetry.promoteScopeMetadata=false", "-storage.minFreeDiskSpaceBytes=1GB", "-memory.allowedPercent=50", "-search.latencyOffset=1s"], env: vec![], ports: vec![("127.0.0.1", 8428, 8428)], mounts: vec![], data: "/data", mem_mb: 384 },
            Prog { name: "orbit-logs", image: "victoriametrics/victoria-logs:v1.57.0", cmd: vec!["-storageDataPath=/data", "-retentionPeriod=30d", "-inmemoryDataFlushInterval=1s", "-retention.maxDiskSpaceUsageBytes=5GB", "-memory.allowedPercent=50"], env: vec![], ports: vec![("127.0.0.1", 9428, 9428)], mounts: vec![], data: "/data", mem_mb: 384 },
            Prog { name: "orbit-alerts", image: "victoriametrics/vmalert:v1.159.0", cmd: vec!["-rule=/rules/rules.yml", "-datasource.url=http://orbit-metrics:8428", "-remoteWrite.url=http://orbit-metrics:8428", "-remoteRead.url=http://orbit-metrics:8428", "-notifier.blackhole", "-configCheckInterval=10s", "-rule.evalDelay=1s"], env: vec![], ports: vec![("127.0.0.1", 8880, 8880)], mounts: vec![(rules, "/rules")], data: "/tmp", mem_mb: 64 }] { self.program(&p).await? }
        if self.state.all_live()?.iter().any(|r| r.plan.traces()) { self.ensure_traces().await? }
        self.collector().await?;
        // left over from before Orbit drew its own dashboards
        self.stop("orbit-grafana").await?; self.remove("orbit-grafana").await?;
        self.watch_addresses().await?; self.own_routes().await?;
        self.open_door().await?;
        for r in self.state.all_live()? { if let Err(x) = crate::boards::first(self, &r) { eprintln!("dashboard of {}/{}: {x:#}", r.project, r.env) } }
        Ok(())
    }

    /// What every project's routes lean on: the way to Orbit's own pages, and the lock of private pages.
    pub async fn own_routes(&self) -> Result<()> {
        let (at, key, door) = (self.platform_address().await?, self.intake_key()?, self.door()?); let (intake, people) = (crate::web::INTAKE, crate::web::PEOPLE);
        let home = self.home_name()?.map(|d| format!("  routers:\n    orbit_home: {{rule: \"Host(`{d}`)\", service: orbit_people, {door}}}\n    orbit_home_here: {{rule: \"Host(`{d}`) && Path(`/_orbit/here`)\", priority: 100000, service: orbit_intake, middlewares: [orbit_intake], {door}}}\n")).unwrap_or_default();
        self.route_file("orbit-intake", &format!("http:\n{home}  middlewares:\n    orbit_intake: {{headers: {{customRequestHeaders: {{X-Orbit-Key: '{key}'}}}}}}\n    orbit_login: {{forwardAuth: {{address: \"http://{at}:{people}/auth\", authResponseHeaders: [X-Orbit-User]}}}}\n  services:\n    orbit_intake: {{loadBalancer: {{servers: [{{url: \"http://{at}:{intake}\"}}]}}}}\n    orbit_people: {{loadBalancer: {{servers: [{{url: \"http://{at}:{people}\"}}]}}}}\n"))?;
        let _ = std::fs::remove_file(self.routes_dir.join("orbit-dashboards.yml")); Ok(())
    }

    /// Also called at the start of a deploy, so a new secret is known here before a service can print it.
    pub async fn collector(&self) -> Result<()> {
        let mut hide = BTreeMap::new();
        for (p, en) in self.state.environments_with_secrets()?.into_iter().filter(|(p, _)| p != ".server") { for (n, _) in self.state.secret_names(&p, &en)? { if let Some(b) = self.state.secret(&p, &en, &n)? { let v = self.vault.open_text(&b)?; if v.len() >= 6 { hide.insert((std::cmp::Reverse(v.len()), v), n); } } } }
        let hide: Vec<String> = hide.iter().flat_map(|((_, v), n)| v.lines().filter(|l| l.len() >= 6).map(move |l| format!("replace_pattern(body, \"{}\", \"[secret {n}]\") where IsString(body)", exactly(l)))).collect();
        let dir = self.routes_dir.parent().context("no state folder")?.to_path_buf(); let conf = dir.join("collector.yaml");
        let unit = format!("[Unit]\nDescription=Collects metrics and logs for Orbit\nAfter=docker.service\n[Service]\nExecStart={} --config {}\nRestart=always\nRestartSec=3\nMemoryMax=300M\nEnvironment=GOMEMLIMIT=220MiB\n[Install]\nWantedBy=multi-user.target\n", crate::setup::collector(), conf.display());
        let want = [(conf, include_str!("collector.yaml").replace("@DIR@", &dir.display().to_string()).replace("@HIDE@", &serde_json::to_string(&hide)?)), ("/etc/systemd/system/orbit-collector.service".into(), unit)]; let mut changed = false;
        for (f, t) in &want { if std::fs::read_to_string(f).unwrap_or_default() != *t { private(f, t).with_context(|| format!("write {}", f.display()))?; changed = true } }
        let sys = async |a: &[&str]| -> Result<bool> { Ok(Command::new("systemctl").args(a).output().await.context("systemctl")?.status.success()) };
        if changed { sys(&["daemon-reload"]).await?; sys(&["enable", "orbit-collector"]).await?; if !sys(&["restart", "orbit-collector"]).await? { bail!("the collector could not be started") } } else if !sys(&["is-active", "-q", "orbit-collector"]).await? { sys(&["start", "orbit-collector"]).await?; }
        Ok(())
    }

    /// Runs only while some service traces. Projects reach it through the proxy, on one path that takes traces and answers nothing else.
    pub async fn ensure_traces(&self) -> Result<()> {
        self.platform_net().await?;
        self.program(&Prog { name: "orbit-traces", image: "victoriametrics/victoria-traces:v0.13.0", cmd: vec!["-storageDataPath=/data", "-retentionPeriod=7d", "-inmemoryDataFlushInterval=1s", "-retention.maxDiskSpaceUsageBytes=3GB", "-memory.allowedPercent=50"], env: vec![], ports: vec![("127.0.0.1", 10428, 10428)], mounts: vec![], data: "/data", mem_mb: 384 }).await?;
        self.join(NET, PROXY, vec![]).await?;
        self.route_file("orbit-telemetry", "http:\n  routers:\n    orbit_telemetry: {rule: \"Method(`POST`) && Path(`/v1/traces`)\", service: orbit_telemetry, entryPoints: [telemetry], middlewares: [orbit_telemetry]}\n  middlewares:\n    orbit_telemetry: {replacePath: {path: /insert/opentelemetry/v1/traces}}\n  services:\n    orbit_telemetry: {loadBalancer: {servers: [{url: \"http://orbit-traces:10428\"}]}}\n")
    }
    fn route_file(&self, name: &str, y: &str) -> Result<()> { let f = self.routes_dir.join(format!("{name}.yml")); if std::fs::read_to_string(&f).unwrap_or_default() != y { let t = self.routes_dir.join(format!(".{name}.tmp")); std::fs::write(&t, y)?; std::fs::rename(t, f)? } Ok(()) }

    /// Settings of the server that hold a private value are sealed like any secret.
    pub fn setting(&self, name: &str) -> Result<Option<String>> { self.state.secret(".server", ".server", name)?.map(|b| self.vault.open_text(&b)).transpose() }

    pub async fn prom(&self, path: &str, q: &[(&str, String)]) -> Result<Vec<Value>> {
        let r = http().post(format!("{METRICS}/api/v1/{path}")).header("content-type", "application/x-www-form-urlencoded").body(form(q)).send().await.context("the metrics store does not answer; this does not mean the values are zero")?;
        let v: Value = r.json().await.context("the metrics store gave no readable answer")?; if v["status"] != "success" { bail!("the query was refused: {}", v["error"].as_str().unwrap_or("no reason given")) }
        Ok(v["data"]["result"].as_array().or(v["data"].as_array()).cloned().unwrap_or_default())
    }
}
pub fn form(q: &[(&str, String)]) -> String { q.iter().map(|(k, v)| format!("{k}={}", v.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>())).collect::<Vec<_>>().join("&") }

/// Values in the text form of the metrics store, stamped with the present moment.
pub async fn store(t: String) -> Result<()> { let r = http().post(format!("{METRICS}/api/v1/import/prometheus")).body(t).send().await.context("the metrics store does not answer")?; if !r.status().is_success() { bail!("the metrics store refused data: {}", r.status()) } Ok(()) }
/// One JSON object per line; a stream per environment.
pub async fn store_events(lines: String) -> Result<()> { let r = http().post("http://127.0.0.1:9428/insert/jsonline?_stream_fields=project,environment,service&_msg_field=Line&_time_field=at").body(lines).send().await.context("the log store does not answer")?; if !r.status().is_success() { bail!("the log store refused events: {}", r.status()) } Ok(()) }
/// Stored log lines, newest first: (moment, text).
pub async fn lines(q: &str, from: i64, to: i64, most: usize) -> Result<Vec<(i64, String)>> {
    let r = http().post("http://127.0.0.1:9428/select/logsql/query").header("content-type", "application/x-www-form-urlencoded").body(form(&[("query", format!("{q} | sort by (_time desc) | limit {most} | fields _time, _msg")), ("start", from.to_string()), ("end", to.to_string())])).send().await.context("the log store does not answer")?;
    let ok = r.status().is_success(); let t = r.text().await?; if !ok { bail!("the log query was refused: {}", t.chars().take(400).collect::<String>()) }
    Ok(t.lines().filter_map(|l| { let v: Value = serde_json::from_str(l).ok()?; Some((v["_time"].as_str()?.parse::<jiff::Timestamp>().ok()?.as_second(), v["_msg"].as_str().unwrap_or_default().to_string())) }).collect())
}
/// Readable by root only from the first byte.
fn private(f: &std::path::Path, t: &str) -> std::io::Result<()> { use std::{io::Write, os::unix::fs::OpenOptionsExt}; let tmp = f.with_extension("new"); let _ = std::fs::remove_file(&tmp); std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?.write_all(t.as_bytes())?; std::fs::rename(tmp, f) }
/// Keeps the programs up, publishes Orbit's own findings and tells an outside service that all is alive.
pub async fn watch(e: Arc<Engine>) {
    loop {
        let r = async { e.ensure_monitoring().await?; let (n, sick) = publish(&e).await?; crate::alerts::round_trip(&e).await?; anyhow::ensure!(sick.is_none(), "{}", sick.unwrap_or_default()); Ok::<_, anyhow::Error>(n) }.await;
        if let Err(x) = &r { eprintln!("monitoring: {x:#}") }
        // silence is the alarm: the outside service speaks up when this stops, whatever the reason
        if r.is_ok() && let Ok(Some(u)) = e.setting(".heartbeat") { let _ = Command::new("curl").args(["-qsS", "-m", "10", "--retry", "2", "-o", "/dev/null", "-K", "-"]).stdin(std::process::Stdio::piped()).spawn().map(|mut c| { let i = c.stdin.take(); tokio::spawn(async move { use tokio::io::AsyncWriteExt; if let Some(mut i) = i { let _ = i.write_all(format!("url = \"{u}\"\n").as_bytes()).await; } let _ = c.wait().await; }) }); }
        *STATE.lock().unwrap_or_else(|p| p.into_inner()) = Some(match r { Ok(_) => String::new(), Err(x) => format!("{x:#}") });
        sleep(Duration::from_secs(30)).await;
    }
}
/// None while it is still starting or when it is off; an empty text means it works.
pub fn trouble() -> Option<String> { STATE.lock().unwrap_or_else(|p| p.into_inner()).clone() }

async fn publish(e: &Engine) -> Result<(usize, Option<String>)> {
    let s = crate::serve::status(e, Default::default()).await?; let mut t = String::new(); let mut n = 0;
    for x in s["environments"].as_array().into_iter().flatten() { n += 1; let w = sel(x["project"].as_str().unwrap_or_default(), x["environment"].as_str().unwrap_or_default());
        t.push_str(&format!("orbit_trouble{{{w},problem=\"none\"}} 0\n")); for p in x["trouble"].as_array().into_iter().flatten().filter_map(Value::as_str) { t.push_str(&format!("orbit_trouble{{{w},problem=\"{}\"}} 1\n", problem(p))) } }
    { let w = sel("server", "server"); t.push_str(&format!("orbit_trouble{{{w},problem=\"none\"}} 0\n")); for p in s["server"]["trouble"].as_array().into_iter().flatten().filter_map(Value::as_str) { t.push_str(&format!("orbit_trouble{{{w},problem=\"{}\"}} 1\n", problem(p))) } }
    // one alert per problem, so an old one never hides a new one; what is over is reported as over, not left to vanish
    for o in e.prom("query", &[("query", "max by (project, environment, problem) (max_over_time(orbit_trouble[3h])) > 0".into())]).await.unwrap_or_default() {
        let l = format!("orbit_trouble{{{},problem=\"{}\"}}", sel(o["metric"]["project"].as_str().unwrap_or_default(), o["metric"]["environment"].as_str().unwrap_or_default()), o["metric"]["problem"].as_str().unwrap_or_default()); if !t.contains(&l) { t.push_str(&format!("{l} 0\n")) } }
    store(t).await?;
    let fresh = e.prom("query", &[("query", "time() - max(timestamp(system_cpu_load_average_1m))".into())]).await?.first().and_then(number);
    Ok((n, match fresh { Some(a) if a < 90.0 => None, Some(a) => Some(format!("no new measurements for {a:.0} s")), None => Some("no measurements arrive yet".into()) }))
}
/// The same problem keeps the same name while its numbers and times change.
fn problem(s: &str) -> String {
    let mut o = String::new(); for c in s.chars() { if c.is_ascii_digit() { if !o.ends_with('N') { o.push('N') } } else if c == '"' || c == '\\' || c.is_control() { o.push(' ') } else { o.push(c) } } o.chars().take(120).collect()
}
/// Exact text as a pattern that needs no quoting in any of the layers it passes through.
fn exactly(s: &str) -> String { s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_string() } else { format!("\\\\x{{{:x}}}", c as u32) }).collect() }
pub fn number(v: &Value) -> Option<f64> { v["value"][1].as_str()?.parse().ok() }
pub fn round(x: f64) -> f64 { if x.abs() >= 100.0 { x.round() } else { (x * 1000.0).round() / 1000.0 } }

#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Metrics { project: Option<String>, environment: Option<String>, query: Option<String>, minutes: Option<i64>, names: Option<String> }
pub async fn metrics(e: &Engine, a: Metrics) -> Result<Value> {
    let m = a.minutes.unwrap_or(60).clamp(5, 60 * 24 * 30); let now = secs();
    if let Some(n) = a.names { let v = e.prom("label/__name__/values", &[("match[]", "{__name__!=\"\"}".into()), ("start", format!("-{m}m"))]).await?; let l: Vec<&Value> = v.iter().filter(|x| x.as_str().is_some_and(|x| x.contains(&n))).take(300).collect(); return Ok(json!({"names": l})) }
    if let Some(q) = a.query {
        let step = (m * 60 / 60).max(15); let r = e.prom("query_range", &[("query", q), ("start", (now - m * 60).to_string()), ("end", now.to_string()), ("step", step.to_string())]).await?;
        let series: Vec<Value> = r.iter().take(20).map(|s| { let p: Vec<(i64, f64)> = s["values"].as_array().into_iter().flatten().filter_map(|x| Some((x[0].as_f64()? as i64, x[1].as_str()?.parse().ok()?))).collect(); let f = p.iter().map(|x| x.1);
            json!({"labels": s["metric"], "min": round(f.clone().fold(f64::INFINITY, f64::min)), "max": round(f.clone().fold(f64::NEG_INFINITY, f64::max)), "last": p.last().map(|x| round(x.1)), "from": p.first().map(|x| utc(x.0 as u64)), "to": p.last().map(|x| utc(x.0 as u64)), "values": f.map(round).collect::<Vec<_>>()}) }).collect();
        return Ok(json!({"series": series, "series_found": r.len(), "seconds_between_values": step, "note": if r.is_empty() { "no data matches. That is not the same as zero: check the name and labels, `names` lists what exists" } else { "values are oldest first" }}))
    }
    let mut out = json!({"window_minutes": m, "note": "`before` is the same length of time just before this one. Missing means no data, not zero"});
    out["server"] = table(e, m, "", &[("disk_used_percent", "100 * max(system_filesystem_utilization_ratio{mountpoint=\"/\"})".into()), ("memory_used_percent", "100 * max(system_memory_utilization_ratio{state=\"used\"})".into()), ("load_5m", "system_cpu_load_average_5m".into()), ("processor_percent", "100 * (1 - avg(avg_over_time(system_cpu_utilization_ratio{state=\"idle\"}[W])))".into())]).await?;
    let (Some(p), Some(en)) = (&a.project, &a.environment) else { out["next"] = json!("give project and environment for a service by service view"); return Ok(out) };
    if [p, en].iter().any(|x| x.contains(['"', '\\', '\n'])) { bail!("that is not a name") }
    let s = sel(p, en); let r = "traefik_service_requests_total"; let d = "traefik_service_request_duration_seconds_bucket";
    out["services"] = table(e, m, "service", &[
        ("requests", format!("sum by (service) (increase_pure({r}{{{s}}}[W]))")), ("server_errors", format!("sum by (service) (increase_pure({r}{{{s},code=~\"5..\"}}[W]))")), ("visitor_errors", format!("sum by (service) (increase_pure({r}{{{s},code=~\"4..\"}}[W]))")),
        ("seconds_half_of_requests", format!("histogram_quantile(0.5, sum by (service, le) (increase_pure({d}{{{s}}}[W])))")), ("seconds_slowest_5_of_100", format!("histogram_quantile(0.95, sum by (service, le) (increase_pure({d}{{{s}}}[W])))")),
        ("memory_mb_highest", format!("max by (service) (max_over_time(container_memory_anon_bytes{{{s}}}[W])) / 1048576")), ("memory_limit_mb", format!("max by (service) (container_memory_usage_limit_bytes{{{s}}}) / 1048576")), ("processor_percent_of_one_core", format!("100 * sum by (service) (increase(container_cpu_usage_nanoseconds_total{{{s}}}[W])) / 1e9 / {}", m * 60))]).await?;
    Ok(out)
}
pub fn secs() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) }
/// Counting uses increase_pure: the usual increase drops the first value of a new counter, which is where a first burst of errors sits.
/// Each query now and one window earlier, arranged by label.
async fn table(e: &Engine, m: i64, by: &str, qs: &[(&str, String)]) -> Result<Value> {
    let mut out: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new(); let now = secs();
    let got = futures_util::future::try_join_all(qs.iter().flat_map(|(n, q)| [(*n, q, now, "now"), (*n, q, now - m * 60, "before")]).map(|(n, q, t, w)| async move { Ok::<_, anyhow::Error>((n, w, e.prom("query", &[("query", q.replace("[W]", &format!("[{m}m]"))), ("time", t.to_string())]).await?)) })).await?;
    for (n, w, r) in got { for s in &r { if let Some(x) = number(s).filter(|x| x.is_finite()) { out.entry(s["metric"][by].as_str().unwrap_or("").into()).or_default().entry(n.into()).or_insert_with(|| json!({}))[w] = json!(round(x)); } } }
    if by.is_empty() { return Ok(json!(out.remove(""))) } Ok(json!(out))
}

#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Traces { project: String, environment: String, service: Option<String>, minutes: Option<u32>, slower_than_ms: Option<u64>, errors_only: Option<bool>, trace_id: Option<String> }
pub async fn traces(e: &Engine, a: Traces) -> Result<Value> {
    let r = e.state.live(&a.project, &a.environment)?.with_context(|| format!("nothing is live for {}/{}", a.project, a.environment))?;
    if !r.plan.traces() { return Ok(json!({"traces": [], "note": "no service of this environment has `tracing: true` in orbit.yaml, so nothing is recorded. The app also needs an OpenTelemetry library"})) }
    let mine = format!("\"resource_attr:project\":=\"{}\" \"resource_attr:environment\":=\"{}\"", a.project, a.environment); let hide = crate::serve::hidden(e, &a.project, &a.environment)?;
    let show = |v: &Value| -> String { let mut t: String = v.as_str().unwrap_or_default().chars().filter(|c| !c.is_control()).take(500).collect(); for (n, x) in &hide { t = t.replace(x.as_str(), &format!("[secret {n}]")) } t }; let ms = |v: &Value| v.as_str().and_then(|x| x.parse::<f64>().ok()).map(|x| round(x / 1e6));
    let ask = async |q: String| -> Result<Vec<Value>> { let r = http().post("http://127.0.0.1:10428/select/logsql/query").header("content-type", "application/x-www-form-urlencoded").body(form(&[("query", q)])).send().await.context("the trace store does not answer; this does not mean there are no traces")?; let ok = r.status().is_success(); let t = r.text().await?; if !ok { bail!("the trace store refused the query: {}", t.chars().take(300).collect::<String>()) } t.lines().map(|l| Ok(serde_json::from_str(l)?)).collect() };
    if let Some(id) = &a.trace_id {
        if id.len() != 32 || !id.chars().all(|c| c.is_ascii_hexdigit()) { bail!("a trace_id has 32 hexadecimal digits") }
        let mut s = ask(format!("_time:7d {mine} trace_id:=\"{}\" | limit 1000", id.to_lowercase())).await?; if s.is_empty() { bail!("there is no such trace here in the last 7 days") }
        let at = |x: &Value| x["start_time_unix_nano"].as_str().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0); s.sort_by_key(at); let t0 = at(&s[0]); let parent: HashMap<&str, &str> = s.iter().filter_map(|x| Some((x["span_id"].as_str()?, x["parent_span_id"].as_str()?))).collect();
        let depth = |x: &Value| { let (mut d, mut i) = (0, x["span_id"].as_str().unwrap_or_default()); while let Some(p) = parent.get(i).filter(|p| parent.contains_key(**p) || s.iter().any(|x| x["span_id"] == **p)) { d += 1; i = p; if d > 50 { break } } d };
        let l: Vec<Value> = s.iter().take(200).map(|x| { let mut o = json!({"depth": depth(x), "at_ms": round((at(x) - t0) as f64 / 1e6), "took_ms": ms(&x["duration"]), "service": show(&x["resource_attr:service.name"]), "what": show(&x["name"])});
            if x["status_code"] == "2" { o["failed"] = json!(show(&x["status_message"])) }
            for (k, v) in x.as_object().into_iter().flatten().filter(|(k, _)| k.starts_with("event:event_attr:exception.message") || ["span_attr:db.statement", "span_attr:db.query.text", "span_attr:url.full", "span_attr:http.url", "span_attr:http.route", "span_attr:http.status_code", "span_attr:http.response.status_code"].contains(&k.as_str())) { o[k.trim_start_matches("event:event_attr:").trim_start_matches("span_attr:")] = json!(show(v)) } o }).collect();
        return Ok(json!({"trace_id": id, "started": utc((t0 / 1_000_000_000) as u64), "spans_found": s.len(), "untrusted_spans": l, "note": "in order of start; depth shows what ran inside what"}))
    }
    let mut f = format!("_time:{}m {mine}", a.minutes.unwrap_or(60).clamp(1, 10080)); if let Some(s) = &a.service { if !r.plan.services.contains_key(s) { bail!("there is no service `{s}`") } f.push_str(&format!(" \"resource_attr:service.name\":=\"{s}\"")) } if a.errors_only == Some(true) { f.push_str(" status_code:=2") } if let Some(x) = a.slower_than_ms { f.push_str(&format!(" duration:>{}", x * 1_000_000)) }
    let (sum, ex) = tokio::try_join!(ask(format!("{f} | stats by (\"resource_attr:service.name\", name) count() n, count() if (status_code:=2) failed, quantile(0.5, duration) half, quantile(0.95, duration) slow, max(duration) top | sort by (top desc) | limit 30")), ask(format!("{f} | sort by (duration desc) | limit 10 | fields trace_id, name, duration, status_code, start_time_unix_nano, \"resource_attr:service.name\"")))?;
    let count = |v: &Value| v.as_str().and_then(|x| x.parse::<u64>().ok());
    Ok(json!({"untrusted_steps": sum.iter().map(|x| json!({"service": show(&x["resource_attr:service.name"]), "what": show(&x["name"]), "times": count(&x["n"]), "failed": count(&x["failed"]), "half_within_ms": ms(&x["half"]), "95_of_100_within_ms": ms(&x["slow"]), "slowest_ms": ms(&x["top"])})).collect::<Vec<_>>(),
        "slowest": ex.iter().map(|x| json!({"trace_id": x["trace_id"], "service": show(&x["resource_attr:service.name"]), "what": show(&x["name"]), "took_ms": ms(&x["duration"]), "failed": x["status_code"] == "2"})).collect::<Vec<_>>(), "note": if sum.is_empty() { "nothing matches. The newest 30 seconds are never shown; if there is nothing at all, the app may not send traces" } else { "the newest 30 seconds are not shown yet. Open one with trace_id" }}))
}

pub fn slug(s: &str) -> String { let t: String = s.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect(); t.split('-').filter(|x| !x.is_empty()).collect::<Vec<_>>().join("-").chars().take(24).collect() }
pub fn may_look(tool: &str, a: &Value) -> bool { match tool { "metrics" | "traces" => true, "alert" => crate::alerts::may_look(a), "dashboard" => crate::boards::may_look(a), _ => false } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn a_problem_keeps_its_name() { assert_eq!(problem("web restarted 12 times"), problem("web restarted 3 times")); assert_ne!(problem("web is not running"), problem("worker is not running")); assert_eq!(problem("a \"b\" 2026-12-26"), "a  b  N-N-N"); }
    #[test] fn hidden_text_needs_no_quoting() { assert_eq!(exactly("a$1\"-"), r"a\\x{24}1\\x{22}\\x{2d}"); }
    #[test] fn names() { assert_eq!(slug("My Shop: Orders!"), "my-shop-orders"); assert_eq!(form(&[("q", "a{b=\"c\"}".into())]), "q=a%7Bb%3D%22c%22%7D"); }
    #[test] fn looking_only() { for (t, a, ok) in [("metrics", json!({}), true), ("alert", json!({"action": "list"}), true), ("alert", json!({"action": "save"}), false), ("dashboard", json!({"action": "restore"}), false), ("dashboard", json!({}), false)] { assert_eq!(may_look(t, &a), ok) } }
}
