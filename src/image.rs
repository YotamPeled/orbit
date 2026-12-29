//! Images sent straight from a developer's machine: `docker save shop:v5 | ssh orbit-agent@server send-image`.
//! No registry is involved. The archive is looked at before Docker may load it.
use crate::{engine::Engine, files::Folder, serve::{Wait, in_background, wait}};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::{Path, PathBuf}, sync::Arc};
use tokio::{io::AsyncWriteExt, process::Command};

const LARGEST: u64 = 8 << 30;
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Load { file: String }

/// Runs as the agent's account: stores standard input and names the file. Leaves a quarter of the free disk alone.
pub async fn receive(dir: &Path) -> Result<PathBuf> {
    let f = dir.join("incoming").join(format!("{}.tar", crate::secrets::random())); let mut out = tokio::fs::OpenOptions::new().write(true).create_new(true).mode(0o640).open(&f).await.context("the server is not ready to take images")?;
    let free = Command::new("df").args(["--output=avail", "-B1"]).arg(dir).output().await?; let free: u64 = String::from_utf8_lossy(&free.stdout).lines().nth(1).and_then(|l| l.trim().parse().ok()).context("free disk space is unknown")?;
    // the archive is stored once and unpacked once
    let most = LARGEST.min(free * 3 / 8); let n = tokio::io::copy(&mut tokio::io::AsyncReadExt::take(tokio::io::stdin(), most + 1), &mut out).await; out.flush().await?;
    match n { Ok(n) if n > most => { let _ = tokio::fs::remove_file(&f).await; bail!("this is larger than the {} MB this server can take now", most >> 20) } Ok(0) => { let _ = tokio::fs::remove_file(&f).await; bail!("nothing arrived") } Ok(_) => Ok(f), Err(x) => { let _ = tokio::fs::remove_file(&f).await; Err(x.into()) } }
}
/// Names in the archive, or why it is refused. Orbit's own programs and official names cannot be replaced.
fn allowed(manifest: &str) -> Result<Vec<String>> {
    let v: Value = serde_json::from_str(manifest).context("this is not a `docker save` archive")?; let tags: Vec<String> = v.as_array().into_iter().flatten().flat_map(|i| i["RepoTags"].as_array().into_iter().flatten()).filter_map(|t| t.as_str().map(str::to_string)).collect();
    if tags.is_empty() { bail!("the archive names no image; save it as NAME:VERSION, not by its id") }
    for t in &tags { let (n, ver) = t.rsplit_once(':').filter(|(_, v)| !v.contains('/')).unwrap_or((t, "")); if ver == "latest" || ver.is_empty() { bail!("`{t}`: give it a version other than latest, such as the commit") }
        if n.starts_with("orbit-") || ["postgres", "traefik"].contains(&n) || ["victoriametrics/", "grafana/", "cloudflare/", "versity/", "restic/", "rclone/"].iter().any(|x| n.starts_with(x)) { bail!("`{t}` is a name Orbit itself relies on; choose another") } }
    Ok(tags)
}
pub async fn load(e: &Engine, a: Load) -> Result<Value> {
    let dir = e.routes_dir.parent().context("no state folder")?.join("incoming"); if a.file.contains('/') || !a.file.ends_with(".tar") { bail!("this is not an incoming image") } let f = dir.join(&a.file);
    let r = async {
        let o = Command::new("tar").args(["-xOf"]).arg(&f).arg("manifest.json").output().await?; if !o.status.success() { bail!("this is not a complete `docker save` archive; nothing was loaded") }
        let tags = allowed(&String::from_utf8_lossy(&o.stdout))?;
        let o = Command::new("docker").args(["load", "-q", "-i"]).arg(&f).output().await?; if !o.status.success() { bail!("Docker refused the image: {}", String::from_utf8_lossy(&o.stderr).trim()) }
        Ok(json!({"received": tags, "next": "deploy with the part after the colon as `version`; orbit.yaml holds the part before it"}))
    }.await; let _ = tokio::fs::remove_file(&f).await; r
}

fn incoming(e: &Engine, f: &str) -> Result<PathBuf> { if f.contains('/') || !f.ends_with(".tar") { bail!("this is not an incoming file") } Ok(e.routes_dir.parent().context("no state folder")?.join("incoming").join(f)) }
/// Unpacks what an agent sent into a folder of its own; nothing in it can point outside.
// folders the archive does not list by name are made open, or an app under a normal user could not read its own files
async fn unpacked(e: &Engine, f: &Path) -> Result<PathBuf> { let d = e.routes_dir.parent().context("no state folder")?.canonicalize()?.join(format!("tmp-{}", &crate::secrets::random()[..12])); std::fs::create_dir(&d)?; let o = Command::new("sh").args(["-c", "umask 022; exec tar --no-same-owner -pxf \"$@\"", "tar"]).arg(f).arg("-C").arg(&d).output().await?; if !o.status.success() { let _ = std::fs::remove_dir_all(&d); bail!("the archive did not arrive whole; nothing was changed") } Ok(d) }

#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Build { file: String, name: String, dockerfile: String }
/// The project's folder comes here and becomes an image on the machine that will run it: right chip, no Docker needed elsewhere.
pub async fn build(e: &Arc<Engine>, a: Build, by: &str) -> Result<Value> {
    let f = incoming(e, &a.file)?; allowed(&json!([{"RepoTags": [a.name]}]).to_string())?; if !a.name.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:".contains(c)) || a.name.starts_with('-') || a.dockerfile.starts_with(['-', '/']) || a.dockerfile.contains("..") { bail!("that is not a name") }
    let short: String = a.name.rsplit('/').next().unwrap_or_default().split(':').next().unwrap_or_default().into(); let job = e.state.start_job(&short, ".build", &format!("build {}", a.name), by)?; let e2 = e.clone();
    in_background(e, job, async move {
        let d = unpacked(&e2, &f).await?; let r = async {
            if !d.join(&a.dockerfile).is_file() { bail!("there is no {} in what was sent. Orbit's skill `orbit-prepare` says how to write one", a.dockerfile) }
            let o = Command::new("nice").args(["docker", "build", "--progress=plain", "-t", &a.name, "-f"]).arg(d.join(&a.dockerfile)).arg(&d).kill_on_drop(true).output().await?; let t = String::from_utf8_lossy(&o.stderr).into_owned() + &String::from_utf8_lossy(&o.stdout);
            if !o.status.success() { bail!("the build failed. The end of its output:\n{}", t.chars().rev().take(4000).collect::<String>().chars().rev().collect::<String>()) } let _ = Command::new("docker").args(["builder", "prune", "-f", "--reserved-space", "3GB"]).output().await;
            Ok(format!("{} is built and stays on this machine; deploy with the part after the colon as version", a.name)) }.await; let _ = std::fs::remove_dir_all(&d); r });
    wait(e, Wait { job, seconds: Some(40) }).await
}
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Import { file: String, environment: String }
/// An archive with orbit.yaml and `dump`, made with `pg_dump -Fc`.
pub async fn import(e: &Arc<Engine>, a: Import, by: &str) -> Result<Value> {
    let d = unpacked(e, &incoming(e, &a.file)?).await?; let r = async { let p = crate::spec::File::parse(&std::fs::read_to_string(d.join("orbit.yaml")).context("orbit.yaml is missing")?)?.plan(&a.environment).map_err(|b| anyhow::anyhow!("orbit.yaml was refused:\n- {}", b.join("\n- ")))?; let f = tokio::fs::File::open(d.join("dump")).await.context("the dump is missing")?; Ok::<_, anyhow::Error>((e.state.start_job(&p.project, &p.env, "import data", by)?, p, f)) }.await;
    let (job, p, f) = match r { Ok(x) => x, Err(x) => { let _ = std::fs::remove_dir_all(&d); return Err(x) } }; let e2 = e.clone();
    in_background(e, job, async move { let r = e2.import(&p, f).await; let _ = std::fs::remove_dir_all(&d); r.map(|c| json!({"rows_per_table": c, "next": "compare these with the source, then deploy"}).to_string()) }); wait(e, Wait { job, seconds: Some(40) }).await
}
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Put { file: String, project: String, environment: String, name: String, #[serde(default)] replace: bool }
/// Files a project already has, into its file storage or one of its data folders. Existing ones with the same name stay, unless asked otherwise.
pub async fn put_files(e: &Arc<Engine>, a: Put, by: &str) -> Result<Value> {
    let r = e.state.live(&a.project, &a.environment)?.with_context(|| format!("nothing is live for {}/{}; deploy first, then bring the files", a.project, a.environment))?; let f = incoming(e, &a.file)?; let stored = r.plan.files.contains(&a.name); let to: Option<Folder> = e.volume_folder(&r.plan, &a.name); if !stored && to.is_none() { bail!("orbit.yaml has no files or volume called `{}`", a.name) }
    let d = unpacked(e, &f).await?; let job = match e.state.start_job(&a.project, &a.environment, &format!("bring files into {}", a.name), by) { Ok(j) => j, Err(x) => { let _ = std::fs::remove_dir_all(&d); return Err(x) } }; let e2 = e.clone();
    in_background(e, job, async move { let r = match to { Some(t) if !stored => if a.replace { e2.fill_replacing(&r, &t, &d).await } else { t.fill(&d) }, _ => e2.fill_bucket(&r.plan, &a.name, &d, a.replace).await }; let _ = std::fs::remove_dir_all(&d); r }); wait(e, Wait { job, seconds: Some(40) }).await
}

#[cfg(test)]
mod tests {
    #[test] fn only_versioned_foreign_names() {
        let m = |t: &str| super::allowed(&format!("[{{\"RepoTags\":[\"{t}\"]}}]")).is_ok();
        assert!(m("shop:v5") && m("ghcr.io/me/shop:abc123") && m("localhost:5000/shop:1")); for t in ["shop:latest", "orbit-postgres:17-1", "traefik:v3.8.3", "grafana/grafana:13.4.1", "localhost:5000/shop"] { assert!(!m(t), "{t}") } assert!(super::allowed("[{\"RepoTags\":null}]").is_err() && super::allowed("x").is_err());
    }
}
