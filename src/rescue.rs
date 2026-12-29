//! What is needed to build a lost server again: Orbit's records and keys, certificates, dashboards and the live images,
//! encrypted to a recovery key whose private half is never kept here. Databases have their own backups.
use crate::{backup::Target, engine::{Engine, PROXY}, secrets, setup::AGENT_USER, state::Release};
use anyhow::{Context, Result, anyhow, bail};
use bollard::{models::*, query_parameters::*};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command, time::sleep};

/// Records are kept in this many slots, the oldest overwritten: weeks of them on a quiet server.
const SLOTS: i64 = 300;
const VOLUMES: &str = "/var/lib/docker/volumes";

/// A request to the backup storage. Its keys go through standard input, so they never show in the process list.
pub async fn s3(t: &Target, key: &str, args: &[&str]) -> Result<Vec<u8>> {
    let port = t.port.map(|p| format!(":{p}")).unwrap_or_default();
    let conf = format!("url = \"https://{}{port}/{}/{}orbit-server/{key}\"\nuser = \"{}:{}\"\naws-sigv4 = \"aws:amz:{}:s3\"\n{}", t.endpoint, t.bucket, t.folder(), t.key, t.secret, t.region, if t.insecure { "insecure\n" } else { "" });
    let mut c = Command::new("curl").args(["-qsS", "--fail-with-body", "--connect-timeout", "15", "--speed-limit", "1000", "--speed-time", "60", "-K", "-"]).args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true).spawn()?;
    c.stdin.take().context("no input")?.write_all(conf.as_bytes()).await?; let o = c.wait_with_output().await?;
    if !o.status.success() { bail!("the backup storage answered: {} {}", String::from_utf8_lossy(&o.stderr).trim(), String::from_utf8_lossy(&o.stdout).chars().take(300).collect::<String>()) } Ok(o.stdout)
}
async fn ran(c: &mut Command) -> Result<()> { let o = c.output().await?; if !o.status.success() { bail!("{}", String::from_utf8_lossy(&o.stderr).trim().chars().take(600).collect::<String>()) } Ok(()) }
fn lock(from: &Path, to: &Path, key: &age::pq::Recipient) -> Result<()> {
    let mut w = age::Encryptor::with_recipients(std::iter::once(key as &dyn age::Recipient))?.wrap_output(fs::File::create(to)?)?; std::io::copy(&mut fs::File::open(from)?, &mut w)?; w.finish()?.sync_all()?; Ok(())
}
fn unlock(from: &Path, to: &Path, key: &age::pq::Identity) -> Result<()> {
    let d = age::Decryptor::new(std::io::BufReader::new(fs::File::open(from)?))?; let mut r = d.decrypt(std::iter::once(key as &dyn age::Identity)).map_err(|_| anyhow!("this recovery key does not open it"))?; std::io::copy(&mut r, &mut fs::File::create(to)?)?; Ok(())
}
/// Deleted when it goes out of use, whatever happened.
struct Temp(PathBuf);
impl Temp { fn new(dir: &Path) -> Result<Temp> { let p = dir.join(format!("tmp-{}", &secrets::random()[..12])); std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(&p)?; Ok(Temp(p)) } }
impl Drop for Temp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

/// Makes the pair and returns the private half, once. Orbit keeps the public half only.
pub fn new_key(dir: &Path, replace: bool) -> Result<String> {
    use age::secrecy::ExposeSecret; let f = dir.join("recovery.pub"); if f.exists() && !replace { bail!("a recovery key exists already. With --replace a new one counts from the next save; keep the old one for older saves") }
    let k = age::pq::Identity::generate(); fs::write(&f, format!("{}\n", k.to_public()))?; let _ = fs::remove_file(dir.join("saved")); Ok(k.to_string().expose_secret().to_string())
}

impl Engine {
    fn dir(&self) -> Result<&Path> { self.routes_dir.parent().context("no state folder") }
    fn recovery(&self) -> Result<Option<age::pq::Recipient>> { match fs::read_to_string(self.dir()?.join("recovery.pub")) { Ok(t) => Ok(Some(t.trim().parse().map_err(|x| anyhow!("recovery.pub: {x}"))?)), Err(x) if x.kind() == std::io::ErrorKind::NotFound => Ok(None), Err(x) => Err(x.into()) } }
    pub fn has_recovery(&self) -> Result<bool> { Ok(self.recovery()?.is_some()) }
    /// Decisions still open that would make this machine safer. None of them is a fault, so nobody is woken for them.
    pub fn open_decisions(&self) -> Result<Vec<String>> {
        let live = self.state.all_live()?; let mut v = vec![]; if live.is_empty() || live.iter().all(|r| !r.plan.backups) { return Ok(v) }
        if self.outside_target()?.is_none() { v.push("this machine could not be rebuilt if it were lost: backups are kept only on it. A person adds a storage: `settings` ask backup_storage".to_string()) }
        else if self.recovery()?.is_none() { v.push("this machine could not be rebuilt if it were lost: nobody has its recovery file yet. An owner downloads it: `settings` ask recovery_file".into()) }
        else if let (Some(m), Some(t)) = (self.setting(".recovery-for")?, self.outside_target()?) && m != t.mark() { v.push("the recovery file is out of date, because the storage for backups changed since. An owner downloads a new one: `settings` ask recovery_file".into()) }
        if self.setting(".notify")?.is_none() { v.push("nobody is told when something breaks: `settings` ask telegram, email or webhook".into()) } Ok(v)
    }
    /// Why saving what a rebuild needs is failing, or None.
    pub fn rescue_gap(&self) -> Result<Option<String>> {
        if self.outside_target()?.is_none() || self.recovery()?.is_none() { return Ok(None) }
        Ok(match self.state.last_backup(".server", ".server", "records", true)? { None => Some("the server's records were not saved yet".into()),
            Some(_) if self.state.age(".server", ".server", "records", true)?.is_some_and(|a| a > 30 * 3600) => Some(format!("the server's records were not saved for more than a day: {}", self.state.last_backup(".server", ".server", "records", false)?.map(|x| x.1).unwrap_or_default())), _ => None })
    }

    /// Saves when something changed that a rebuilt server would need, and at least daily.
    pub async fn save_records(&self) -> Result<bool> {
        let (Some(t), Some(key)) = (self.outside_target()?, self.recovery()?) else { return Ok(false) }; let dir = self.dir()?.to_path_buf();
        let acme = PathBuf::from(format!("{VOLUMES}/orbit.platform.{PROXY}/_data/acme.json")); let agents = PathBuf::from(format!("/home/{AGENT_USER}/.ssh/authorized_keys"));
        let sum = |f: &Path| hex::encode(Sha256::digest(fs::read(f).unwrap_or_default()));
        let mark = hex::encode(Sha256::digest(format!("{}|{}|{}", self.state.fingerprint()?, sum(&acme), sum(&agents)))); let seen = dir.join("saved");
        if fs::read_to_string(&seen).is_ok_and(|s| s == mark) && self.state.age(".server", ".server", "records", true)?.is_some_and(|a| a < 86000) { return Ok(false) }
        let out = async {
            self.save_images(&t, &key, &dir).await?;
            let w = Temp::new(&dir)?; let d = w.0.join("records"); fs::create_dir(&d)?; self.state.copy_to(&d.join("orbit.db"))?;
            for (f, n) in [(dir.join("server.key"), "server.key"), (dir.join("recovery.pub"), "recovery.pub"), (acme, "acme.json"), (agents, "agents")] { match fs::copy(&f, d.join(n)) { Ok(_) => {} Err(x) if x.kind() == std::io::ErrorKind::NotFound && n != "server.key" => {} Err(x) => return Err(x.into()) } }
            let (tar, sealed) = (w.0.join("t"), w.0.join("s")); ran(Command::new("tar").arg("-cf").arg(&tar).arg("-C").arg(&w.0).arg("records")).await?; lock(&tar, &sealed, &key)?;
            let n = self.state.saves()? % SLOTS; s3(&t, &format!("records/{n}"), &["-T", &sealed.to_string_lossy()]).await?;
            // the pointer moves only after the records are there
            let p = w.0.join("p"); fs::write(&p, format!("records/{n}\n"))?; s3(&t, "latest", &["-T", &p.to_string_lossy()]).await?; Ok::<_, anyhow::Error>(())
        }.await;
        self.state.note_backup(".server", ".server", "records", out.is_ok(), &out.as_ref().err().map(|x| format!("{x:#}")).unwrap_or_default())?; out?; fs::write(seen, mark)?; Ok(true)
    }
    /// Live images, each once. An image sent straight from a developer's machine exists nowhere else.
    async fn save_images(&self, t: &Target, key: &age::pq::Recipient, dir: &Path) -> Result<()> {
        let live: BTreeSet<String> = self.state.all_live()?.into_iter().flat_map(|r| r.images.into_values()).collect(); let have: BTreeSet<String> = self.state.saved_images()?.into_iter().collect();
        for i in live.difference(&have) {
            let w = Temp::new(dir)?; let (raw, sealed) = (w.0.join("i"), w.0.join("s")); ran(Command::new("bash").args(["-c", "set -o pipefail; docker save \"$1\" | zstd -q -3 -T1 > \"$2\"", "_", i]).arg(&raw)).await.with_context(|| format!("save image {i}"))?;
            let (a, b, k) = (raw.clone(), sealed.clone(), key.clone()); tokio::task::spawn_blocking(move || lock(&a, &b, &k)).await??; fs::remove_file(&raw)?;
            s3(t, &format!("images/{}", i.trim_start_matches("sha256:")), &["-T", &sealed.to_string_lossy()]).await?; self.state.image_saved(i, true)?;
        }
        for i in have.difference(&live) { s3(t, &format!("images/{}", i.trim_start_matches("sha256:")), &["-X", "DELETE"]).await?; self.state.image_saved(i, false)? }
        Ok(())
    }

    /// Puts the newest saved state of a database into its empty place. PostgreSQL then replays every saved change.
    async fn refill(&self, r: &Release) -> Result<()> {
        let (p, e) = (&r.project, &r.env); let Some(d) = &r.plan.database else { return Ok(()) }; let vol = self.state.volume(p, e)?.context("no volume is recorded")?;
        let c = format!("{p}.{e}.database-refill"); self.remove(&c).await?; self.ensure_network(&crate::engine::net(p, e), false).await?;
        // a finished refill leaves its mark in the volume, an interrupted one starts over
        if !r.plan.backups { self.docker.create_volume(VolumeCreateRequest { name: Some(vol), ..Default::default() }).await?; return Ok(()) }
        let t = self.outside_target()?.context("the records name no backup storage")?;
        let script = "set -e; [ -f /db/refilled ] && exit 0; rm -rf /db/data; install -d -o postgres -m 700 /db/data; gosu postgres pgbackrest --type=default --target-timeline=latest restore; touch /db/refilled";
        let mut env = t.env(p, e, d.postgres); env.push("PGDATA=/db/data".into());
        let body = ContainerCreateBody { image: Some(self.postgres_image(d.postgres).await?), entrypoint: Some(vec!["bash".into(), "-c".into(), script.into()]), env: Some(env),
            host_config: Some(HostConfig { network_mode: Some(crate::engine::net(p, e)), mounts: Some(vec![Mount { typ: Some(MountType::VOLUME), source: Some(vol), target: Some("/db".into()), ..Default::default() }]), ..Default::default() }), ..Default::default() };
        self.docker.create_container(Some(CreateContainerOptions { name: Some(c.clone()), ..Default::default() }), body).await?; self.docker.start_container(&c, None).await?;
        let code = loop { let s = self.docker.inspect_container(&c, None).await?.state.unwrap_or_default(); if s.running != Some(true) { break s.exit_code } sleep(Duration::from_secs(1)).await };
        let said = self.tail(&c).await; self.remove(&c).await?; if code != Some(0) { bail!("the data of {p}/{e} could not be fetched: {said}") } Ok(())
    }
}

/// Every minute; a failure is noted and shown by status.
pub async fn watch(e: Arc<Engine>) { loop { sleep(Duration::from_secs(60)).await; if let Err(x) = e.save_records().await { eprintln!("saving the server's records: {x:#}"); sleep(Duration::from_secs(240)).await } } }

#[derive(Deserialize)] #[serde(deny_unknown_fields)] struct Input { target: Target, recovery_key: String, #[serde(default)] #[allow(dead_code)] about: String }
/// Only an empty server may be rebuilt, or one whose rebuild was interrupted.
pub fn check(dir: &Path) -> Result<()> {
    if dir.join("orbit.db").exists() && !dir.join("rebuilding").exists() { let s = crate::state::State::open(&dir.join("orbit.db"))?; if s.releases_made()? > 0 { bail!("this server already runs projects. Rebuild only on an empty one") } }
    Ok(())
}
/// On a fresh server: first the records, so that the rest can be read from them. Can be repeated after an interruption.
pub async fn fetch(dir: &Path, input: &str) -> Result<()> {
    let i: Input = serde_json::from_str(input).context("expected {\"target\": {endpoint, bucket, region, key, secret}, \"recovery_key\": \"...\"}")?; let key: age::pq::Identity = i.recovery_key.trim().parse().map_err(|x| anyhow!("the recovery key is not complete: {x}"))?;
    let w = Temp::new(dir)?; let at = String::from_utf8(s3(&i.target, "latest", &[]).await.context("no saved server is there")?)?; let (sealed, tar) = (w.0.join("s"), w.0.join("t"));
    s3(&i.target, at.trim(), &["-o", &sealed.to_string_lossy()]).await?; unlock(&sealed, &tar, &key)?; ran(Command::new("tar").arg("-xf").arg(&tar).arg("-C").arg(&w.0).args(["--no-same-owner", "records"])).await?; let d = w.0.join("records");
    fs::write(dir.join("rebuilding"), &i.recovery_key)?; fs::set_permissions(dir.join("rebuilding"), std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    for f in ["orbit.db-wal", "orbit.db-shm"] { let _ = fs::remove_file(dir.join(f)); }
    for f in ["server.key", "recovery.pub", "orbit.db"] { if d.join(f).exists() { fs::rename(d.join(f), dir.join(f))? } }
    for (f, vol, name) in [("acme.json", format!("orbit.platform.{PROXY}"), "acme.json")] { if d.join(f).exists() {
        let _ = ran(Command::new("docker").args(["rm", "-f", PROXY])).await;
        // an empty place: what a half-started program left there must not mix with the saved file
        let _ = ran(Command::new("docker").args(["volume", "rm", &vol])).await; ran(Command::new("docker").args(["volume", "create", &vol])).await?; if fs::read_dir(format!("{VOLUMES}/{vol}/_data"))?.next().is_some() { bail!("the volume {vol} is in use and could not be emptied") } let to = format!("{VOLUMES}/{vol}/_data/{name}"); fs::copy(d.join(f), &to)?;
        // the certificate file must be private or the proxy refuses it
        fs::set_permissions(&to, std::os::unix::fs::PermissionsExt::from_mode(0o600))? } }
    if d.join("agents").exists() { let to = format!("/home/{AGENT_USER}/.ssh/authorized_keys"); fs::write(&to, fs::read(d.join("agents"))?)?; fs::set_permissions(&to, std::os::unix::fs::PermissionsExt::from_mode(0o644))? }
    Ok(())
}
/// Second half, with the fetched records open: images, data, then everything is started.
pub async fn rebuild(e: &Engine) -> Result<Vec<String>> {
    let dir = e.dir()?.to_path_buf(); let key: age::pq::Identity = fs::read_to_string(dir.join("rebuilding")).context("fetch the records first")?.trim().parse().map_err(|x| anyhow!("{x}"))?; let t = e.outside_target()?.context("the records name no backup storage")?; let live = e.state.all_live()?; let mut said = vec![];
    for i in live.iter().flat_map(|r| r.images.values()).collect::<BTreeSet<_>>() {
        if e.docker.inspect_image(i, None::<InspectImageOptions>).await.is_ok() { continue } let w = Temp::new(&dir)?; let (sealed, raw) = (w.0.join("s"), w.0.join("i"));
        s3(&t, &format!("images/{}", i.trim_start_matches("sha256:")), &["-o", &sealed.to_string_lossy()]).await.with_context(|| format!("image {i}"))?; let (a, b, k) = (sealed, raw.clone(), key.clone()); tokio::task::spawn_blocking(move || unlock(&a, &b, &k)).await??;
        ran(Command::new("bash").args(["-c", "set -o pipefail; zstd -dcq \"$1\" | docker load -q", "_"]).arg(&raw)).await?; e.docker.inspect_image(i, None::<InspectImageOptions>).await.with_context(|| format!("image {i} came back under another name"))?;
    }
    said.push("images are back".into());
    for r in &live { if r.plan.database.is_some() { match e.refill(r).await { Ok(()) => said.push(format!("{}/{}: {}", r.project, r.env, if r.plan.backups { "data fetched" } else { "EMPTY database, its backups were turned off in orbit.yaml" })), Err(x) => said.push(format!("FAILED {}/{}: {x:#}", r.project, r.env)) } } }
    for r in live.iter().filter(|r| r.plan.backups) { let out = async { if !r.plan.files.is_empty() { e.ensure_network(&crate::engine::net(&r.project, &r.env), false).await?; e.ensure_files(&r.plan).await? } e.bring_folders(r).await }.await; match out { Ok(0) => {} Ok(n) => said.push(format!("{}/{}: files fetched for {n} places", r.project, r.env)), Err(x) => said.push(format!("FAILED {}/{} files: {x:#}", r.project, r.env)) } }
    if said.iter().any(|s| s.starts_with("FAILED")) { bail!("{}\nNothing was started. Repeat the rebuild after fixing this", said.join("\n")) }
    fs::remove_file(dir.join("rebuilding"))?; Ok(said)
}
