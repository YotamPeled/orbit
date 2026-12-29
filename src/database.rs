//! One PostgreSQL server per project and environment. The app gets its own role, never the superuser.
use crate::{backup::Target, engine::{Engine, gone, net}, secrets, spec::{Database, bytes}};
use anyhow::{Context, Result, bail};
use bollard::{exec::{CreateExecOptions, StartExecResults}, models::*, query_parameters::*};
use futures_util::StreamExt;
use std::{collections::{BTreeMap, HashMap}, time::Duration};
use tokio::time::{Instant, sleep};

pub const CONF: [&str; 10] = ["shared_buffers=32MB", "max_connections=50", "work_mem=4MB", "maintenance_work_mem=32MB", "wal_compression=on", "max_wal_size=256MB", "password_encryption=scram-sha-256", "log_min_duration_statement=1000", "log_checkpoints=off", "shared_preload_libraries=pg_stat_statements"];
const PASSWORD: &str = ".database"; // the leading dot cannot be typed by a user
pub fn name(p: &str, e: &str) -> String { format!("{p}.{e}.database") }
pub fn volume(p: &str, e: &str) -> String { format!("orbit.{p}.{e}.database") }
pub fn role(p: &str) -> String { p.replace('-', "_") }

impl Engine {
    pub fn database_password(&self, p: &str, e: &str) -> Result<Option<String>> { self.state.secret(p, e, PASSWORD)?.map(|b| self.vault.open_text(&b)).transpose() }
    pub fn database_env(&self, p: &str, e: &str) -> Result<BTreeMap<String, String>> {
        let (r, pw) = (role(p), self.database_password(p, e)?.context("the database has no password yet")?);
        Ok([("DATABASE_URL", format!("postgresql://{r}:{pw}@database:5432/{r}")), ("PGHOST", "database".into()), ("PGPORT", "5432".into()), ("PGUSER", r.clone()), ("PGPASSWORD", pw.clone()), ("PGDATABASE", r.clone())]
            .into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    /// Runs a program inside a container; its output, or an error that carries it.
    pub async fn exec(&self, c: &str, user: &str, cmd: &[&str]) -> Result<String> {
        let o = CreateExecOptions { cmd: Some(cmd.iter().map(|s| s.to_string()).collect::<Vec<_>>()), user: Some(user.to_string()), attach_stdout: Some(true), attach_stderr: Some(true), ..Default::default() };
        let id = self.docker.create_exec(c, o).await?.id; let mut out = String::new();
        if let StartExecResults::Attached { mut output, .. } = self.docker.start_exec(&id, None).await? { while let Some(l) = output.next().await { out.push_str(&l?.to_string()) } }
        match self.docker.inspect_exec(&id).await?.exit_code { Some(0) => Ok(out), c => bail!("{} ended with {c:?}: {}", cmd[0], out.trim()) }
    }
    /// SQL as the superuser, over the socket inside the container.
    pub async fn sql(&self, c: &str, db: &str, q: &str) -> Result<String> {
        Ok(self.exec(c, "postgres", &["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-d", db, "-c", q]).await?.trim_end().to_string())
    }

    /// The settings the database's container was made with.
    pub async fn database_shape(&self, p: &str, e: &str) -> Result<Option<String>> { match self.docker.inspect_container(&name(p, e), None).await { Ok(i) => Ok(i.config.and_then(|c| c.labels).and_then(|l| l.get("orbit.shape").cloned())), Err(x) if gone(&x) => Ok(None), Err(x) => Err(x.into()) } }
    pub fn wanted_shape(&self, p: &str, e: &str, d: &Database, backups: bool) -> Result<String> { Ok(format!("{}{}", self.shape(d, if backups { Some(self.backup_target()?) } else { None }.as_ref())?, self.state.volume(p, e)?.unwrap_or(volume(p, e)))) }
    /// At Orbit's own start a running database is left alone, even when its settings have changed since: only a change somebody asked for may interrupt it.
    pub async fn keep_database(&self, p: &str, e: &str, d: &Database, backups: bool) -> Result<bool> { if let Ok(i) = self.docker.inspect_container(&name(p, e), None).await && i.state.and_then(|s| s.running) == Some(true) { return Ok(false) } self.ensure_database(p, e, d, backups).await }
    /// Returns true when it was created now.
    pub async fn ensure_database(&self, p: &str, e: &str, d: &Database, backups: bool) -> Result<bool> {
        let c = name(p, e); let r = role(p); let vol = match self.state.volume(p, e)? { Some(v) => v, None => { let v = volume(p, e); self.state.set_volume(p, e, &v)?; v } };
        let target = if backups { Some(self.backup_target()?) } else { None }; let shape = self.shape(d, target.as_ref())?; let mem = bytes(d.memory.as_deref().unwrap_or("256MB"))?;
        let mut there = match self.docker.inspect_container(&c, None).await { Ok(i) => Some(i), Err(x) if gone(&x) => None, Err(x) => return Err(x.into()) };
        let new = self.docker.inspect_volume(&vol).await.is_err();
        if new && self.state.live(p, e)?.is_some_and(|l| l.plan.database.is_some()) { bail!("the data volume of {p}/{e} is gone although a release uses it. Nothing was created in its place; restore a backup") }
        // settings, image or volume differ: replace the container. The data stays in its volume; the database is away for a moment
        let current = there.as_ref().and_then(|i| i.config.as_ref()).and_then(|c| c.labels.as_ref()).and_then(|l| l.get("orbit.shape")).cloned();
        if there.is_some() && current.as_deref() != Some(&format!("{shape}{vol}")) { self.stop(&c).await?; self.remove(&c).await?; there = None }
        if there.is_none() {
            let image = self.postgres_image(d.postgres).await?;
            let mut conf: Vec<String> = CONF.iter().map(|s| s.to_string()).collect();
            if target.is_some() { conf.extend(["archive_mode=on".into(), "archive_timeout=60".into(), "archive_command=pgbackrest archive-push %p".into()]) }
            let mut env = vec!["PGDATA=/db/data".to_string(), format!("POSTGRES_PASSWORD={}", secrets::random()), "POSTGRES_INITDB_ARGS=--encoding=UTF8 --locale=C --auth-host=scram-sha-256".into()];
            let mut mounts = vec![Mount { typ: Some(MountType::VOLUME), source: Some(vol.clone()), target: Some("/db".into()), ..Default::default() }]; if let Some(t) = &target { env.extend(t.env(p, e, d.postgres)); mounts.extend(t.mounts(p, e)?) }
            let body = ContainerCreateBody {
                image: Some(image), cmd: Some(std::iter::once("postgres".to_string()).chain(conf.iter().flat_map(|s| ["-c".to_string(), s.to_string()])).collect()),
                // the superuser has a random password nobody keeps; Orbit uses the socket
                env: Some(env),
                labels: Some(HashMap::from([("orbit.database".into(), "1".into()), ("orbit.project".into(), p.into()), ("orbit.env".into(), e.into()), ("orbit.service".into(), "database".into()), ("orbit.shape".into(), format!("{shape}{vol}"))])),
                stop_signal: Some("SIGINT".into()), stop_timeout: Some(60),
                host_config: Some(HostConfig {
                    memory: Some(mem), memory_swap: Some(mem), pids_limit: Some(256), shm_size: Some(64 << 20), oom_score_adj: Some(-600), network_mode: Some(net(p, e)),
                    mounts: Some(mounts),
                    security_opt: Some(vec!["no-new-privileges".into()]), restart_policy: Some(RestartPolicy { name: Some(RestartPolicyNameEnum::UNLESS_STOPPED), maximum_retry_count: None }),
                    log_config: Some(HostConfigLogConfig { typ: Some("journald".into()), config: Some(HashMap::from([("labels".into(), "orbit.project,orbit.env,orbit.service".into())])) }), ..Default::default()
                }),
                networking_config: Some(NetworkingConfig { endpoints_config: Some(HashMap::from([(net(p, e), EndpointSettings { aliases: Some(vec!["database".into()]), ..Default::default() })])) }), ..Default::default()
            };
            self.docker.create_container(Some(CreateContainerOptions { name: Some(c.clone()), ..Default::default() }), body).await.context("create")?;
        }
        match self.docker.start_container(&c, None).await { Ok(_) => {} Err(x) if gone(&x) => {} Err(x) => return Err(x.into()) }
        self.wait_ready(&c, 90).await?; let start = Instant::now();
        // after a rebuild it still replays the saved changes and takes no writes until it is through
        while self.sql(&c, "postgres", "SELECT pg_is_in_recovery()").await? != "f" { if start.elapsed() > Duration::from_secs(3600) { bail!("the database is still replaying its saved changes after an hour") } sleep(Duration::from_millis(500)).await }
        // each step looks first, so an interrupted setup is finished by the next run
        let pw = match self.database_password(p, e)? { Some(x) => x, None => { let x = secrets::random(); self.state.put_secret(p, e, PASSWORD, &self.vault.seal(&x)?)?; x } };
        if self.sql(&c, "postgres", &format!("SELECT 1 FROM pg_roles WHERE rolname='{r}'")).await?.is_empty() { self.sql(&c, "postgres", &format!("CREATE ROLE \"{r}\" LOGIN PASSWORD '{pw}'")).await?; }
        if self.sql(&c, "postgres", &format!("SELECT 1 FROM pg_database WHERE datname='{r}'")).await?.is_empty() { self.sql(&c, "postgres", &format!("CREATE DATABASE \"{r}\" OWNER \"{r}\"")).await?; self.sql(&c, "postgres", &format!("REVOKE ALL ON DATABASE \"{r}\" FROM PUBLIC")).await?; }
        // the backup storage is not contacted here: a site must start also when that storage is away
        Ok(new)
    }
    /// Brings existing data into an environment that is not live yet. All of it or nothing.
    pub async fn import(&self, plan: &crate::spec::Plan, mut dump: impl tokio::io::AsyncRead + Unpin) -> Result<std::collections::BTreeMap<String, i64>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (p, e) = (&plan.project, &plan.env); let d = plan.database.as_ref().context("orbit.yaml gives this project no database")?; if self.state.live(p, e)?.is_some() { bail!("{p}/{e} is live; data can only be brought in before its first deploy") }
        let mut head = [0u8; 5]; dump.read_exact(&mut head).await.context("nothing arrived")?; if &head != b"PGDMP" { bail!("expected a dump made with `pg_dump -Fc`") }
        self.ensure_network(&net(p, e), false).await?; self.ensure_network(&crate::engine::names_net(p, e), true).await?; self.ensure_database(p, e, d, false).await?; let (c, r) = (name(p, e), role(p));
        if !self.counts(&c, &r).await?.is_empty() { bail!("the database of {p}/{e} already has tables; nothing was changed") }
        let mut ch = tokio::process::Command::new("docker").args(["exec", "-i", "-u", "postgres", &c, "pg_restore", "--no-owner", "--no-acl", "--exit-on-error", "--single-transaction", &format!("--role={r}"), "-d", &r]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).kill_on_drop(true).spawn()?;
        let mut i = ch.stdin.take().context("no input")?; let sent = async move { i.write_all(&head).await?; tokio::io::copy(&mut dump, &mut i).await?; i.shutdown().await }; let (s, o) = tokio::join!(sent, ch.wait_with_output()); let o = o?;
        if !o.status.success() { bail!("nothing was brought in: {}", String::from_utf8_lossy(&o.stderr).trim().chars().take(800).collect::<String>()) } s?;
        self.sql(&c, &r, "ANALYZE").await?; self.counts(&c, &r).await
    }
    /// Over TCP: during first setup the server listens on its socket only.
    pub async fn wait_ready(&self, c: &str, secs: u64) -> Result<()> {
        let start = Instant::now();
        while self.exec(c, "postgres", &["pg_isready", "-q", "-h", "127.0.0.1"]).await.is_err() {
            if self.docker.inspect_container(c, None).await?.state.and_then(|s| s.running) != Some(true) { bail!("PostgreSQL stopped while starting. Its last output:\n{}", self.tail(c).await) }
            if start.elapsed() > Duration::from_secs(secs) { bail!("PostgreSQL did not become ready within {secs} s. Its last output:\n{}", self.tail(c).await) } sleep(Duration::from_millis(300)).await;
        } Ok(())
    }
    fn shape(&self, d: &Database, t: Option<&Target>) -> Result<String> { Ok(hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(serde_json::to_vec(&(d, CONF, t))?)[..8])) }
    /// The official image plus the backup tool. Built on the server once per major version.
    pub async fn postgres_image(&self, v: u16) -> Result<String> {
        let tag = format!("orbit-postgres:{v}-1");
        if self.docker.inspect_image(&tag, None::<InspectImageOptions>).await.is_err() {
            use tokio::io::AsyncWriteExt;
            let mut c = tokio::process::Command::new("docker").args(["build", "-q", "-t", &tag, "-"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn().context("docker build")?;
            let f = format!("FROM postgres:{v}-bookworm\nRUN apt-get update -qq && apt-get install -y -qq --no-install-recommends pgbackrest ca-certificates && rm -rf /var/lib/apt/lists/* && install -d -o postgres -g postgres /var/spool/pgbackrest /var/log/pgbackrest /tmp/pgbackrest\n");
            c.stdin.take().context("no input")?.write_all(f.as_bytes()).await?; let o = c.wait_with_output().await?;
            if !o.status.success() { bail!("the PostgreSQL {v} image could not be built: {}", String::from_utf8_lossy(&o.stderr).chars().rev().take(800).collect::<String>().chars().rev().collect::<String>()) }
        }
        Ok(tag)
    }
}
