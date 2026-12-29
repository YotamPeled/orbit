//! Files. A project asks for storage in orbit.yaml like it asks for a database, and its services get the usual S3 variables.
//! One small S3 program serves all of it, from this machine's disk or from any S3 storage behind it; apps cannot tell.
//! Each environment has its own key and sees nothing of the others. It runs only while some project has files.
//! Folders (`volumes` of the kind data) and files kept here are backed up every hour.
use crate::{backup::Target, engine::{Engine, gone, net}, monitor::NET, spec::{Keep, Plan}, state::Release};
use anyhow::{Context, Result, bail};
use bollard::{models::*, query_parameters::*};
use serde_json::{Value, json};
use std::{collections::{BTreeMap, HashMap}, os::unix::fs::MetadataExt, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::Duration};
use tokio::{process::Command, time::sleep};

pub const PROGRAM: &str = "orbit-files";
const IMAGE: &str = "versity/versitygw:v1.12.0"; const RESTIC: &str = "restic/restic:0.20.0"; const RCLONE: &str = "rclone/rclone:1.74.0"; const ADMIN: u16 = 9001;
pub const PORT: u16 = 9000;
const HOST: &str = "/var/lib/docker/volumes";
const KEY: &str = ".files";
pub const ENV: [&str; 10] = ["S3_FORCE_PATH_STYLE", "S3_ENDPOINT", "S3_PUBLIC_ENDPOINT", "S3_REGION", "S3_BUCKET", "S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_REGION"];

fn user(p: &str, e: &str) -> String { format!("{p}.{e}") }

/// Something of an environment that is kept in a folder on this machine.
#[derive(Clone)] pub struct Folder { pub name: String, pub at: PathBuf, /// a folder the app writes to itself, not through the file storage
    pub volume: bool, /** its bucket, when a storage elsewhere holds the files and `at` is a copy */ pub far: Option<String> }
impl Folder {
    /// The files belong to whoever owns the folder, which is the app's own account.
    pub fn fill(&self, from: &Path) -> Result<String> {
        let own = std::fs::metadata(&self.at).with_context(|| format!("{} is not there yet; deploy first", self.name))?; let (there, new) = (walk(&self.at)?, walk(from)?); let mut n = 0;
        for k in new.keys().filter(|k| !there.contains_key(*k)) { let to = self.at.join(k); let mut d = to.parent(); let mut made = vec![]; while let Some(x) = d.filter(|x| !x.exists()) { made.push(x.to_path_buf()); d = x.parent() } std::fs::create_dir_all(to.parent().context("no folder")?)?; std::fs::copy(from.join(k), &to)?; for x in made.iter().chain([&to]) { std::os::unix::fs::chown(x, Some(own.uid()), Some(own.gid()))? } n += 1 }
        let left: Vec<&String> = new.keys().filter(|k| there.contains_key(*k)).collect(); if left.is_empty() { return Ok(format!("{n} files brought into {}", self.name)) }
        Ok(format!("{n} files brought into {}. LEFT ALONE, because these names exist there: {}. An app often makes an empty database file when it first starts. To put yours in their place: the same command with --replace", self.name, few(&left)))
    }
    /// The app stands still meanwhile, because it must not hold a file open while another takes its place.
    fn take(&self, from: &Path) -> Result<()> {
        let there = walk(&self.at)?; for k in walk(from)?.keys().filter(|k| there.contains_key(*k)) { let to = self.at.join(k); let m = std::fs::metadata(&to)?; std::fs::remove_file(&to)?; for x in ["-wal", "-shm", "-journal"] { let _ = std::fs::remove_file(format!("{}{x}", to.display())); } std::fs::copy(from.join(k), &to)?; std::os::unix::fs::chown(&to, Some(m.uid()), Some(m.gid()))? } Ok(())
    }
}

fn few(l: &[&String]) -> String { let s = l.iter().take(5).map(|x| x.as_str()).collect::<Vec<_>>().join(", "); if l.len() > 5 { format!("{s} and {} more", l.len() - 5) } else { s } }

impl Engine {
    /// Files of the person take the place of those with the same name. What was there is in the last backup.
    pub async fn fill_replacing(&self, r: &Release, f: &Folder, from: &Path) -> Result<String> {
        let kept = self.folders(&r.plan)?.iter().any(|x| x.name == f.name); if kept { self.save_folder(r, f).await.context("a copy of the present files is needed first; nothing was changed")? } let users = self.users_of(r, &f.name); for c in &users { self.stop(c).await? }
        let out = f.take(from).and_then(|_| f.fill(from)); for c in &users { self.docker.start_container(c, None).await?; } out?; Ok(format!("{} files are in {} now; {}", walk(from)?.len(), f.name, if kept { "what had the same names is in the last backup" } else { "this folder has no backups, so what had the same names is gone" }))
    }
    fn users_of(&self, r: &Release, name: &str) -> Vec<String> { r.plan.services.iter().filter(|(_, s)| s.schedule.is_none() && s.mounts.contains_key(name)).map(|(n, _)| format!("{}.{}.{n}.{}", r.project, r.env, r.id)).collect() }
    pub fn file_storage(&self) -> Result<Option<Target>> { self.setting(".file-storage")?.map(|s| Ok(serde_json::from_str(&s)?)).transpose() }
    fn files_root(&self) -> Result<String> { Ok(match self.setting(".files-root")? { Some(k) => k, None => { let k = crate::secrets::random(); self.set(".files-root", &k)?; k } }) }
    /// Unlike any other in the world, because large providers share one list of names, and the same wherever the files are kept.
    pub fn bucket(&self, p: &str, e: &str, n: &str) -> Result<String> { let h = crate::people::sealed(&format!("{}/{p}/{e}/{n}", self.files_root()?)); let c = |s: &str, n: usize| s.chars().take(n).collect::<String>(); Ok(format!("{}-{}-{}-{}", c(p, 20), c(e, 10), c(n, 16), &h[..12])) }
    fn files_key(&self, p: &str, e: &str) -> Result<String> { Ok(match self.state.secret(p, e, KEY)? { Some(b) => self.vault.open_text(&b)?, None => { let k = crate::secrets::random(); self.state.put_secret(p, e, KEY, &self.vault.seal(&k)?)?; k } }) }
    /// The address a visitor's browser uses for links the app signs.
    pub fn files_name(&self, p: &Plan) -> Result<Option<String>> { Ok(if p.files.is_empty() { None } else { self.base()?.map(|b| if p.env == "prod" { format!("files-{}.{b}", p.project) } else { format!("files-{}-{}.{b}", p.project, p.env) }) }) }
    pub fn files_env(&self, p: &Plan) -> Result<BTreeMap<String, String>> {
        let (k, s) = (user(&p.project, &p.env), self.files_key(&p.project, &p.env)?); let at = format!("http://files:{PORT}"); let public = self.files_name(p)?.map(|n| self.url(&n)).transpose()?.unwrap_or(at.clone());
        let mut m: BTreeMap<String, String> = [("S3_FORCE_PATH_STYLE", "true".into()), ("S3_ENDPOINT", at), ("S3_PUBLIC_ENDPOINT", public), ("S3_REGION", "us-east-1".into()), ("AWS_REGION", "us-east-1".into()), ("S3_ACCESS_KEY_ID", k.clone()), ("AWS_ACCESS_KEY_ID", k), ("S3_SECRET_ACCESS_KEY", s.clone()), ("AWS_SECRET_ACCESS_KEY", s)].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        for (i, n) in p.files.iter().enumerate() { let b = self.bucket(&p.project, &p.env, n)?; if i == 0 { m.insert("S3_BUCKET".into(), b.clone()); } m.insert(format!("S3_BUCKET_{}", n.to_uppercase().replace('-', "_")), b); } Ok(m)
    }
    /// One program that speaks S3; `t` is the storage behind it, or this machine's disk.
    async fn gateway(&self, name: &str, t: Option<&Target>) -> Result<()> {
        self.platform_net().await?; let mut cmd: Vec<String> = [&format!("--port=:{PORT}"), &format!("--admin-port=127.0.0.1:{ADMIN}"), "--quiet", "--iam-dir=/data/iam"].map(str::to_string).to_vec(); let mut env = vec!["ROOT_ACCESS_KEY=orbit".to_string(), format!("ROOT_SECRET_KEY={}", self.files_root()?)];
        match t { None => cmd.extend(["posix", "/data/files"].map(str::to_string)), Some(t) => { cmd.extend(["s3".to_string(), "--endpoint".into(), t.url(), "--region".into(), t.region.clone(), "--use-path-style".into(), "--disable-data-integrity-check".into(), "--meta-bucket".into(), t.bucket.clone()]); if t.insecure { cmd.push("--ssl-skip-verify".into()) } env.extend([format!("VGW_S3_ACCESS_KEY={}", t.key), format!("VGW_S3_SECRET_KEY={}", t.secret)]) } }
        let shape = crate::monitor::hash(&format!("{IMAGE}{cmd:?}{env:?}"));
        match self.docker.inspect_container(name, None).await { Ok(i) if i.config.as_ref().and_then(|c| c.labels.as_ref()).and_then(|l| l.get("orbit.shape")) == Some(&shape) => { if i.state.and_then(|s| s.running) == Some(true) { return Ok(()) } self.docker.start_container(name, None).await?; } Ok(_) => { self.remove(name).await?; self.new_gateway(name, cmd, env, shape).await? } Err(x) if gone(&x) => self.new_gateway(name, cmd, env, shape).await?, Err(x) => return Err(x.into()) }
        for n in 0.. { if self.files_admin(name, &["list-buckets"]).await.is_ok() { break } if n > 40 { bail!("the file storage did not start. Its last output:\n{}", self.tail(name).await) } sleep(Duration::from_millis(250)).await } Ok(())
    }
    async fn new_gateway(&self, name: &str, cmd: Vec<String>, env: Vec<String>, shape: String) -> Result<()> {
        self.pull(IMAGE).await?; let vol = format!("orbit.platform.{PROGRAM}"); self.docker.create_volume(VolumeCreateRequest { name: Some(vol.clone()), ..Default::default() }).await?; for d in ["iam", "files"] { std::fs::create_dir_all(format!("{HOST}/{vol}/_data/{d}"))? }
        let body = ContainerCreateBody { image: Some(IMAGE.into()), cmd: Some(cmd), env: Some(env), labels: Some(HashMap::from([("orbit.platform".into(), "1".into()), ("orbit.shape".into(), shape)])),
            host_config: Some(HostConfig { memory: Some(256 << 20), memory_swap: Some(256 << 20), pids_limit: Some(256), network_mode: Some(NET.into()), security_opt: Some(vec!["no-new-privileges".into()]), mounts: Some(std::iter::once(Mount { typ: Some(MountType::VOLUME), source: Some(vol), target: Some("/data".into()), ..Default::default() }).chain(crate::backup::trusted()).collect()),
                restart_policy: Some(RestartPolicy { name: Some(RestartPolicyNameEnum::UNLESS_STOPPED), maximum_retry_count: None }), log_config: Some(HostConfigLogConfig { typ: Some("journald".into()), config: None }), ..Default::default() }), ..Default::default() };
        self.docker.create_container(Some(CreateContainerOptions { name: Some(name.into()), ..Default::default() }), body).await.context("create the file storage")?; self.docker.start_container(name, None).await?; Ok(())
    }
    /// The root key is in the container's own environment, so it is on no command line; this door is open only inside the container.
    async fn files_admin(&self, name: &str, a: &[&str]) -> Result<String> { let s = format!("ADMIN_ENDPOINT_URL=http://127.0.0.1:{ADMIN} ADMIN_ACCESS_KEY=$ROOT_ACCESS_KEY ADMIN_SECRET_KEY=$ROOT_SECRET_KEY exec versitygw admin \"$@\""); let mut c = vec!["sh", "-c", &s, "sh"]; c.extend(a); self.exec(name, "root", &c).await }
    async fn rooms(&self, name: &str, p: &Plan) -> Result<()> {
        let (u, k) = (user(&p.project, &p.env), self.files_key(&p.project, &p.env)?);
        if !self.files_admin(name, &["list-users"]).await?.split_whitespace().any(|w| w == u) { self.files_admin(name, &["create-user", "-a", &u, "-s", &k, "-r", "user"]).await?; }
        let have = self.files_admin(name, &["list-buckets"]).await?; for n in &p.files { let b = self.bucket(&p.project, &p.env, n)?; if !have.split_whitespace().any(|w| w == b) { self.files_admin(name, &["create-bucket", "--bucket", &b, "--owner", &u]).await?; } } Ok(())
    }
    /// Storage, key and buckets of one environment. Safe to repeat.
    pub async fn ensure_files(&self, p: &Plan) -> Result<()> {
        if p.files.is_empty() { return Ok(()) } self.gateway(PROGRAM, self.file_storage()?.as_ref()).await?; self.rooms(PROGRAM, p).await?; self.join(&net(&p.project, &p.env), PROGRAM, vec!["files".into()]).await
    }
    /// Every quarter of a minute: whatever stopped the program, it comes back.
    pub async fn keep_files(&self) -> Result<()> { if self.state.all_live()?.iter().all(|r| r.plan.files.is_empty()) || self.docker.inspect_container(PROGRAM, None).await.ok().and_then(|i| i.state).and_then(|s| s.running) == Some(true) { return Ok(()) } self.gateway(PROGRAM, self.file_storage()?.as_ref()).await }
    /// The files move first, from wherever they are to the new place; only then the new place counts. Apps keep their names and keys.
    pub async fn set_file_storage(&self, t: Target) -> Result<()> {
        let live: Vec<Release> = self.state.all_live()?.into_iter().filter(|r| !r.plan.files.is_empty()).collect(); const NEXT: &str = "orbit-files-next";
        let r = async { self.gateway(NEXT, Some(&t)).await?; let copy = async || -> Result<()> { for r in &live { self.rooms(NEXT, &r.plan).await?; for n in &r.plan.files { let b = self.bucket(&r.project, &r.env, n)?; self.rclone(&["sync", "--metadata", &format!("a:{b}"), &format!("b:{b}")], NEXT, &[]).await.with_context(|| format!("copying the files of {}/{}", r.project, r.env))?; } } Ok(()) };
            copy().await?; for r in &live { let _ = self.docker.disconnect_network(&net(&r.project, &r.env), NetworkDisconnectRequest { container: PROGRAM.into(), force: Some(true) }).await; } let last = copy().await; if last.is_ok() { self.set(".file-storage", &serde_json::to_string(&t)?)? } for r in &live { self.ensure_files(&r.plan).await? } last }.await;
        self.remove(NEXT).await?; r.map_err(|x: anyhow::Error| x.context("The files stay where they were."))
    }
    async fn rclone(&self, cmd: &[&str], to: &str, binds: &[(String, &str, bool)]) -> Result<String> {
        let mut env = vec![]; for (n, host) in [("A", PROGRAM), ("B", to)] { for (k, v) in [("TYPE", "s3".to_string()), ("PROVIDER", "Other".into()), ("ENDPOINT", format!("http://{host}:{PORT}")), ("ACCESS_KEY_ID", "orbit".into()), ("SECRET_ACCESS_KEY", self.files_root()?)] { env.push((format!("RCLONE_CONFIG_{n}_{k}"), v)) } }
        let env: Vec<(&str, String)> = env.iter().map(|(k, v)| (k.as_str(), v.clone())).collect(); self.once(RCLONE, cmd, &env, binds).await
    }
    pub async fn fill_bucket(&self, p: &Plan, name: &str, from: &Path, replace: bool) -> Result<String> { self.ensure_files(p).await?; let b = self.bucket(&p.project, &p.env, name)?; let n = walk(from)?.len(); self.rclone(&["copy", if replace { "--ignore-times" } else { "--ignore-existing" }, "/in", &format!("a:{b}")], PROGRAM, &[(from.display().to_string(), "/in", true)]).await?; Ok(format!("{n} files brought into {name}; names that existed were {}", if replace { "replaced" } else { "left alone (--replace puts yours in their place)" })) }
    pub fn volume_folder(&self, p: &Plan, n: &str) -> Option<Folder> { p.volumes.contains_key(n).then(|| Folder { name: n.into(), at: format!("{HOST}/orbit.{}.{}.{n}/_data", p.project, p.env).into(), volume: true, far: None }) }

    /// A program that runs once in a container of its own and leaves nothing behind.
    async fn once(&self, image: &str, cmd: &[&str], env: &[(&str, String)], binds: &[(String, &str, bool)]) -> Result<String> {
        self.pull(image).await?; let mut c = Command::new("docker"); c.args(["run", "--rm", "--network", NET, "--memory", "512m", "--log-driver", "none"]); for (k, v) in env { c.args(["-e", k]).env(k, v); } if let Some(m) = crate::backup::trusted() { c.args(["-v", &format!("{0}:{1}:ro", m.source.unwrap_or_default(), m.target.unwrap_or_default())]); } for (from, to, ro) in binds { c.args(["-v", &format!("{from}:{to}{}", if *ro { ":ro" } else { "" })]); }
        let o = c.arg(image).args(cmd).kill_on_drop(true).output().await?; if !o.status.success() { bail!("{}", String::from_utf8_lossy(&o.stderr).trim().chars().rev().take(500).collect::<String>().chars().rev().collect::<String>()) } Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    }

    // ---- backups of folders and files
    pub fn folders(&self, p: &Plan) -> Result<Vec<Folder>> {
        let mut v: Vec<Folder> = p.volumes.iter().filter(|(_, k)| **k == Keep::Data).filter_map(|(n, _)| self.volume_folder(p, n)).collect();
        let away = self.file_storage()?.is_some(); for n in &p.files { let b = self.bucket(&p.project, &p.env, n)?; v.push(Folder { name: n.clone(), at: if away { self.mirror(&b)? } else { format!("{HOST}/orbit.platform.{PROGRAM}/_data/files/{b}").into() }, volume: false, far: away.then_some(b) }) } Ok(v)
    }
    /// What is kept in a storage elsewhere is copied here first and then backed up like any folder; only changes travel.
    pub fn mirror(&self, bucket: &str) -> Result<PathBuf> { Ok(self.routes_dir.parent().context("no state folder")?.canonicalize()?.join("mirror").join(bucket)) }
    async fn fetch(&self, f: &Folder) -> Result<()> {
        let Some(b) = &f.far else { return Ok(()) }; std::fs::create_dir_all(&f.at)?; let v: Value = serde_json::from_str(&self.rclone(&["size", "--json", &format!("a:{b}")], PROGRAM, &[]).await?)?; let more = v["bytes"].as_u64().unwrap_or(0).saturating_sub(walk(&f.at)?.values().map(|x| x.0).sum());
        let o = Command::new("df").args(["--output=avail", "-B1"]).arg(&f.at).output().await?; let free: u64 = String::from_utf8_lossy(&o.stdout).lines().last().and_then(|l| l.trim().parse().ok()).unwrap_or(0);
        if more > free / 2 { bail!("they need {} MB more on this machine's disk for a backup, and only {} MB are free. Turn on versioning at their storage provider, or give this machine more disk", more >> 20, free >> 20) }
        self.rclone(&["sync", "--metadata", &format!("a:{b}"), "/here"], PROGRAM, &[(f.at.display().to_string(), "/here", false)]).await?; Ok(())
    }
    fn repo(&self, r: &Release) -> Result<(Vec<(&'static str, String)>, Vec<(String, &'static str, bool)>, Vec<String>)> {
        let t = self.backup_target()?; let mut o = vec!["--no-cache".to_string(), "-q".into()]; let at = format!("orbit/{}/{}/files", r.project, r.env);
        if let Some(d) = &t.local { let d = format!("{d}/{}.{}/files", r.project, r.env); std::fs::create_dir_all(&d)?; return Ok((vec![("RESTIC_REPOSITORY", "/repo".into()), ("RESTIC_PASSWORD", t.cipher.clone())], vec![(d, "/repo", false)], o)) }
        if t.insecure { o.push("--insecure-tls".into()) } o.extend(["-o".into(), "s3.bucket-lookup=path".into()]);
        Ok((vec![("RESTIC_REPOSITORY", format!("s3:{}/{}/{}{at}", t.url(), t.bucket, t.folder())), ("RESTIC_PASSWORD", t.cipher.clone()), ("AWS_ACCESS_KEY_ID", t.key.clone()), ("AWS_SECRET_ACCESS_KEY", t.secret.clone()), ("AWS_DEFAULT_REGION", t.region.clone())], vec![], o))
    }
    async fn restic(&self, r: &Release, cmd: &[&str], more: &[(String, &str, bool)]) -> Result<String> { let (env, b, o) = self.repo(r)?; let mut b: Vec<(String, &str, bool)> = b; b.extend(more.iter().cloned()); let mut c: Vec<&str> = o.iter().map(String::as_str).collect(); c.extend(cmd); self.once(RESTIC, &c, &env, &b).await }
    /// One at a time per environment. The hourly save and a person's `put-files` right after a first deploy both found no store and made it at the same moment, which left one nobody can read.
    fn turn(&self, r: &Release) -> Arc<tokio::sync::Mutex<()>> {
        static TURNS: Mutex<Option<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);
        TURNS.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_default().entry(format!("{}/{}", r.project, r.env)).or_default().clone()
    }
    async fn open_store(&self, r: &Release) -> Result<()> {
        let Err(why) = self.restic(r, &["cat", "config"], &[]).await else { return Ok(()) }; let t = self.backup_target()?;
        // a store that was never finished (a power cut while it was made) holds no save: it is put aside and made anew
        if let Some(d) = &t.local && let at = PathBuf::from(format!("{d}/{}.{}/files", r.project, r.env)) && at.join("keys").is_dir() && std::fs::read_dir(at.join("snapshots")).map_or(true, |mut l| l.next().is_none()) {
            eprintln!("{}/{}: its store for files was never finished ({why:#}); a new one is made", r.project, r.env); std::fs::rename(&at, at.with_file_name(format!("files-unfinished-{}", jiff::Timestamp::now().as_second())))?
        }
        self.restic(r, &["init"], &[]).await.context("the backup storage took no files")?; Ok(())
    }
    pub async fn save_folder(&self, r: &Release, f: &Folder) -> Result<()> {
        let turn = self.turn(r); let _mine = turn.lock().await;
        let out = async { self.fetch(f).await?; if !f.at.is_dir() { return Ok(()) } self.open_store(r).await?;
            let (still, mut binds) = (Still::of(f, &self.routes_dir)?, vec![(f.at.display().to_string(), "/data".to_string(), true)]); let mut cmd: Vec<String> = ["backup", "--host", "orbit", "--tag", &f.name, "/data"].map(str::to_string).to_vec();
            for k in &still.files { binds.push((still.at.join(k).display().to_string(), format!("/data/{k}"), true)); for x in ["-wal", "-shm", "-journal"] { cmd.push(format!("--exclude=/data/{k}{x}")) } }
            self.restic(r, &cmd.iter().map(String::as_str).collect::<Vec<_>>(), &binds.iter().map(|(a, b, c)| (a.clone(), b.as_str(), *c)).collect::<Vec<_>>()).await?; Ok::<_, anyhow::Error>(()) }.await;
        self.state.note_backup(&r.project, &r.env, &format!("files:{}", f.name), out.is_ok(), &out.as_ref().err().map(|x| format!("{x:#}")).unwrap_or_default())?; out
    }
    pub async fn thin_folders(&self, r: &Release) -> Result<()> { let turn = self.turn(r); let _mine = turn.lock().await; let o = self.restic(r, &["forget", "--group-by", "tags", "--keep-within-hourly", "2d", "--keep-within-daily", "14d", "--prune"], &[]).await; self.state.note_backup(&r.project, &r.env, "thinned", o.is_ok(), "")?; o.map(|_| ()) }
    /// (moment, id), oldest first
    async fn saves_of(&self, r: &Release, name: &str) -> Result<Vec<(jiff::Timestamp, String)>> { let v: Value = serde_json::from_str(&self.restic(r, &["snapshots", "--json", "--tag", name], &[]).await?)?; let mut l: Vec<_> = v.as_array().into_iter().flatten().filter_map(|s| Some((s["time"].as_str()?.parse().ok()?, s["id"].as_str()?.to_string()))).collect(); l.sort(); Ok(l) }
    fn beside(&self, r: &Release, name: &str) -> Result<PathBuf> { Ok(self.routes_dir.parent().context("no state folder")?.canonicalize()?.join("restored").join(format!("{}.{}.{name}", r.project, r.env))) }
    fn folder(&self, r: &Release, name: &str) -> Result<Folder> { self.folders(&r.plan)?.into_iter().find(|f| f.name == name).with_context(|| format!("{}/{} has no backed-up folder or files called `{name}`", r.project, r.env)) }
    /// Puts the files as they were beside the live ones and compares. Nothing live changes.
    pub async fn open_files(&self, r: &Release, name: &str, at: &str) -> Result<Value> {
        self.folder(r, name)?; let when: jiff::Timestamp = at.parse().context("write the moment in UTC like 2026-12-26T13:05:00Z")?; let l = self.saves_of(r, name).await?; let (t, id) = l.iter().rev().find(|(t, _)| *t <= when).with_context(|| format!("there is no copy that old; the oldest is of {}", l.first().map(|x| x.0.to_string()).unwrap_or("never".into())))?;
        let d = self.beside(r, name)?; let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d)?; self.restic(r, &["restore", id, "--target", "/out"], &[(d.display().to_string(), "/out", false)]).await?;
        self.fetch(&self.folder(r, name)?).await?; let mut v = self.compare_files(r, name)?; v["copy_is_of"] = json!(t.to_string()); v["next"] = json!("nothing live has changed. Choose an action with the same `files`: return_missing_rows puts back files that are gone and touches nothing else; switch makes all files as they were then; discard deletes the copy"); Ok(v)
    }
    fn compare_files(&self, r: &Release, name: &str) -> Result<Value> { let (then, now) = (walk(&self.beside(r, name)?.join("data"))?, walk(&self.folder(r, name)?.at)?); let few = |v: Vec<&String>| json!({"count": v.len(), "first": v.into_iter().take(20).collect::<Vec<_>>()});
        Ok(json!({"files_then": then.len(), "files_now": now.len(), "gone_since": few(then.keys().filter(|k| !now.contains_key(*k)).collect()), "new_since": few(now.keys().filter(|k| !then.contains_key(*k)).collect()), "changed_since": few(then.iter().filter(|(k, v)| now.get(*k).is_some_and(|n| n != *v)).map(|x| x.0).collect())})) }
    pub fn files_open(&self, r: &Release, name: &str) -> Result<bool> { Ok(self.beside(r, name)?.is_dir()) }
    pub fn discard_files(&self, r: &Release, name: &str) -> Result<String> { std::fs::remove_dir_all(self.beside(r, name)?)?; Ok("the copy is gone; the live files were not touched".into()) }
    pub async fn put_back(&self, r: &Release, name: &str, all: bool) -> Result<String> {
        let f = self.folder(r, name)?; let from = self.beside(r, name)?.join("data"); self.fetch(&f).await?; let (then, now) = (walk(&from)?, walk(&f.at)?); if all { self.save_folder(r, &f).await.context("a last copy of the present files is needed first; nothing was changed")? }
        let bring: Vec<&String> = then.iter().filter(|(k, v)| match now.get(*k) { None => true, Some(n) => all && n != *v }).map(|x| x.0).collect();
        // an app that writes itself must not hold files open while they are replaced
        let users: Vec<String> = if all && f.volume { self.users_of(r, name) } else { vec![] }; for c in &users { self.stop(c).await? }
        let mut out = self.replace(&f, &from, &bring, &then, &now, all).await;
        if let (Some(b), Ok(_)) = (&f.far, &out) && let Err(x) = self.rclone(&[if all { "sync" } else { "copy" }, "--metadata", "/here", &format!("a:{b}")], PROGRAM, &[(f.at.display().to_string(), "/here", true)]).await { out = Err(x) } for c in &users { self.docker.start_container(c, None).await?; } let away = out?;
        Ok(format!("{} files put back{}. The copy is still open; use `discard` when it is no longer needed", bring.len(), if all { format!(", {away} newer ones taken away (they are in the last backup)") } else { String::new() }))
    }
    async fn replace(&self, f: &Folder, from: &Path, bring: &[&String], then: &BTreeMap<String, (u64, i64)>, now: &BTreeMap<String, (u64, i64)>, all: bool) -> Result<usize> {
        // `cp -a` keeps owner, rights and the notes the storage program attaches to a file
        for some in bring.chunks(200) { let o = Command::new("cp").args(["-a", "--parents", "--"]).args(some).arg(&f.at).current_dir(&from).output().await?; if !o.status.success() { bail!("copying stopped: {}", String::from_utf8_lossy(&o.stderr).trim().chars().take(300).collect::<String>()) } }
        let mut away = 0; if all { for k in now.keys().filter(|k| !then.contains_key(*k)) { match std::fs::remove_file(f.at.join(k)) { Ok(()) => away += 1, Err(x) if x.kind() == std::io::ErrorKind::NotFound => {} Err(x) => return Err(x.into()) } } } Ok(away)
    }
    /// After a lost machine: the newest copy of every folder.
    pub async fn bring_folders(&self, r: &Release) -> Result<usize> { let mut n = 0; for f in self.folders(&r.plan)?.into_iter().filter(|f| f.far.is_none()) { if self.state.last_backup(&r.project, &r.env, &format!("files:{}", f.name), true)?.is_some() && let Some((_, id)) = self.saves_of(r, &f.name).await?.pop() { std::fs::create_dir_all(&f.at)?; self.restic(r, &["restore", &format!("{id}:/data"), "--target", "/out"], &[(f.at.display().to_string(), "/out", false)]).await?; n += 1 } } Ok(n) }
    /// For status.
    pub fn folder_state(&self, r: &Release, trouble: &mut Vec<String>) -> Result<Value> {
        let mut m = serde_json::Map::new(); for f in self.folders(&r.plan)? { let k = format!("files:{}", f.name); let ok = self.state.last_backup(&r.project, &r.env, &k, true)?; let bad = self.state.last_backup(&r.project, &r.env, &k, false)?;
            if let Some((t, why)) = &bad && ok.as_ref().is_none_or(|o| o.0 < *t) { trouble.push(format!("the files in {} were not backed up: {}", f.name, why.chars().take(200).collect::<String>())) } m.insert(f.name.clone(), json!({"last_backup": ok.map(|x| x.0)})); } Ok(Value::Object(m))
    }
    pub async fn due_folders(&self) -> Result<()> {
        for r in self.state.all_live()?.into_iter().filter(|r| r.plan.backups) { let l = self.folders(&r.plan)?; if l.is_empty() { continue } let old = |k: &str, s: i64| -> Result<bool> { Ok(self.state.age(&r.project, &r.env, k, true)?.is_none_or(|a| a > s) && self.state.age(&r.project, &r.env, k, false)?.is_none_or(|a| a > 600)) };
            for f in &l { if old(&format!("files:{}", f.name), 3500)? { let _ = self.save_folder(&r, f).await; } } if self.state.age(&r.project, &r.env, "thinned", true)?.is_none() { self.state.note_backup(&r.project, &r.env, "thinned", true, "first")? } else if old("thinned", 23 * 3600)? { self.thin_folders(&r).await? } } Ok(())
    }
}
/// Database files (SQLite) an app may be writing to right now: each is copied as one consistent moment, and that copy is what gets stored.
struct Still { at: PathBuf, files: Vec<String> }
impl Still {
    fn of(f: &Folder, routes: &Path) -> Result<Still> {
        let mut s = Still { at: routes.parent().context("no state folder")?.canonicalize()?.join(format!("tmp-{}", &crate::secrets::random()[..12])), files: vec![] }; if !f.volume { return Ok(s) }
        for k in walk(&f.at)?.into_keys() { let from = f.at.join(&k); let mut head = [0u8; 16]; if std::fs::File::open(&from).and_then(|mut x| std::io::Read::read_exact(&mut x, &mut head)).is_err() || &head != b"SQLite format 3\0" { continue }
            let to = s.at.join(&k); std::fs::create_dir_all(to.parent().context("no folder")?)?; let c = rusqlite::Connection::open_with_flags(&from, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?; c.busy_timeout(Duration::from_secs(20))?; c.execute("VACUUM INTO ?1", [to.to_string_lossy()]).with_context(|| format!("the database file {k} could not be copied"))?;
            let m = std::fs::metadata(&from)?; std::os::unix::fs::chown(&to, Some(m.uid()), Some(m.gid()))?; std::fs::set_permissions(&to, m.permissions())?; std::fs::File::open(&to)?.set_modified(m.modified()?)?; s.files.push(k) } Ok(s)
    }
}
impl Drop for Still { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.at); } }
/// path -> size and time of the last change; good enough to say what differs without reading everything
fn walk(at: &Path) -> Result<BTreeMap<String, (u64, i64)>> {
    let mut out = BTreeMap::new(); let mut todo = vec![at.to_path_buf()]; while let Some(d) = todo.pop() { let l = match std::fs::read_dir(&d) { Ok(l) => l, Err(x) if x.kind() == std::io::ErrorKind::NotFound => continue, Err(x) => return Err(x.into()) };
        for f in l { let f = f?; let t = f.file_type()?; if t.is_dir() { if f.file_name() != ".sgwtmp" { todo.push(f.path()) } } else { let m = f.metadata()?; out.insert(f.path().strip_prefix(at)?.to_string_lossy().into_owned(), (m.size(), m.mtime())); } } } Ok(out)
}

#[cfg(test)]
mod tests { use super::*; #[test] fn walking() { let d = std::env::temp_dir().join(format!("orbit-walk-{}", crate::secrets::random())); std::fs::create_dir_all(d.join("a/.sgwtmp")).unwrap(); std::fs::write(d.join("a/x"), "1").unwrap(); std::fs::write(d.join("a/.sgwtmp/part"), "1").unwrap(); let w = walk(&d).unwrap(); assert_eq!(w.keys().collect::<Vec<_>>(), ["a/x"]); assert!(walk(&d.join("none")).unwrap().is_empty()); std::fs::remove_dir_all(d).unwrap() } }
