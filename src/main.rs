mod address;
mod alerts;
mod backup;
mod boards;
mod database;
mod draw;
mod engine;
mod events;
mod files;
mod image;
mod jobs;
mod mcp;
mod monitor;
mod numbers;
mod rescue;
mod serve;
mod setup;
mod people;
mod secrets;
mod settings;
mod spec;
mod state;
mod web;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::{path::PathBuf, sync::Arc};

#[derive(Parser)]
#[command(version, about = "Runs projects on one server, operated by agents")]
struct Cli { #[arg(long, default_value = "/var/lib/orbit", global = true)] dir: PathBuf, #[command(subcommand)] cmd: Cmd }
#[derive(Subcommand)]
enum Cmd {
    /// Check an orbit.yaml without touching the server
    Check { file: PathBuf, env: String },
    /// Deploy a version directly on the server
    Deploy { file: PathBuf, env: String, version: String },
    /// Bring existing data into an environment before its first deploy; a `pg_dump -Fc` file on standard input
    ImportData { file: PathBuf, env: String },
    /// Put an earlier release back
    Rollback { release: i64 },
    /// Set a secret from standard input, or let the server make one up
    Secret { project: String, env: String, name: String, #[arg(long)] generate: bool },
    /// Where backups go: JSON on standard input {"endpoint","bucket","region","key","secret"}
    BackupTarget,
    /// Make the key that can build this server again, and print it once. Keep it anywhere but here:
    /// ssh <server> orbit recovery-key > orbit-recovery-key.txt
    RecoveryKey { #[arg(long)] replace: bool },
    /// Build a lost server again on this empty one: JSON on standard input {"target": {..}, "recovery_key": ".."}. The lost one must be off
    Rebuild,
    /// Delete the database files of an environment that was removed, for good. Its backups stay in the storage until they expire
    DeleteData { project: String, env: String, #[arg(long, help = "type project/environment again")] really: String },
    /// What is live
    Status,
    /// The always-running service
    Serve { #[arg(long)] without_monitoring: bool, /** run the web proxy on ports 80 and 443 */ #[arg(long)] public: bool },
    /// Install Orbit on this machine; safe to repeat
    Setup { #[arg(long)] check: bool, /** this machine is used for other things too: change nothing but Docker and Orbit */ #[arg(long)] shared: bool,
        /** the account of the person whose computer this is */ #[arg(long)] owner: Option<String>, /** how visitors get here; found out by itself when left out */ #[arg(long, value_enum)] reach: Option<address::Reach>, /** return to the version before the last upgrade */ #[arg(long)] back: bool },
    /// Let an agent in, with its public key on standard input
    AgentKey { name: String, #[arg(long, value_enum, default_value = "investigate")] role: serve::Role },
    /// Shut an agent out
    RemoveAgent { name: String },
    /// Who has a key
    Agents,
    /// What an agent's key leads to; started by SSH
    #[command(hide = true)] Gate { #[arg(long, value_enum)] role: serve::Role, #[arg(long)] name: String },
    /// Certificates from the test authority, which browsers do not trust, for trying things out
    TestCertificates,
    /// Where alert messages go: JSON on standard input, {"type":"telegram","settings":{"bottoken":"..","chatid":".."}} or email, webhook
    NotifyTarget,
    /// An address that expects a call every minute and warns people when it stays away; on standard input
    Heartbeat,
    /// The public address of the dashboards
    DashboardsDomain { domain: String },
    /// A link that lets one person sign in to Orbit's own pages and to private pages; good once, for 3 days
    Invite { name: String, #[arg(long)] owner: bool, #[arg(long)] lost_device: bool },
    /// Agent tools over standard input and output; started by SSH, talks to the service
    Mcp { #[arg(long, value_enum, default_value = "investigate")] role: serve::Role, #[arg(long, default_value = "unknown")] name: String },
    /// Make the server match what is recorded as live
    Recover,
}

fn plan(file: &PathBuf, env: &str) -> Result<spec::Plan> {
    let t = std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    spec::File::parse(&t)?.plan(env).map_err(|e| anyhow::anyhow!("orbit.yaml was refused, nothing changed:\n- {}", e.join("\n- ")))
}

fn typed() -> Result<String> { let mut s = String::new(); std::io::Read::read_to_string(&mut std::io::Read::take(std::io::stdin(), 64 * 1024), &mut s)?; Ok(s.trim_end_matches(['\n', '\r']).to_string()) }
fn server_setting(e: &engine::Engine, name: &str, v: &str) -> Result<()> { e.state.put_secret(".server", ".server", name, &e.vault.seal(v)?) }

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Cmd::Check { file, env } = &cli.cmd { println!("{}", serde_json::to_string_pretty(&plan(file, env)?)?); return Ok(()) }
    let socket = cli.dir.join("orbit.sock");
    if let Cmd::Mcp { role, name } = cli.cmd { return mcp::run(socket, role, name).await }
    match &cli.cmd {
        Cmd::Gate { role, name } => return mcp::gate(cli.dir.clone(), socket, *role, name.clone()).await,
        Cmd::Setup { back: true, .. } => return setup::back(),
        Cmd::Setup { check, shared, owner, reach, .. } => return setup::run(*check, *shared, owner.clone(), *reach),
        Cmd::AgentKey { name, role } => { setup::agent_key(name, *role, &typed()?)?; println!("{name} can connect as {}@<this server>", setup::AGENT_USER); return Ok(()) }
        Cmd::RecoveryKey { replace } => { println!("{}", rescue::new_key(&cli.dir, *replace)?); eprintln!("this key was shown once and is not kept here; without it and the storage's access key a lost server cannot be rebuilt"); return Ok(()) }
        Cmd::RemoveAgent { name } => { setup::remove_key(name)?; println!("{name} is shut out, open connections included"); return Ok(()) }
        Cmd::Agents => { for (n, r) in setup::agents()? { println!("{n} {r}") } return Ok(()) } _ => {}
    }
    // SAFETY: only sets the mode of files made from here on; no other thread makes files yet
    unsafe { libc::umask(0o077); }
    let unit = |a: &str| std::process::Command::new("systemctl").args([a, "orbit"]).status().is_ok_and(|s| s.success());
    if matches!(cli.cmd, Cmd::Rebuild) {
        let input = typed()?; rescue::check(&cli.dir)?; unit("stop");
        if let Err(x) = rescue::fetch(&cli.dir, &input).await { if !cli.dir.join("rebuilding").exists() { unit("start"); } return Err(x.context("the rebuild did not go through")) } println!("records are back")
    }
    let routes_dir = cli.dir.join("routes"); std::fs::create_dir_all(&routes_dir)?;
    let vault = secrets::Vault::open(&cli.dir)?; let state = Arc::new(state::State::open(&cli.dir.join("orbit.db"))?);
    let e = engine::Engine { docker: bollard::Docker::connect_with_local_defaults()?, state: state.clone(), routes_dir, vault };
    let e = Arc::new(e); let run = async |rel: i64, p: &str, env: &str, what: &str| -> Result<()> {
        let job = state.start_job(p, env, what, "command line")?; let out = e.deploy(job, rel).await;
        state.end_job(job, out.is_ok(), &match &out { Ok(s) => s.clone(), Err(x) => format!("{x:#}") })?;
        for s in state.job(job)?.map(|j| j.steps).unwrap_or_default() { println!("  {s}") }
        println!("{}", out?); Ok(())
    };
    match cli.cmd {
        Cmd::Check { .. } | Cmd::Mcp { .. } | Cmd::Gate { .. } | Cmd::Setup { .. } | Cmd::AgentKey { .. } | Cmd::RemoveAgent { .. } | Cmd::Agents | Cmd::RecoveryKey { .. } => unreachable!(),
        Cmd::Rebuild => { for s in rescue::rebuild(&e).await? { println!("{s}") } drop(e); if !unit("start") { bail!("Orbit did not start: journalctl -u orbit") } println!("Orbit is starting every project; follow it with status. Check that DNS leads to this server. Measurements and stored logs of the lost server are gone") },
        Cmd::Serve { without_monitoring, public } => serve::run(e.clone(), socket, !without_monitoring, public).await?,
        Cmd::TestCertificates => { server_setting(&e, ".staging", "yes")?; println!("used from the next start of Orbit") }
        Cmd::NotifyTarget => { let v: serde_json::Value = serde_json::from_str(&typed()?).context("this is not JSON")?; if !v["type"].is_string() || !v["settings"].is_object() { bail!("expected type and settings") } server_setting(&e, ".notify", &v.to_string())?; println!("alert messages go there within a minute") }
        Cmd::Heartbeat => { let u = typed()?; if !u.starts_with("https://") || u.contains(['"', '\\', '\n', ' ']) { bail!("expected an https address") } server_setting(&e, ".heartbeat", &u)?; println!("set") }
        Cmd::DashboardsDomain { domain } => { if domain.is_empty() || !domain.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-".contains(c)) { bail!("that is not a domain") } if let Some(o) = state.domain_owner(&domain, "", "")? { bail!("{domain} belongs to {o}") } server_setting(&e, ".dashboards", &domain)?; println!("dashboards open at https://{domain} within a minute") }
        Cmd::Invite { name, owner, lost_device } => { e.find_reach().await?; for _ in 0..60 { if e.home()?.is_some() { break } tokio::time::sleep(std::time::Duration::from_secs(1)).await } let v = people::people(&e, serde_json::from_value(serde_json::json!({"action": "invite", "name": name, "lost_device": lost_device, "role": owner.then_some("owner")}))?)?; println!("{}", v["link"].as_str().unwrap_or_default()) }
        Cmd::Deploy { file, env, version } => {
            e.find_reach().await?; let mut p = plan(&file, &env)?; e.give_address(&mut p)?; let bad = e.refusals(&p)?; if !bad.is_empty() { bail!("refused, nothing changed:\n- {}", bad.join("\n- ")) }
            let images = e.images(&p, &version).await?; let id = state.add_release(&p, &images, &version)?; run(id, &p.project, &p.env, "deploy").await?;
        }
        Cmd::ImportData { file, env } => {
            let p = plan(&file, &env)?; let job = state.start_job(&p.project, &p.env, "import data", "command line")?; let out = e.import(&p, tokio::io::stdin()).await;
            state.end_job(job, out.is_ok(), &match &out { Ok(c) => format!("{} tables, {} rows", c.len(), c.values().sum::<i64>()), Err(x) => format!("{x:#}") })?; for (t, n) in out? { println!("{t} {n}") }
        }
        Cmd::Rollback { release } => {
            let r = state.release(release)?.context("no such release")?; let bad = e.refusals(&r.plan)?; if !bad.is_empty() { bail!("refused, nothing changed:\n- {}", bad.join("\n- ")) }
            let id = state.add_release(&r.plan, &r.images, &r.version)?; run(id, &r.project, &r.env, "rollback").await?;
        }
        Cmd::Secret { project, env, name, generate } => {
            let v = if generate { secrets::random() } else { let mut s = String::new(); std::io::Read::read_to_string(&mut std::io::Read::take(std::io::stdin(), 64 * 1024), &mut s)?; s.strip_suffix('\n').map(str::to_string).unwrap_or(s) };
            if v.is_empty() { bail!("the value is empty; nothing changed") } if v.contains('\0') { bail!("the value holds a zero byte; nothing changed") }
            if name.starts_with('.') { bail!("this name is reserved") }
            state.put_secret(&project, &env, &name, &e.vault.seal(&v)?)?; println!("{name} is set for {project}/{env}. Running services get it on their next deploy");
        }
        Cmd::BackupTarget => {
            let mut t: backup::Target = serde_json::from_reader(std::io::Read::take(std::io::stdin(), 64 * 1024)).context("the target is not the expected JSON")?;
            if !t.prefix.chars().all(|c| c.is_ascii_alphanumeric() || "-_/".contains(c)) || t.prefix.starts_with('/') || t.prefix.ends_with('/') || t.prefix.contains("//") { bail!("prefix: a plain folder name such as orbit-main") }
            t.local = None; e.set_backup_target(t)?; e.move_backups().await?; println!("backup storage is set, and a first copy of every project is on its way there");
        }
        Cmd::DeleteData { project, env, really } => {
            if really != format!("{project}/{env}") { bail!("--really must repeat {project}/{env}; nothing was deleted") }
            let v = state.kept_data()?.into_iter().find(|(p, n, _)| *p == project && *n == env).map(|x| x.2).with_context(|| format!("{project}/{env} is not a removed environment with data; nothing was deleted"))?;
            e.docker.remove_volume(&v, None::<bollard::query_parameters::RemoveVolumeOptions>).await?; state.forget_volume(&project, &env)?; println!("deleted")
        }
        Cmd::Status => for r in state.all_live()? { println!("{}/{} release {} version {} since {}", r.project, r.env, r.id, r.version, r.created); for h in state.history(&r.project, &r.env, 5)? { println!("   {} {} {}", h.id, h.version, h.status) } },
        Cmd::Recover => for s in e.recover().await? { println!("{s}") },
    }
    Ok(())
}
