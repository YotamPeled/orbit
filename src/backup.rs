//! Backups and going back in time. Every change is archived within about a minute; a restore always opens beside the
//! live database first, and the database it replaces is kept.
use crate::{database::{self, CONF, name, role}, engine::{Engine, gone}, serve::{Wait, in_background, wait}, state::Release};
use anyhow::{Context, Result, anyhow, bail};
use bollard::{models::*, query_parameters::*};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, sync::Arc, time::Duration};
use tokio::time::{Instant, sleep};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target { pub endpoint: String, pub bucket: String, pub region: String, pub key: String, pub secret: String, #[serde(default)] pub port: Option<u16>, /// only for a test storage with its own certificate
    #[serde(default)] pub insecure: bool, #[serde(default)] pub cipher: String,
    /// a folder of its own, for a bucket that others use too
    #[serde(default, skip_serializing_if = "String::is_empty")] pub prefix: String,
    /// a folder on this machine instead of a storage: undoes mistakes, but is lost together with the machine
    #[serde(default, skip_serializing_if = "Option::is_none")] pub local: Option<String> }

impl Target {
    /// Changes when a recovery file made for this storage stops being enough.
    pub fn mark(&self) -> String { crate::people::sealed(&format!("{}|{:?}|{}|{}|{}", self.endpoint, self.port, self.bucket, self.key, self.secret)) }
    pub fn folder(&self) -> String { if self.prefix.is_empty() { String::new() } else { format!("{}/", self.prefix) } }
    /// Settings for the backup tool, as its environment. The path carries the major version: two versions cannot share one.
    pub fn env(&self, p: &str, e: &str, version: u16) -> Vec<String> {
        let place: Vec<(&str, String)> = if self.local.is_some() { vec![("REPO1_TYPE", "posix".into()), ("REPO1_PATH", format!("/repo/pg{version}"))] } else { vec![("REPO1_TYPE", "s3".into()), ("REPO1_PATH", format!("/{}orbit/{p}/{e}/pg{version}", self.folder())), ("REPO1_S3_ENDPOINT", self.endpoint.clone()), ("REPO1_S3_BUCKET", self.bucket.clone()), ("REPO1_S3_REGION", self.region.clone()),
            ("REPO1_S3_KEY", self.key.clone()), ("REPO1_S3_KEY_SECRET", self.secret.clone()), ("REPO1_S3_URI_STYLE", "path".into())] };
        let mut v: Vec<(&str, String)> = vec![("STANZA", "db".into()), ("PG1_PATH", "/db/data".into())]; v.extend(place); v.extend([("REPO1_CIPHER_TYPE", "aes-256-cbc".into()), ("REPO1_CIPHER_PASS", self.cipher.clone()),
            ("REPO1_RETENTION_FULL_TYPE", "time".into()), ("REPO1_RETENTION_FULL", "14".into()), ("REPO1_BUNDLE", "y".into()), ("REPO1_BLOCK", "y".into()), ("COMPRESS_TYPE", "zst".into()), ("PROCESS_MAX", "1".into()), ("START_FAST", "y".into()), ("LOG_LEVEL_CONSOLE", "warn".into()), ("LOG_LEVEL_FILE", "off".into())]);
        if let Some(p) = self.port { v.push(("REPO1_STORAGE_PORT", p.to_string())) } if self.insecure { v.push(("REPO1_STORAGE_VERIFY_TLS", "n".into())) }
        v.into_iter().map(|(k, v)| format!("PGBACKREST_{k}={v}")).collect()
    }
    pub fn url(&self) -> String { format!("https://{}{}", self.endpoint, self.port.map(|p| format!(":{p}")).unwrap_or_default()) }
    /// The folder a database's container needs when backups stay on this machine. 999 is PostgreSQL's account in its image.
    pub fn mounts(&self, p: &str, e: &str) -> Result<Vec<Mount>> { let Some(l) = &self.local else { return Ok(trusted().into_iter().collect()) }; let d = format!("{l}/{p}.{e}/db"); std::fs::create_dir_all(&d)?; std::os::unix::fs::chown(&d, Some(999), Some(999))?; Ok(vec![Mount { typ: Some(MountType::BIND), source: Some(d), target: Some("/repo".into()), ..Default::default() }]) }
}
/// Certificate authorities this machine trusts, for a storage with a certificate of the owner's own making.
pub fn trusted() -> Option<Mount> { const F: &str = "/etc/ssl/certs/ca-certificates.crt"; let real = std::fs::canonicalize(F).ok()?; Some(Mount { typ: Some(MountType::BIND), source: Some(real.display().to_string()), target: Some(F.into()), read_only: Some(true), ..Default::default() }) }
fn copy(p: &str, e: &str) -> String { format!("{p}.{e}.database-copy") }
fn literal(s: &str) -> String { format!("'{}'", s.replace('\'', "''")) }
fn ident(s: &str) -> String { format!("\"{}\"", s.replace('"', "\"\"")) }
/// `2026-12-26T13:05:00Z` only: a moment without a zone would restore the wrong one without an error.
fn moment(s: &str) -> Result<String> {
    let b = s.as_bytes(); let shape = b.len() >= 20 && b.len() <= 27 && b.iter().enumerate().all(|(i, c)| match i { 4 | 7 => *c == b'-', 10 => *c == b'T', 13 | 16 => *c == b':', 19 if b.len() > 20 => *c == b'.', _ if i == b.len() - 1 => *c == b'Z', _ => c.is_ascii_digit() });
    if !shape { bail!("`{s}`: write the moment in UTC like 2026-12-26T13:05:00Z") } Ok(format!("{} {}+00", &s[..10], &s[11..s.len() - 1]))
}
const COUNTS: &str = "SELECT coalesce(json_object_agg(n, c), '{}') FROM (SELECT format('%I.%I', schemaname, tablename) n, (xpath('/row/c/text()', query_to_xml(format('SELECT count(*) c FROM %I.%I', schemaname, tablename), false, true, '')))[1]::text::bigint c FROM pg_tables WHERE schemaname NOT IN ('pg_catalog','information_schema')) t";

impl Engine {
    /// The storage a person gave, away from this machine.
    pub fn outside_target(&self) -> Result<Option<Target>> { self.setting(".backup")?.map(|s| Ok(serde_json::from_str(&s)?)).transpose() }
    pub fn backup_target(&self) -> Result<Target> {
        if let Some(t) = self.outside_target()? { return Ok(t) } let cipher = match self.setting(".backup-here")? { Some(c) => c, None => { let c = crate::secrets::random(); self.set(".backup-here", &c)?; c } };
        Ok(Target { endpoint: String::new(), bucket: String::new(), region: String::new(), key: String::new(), secret: String::new(), port: None, insecure: false, cipher, prefix: String::new(), local: Some(self.routes_dir.parent().context("no state folder")?.canonicalize()?.join("backups").display().to_string()) })
    }
    /// What was encrypted with the old password stays readable: it never changes once set.
    pub fn set_backup_target(&self, mut t: Target) -> Result<()> { if let Some(old) = self.outside_target()? { t.cipher = old.cipher } else if t.cipher.is_empty() { t.cipher = crate::secrets::random() } self.set(".backup", &serde_json::to_string(&t)?) }
    /// Writes, reads back and deletes a small file, so that a wrong key or name shows now and not on the day of need.
    pub async fn try_storage(&self, t: &Target) -> Result<()> {
        let word = crate::secrets::random(); let f = std::env::temp_dir().join(format!("orbit-try-{word}")); std::fs::write(&f, &word)?; let r = async { crate::rescue::s3(t, "try", &["-T", &f.to_string_lossy()]).await?; let back = crate::rescue::s3(t, "try", &[]).await?; crate::rescue::s3(t, "try", &["-X", "DELETE"]).await?; anyhow::ensure!(back == word.as_bytes(), "it gave back something else than was stored"); Ok::<_, anyhow::Error>(()) }.await; let _ = std::fs::remove_file(&f);
        r.map_err(|x| { let s = format!("{x:#}"); let has = |l: &[&str]| l.iter().any(|w| s.contains(w)); anyhow!("{} Nothing was saved.", if has(&["Could not resolve"]) { "There is no storage at this endpoint. Check its spelling.".into() } else if has(&["NoSuchBucket"]) { format!("The storage answered, but it has no bucket called {}.", t.bucket) } else if has(&["InvalidAccessKeyId", "SignatureDoesNotMatch", "InvalidArgument", "Unauthorized"]) { "The storage does not accept this key. Copy the access key and the secret key again; also check the region.".into() } else if has(&["AccessDenied", "403"]) { "The key works, but may not write to this bucket. Give it read and write rights there.".into() } else if has(&["Region", "Redirect", "301"]) { "The region is not the one this bucket is in.".into() } else { format!("The storage did not take a test file: {}.", s.chars().take(200).collect::<String>()) }) })
    }
    /// Is the database already saving to where backups go now?
    async fn saves_there(&self, r: &Release) -> Result<bool> { let Some(d) = &r.plan.database else { return Ok(false) }; Ok(self.database_shape(&r.project, &r.env).await? == Some(self.wanted_shape(&r.project, &r.env, d, r.plan.backups)?)) }
    /// Backups moved to another place: every database restarts once with the new settings, a first copy is made there and restored once.
    pub async fn move_backups(&self) -> Result<()> {
        for r in self.state.all_live()?.into_iter().filter(|r| r.plan.backups) { let Ok(job) = self.state.start_job(&r.project, &r.env, "backups to their new place", "orbit") else { continue };
            let out = async { let mut said = "stored there".to_string(); if r.plan.database.is_some() { self.take_backup(&r).await?; said = format!("stored there; {}", prove(self, &r).await?) } for f in self.folders(&r.plan)? { self.save_folder(&r, &f).await? } Ok::<_, anyhow::Error>(said) }.await; self.state.end_job(job, out.is_ok(), &match out { Ok(s) => s, Err(x) => format!("{x:#}") })? } Ok(())
    }
    pub async fn counts(&self, c: &str, db: &str) -> Result<BTreeMap<String, i64>> { Ok(serde_json::from_str(&self.sql(c, db, COUNTS).await?)?) }

    pub async fn take_backup(&self, r: &Release) -> Result<()> {
        let (p, e) = (&r.project, &r.env); let c = name(p, e); let moved = !self.saves_there(r).await?; if moved { self.ensure_database(p, e, r.plan.database.as_ref().context("no database")?, r.plan.backups).await?; }
        let full = moved || self.state.age(p, e, "full", true)?.is_none_or(|a| a > 6 * 86400 + 43200); let kind = if full { "full" } else { "incr" };
        // creating the storage's folder for this database does nothing when it is there already
        let out = match self.exec(&c, "postgres", &["pgbackrest", "stanza-create"]).await { Ok(_) => self.exec(&c, "postgres", &["pgbackrest", &format!("--type={kind}"), "backup"]).await, bad => bad };
        self.state.note_backup(p, e, kind, out.is_ok(), &out.as_ref().err().map(|x| format!("{x:#}")).unwrap_or_default())?; out.map(|_| ()).context("backup")
    }

    async fn drop_copy(&self, p: &str, e: &str) -> Result<()> {
        let c = copy(p, e);
        let vol = match self.docker.inspect_container(&c, None).await { Ok(i) => i.config.and_then(|c| c.labels).and_then(|l| l.get("orbit.volume").cloned()), Err(x) if gone(&x) => None, Err(x) => return Err(x.into()) };
        self.remove(&c).await?;
        // after an interrupted switch the copy's volume may already be the live one: then only the container goes
        if let Some(v) = vol.filter(|v| self.state.volume(p, e).is_ok_and(|l| l.as_deref() != Some(v))) { match self.docker.remove_volume(&v, None::<RemoveVolumeOptions>).await { Ok(_) => {} Err(x) if gone(&x) => {} Err(x) => return Err(x.into()) } }
        Ok(())
    }

    /// Opens the data as it was at `at` in its own container, paused there. Archiving is off so it cannot write into the live history.
    async fn open_copy(&self, r: &Release, at: &str) -> Result<String> {
        let (p, e) = (&r.project, &r.env); let d = r.plan.database.as_ref().context("this project has no database")?; let live = name(p, e);
        if !r.plan.backups { bail!("this environment has no backups") } let t = self.backup_target()?; let mut mounts = t.mounts(p, e)?;
        // the archive must reach past the moment: commit something, close the current file, and see it stored
        let last = self.sql(&live, "postgres", "SELECT pg_current_xact_id()").await.and(self.sql(&live, "postgres", "SELECT pg_walfile_name(pg_switch_wal())").await).context("the live database does not answer")?;
        let start = Instant::now();
        while self.sql(&live, "postgres", &format!("SELECT coalesce(last_archived_wal >= '{last}', false) FROM pg_stat_archiver")).await? != "t" {
            if start.elapsed() > Duration::from_secs(120) { bail!("the newest changes did not reach the backup storage within 120 s, so the copy could be incomplete: {}", self.sql(&live, "postgres", "SELECT coalesce(last_failed_wal,'none')||' failed at '||coalesce(last_failed_time::text,'never') FROM pg_stat_archiver").await?) } sleep(Duration::from_millis(500)).await;
        }
        let info: Value = serde_json::from_str(&self.exec(&live, "postgres", &["pgbackrest", "--output=json", "info"]).await?)?;
        let first = info[0]["backup"].as_array().and_then(|b| b.iter().filter_map(|b| b["timestamp"]["stop"].as_i64()).min()).context("there is no finished backup yet")?;
        if self.sql(&live, "postgres", &format!("SELECT {}::timestamptz < to_timestamp({first} + 1)", literal(at))).await? == "t" { bail!("the oldest backup finished at {}; an earlier moment cannot be restored", self.sql(&live, "postgres", &format!("SELECT to_timestamp({first}) AT TIME ZONE 'UTC'")).await?) }
        if self.sql(&live, "postgres", &format!("SELECT {}::timestamptz > now()", literal(at))).await? == "t" { bail!("that moment is in the future") }
        self.drop_copy(p, e).await?;
        let vol = format!("{}.{}", database::volume(p, e), &crate::secrets::random()[..8]); let c = copy(p, e);
        let conf: String = CONF.iter().map(|s| format!(" -c {s}")).collect();
        let script = format!("set -e; install -d -o postgres -m 700 /db/data; [ -f /db/restored ] || {{ gosu postgres pgbackrest --type=time --target=\"$AT\" --target-action=pause --target-timeline=current restore; touch /db/restored; }}; exec gosu postgres postgres -D /db/data -c archive_mode=off -c listen_addresses=127.0.0.1{conf}");
        let mut env = t.env(p, e, d.postgres); env.push(format!("AT={at}")); env.push("PGDATA=/db/data".into());
        let mem = crate::spec::bytes(d.memory.as_deref().unwrap_or("256MB"))?;
        let body = ContainerCreateBody { image: Some(self.postgres_image(d.postgres).await?), entrypoint: Some(vec!["bash".into(), "-c".into(), script]), env: Some(env),
            labels: Some(HashMap::from([("orbit.project".into(), p.clone()), ("orbit.env".into(), e.clone()), ("orbit.service".into(), "database-copy".into()), ("orbit.volume".into(), vol.clone()), ("orbit.at".into(), at.into())])),
            host_config: Some(HostConfig { memory: Some(mem), memory_swap: Some(mem), pids_limit: Some(256), shm_size: Some(64 << 20), network_mode: Some(crate::engine::net(p, e)), oom_score_adj: Some(500), security_opt: Some(vec!["no-new-privileges".into()]),
                mounts: Some({ mounts.push(Mount { typ: Some(MountType::VOLUME), source: Some(vol), target: Some("/db".into()), ..Default::default() }); mounts }), ..Default::default() }), ..Default::default() };
        self.docker.create_container(Some(CreateContainerOptions { name: Some(c.clone()), ..Default::default() }), body).await?; self.docker.start_container(&c, None).await?;
        self.wait_ready(&c, 1800).await?; let start = Instant::now();
        while self.sql(&c, "postgres", "SELECT pg_get_wal_replay_pause_state()").await? != "paused" { if start.elapsed() > Duration::from_secs(1800) { bail!("the copy did not reach the moment within 30 minutes") } sleep(Duration::from_millis(500)).await }
        self.sql(&c, "postgres", "SELECT coalesce((pg_last_xact_replay_timestamp() AT TIME ZONE 'UTC')::text || ' UTC', 'at the backup itself')").await
    }

    async fn compare(&self, r: &Release) -> Result<Value> {
        let (then, now) = (self.counts(&copy(&r.project, &r.env), &role(&r.project)).await?, self.counts(&name(&r.project, &r.env), &role(&r.project)).await?);
        let all: BTreeSet<&String> = then.keys().chain(now.keys()).collect();
        let (diff, same): (Vec<_>, Vec<_>) = all.into_iter().partition(|t| then.get(*t) != now.get(*t));
        Ok(json!({"tables_that_differ": diff.iter().map(|t| json!({"table": t, "rows_then": then.get(*t), "rows_now": now.get(*t)})).collect::<Vec<_>>(), "tables_with_equal_row_counts": same, "note": "equal counts do not prove equal contents: changed values do not show here"}))
    }

    /// Inserts rows whose primary key is in the copy and not in the live table. Live rows are never changed.
    async fn return_rows(&self, r: &Release, tables: &[String]) -> Result<String> {
        let (l, c, db) = (name(&r.project, &r.env), copy(&r.project, &r.env), role(&r.project)); let known = self.counts(&c, &db).await?; let live = self.counts(&l, &db).await?; let mut said = vec![];
        if tables.is_empty() { bail!("name the tables; the comparison lists them") }
        for t in tables {
            if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') { bail!("the table name {t} is too unusual to handle automatically") }
            if !known.contains_key(t) { bail!("the copy has no table `{t}`; use the names from the comparison") } if !live.contains_key(t) { bail!("the live database has no table `{t}` any more: rows cannot be returned into it; `switch` is the way back") }
            let q = format!("SELECT string_agg(quote_ident(attname), ',' ORDER BY attnum) FROM pg_attribute WHERE attrelid={}::regclass AND attnum>0 AND NOT attisdropped AND attgenerated=''", literal(t));
            if self.sql(&c, &db, &q).await? != self.sql(&l, &db, &q).await? { bail!("the columns of {t} changed since then, so its rows cannot be returned automatically") }
            if self.sql(&l, &db, &format!("SELECT count(*) FROM pg_index WHERE indrelid={}::regclass AND indisprimary", literal(t))).await? != "1" { bail!("{t} has no primary key, so missing rows cannot be told from changed ones") }
        }
        // one transaction over all tables; checks of links between tables wait until every table is back
        let load = String::from("\\set ON_ERROR_STOP 1\nBEGIN;\nSET LOCAL session_replication_role=replica;\n"); let mut dump = String::new();
        for (i, t) in tables.iter().enumerate() {
            let cols = self.sql(&c, &db, &format!("SELECT string_agg(quote_ident(attname), ',' ORDER BY attnum) FROM pg_attribute WHERE attrelid={}::regclass AND attnum>0 AND NOT attisdropped AND attgenerated=''", literal(t))).await?;
            dump.push_str(&format!("echo 'CREATE TEMP TABLE back{i} ON COMMIT DROP AS SELECT {cols} FROM {t} LIMIT 0;'; echo 'COPY back{i}({cols}) FROM stdin;'; psql -XAtq -v ON_ERROR_STOP=1 -d {db} -c \"COPY {t}({cols}) TO stdout\" || exit 1; echo '\\.'; echo 'WITH x AS (INSERT INTO {t}({cols}) OVERRIDING SYSTEM VALUE SELECT * FROM back{i} ON CONFLICT DO NOTHING RETURNING 1) SELECT '\"'\"'returned '\"'\"'||count(*) FROM x;'; "));
        }
        let script = format!("set -o pipefail; {{ printf '%s' {}; docker exec -u postgres {c} bash -c {} || echo 'ROLLBACK; SELECT 1/0;'; echo 'COMMIT;'; }} | docker exec -i -u postgres {l} psql -XAtq -v ON_ERROR_STOP=1 -d {db}", sh(&load), sh(&dump));
        let o = tokio::process::Command::new("bash").args(["-c", &script]).output().await?;
        if !o.status.success() { bail!("nothing was returned, the live database is as it was: {}", String::from_utf8_lossy(&o.stderr).trim()) }
        for (t, n) in tables.iter().zip(String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.strip_prefix("returned "))) { said.push(format!("{t}: {n} rows")) }
        if said.len() != tables.len() { bail!("the result could not be read back; compare again before doing anything else") }
        Ok(format!("returned {}. Rows that exist were not touched. The copy is still open; use `discard` when it is no longer needed", said.join(", ")))
    }

    async fn switch_to_copy(&self, job: i64, r: &Release) -> Result<String> {
        let (p, e) = (&r.project, &r.env); let (l, c) = (name(p, e), copy(p, e)); let step = |t: &str| self.state.step(job, t); let d = r.plan.database.as_ref().context("no database")?;
        let i = self.docker.inspect_container(&c, None).await.map_err(|_| anyhow!("there is no copy open; call restore with `at` first"))?; let labels = i.config.and_then(|c| c.labels).unwrap_or_default();
        let (vol, at) = (labels.get("orbit.volume").cloned().context("copy without volume")?, labels.get("orbit.at").cloned().unwrap_or_default()); let old = self.state.volume(p, e)?.context("no live volume")?;
        self.take_backup(r).await.context("a last backup of the live database is needed first; nothing was changed")?; step("last backup of the present data taken")?;
        self.sql(&c, "postgres", "SELECT pg_wal_replay_resume()").await?; let start = Instant::now(); // at its target, resuming ends recovery there
        while self.sql(&c, "postgres", "SELECT pg_is_in_recovery()").await? != "f" { if start.elapsed() > Duration::from_secs(120) { bail!("the copy did not open for writing; the live database was not touched") } sleep(Duration::from_millis(300)).await }
        self.sql(&c, "postgres", &format!("ALTER ROLE {} PASSWORD '{}'", ident(&role(p)), self.database_password(p, e)?.context("no password")?)).await?; self.sql(&c, "postgres", "CHECKPOINT").await?; self.docker.stop_container(&c, Some(StopContainerOptions { t: Some(60), signal: Some("SIGINT".into()) })).await?;
        self.stop(&l).await?; step("live database stopped")?;
        self.state.set_volume(p, e, &vol)?; // from here the restored data is the live data, whatever happens next
        self.remove(&c).await?; self.ensure_database(p, e, d, r.plan.backups).await?; step("restored data is live")?;
        let b = self.take_backup(r).await; if let Err(x) = &b { step(&format!("WARNING: the first backup after the switch failed: {x:#}"))? }
        Ok(format!("{p}/{e} now has its data as of {at}. The replaced database is kept in volume {old}"))
    }
}
fn sh(s: &str) -> String { format!("'{}'", s.replace('\'', "'\\''")) }

#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Env { project: String, environment: String }
fn live_db(e: &Engine, p: &str, env: &str) -> Result<Release> {
    let r = e.state.live(p, env)?.with_context(|| format!("nothing is live for {p}/{env}"))?; if r.plan.database.is_none() { bail!("{p}/{env} has no database") }
    if !r.plan.backups { bail!("orbit.yaml turns backups off for {p}/{env}") } Ok(r)
}
pub async fn backup(e: &Arc<Engine>, a: Env, by: &str) -> Result<Value> {
    let r = e.state.live(&a.project, &a.environment)?.with_context(|| format!("nothing is live for {}/{}", a.project, a.environment))?; if !r.plan.backups { bail!("orbit.yaml turns backups off for {}/{}", a.project, a.environment) } let l = e.folders(&r.plan)?; if r.plan.database.is_none() && l.is_empty() { bail!("{}/{} has no database, files or data folders", a.project, a.environment) }
    let job = e.state.start_job(&r.project, &r.env, "backup", by)?; let e2 = e.clone();
    in_background(e, job, async move { let mut said = vec![]; if r.plan.database.is_some() { e2.take_backup(&r).await?; e2.state.step(job, "database stored")?; said.push(prove(&e2, &r).await?) } for f in &l { e2.save_folder(&r, f).await?; said.push(format!("files in {} stored", f.name)) } if e2.outside_target()?.is_none() { said.push("kept on this machine only: this undoes mistakes, but is no protection against losing the machine".into()) } Ok(said.join("; ")) });
    wait(e, Wait { job, seconds: Some(40) }).await
}
/// Restores the newest state into a throwaway copy and counts it.
async fn prove(e: &Engine, r: &Release) -> Result<String> {
    let (p, en) = (&r.project, &r.env);
    if e.docker.inspect_container(&copy(p, en), None).await.is_ok() { bail!("the backup is stored, but it was not proven: a restored copy is open. Finish that restore first") }
    // the backup tool counts in whole seconds and needs a moment in a later second than the end of the backup
    sleep(Duration::from_millis(1100)).await;
    let now = e.sql(&name(p, en), "postgres", "SELECT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.US')||'+00'").await?;
    let out = async { let seen = e.open_copy(r, &now).await?; let n = e.counts(&copy(p, en), &role(p)).await?; Ok::<_, anyhow::Error>(format!("restored into a copy: {} tables, {} rows, last change {seen}", n.len(), n.values().sum::<i64>())) }.await;
    let gone = e.drop_copy(p, en).await; e.state.note_backup(p, en, "proof", out.is_ok(), &match &out { Ok(s) => s.clone(), Err(x) => format!("{x:#}") })?; gone?; out.context("the backup is stored but restoring it FAILED")
}

#[derive(Deserialize, Clone, Copy)] #[serde(rename_all = "snake_case")] pub enum Action { ReturnMissingRows, Switch, Discard }
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Restore { project: String, environment: String, at: Option<String>, action: Option<Action>, #[serde(default)] tables: Vec<String>, files: Option<String> }
pub async fn restore(e: &Arc<Engine>, a: Restore, by: &str) -> Result<Value> {
    if let Some(name) = a.files.clone() { return restore_files(e, a, name, by).await } let r = live_db(e, &a.project, &a.environment)?; let (p, en) = (r.project.clone(), r.env.clone()); let e2 = e.clone();
    match (a.at, a.action) {
        (Some(at), None) => {
            let at = moment(&at)?; let job = e.state.start_job(&p, &en, &format!("open the data of {at}"), by)?;
            in_background(e, job, async move { let seen = match e2.open_copy(&r, &at).await { Ok(s) => s, Err(x) => { let _ = e2.drop_copy(&r.project, &r.env).await; return Err(x.context("the live database was not touched")) } };
                Ok(json!({"copy_shows": at, "last_change_in_copy": seen, "comparison": e2.compare(&r).await?, "next": "nothing live has changed. Choose an action: return_missing_rows, switch or discard"}).to_string()) });
            wait(e, Wait { job, seconds: Some(40) }).await
        }
        (None, Some(act)) => {
            if e.docker.inspect_container(&copy(&p, &en), None).await.is_err() { bail!("there is no copy open; call restore with `at` first") }
            let job = e.state.start_job(&p, &en, match act { Action::Switch => "switch to the restored data", Action::Discard => "discard the restored copy", Action::ReturnMissingRows => "return missing rows" }, by)?;
            in_background(e, job, async move { match act { Action::Switch => e2.switch_to_copy(job, &r).await, Action::Discard => e2.drop_copy(&r.project, &r.env).await.map(|_| "the copy is gone; the live database was not touched".into()), Action::ReturnMissingRows => e2.return_rows(&r, &a.tables).await } });
            wait(e, Wait { job, seconds: Some(40) }).await
        }
        _ => bail!("give `at` to open a moment, or `action` to decide about the copy that is open"),
    }
}

async fn restore_files(e: &Arc<Engine>, a: Restore, name: String, by: &str) -> Result<Value> {
    let r = e.state.live(&a.project, &a.environment)?.with_context(|| format!("nothing is live for {}/{}", a.project, a.environment))?; let e2 = e.clone(); if a.at.is_none() && !e.files_open(&r, &name)? { bail!("there is no copy of `{name}` open; call restore with `at` first") }
    let job = e.state.start_job(&r.project, &r.env, &format!("files in {name}: {}", match (&a.at, a.action) { (Some(at), None) => format!("open those of {at}"), (None, Some(Action::Switch)) => "switch to the restored ones".into(), (None, Some(Action::Discard)) => "discard the copy".into(), (None, Some(Action::ReturnMissingRows)) => "return missing ones".into(), _ => bail!("give `at` to open a moment, or `action` to decide about the copy that is open") }), by)?;
    in_background(e, job, async move { match (a.at, a.action) { (Some(at), _) => e2.open_files(&r, &name, &at).await.map(|v| v.to_string()), (_, Some(Action::Switch)) => e2.put_back(&r, &name, true).await, (_, Some(Action::ReturnMissingRows)) => e2.put_back(&r, &name, false).await, _ => e2.discard_files(&r, &name) } }); wait(e, Wait { job, seconds: Some(40) }).await
}

/// For status: what is known about backups, and trouble when it is not good.
pub async fn state(e: &Engine, r: &Release, trouble: &mut Vec<String>) -> Result<Value> {
    let (p, en) = (&r.project, &r.env); if !r.plan.backups { return Ok(json!("turned off in orbit.yaml")) } let kept = if e.outside_target()?.is_some() { "in the backup storage" } else { "ONLY ON THIS MACHINE: undoes mistakes, no protection against losing the machine" };
    let files = e.folder_state(r, trouble)?; if r.plan.database.is_none() { return Ok(json!({"kept": kept, "files": files})) } if !e.saves_there(r).await? { return Ok(json!({"kept": kept, "files": files, "note": "the database is not being saved to its present place yet: this begins with the next deploy or with the `backup` tool, and stops the database for about two seconds"})) }
    let (done, proof) = (e.state.last_backup(p, en, "full incr", true)?, e.state.last_backup(p, en, "proof", true)?);
    match e.state.age(p, en, "full incr", true)? { None if e.state.live_minute(r.id)? * 60 + 900 < crate::monitor::secs() => trouble.push("no backup has finished yet".into()), Some(a) if a > 30 * 3600 => trouble.push(format!("the last good backup is {} hours old", a / 3600)), _ => {} }
    if let (Some(bad), last) = (e.state.last_backup(p, en, "proof", false)?, &proof) && last.as_ref().is_none_or(|l| l.0 < bad.0) { trouble.push(format!("the last try to restore a backup failed: {}", bad.1.chars().take(300).collect::<String>())) }
    // storage that hangs reports no failure, so also look at how long finished files have been waiting
    let arch = e.sql(&name(p, en), "postgres", "SELECT CASE WHEN last_failed_time > coalesce(last_archived_time,'-infinity') THEN 'FAILING since '||(last_failed_time AT TIME ZONE 'UTC') WHEN w.since < now() - interval '2 minutes' THEN 'STUCK, changes wait since '||(w.since AT TIME ZONE 'UTC') ELSE 'ok' END FROM pg_stat_archiver, (SELECT min(modification) since FROM pg_ls_archive_statusdir() WHERE name LIKE '%.ready') w").await.unwrap_or_else(|x| format!("unknown: {x:#}"));
    if arch != "ok" && (done.is_some() || e.state.live_minute(r.id)? * 60 + 900 < crate::monitor::secs()) { trouble.push(format!("saving changes to the backup storage: {arch}")) }
    Ok(json!({"kept": kept, "files": files, "last_backup": done.as_ref().map(|d| &d.0), "last_proof": proof.map(|(t, n)| json!({"at": t, "result": n})), "continuous_saving": if done.is_none() && arch != "ok" { "starts with the first backup, within minutes".into() } else { arch }, "restored_copy_open": e.docker.inspect_container(&copy(p, en), None).await.ok().and_then(|i| i.config).and_then(|c| c.labels).and_then(|l| l.get("orbit.at").cloned())}))
}
/// Daily backup, weekly proof; one at a time, and never beside another change of the same environment.
pub async fn due(e: &Arc<Engine>) -> Result<()> {
    e.due_folders().await?;
    for r in e.state.all_live()?.into_iter().filter(|r| r.plan.database.is_some() && r.plan.backups) {
        if !e.saves_there(&r).await? { continue } let (p, en) = (&r.project, &r.env); let old = |k: &str, s: i64| -> Result<bool> { Ok(e.state.age(p, en, k, true)?.is_none_or(|a| a > s) && e.state.age(p, en, k, false)?.is_none_or(|a| a > 1800)) };
        let (b, pr) = (old("full incr", 23 * 3600 + 1800)?, old("proof", 7 * 86400)?); if !b && !pr { continue }
        let Ok(job) = e.state.start_job(p, en, "scheduled backup", "orbit") else { continue };
        let out = async { if b { e.take_backup(&r).await?; } if pr { prove(e, &r).await } else { Ok("backup stored".into()) } }.await;
        e.state.end_job(job, out.is_ok(), &match out { Ok(s) => s, Err(x) => format!("{x:#}") })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test] fn a_moment_needs_its_zone() {
        assert_eq!(super::moment("2026-12-26T13:05:00Z").unwrap(), "2026-12-26 13:05:00+00"); assert_eq!(super::moment("2026-12-26T13:05:00.123Z").unwrap(), "2026-12-26 13:05:00.123+00");
        for no in ["2026-12-26 13:05:00", "2026-12-26T13:05:00", "2026-12-26T13:05:00+02:00", "yesterday", "2026-12-26T13:05:00'; --Z", ""] { assert!(super::moment(no).is_err(), "{no}") }
    }
}
