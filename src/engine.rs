//! Puts a release on an environment. Order that matters: the new version is proven healthy beside the
//! old one, the traffic file is switched, the release is recorded as live, and only then the old one stops.
use crate::{secrets::Vault, spec::{DEFAULT_DRAIN, DEFAULT_MEMORY, Plan, Service, bytes}, state::{Release, State}};
use crate::address::Reach;
use anyhow::{Context, Result, anyhow, bail};
use bollard::{Docker, models::*, query_parameters::*};
use futures_util::{StreamExt, TryStreamExt};
use std::{collections::{BTreeMap, HashMap}, fmt::Write as _, path::PathBuf, sync::Arc, time::Duration};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpStream, time::{Instant, sleep, timeout}};

pub struct Engine { pub docker: Docker, pub state: Arc<State>, pub routes_dir: PathBuf, pub vault: Vault }

pub const PROXY: &str = "orbit-proxy";
const HEALTH_WAIT: Duration = Duration::from_secs(60);
const STEADY: Duration = Duration::from_secs(5);

fn slug(p: &str, e: &str) -> String { format!("{p}.{e}") }
fn container(p: &str, e: &str, s: &str, r: i64) -> String { format!("{p}.{e}.{s}.{r}") }
/// Everything of the environment can reach everything else and the internet, nothing outside it.
pub fn net(p: &str, e: &str) -> String { format!("orbit.{p}.{e}") }
/// Second network that carries the plain service names. A new container joins it at once without a name, so it can
/// look up its siblings while starting; it gets its own name there only once healthy (see `announce`).
pub fn names_net(p: &str, e: &str) -> String { format!("orbit.{p}.{e}.names") }
pub fn gone(e: &bollard::errors::Error) -> bool { matches!(e, bollard::errors::Error::DockerResponseServerError { status_code: 404 | 304, .. }) }

impl Engine {
    /// Rules that need the server's knowledge. Empty means the plan may be applied.
    pub fn refusals(&self, plan: &Plan) -> Result<Vec<String>> {
        let mut bad = vec![];
        if self.reach()? == Reach::Tunnel && self.cloud()?.is_none() && !plan.auto && plan.all_domains().next().is_some() { bad.push(format!("this machine has no public address of its own, so {} can lead here only through Cloudflare. A person connects the domain once: `settings` ask domain. Until then leave `domains` out: the project gets a temporary address by itself", plan.all_domains().cloned().collect::<Vec<_>>().join(", "))) }
        for d in plan.all_domains().chain(plan.redirects.keys()) {
            if let Some(o) = self.state.domain_owner(d, &plan.project, &plan.env)? { bad.push(format!("domain `{d}` belongs to {o}")) }
        }
        let have: Vec<String> = self.state.secret_names(&plan.project, &plan.env)?.into_iter().map(|(n, _)| n).collect();
        let mut missing: Vec<&String> = plan.services.values().flat_map(|s| &s.secrets).filter(|n| !have.contains(n)).collect(); missing.sort(); missing.dedup();
        for n in missing { bad.push(format!("secret `{n}` has no value for {}/{}; set it first", plan.project, plan.env)) }
        if let Some(o) = self.state.live(&plan.project, &plan.env)? { match (&o.plan.database, &plan.database) {
            (Some(a), Some(b)) if a.postgres != b.postgres => bad.push(format!("the database runs PostgreSQL {}; changing it to {} needs a planned upgrade, not a deploy", a.postgres, b.postgres)),
            (Some(_), None) => bad.push("this release drops the project's database; a deploy never removes data".into()), _ => {}
        } }
        Ok(bad)
    }

    /// Exact image per service. Pulled when absent; an image sent from a developer machine is already here.
    pub async fn images(&self, plan: &Plan, version: &str) -> Result<BTreeMap<String, String>> {
        let mut by_ref: BTreeMap<String, String> = BTreeMap::new(); let mut out = BTreeMap::new();
        for (n, s) in &plan.services {
            let r = format!("{}:{version}", s.image.as_deref().unwrap_or_default());
            if !by_ref.contains_key(&r) {
                self.pull(&r).await.with_context(|| format!("image {r} is not here and could not be fetched. `orbit build {r}` makes it here from the project's folder"))?;
                let id = self.docker.inspect_image(&r, None::<InspectImageOptions>).await?.id.context("image has no id")?;
                by_ref.insert(r.clone(), id);
            }
            out.insert(n.clone(), by_ref[&r].clone());
        }
        Ok(out)
    }

    /// Fetches an image unless it is here.
    pub async fn pull(&self, i: &str) -> Result<()> { if self.docker.inspect_image(i, None::<InspectImageOptions>).await.is_ok() { return Ok(()) } let o = CreateImageOptions { from_image: Some(i.into()), ..Default::default() }; self.docker.create_image(Some(o), None, None).try_for_each(|_| async { Ok(()) }).await.with_context(|| format!("pull {i}")) }

    pub async fn ensure_network(&self, name: &str, internal: bool) -> Result<()> {
        match self.docker.inspect_network(name, None).await {
            Ok(_) => Ok(()), Err(e) if gone(&e) => {
                self.docker.create_network(NetworkCreateRequest { name: name.into(), driver: Some("bridge".into()), internal: Some(internal), ..Default::default() }).await?; Ok(())
            } Err(e) => Err(e.into()),
        }
    }
    pub async fn join(&self, network: &str, who: &str, aliases: Vec<String>) -> Result<()> {
        let cfg = NetworkConnectRequest { container: who.into(), endpoint_config: Some(EndpointSettings { aliases: Some(aliases), ..Default::default() }) };
        match self.docker.connect_network(network, cfg).await {
            Ok(()) => Ok(()), Err(e) if e.to_string().contains("already exists in network") => Ok(()), Err(e) => Err(e.into()),
        }
    }

    /// `run` marks one run of a scheduled job: its container is not part of a release, so deploys leave it alone.
    pub async fn create(&self, plan: &Plan, name: &str, svc: &Service, image: &str, release: i64, run: Option<i64>) -> Result<String> {
        let c = match run { Some(n) => format!("{}.{}.{name}.run{n}", plan.project, plan.env), None => container(&plan.project, &plan.env, name, release) };
        let memory = bytes(svc.memory.as_deref().unwrap_or(DEFAULT_MEMORY))?;
        let mut env: BTreeMap<String, String> = svc.env.clone();
        if let Some(p) = svc.port { env.entry("PORT".into()).or_insert(p.to_string()); }
        for n in &svc.secrets { env.insert(n.clone(), self.vault.open_text(&self.state.secret(&plan.project, &plan.env, n)?.with_context(|| format!("secret `{n}` has no value"))?)?); }
        if plan.database.is_some() { env.extend(self.database_env(&plan.project, &plan.env)?) }
        if !plan.files.is_empty() { env.extend(self.files_env(plan)?) }
        // where visitors find the project, for links in emails and sign-in addresses
        if let Some(d) = plan.domains.first().or_else(|| plan.all_domains().next()) { env.insert("ORBIT_URL".into(), self.url(d)?); }
        env.insert("ORBIT_RELEASE".into(), release.to_string());
        if svc.tracing == Some(true) {
            for (k, v) in [("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://{PROXY}:4318")), ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf".into()), ("OTEL_SERVICE_NAME", name.into()), ("OTEL_TRACES_EXPORTER", "otlp".into()), ("OTEL_METRICS_EXPORTER", "none".into()), ("OTEL_LOGS_EXPORTER", "none".into()),
                ("OTEL_RESOURCE_ATTRIBUTES", format!("project={},environment={},release={release}", plan.project, plan.env))] { env.entry(k.into()).or_insert(v); }
        }
        let label = |k: &str, v: &str| (format!("orbit.{k}"), v.to_string());
        let mounts = svc.mounts.iter().map(|(v, at)| Mount { typ: Some(MountType::VOLUME), source: Some(format!("orbit.{}.{}.{v}", plan.project, plan.env)), target: Some(at.clone()), ..Default::default() }).collect();
        let body = ContainerCreateBody {
            image: Some(image.into()), cmd: svc.command.clone(), env: Some(env.into_iter().map(|(k, v)| format!("{k}={v}")).collect()),
            labels: Some(HashMap::from_iter([label("project", &plan.project), label("env", &plan.env), label("service", name), label("release", &release.to_string())].into_iter().chain(run.map(|n| label("run", &n.to_string()))))),
            stop_timeout: Some(svc.drain.unwrap_or(DEFAULT_DRAIN).into()),
            // Docker's own health checks stay off: Orbit probes, and they are a known cause of dockerd growth
            healthcheck: Some(HealthConfig { test: Some(vec!["NONE".into()]), ..Default::default() }),
            host_config: Some(HostConfig {
                memory: Some(memory), memory_swap: Some(memory), pids_limit: Some(512), network_mode: Some(net(&plan.project, &plan.env)), mounts: Some(mounts), init: Some(true),
                security_opt: Some(vec!["no-new-privileges".into()]),
                restart_policy: Some(RestartPolicy { name: Some(RestartPolicyNameEnum::NO), maximum_retry_count: None }),
                log_config: Some(HostConfigLogConfig { typ: Some("journald".into()), config: Some(HashMap::from([("labels".into(), "orbit.project,orbit.env,orbit.service,orbit.release".into())])) }),
                ..Default::default()
            }), ..Default::default()
        };
        self.docker.create_container(Some(CreateContainerOptions { name: Some(c.clone()), ..Default::default() }), body).await.with_context(|| format!("create {name}"))?;
        self.join(&names_net(&plan.project, &plan.env), &c, vec![]).await?;
        self.docker.start_container(&c, None).await.with_context(|| format!("start {name}"))?;
        Ok(c)
    }

    /// Gives a healthy container its service name. Docker cannot add a name in place, so it leaves the names network
    /// and returns; connections it opened to siblings while starting are cut once, before it has any traffic.
    async fn announce(&self, p: &str, e: &str, c: &str, service: &str) -> Result<()> {
        let n = names_net(p, e);
        self.docker.disconnect_network(&n, NetworkDisconnectRequest { container: c.into(), force: Some(true) }).await?;
        self.join(&n, c, vec![service.into()]).await
    }

    pub async fn tail(&self, c: &str) -> String {
        let o = LogsOptions { stdout: true, stderr: true, tail: "30".into(), ..Default::default() };
        let lines: Vec<String> = self.docker.logs(c, Some(o)).filter_map(|l| async { l.ok().map(|l| l.to_string()) }).collect().await;
        lines.concat().chars().filter(|c| !c.is_control() || *c == '\n').collect::<String>().chars().rev().take(4000).collect::<String>().chars().rev().collect()
    }

    /// Was it killed for using more memory than its limit? Docker notes that a moment after the end itself.
    pub async fn was_memory(&self, c: &str, st: &bollard::models::ContainerState) -> bool {
        if st.oom_killed == Some(true) || st.exit_code != Some(137) { return st.oom_killed == Some(true) } sleep(Duration::from_secs(2)).await;
        self.docker.inspect_container(c, None).await.ok().and_then(|i| i.state).and_then(|s| s.oom_killed) == Some(true)
    }
    /// Healthy, or a reason that names what was seen.
    async fn prove(&self, c: &str, name: &str, svc: &Service, plan: &Plan) -> Result<()> {
        let start = Instant::now(); let mut last;
        loop {
            let i = self.docker.inspect_container(c, None).await?; let st = i.state.unwrap_or_default();
            if st.running != Some(true) {
                let memory = self.was_memory(c, &st).await;
                let why = if memory { "was killed for using more memory than its limit".into() } else { format!("stopped with exit code {}", st.exit_code.unwrap_or(-1)) };
                bail!("service `{name}` {why} {} s after starting. Its last output:\n{}", start.elapsed().as_secs(), self.tail(c).await)
            }
            match (svc.port, &svc.health) {
                (Some(port), Some(path)) => {
                    let ip = i.network_settings.and_then(|n| n.networks).and_then(|n| n.get(&net(&plan.project, &plan.env)).and_then(|e| e.ip_address.as_ref().map(|a| a.to_string()))).unwrap_or_default();
                    // asked by the name visitors use for this very service: some apps answer to nothing else
                    let host = plan.own_domains.iter().find(|(_, o)| o.service == name).map(|(d, _)| d).filter(|_| svc.routes.is_empty()).or_else(|| plan.all_domains().next()).map_or("localhost", |s| s);
                    match timeout(Duration::from_secs(5), http_status(&ip, port, host, path)).await {
                        Ok(Ok(s)) if (200..400).contains(&s) => return Ok(()),
                        Ok(Ok(s)) => last = format!("{path} answered {s}"), Ok(Err(e)) => last = format!("port {port}: {e}"), Err(_) => last = format!("{path} did not answer within 5 s"),
                    }
                }
                _ if start.elapsed() >= STEADY => return Ok(()),
                _ => last = "still starting".into(),
            }
            if start.elapsed() > HEALTH_WAIT { bail!("service `{name}` was not healthy after {} s: {last}. Its last output:\n{}", HEALTH_WAIT.as_secs(), self.tail(c).await) }
            sleep(Duration::from_millis(250)).await;
        }
    }

    /// Writes the proxy's file for one environment, atomically. The proxy watches the folder.
    pub fn write_routes(&self, r: &Release) -> Result<()> {
        let (p, id) = (&r.plan, slug(&r.project, &r.env).replace('.', "_")); let file = self.routes_dir.join(format!("{id}.yml"));
        if p.all_domains().next().is_none() { return match std::fs::remove_file(&file) { Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()), _ => Ok(()) } }
        let (mut routers, mut services, mut mids) = (String::new(), String::new(), String::new());
        // orbit_login asks Orbit about every request. When it is missing or does not answer, the page stays closed
        let lock = |on: bool| if on { ", middlewares: [orbit_login]" } else { "" }; let door = self.door()?;
        for (i, (d, o)) in p.own_domains.iter().enumerate() { writeln!(routers, "    {id}_o{i}: {{rule: \"Host(`{d}`)\", service: {id}_{}, {door}{}}}", o.service, lock(o.private || p.private))? }
        for (n, s) in p.services.iter().filter(|(n, s)| s.routes.is_empty() && p.own_domains.values().any(|o| o.service == **n)) { writeln!(services, "    {id}_{n}: {{loadBalancer: {{servers: [{{url: \"http://{}:{}\"}}]}}}}", container(&r.project, &r.env, n, r.id), s.port.context("own domain without port")?)? }
        for (n, s) in p.services.iter().filter(|(_, s)| !s.routes.is_empty()) {
            let paths = s.routes.iter().map(|r| if r == "/" { "PathPrefix(`/`)".into() } else { format!("Path(`{r}`) || PathPrefix(`{r}/`)") }).collect::<Vec<String>>().join(" || ");
            let prio = 10 + s.routes.iter().map(|r| r.len()).max().unwrap_or(0);
            // one certificate per domain: a name that cannot get one must not hold back the others
            for (i, d) in p.domains.iter().enumerate() { writeln!(routers, "    {id}_{n}_{i}: {{rule: \"Host(`{d}`) && ({paths})\", priority: {prio}, service: {id}_{n}, {door}{}}}", lock(p.private))? }
            writeln!(services, "    {id}_{n}: {{loadBalancer: {{servers: [{{url: \"http://{}:{}\"}}]}}}}", container(&r.project, &r.env, n, r.id), s.port.context("route without port")?)?;
        }
        // events of the site's own pages; whose they are is written here, not taken from the visitor
        writeln!(mids, "    {id}_event: {{headers: {{customRequestHeaders: {{X-Orbit-Env: '{}/{}'}}}}}}", r.project, r.env)?;
        for (i, (d, on)) in p.domains.iter().map(|d| (d, p.private)).chain(p.own_domains.iter().map(|(d, o)| (d, o.private || p.private))).enumerate() { writeln!(routers, "    {id}_e{i}: {{rule: \"Host(`{d}`) && Path(`/_orbit/event`)\", priority: 100000, service: orbit_intake, {door}, middlewares: [{}{id}_event, orbit_intake]}}\n    {id}_h{i}: {{rule: \"Host(`{d}`) && Path(`/_orbit/here`)\", priority: 100000, service: orbit_intake, {door}, middlewares: [orbit_intake]}}", if on { "orbit_login, " } else { "" })?; if on { writeln!(routers, "    {id}_i{i}: {{rule: \"Host(`{d}`) && Path(`/_orbit/in`)\", priority: 100000, service: orbit_people, {door}}}")? } }
        if let Some(d) = self.files_name(p)? { writeln!(routers, "    {id}_files: {{rule: \"Host(`{d}`)\", service: {id}_files, {door}}}")?; writeln!(services, "    {id}_files: {{loadBalancer: {{servers: [{{url: \"http://{}:{}\"}}]}}}}", crate::files::PROGRAM, crate::files::PORT)? }
        for (i, (from, to)) in p.redirects.iter().enumerate() {
            writeln!(routers, "    {id}_r{i}: {{rule: \"Host(`{from}`)\", service: noop@internal, middlewares: [{id}_r{i}], {door}}}")?;
            writeln!(mids, "    {id}_r{i}: {{redirectRegex: {{regex: '^https?://[^/]+/(.*)', replacement: '{}/${{1}}', permanent: true}}}}", self.url(to)?)?;
        }
        let mut y = format!("# written by Orbit for release {}; edits are overwritten\nhttp:\n  routers:\n{routers}  services:\n{services}", r.id);
        if !mids.is_empty() { write!(y, "  middlewares:\n{mids}")? }
        let tmp = self.routes_dir.join(format!(".{id}.tmp"));
        let f = std::fs::File::create(&tmp)?; std::io::Write::write_all(&mut &f, y.as_bytes())?; f.sync_all()?;
        std::fs::rename(&tmp, &file)?; std::fs::File::open(&self.routes_dir)?.sync_all()?; Ok(())
    }

    pub async fn stop(&self, c: &str) -> Result<()> { match self.docker.stop_container(c, None).await { Ok(_) => Ok(()), Err(e) if gone(&e) => Ok(()), Err(e) => Err(e.into()) } }
    pub async fn remove(&self, c: &str) -> Result<()> {
        match self.docker.remove_container(c, Some(RemoveContainerOptions { force: true, ..Default::default() })).await { Ok(_) => Ok(()), Err(e) if gone(&e) => Ok(()), Err(e) => Err(e.into()) }
    }
    async fn keep_running(&self, c: &str) -> Result<()> {
        let p = RestartPolicy { name: Some(RestartPolicyNameEnum::UNLESS_STOPPED), maximum_retry_count: None };
        Ok(self.docker.update_container(c, ContainerUpdateBody { restart_policy: Some(p), ..Default::default() }).await?)
    }
    /// name -> (project, env, service, release) of every container that belongs to a release; runs of scheduled jobs are not among them
    pub async fn ours(&self) -> Result<BTreeMap<String, (String, String, String, i64)>> {
        let o = ListContainersOptions { all: true, filters: Some(HashMap::from([("label".into(), vec!["orbit.release".into()])])), ..Default::default() };
        Ok(self.docker.list_containers(Some(o)).await?.into_iter().filter_map(|c| {
            let l = c.labels?; if l.contains_key("orbit.run") { return None } let g = |k: &str| l.get(&format!("orbit.{k}")).cloned();
            Some((c.names?.first()?.trim_start_matches('/').to_string(), (g("project")?, g("env")?, g("service")?, g("release")?.parse().ok()?)))
        }).collect())
    }

    /// Runs the whole deploy. On any error the environment is back on its previous release.
    pub async fn deploy(&self, job: i64, release: i64) -> Result<String> {
        let r = self.state.release(release)?.context("release not found")?;
        let old = self.state.live(&r.project, &r.env)?;
        match self.bring_up(job, &r, old.as_ref()).await {
            Ok(()) => {
                if let Err(e) = self.retire(&r, old.as_ref()).await { self.state.step(job, &format!("the new release is live, but cleaning up the old one failed: {e:#}; it is retried when Orbit starts"))?; }
                let at = self.state.live(&r.project, &r.env)?.map(|r| r.plan.all_domains().map(|d| self.url(d)).collect::<Result<Vec<_>>>()).transpose()?.unwrap_or_default(); let _ = self.tidy_images().await;
                Ok(format!("release {} (version {}) is live on {}/{}{}", r.id, r.version, r.project, r.env, if at.is_empty() { String::new() } else { format!(" at {}", at.join(", ")) }))
            }
            Err(e) => {
                self.state.fail_release(r.id)?;
                let undone = self.settle(&r.project, &r.env).await;
                let now = match (&old, undone) { (_, Err(u)) => format!("GOING BACK ALSO FAILED: {u:#}"), (Some(o), _) => format!("release {} (version {}) is serving again", o.id, o.version), (None, _) => "nothing is running there, as before".into() };
                Err(anyhow!("{e:#}\n\n{now}"))
            }
        }
    }

    async fn bring_up(&self, job: i64, r: &Release, old: Option<&Release>) -> Result<()> {
        let (p, e, plan) = (&r.project, &r.env, &r.plan); let step = |t: String| self.state.step(job, &t);
        self.ensure_network(&net(p, e), false).await?; self.ensure_network(&names_net(p, e), true).await?;
        if plan.traces() && crate::monitor::trouble().is_some() && let Err(x) = self.ensure_traces().await { step(format!("the trace store did not start, so traces are lost until it does: {x:#}"))? }
        if plan.needs_proxy() { self.join(&net(p, e), PROXY, vec![]).await.context("connect the web proxy")? }
        if crate::monitor::trouble().is_some() && let Err(x) = self.collector().await { step(format!("the log collector could not be prepared, so new secrets may show in stored logs: {x:#}"))? }
        if old.is_none_or(|o| o.plan.domains != plan.domains || o.plan.own_domains != plan.own_domains || o.plan.redirects != plan.redirects) { self.make_names(plan).await? }
        if !plan.files.is_empty() { self.ensure_files(plan).await.context("file storage")?; step("file storage: ready".into())? }
        if let Some(d) = &plan.database { let new = self.ensure_database(p, e, d, plan.backups).await.context("database")?; step(format!("database: {}", if new { "created" } else { "ready" }))? }
        let long: Vec<_> = plan.services.iter().filter(|(_, s)| s.schedule.is_none()).collect();
        // services with a port run beside the old copy; the rest (listeners, workers) must never run twice
        for (n, s) in long.iter().filter(|(_, s)| s.port.is_some()) { self.create(plan, n, s, &r.images[*n], r.id, None).await?; }
        for (n, s) in long.iter().filter(|(_, s)| s.port.is_some()) {
            let c = container(p, e, n, r.id); self.prove(&c, n, s, plan).await?; self.announce(p, e, &c, n).await?; step(format!("{n}: healthy"))?;
        }
        for (n, s) in long.iter().filter(|(_, s)| s.port.is_none()) {
            if let Some(o) = old { self.stop(&container(p, e, n, o.id)).await? }
            let c = self.create(plan, n, s, &r.images[*n], r.id, None).await?; self.prove(&c, n, s, plan).await?; step(format!("{n}: running"))?;
        }
        for (n, _) in &long { self.keep_running(&container(p, e, n, r.id)).await? }
        self.write_routes(r)?; self.state.go_live(r.id)?;
        step("traffic switched".into())?; if let Some((d, known)) = self.quick_address(r, 25).await? { step(format!("temporary address: https://{d}{}", if known { "" } else { ". NOT REACHABLE YET: Cloudflare has not made the name known, which takes up to 15 minutes at busy times. Wait and do not restart anything, that starts the wait over; hand it over once it opens" }))? } else if r.plan.auto && let Some(live) = self.state.live(&r.project, &r.env)? && let Some(why) = self.no_address(&live).await { step(why.into())? } Ok(())
    }

    /// After the switch: let the proxy pick up the file and open requests finish, then stop the old copies.
    async fn retire(&self, r: &Release, old: Option<&Release>) -> Result<()> {
        if old.is_some() { sleep(Duration::from_secs(3)).await }
        self.sweep(&r.project, &r.env, Some(r.id)).await
    }
    async fn sweep(&self, p: &str, e: &str, keep: Option<i64>) -> Result<()> {
        for (c, (cp, ce, _, rel)) in self.ours().await? { if cp == p && ce == e && Some(rel) != keep { self.stop(&c).await?; self.remove(&c).await? } }
        Ok(())
    }

    /// Makes the server match what is recorded as live: used after a failure and at every start.
    pub async fn settle(&self, p: &str, e: &str) -> Result<()> {
        let live = self.state.live(p, e)?;
        if let Some(r) = &live {
            if let Some(d) = &r.plan.database { self.ensure_network(&net(p, e), false).await?; self.ensure_network(&names_net(p, e), true).await?; self.keep_database(p, e, d, r.plan.backups).await.context("database")?; }
            if !r.plan.files.is_empty() { self.ensure_network(&net(p, e), false).await?; self.ensure_files(&r.plan).await.context("file storage")? }
            let there = self.ours().await?;
            for (n, s) in r.plan.services.iter().filter(|(_, s)| s.schedule.is_none()) {
                let c = container(p, e, n, r.id);
                if there.contains_key(&c) { match self.docker.start_container(&c, None).await { Ok(_) => {} Err(x) if gone(&x) => {} Err(x) => return Err(x.into()) } }
                else { self.ensure_network(&net(p, e), false).await?; self.ensure_network(&names_net(p, e), true).await?; self.create(&r.plan, n, s, &r.images[n], r.id, None).await?; if s.port.is_some() { self.announce(p, e, &c, n).await? } }
                self.keep_running(&c).await?;
            }
            if r.plan.needs_proxy() { self.join(&net(p, e), PROXY, vec![]).await? }
            self.write_routes(r)?;
        }
        self.sweep(p, e, live.map(|r| r.id)).await
    }

    /// Takes an environment off the server. Its data stays: the volume, the backups, the secrets and the releases.
    pub async fn take_down(&self, job: i64, r: &Release) -> Result<String> {
        let (p, e) = (&r.project, &r.env); let step = |t: &str| self.state.step(job, t); let backed = r.plan.database.is_some() && r.plan.backups;
        if r.plan.backups { for f in self.folders(&r.plan)? { self.save_folder(r, &f).await.context("the last backup failed, so nothing was removed")? } }
        if backed { self.take_backup(r).await.context("the last backup failed, so nothing was removed")?; step("last backup taken")? }
        self.state.retire(p, e)?; self.clear(p, e).await?; step("everything stopped")?;
        Ok(format!("{p}/{e} is off this server.{} Its secrets and releases are kept, and deploying release {} brings it back as it was", if r.plan.database.is_some() { " Its database files are kept on the server." } else { "" }, r.id))
    }
    /// Also run at start, in case it was interrupted: whatever runs for an environment that is not live goes.
    pub async fn clear(&self, p: &str, e: &str) -> Result<()> {
        let f = self.routes_dir.join(format!("{}.yml", slug(p, e).replace('.', "_"))); match std::fs::remove_file(f) { Err(x) if x.kind() != std::io::ErrorKind::NotFound => return Err(x.into()), _ => {} }
        let o = ListContainersOptions { all: true, filters: Some(HashMap::from([("label".into(), vec![format!("orbit.project={p}"), format!("orbit.env={e}")])])), ..Default::default() };
        for c in self.docker.list_containers(Some(o)).await?.into_iter().filter_map(|c| Some(c.names?.first()?.trim_start_matches('/').to_string())) { self.stop(&c).await?; self.remove(&c).await? }
        let _ = self.docker.disconnect_network(&net(p, e), NetworkDisconnectRequest { container: crate::files::PROGRAM.into(), force: Some(true) }).await;
        for n in [net(p, e), names_net(p, e)] { let _ = self.docker.disconnect_network(&n, NetworkDisconnectRequest { container: PROXY.into(), force: Some(true) }).await; match self.docker.remove_network(&n).await { Ok(_) => {} Err(x) if gone(&x) => {} Err(x) => return Err(x.into()) } } Ok(())
    }

    /// Images that are neither live nor among the last ten different ones of their environment. Only what a release used is ever taken away.
    async fn tidy_images(&self) -> Result<()> {
        let mut keep = std::collections::BTreeSet::new(); let mut all = std::collections::BTreeSet::new(); for r in self.state.all_live()? { keep.extend(r.images.values().cloned()); let mut seen: Vec<BTreeMap<String, String>> = vec![]; for x in self.state.history(&r.project, &r.env, 1000)? { if seen.contains(&x.images) { continue } if seen.len() < 10 { keep.extend(x.images.values().cloned()) } else { all.extend(x.images.values().cloned()) } seen.push(x.images) } }
        for i in all.difference(&keep) { if let Ok(x) = self.docker.inspect_image(i, None::<InspectImageOptions>).await { let _ = self.docker.remove_image(x.repo_tags.and_then(|t| t.into_iter().next()).as_deref().unwrap_or(i), None::<RemoveImageOptions>, None).await; } } Ok(())
    }

    /// A crash or reboot in the middle of a deploy leaves a running job behind. The recorded live release wins.
    pub async fn recover(&self) -> Result<Vec<String>> {
        let mut said = vec![]; let mut envs: Vec<(String, String)> = self.state.all_live()?.into_iter().map(|r| (r.project, r.env)).collect();
        let jobs = self.state.running_jobs()?; self.state.fail_unfinished()?;
        envs.extend(jobs.iter().map(|j| (j.project.clone(), j.env.clone()))); envs.sort(); envs.dedup();
        for (p, e, _) in self.state.kept_data()? { if !envs.contains(&(p.clone(), e.clone())) && let Err(x) = self.clear(&p, &e).await { said.push(format!("{p}/{e}: {x:#}")) } }
        for (p, e) in &envs { if let Err(x) = if self.state.live(p, e)?.is_none() { self.clear(p, e).await } else { self.settle(p, e).await } { said.push(format!("{p}/{e}: {x:#}")) } }
        for j in jobs { self.state.end_job(j.id, false, "Orbit was restarted during this change. The release recorded as live is running; check status before trying again")?; said.push(format!("job {} was interrupted", j.id)) }
        Ok(said)
    }
}

async fn http_status(ip: &str, port: u16, host: &str, path: &str) -> Result<u16> {
    let mut s = TcpStream::connect((ip, port)).await?;
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nX-Forwarded-Proto: https\r\nUser-Agent: orbit-health\r\nConnection: close\r\n\r\n").as_bytes()).await?;
    let mut b = vec![0u8; 64]; let mut n = 0;
    while n < 12 { let k = s.read(&mut b[n..]).await?; if k == 0 { bail!("closed the connection without an answer") } n += k }
    std::str::from_utf8(&b[9..12])?.parse().context("not an HTTP answer")
}
