//! What a person decides about their machine: where alerts go, the domain, storage. Each setting is one small form that
//! is tried out before it is kept. The form is the same on the settings page and behind a one-time link from an agent,
//! so a secret goes from the person's browser to this machine and never through a conversation.
use crate::{address::{self, Reach}, backup::Target, engine::Engine, monitor::secs, people::{Rank, sealed}, state::State};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{OptionalExtension, params};
use webauthn_rs::prelude::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const GOOD: i64 = 86400;
pub const HERE: &str = "this machine's disk";
pub const TABLES: &str = "CREATE TABLE IF NOT EXISTS links(token TEXT PRIMARY KEY, what TEXT NOT NULL, until INTEGER NOT NULL);";
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)] #[serde(rename_all = "snake_case")] pub enum What { Telegram, Email, Webhook, Domain, BackupStorage, FileStorage, Secret, RecoveryFile }
#[derive(Debug, Clone, Serialize, Deserialize)] pub struct Wish { pub what: What, #[serde(default)] pub project: String, #[serde(default)] pub env: String, #[serde(default)] pub names: Vec<String>, #[serde(default)] pub why: String, pub by: String }
/// name, label, what helps to fill it in, hidden while typing, may stay empty
pub struct Field { pub name: String, pub label: String, pub hint: String, pub hidden: bool, pub optional: bool }
pub type Given = BTreeMap<String, String>;

impl State {
    pub fn ask(&self, w: &Wish) -> Result<String> { let t = crate::secrets::random(); let db = self.db(); db.execute("DELETE FROM links WHERE until<?1", [secs()])?; db.execute("INSERT INTO links VALUES(?1,?2,?3)", params![sealed(&t), serde_json::to_string(w)?, secs() + GOOD])?; Ok(t) }
    pub fn asked(&self, t: &str) -> Result<Option<Wish>> { self.db().query_row("SELECT what FROM links WHERE token=?1 AND until>?2", params![sealed(t), secs()], |r| r.get::<_, String>(0)).optional()?.map(|s| Ok(serde_json::from_str(&s)?)).transpose() }
    pub fn answered(&self, t: &str) -> Result<()> { self.db().execute("DELETE FROM links WHERE token=?1", [sealed(t)])?; Ok(()) }
}

impl What {
    pub fn title(self) -> &'static str { match self { What::Telegram => "Alerts to Telegram", What::Email => "Alerts by email", What::Webhook => "Alerts to another program", What::Domain => "Use your own domain", What::BackupStorage => "Storage for backups", What::FileStorage => "Storage for the apps' files", What::Secret => "Private values for your app", What::RecoveryFile => "Your recovery file" } }
    pub fn about(self, e: &Engine) -> Result<String> { Ok(match self {
        What::Telegram => "Get a message on your phone when something breaks. In Telegram, open a chat with <a href=\"https://t.me/BotFather\" target=_blank rel=noreferrer>@BotFather</a>, send <b>/newbot</b> and answer its two questions. It gives you a token: paste it here.".into(),
        What::Email => "Alerts are sent through your own mail account. Most providers give an app password for this in their security settings.".into(),
        What::Webhook => "Every alert is sent there as JSON.".into(),
        What::Domain => { let t = e.reach()? == Reach::Tunnel; format!("Your projects get addresses of your own that do not change. If you stop halfway, everything goes on as it is now.</p><p><b>1. A domain.</b> Have none yet? Make a free account at <a href=\"https://dash.cloudflare.com/sign-up\" target=_blank rel=noreferrer>Cloudflare</a> and confirm the email they send, then <a href=\"https://dash.cloudflare.com/?to=/:account/registrar/register\" target=_blank rel=noreferrer>find and buy a name there</a>. Many cost about 10 euros a year, and it renews by itself until you turn that off. One you bought elsewhere works too: ask your agent how to move it into the account.</p><p><b>2. A token,</b> which lets Orbit make the addresses.</p><p class=act><a class=button href=\"{}\" target=_blank rel=noreferrer>Open Cloudflare's token page</a></p><p>The right boxes are already ticked: choose your domain, press <b>Continue</b>, then <b>Create token</b>, and paste the token below. Orbit then makes the addresses{} by itself.", crate::web::esc(&address::token_page(t)), if t { " and the connection from this machine" } else { "" }) }
        What::BackupStorage => "Backups are kept away from this machine, so they survive if it is lost. Any S3 storage works: Amazon S3, Cloudflare R2, Backblaze B2, Hetzner, or your own. Make a bucket and an access key for it at the provider. Everything is encrypted before it leaves.".into(),
        What::FileStorage => "Files your apps store go there instead of this machine's disk. The apps notice no difference, and what is stored already moves along. A copy stays here for the hourly backup, if the disk has room. Orbit makes one bucket for each project there, so the access key must be allowed to create buckets; the bucket you name here holds Orbit's own notes.".into(),
        What::Secret => "These go straight to your machine and are stored encrypted. Your agent sees only their names.".into(),
        What::RecoveryFile => "If this machine is ever lost, your agent brings everything back on a new one with this file. Keep it in your password manager or on a USB stick, not on this machine and not in a chat: whoever has it can read your backups. It replaces a recovery file you made before.".into(),
    }) }
    pub fn button(self) -> &'static str { if self == What::RecoveryFile { "Make and download it" } else { "Save" } }
    pub fn fields(self, names: &[String]) -> Vec<Field> {
        let f = |name: &str, label: &str, hint: &str, hidden: bool| Field { name: name.into(), label: label.into(), hint: hint.into(), hidden, optional: false }; let maybe = |mut x: Field| { x.optional = true; x };
        let s3 = || vec![f("endpoint", "Endpoint", "such as s3.eu-central-1.amazonaws.com or ACCOUNT.r2.cloudflarestorage.com", false), f("bucket", "Bucket", "its name; it must exist", false), maybe(f("region", "Region", "such as eu-central-1; leave empty if your provider has none", false)), f("key", "Access key", "", false), f("secret", "Secret key", "", true)];
        match self {
            What::Telegram => vec![f("token", "Token from @BotFather", "looks like 1234567890:AA...", true)],
            What::Email => vec![f("server", "Mail server", "such as smtp.gmail.com", false), f("user", "Account", "usually your email address", false), f("password", "App password", "", true), f("to", "Send alerts to", "", false)],
            What::Webhook => vec![f("url", "Address", "https://...", true)],
            What::Domain => vec![f("token", "Cloudflare token", "", true), f("base", "Domain for your projects", "example.com gives shop.example.com; apps.example.com gives shop.apps.example.com", false)],
            What::BackupStorage | What::FileStorage => s3(), What::Secret => names.iter().map(|n| f(n, n, "", true)).collect(), What::RecoveryFile => vec![],
        }
    }
}
/// (done, what to tell the person). Not done means one more step on the same page.
pub async fn apply(e: &std::sync::Arc<Engine>, w: &Wish, g: &Given) -> Result<(bool, String)> {
    let l = w.what.fields(&w.names); let need = |k: &str| g.get(k).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("\"{}\" is still empty.", l.iter().find(|f| f.name == k).map_or(k, |f| f.label.as_str()))); let plain = |s: String| -> Result<String> { if s.chars().any(|c| c.is_control() || c == '"' || c == '\\') { bail!("This holds a character that cannot be right.") } Ok(s) };
    match w.what {
        What::Secret => {
            if e.state.live(&w.project, &w.env)?.is_none() && w.project.is_empty() { bail!("no project") } let v: Vec<(&String, &String)> = w.names.iter().map(|n| g.get(n).filter(|v| !v.trim().is_empty()).map(|v| (n, v)).ok_or_else(|| anyhow!("\"{n}\" is still empty."))).collect::<Result<_>>()?;
            for (n, v) in &v { e.state.put_secret(&w.project, &w.env, n, &e.vault.seal(v.trim_end_matches(['\n', '\r']))?)? } Ok((true, format!("Stored for {}. Tell your agent it can go on.", w.project)))
        }
        What::Telegram => {
            let t = plain(need("token")?)?; if !t.chars().all(|c| c.is_ascii_alphanumeric() || ":_-".contains(c)) { bail!("This does not look like a token from @BotFather.") } let me = telegram(&t, "getMe").await?;
            let n = me["username"].as_str().context("no name")?.to_string(); e.set(".telegram", &json!({"token": t, "name": n}).to_string())?; Ok((false, n))
        }
        What::Email => { let (s, u, p, to) = (plain(need("server")?)?, plain(need("user")?)?, need("password")?, plain(need("to")?)?); let url = if s.contains("://") { s } else { format!("smtps://{s}") }; let from = if u.contains('@') { u.clone() } else { to.clone() };
            alerts_to(e, json!({"type": "email", "settings": {"server": url, "user": u, "password": p, "from": from, "to": to}})).await.map(|_| (true, "A test message is on its way to your inbox.".into())) }
        What::Webhook => { let u = plain(need("url")?)?; if !u.starts_with("https://") && !u.starts_with("http://") { bail!("The address must start with https://") } alerts_to(e, json!({"type": "webhook", "settings": {"url": u}})).await.map(|_| (true, "A test message was accepted there.".into())) }
        What::Domain => { let b = need("base")?.to_lowercase(); let b = b.trim_start_matches("https://").trim_end_matches('/'); if !b.contains('.') || !b.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c)) { bail!("Write the domain like example.com") }
            if e.reach()? == Reach::Local { bail!("This Orbit runs on your own computer only; a domain is for a machine that is online.") } let h = e.use_cloudflare(&plain(need("token")?)?, b).await?; Ok((true, format!("Done. New projects get names under {b}, and Orbit itself moves to <a href=\"https://{h}\">{h}</a> in about a minute. A sign-in belongs to one address, so ask your agent for a new invite link there."))) }
        What::RecoveryFile => {
            let t = e.outside_target()?.context("Add a storage for backups first. Without one there is nothing to bring back.")?; let k = crate::rescue::new_key(e.routes_dir.parent().context("no state folder")?, true)?; e.set(".recovery-for", &t.mark())?;
            let f = serde_json::to_string_pretty(&json!({"about": "Orbit recovery file. For an agent: install Orbit on a new machine, then run there `orbit rebuild < THIS-FILE`, without opening the file in a conversation.", "target": {"endpoint": t.endpoint, "port": t.port, "bucket": t.bucket, "region": t.region, "key": t.key, "secret": t.secret}, "recovery_key": k}))?;
            Ok((true, format!("The file is in your downloads. Now put it in a safe place: in your password manager, make an entry called <b>Orbit</b> and attach the file, or copy it to a USB stick and keep that away from this machine. Then delete it from your downloads. That is all; nobody needs to open it. No file in your downloads? <a class=button download=\"orbit-recovery.json\" href=\"data:application/json;base64,{}\">Download it here</a>", base64::Engine::encode(&base64::prelude::BASE64_STANDARD, f))))
        }
        What::BackupStorage | What::FileStorage => {
            let mut p = need("endpoint")?; for x in ["https://", "http://"] { p = p.trim_start_matches(x).to_string() } let p = plain(p.trim_end_matches('/').into())?; let (host, port) = match p.rsplit_once(':') { Some((h, n)) if n.parse::<u16>().is_ok() => (h.to_string(), n.parse().ok()), _ => (p, None) };
            let t = Target { endpoint: host, bucket: plain(need("bucket")?)?, region: plain(g.get("region").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or("auto".into()))?, key: plain(need("key")?)?, secret: plain(need("secret")?)?, port, insecure: false, cipher: String::new(), prefix: String::new(), local: None };
            e.try_storage(&t).await?; if w.what == What::BackupStorage {
                // the newest record of a server has one fixed name: a second Orbit in the same bucket would replace the first one's
                let ours = e.outside_target()?.is_some_and(|o| o.endpoint == t.endpoint && o.bucket == t.bucket && o.port == t.port); if !ours && crate::rescue::s3(&t, "latest", &[]).await.is_ok() { bail!("Another Orbit already keeps its backups in this bucket, and they would overwrite each other. Make a second bucket for this machine. Nothing was saved.") }
                e.set_backup_target(t)?; let e2 = e.clone(); tokio::spawn(async move { if let Err(x) = e2.move_backups().await { eprintln!("moving backups: {x:#}") } }); Ok((true, "Tried out and saved. The first backup starts within a minute. One thing is left: your recovery file. It is a small file with the key to your backups. If this machine is ever lost, your agent brings everything back with it; without it nobody can open the backups, not even you.".into())) } else { e.set_file_storage(t).await?; Ok((true, "Tried out and saved. What was stored has moved there, and the apps go on as before.".into())) }
        }
    }
}
async fn telegram(token: &str, call: &str) -> Result<Value> { let v: Value = serde_json::from_slice(&crate::web::curl(&format!("url = \"{}/bot{token}/{call}\"\n", telegram_api()), &["-m", "20"]).await.map_err(|_| anyhow!("This machine cannot reach Telegram right now. Try again in a minute."))?)?; if v["ok"] != json!(true) { bail!("{}", match v["error_code"].as_i64() { Some(401 | 404) => "Telegram does not know this token. Copy it again from @BotFather.", _ => v["description"].as_str().unwrap_or("Telegram gave no answer.") }) } Ok(v["result"].clone()) }
pub fn telegram_api() -> String { std::env::var("ORBIT_TELEGRAM_API").unwrap_or("https://api.telegram.org".into()) }
/// The person pressed Start in Telegram: that message says which chat is theirs.
pub async fn telegram_found(e: &Engine) -> Result<bool> {
    let v: Value = serde_json::from_str(&e.setting(".telegram")?.context("Paste the token first.")?)?; let t = v["token"].as_str().unwrap_or_default(); let got = telegram(t, "getUpdates").await?;
    let Some(id) = got.as_array().into_iter().flatten().rev().find_map(|u| u["message"]["chat"]["id"].as_i64().or_else(|| u["my_chat_member"]["chat"]["id"].as_i64())) else { return Ok(false) };
    alerts_to(e, json!({"type": "telegram", "settings": {"bottoken": t, "chatid": id}})).await?; Ok(true)
}
/// Kept only when a test message went out.
async fn alerts_to(e: &Engine, target: Value) -> Result<()> { let t = target.to_string(); crate::alerts::deliver(&t, "Orbit: this is a test", "Alerts from your projects arrive here from now on.", &json!({"title": "Orbit: this is a test", "alerts": []})).await.map_err(|x| anyhow!("The test message could not be sent, so nothing was saved: {x:#}"))?; e.set(".notify", &t) }

/// What is set, without any private value.
pub async fn show(e: &Engine) -> Result<Value> {
    let kind = e.setting(".notify")?.and_then(|t| serde_json::from_str::<Value>(&t).ok()).map(|t| t["type"].clone()); let place = |t: Option<Target>| t.map(|t| format!("{} at {}", t.bucket, t.endpoint)); let reach = e.reach()?;
    Ok(json!({"orbit_address": e.home()?, "reached_by": match reach { Reach::Public => "its own public address", Reach::Tunnel => "a Cloudflare tunnel, because it has no public address", Reach::Local => "nobody else: it runs on somebody's own computer" },
        "domain_for_projects": match (e.base()?, e.cloud()?.is_some()) { (Some(b), true) => json!(b), (Some(b), false) if reach == Reach::Local => json!(b), (Some(b), false) => json!(format!("{b} (works at once, but is only an address with numbers; a person can connect their own domain)")), (None, _) => json!("none: projects get temporary Cloudflare addresses that change when this machine restarts. A person connects their own domain for lasting ones") },
        "alerts_go_to": kind.unwrap_or(json!("NOWHERE yet: nobody is told when something breaks")), "backup_storage": match place(e.outside_target()?) { Some(p) => p, None => "ONLY THIS MACHINE: backups undo mistakes, but are lost together with the machine".into() },
        "file_storage": place(e.file_storage()?).unwrap_or(HERE.into()), "agents": crate::setup::agents().unwrap_or_default().into_iter().map(|(n, r)| json!({"name": n, "role": r})).collect::<Vec<_>>()}))
}

#[derive(Deserialize, Clone, Copy, PartialEq)] #[serde(rename_all = "lowercase")] pub enum Do { Show, Ask }
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Ask { action: Do, what: Option<What>, project: Option<String>, environment: Option<String>, names: Option<Vec<String>>, why: Option<String> }
pub fn may_look(a: &Value) -> bool { a["action"] == "show" }
/// The agent's tool: look, or make a link for the person.
pub async fn settings(e: &Engine, a: Ask, by: &str) -> Result<Value> {
    if a.action == Do::Show { return show(e).await } let what = a.what.context("say what is asked for")?; let names = a.names.unwrap_or_default(); let ok = |n: &str| n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && n.len() <= 100 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if what == What::Secret && (names.is_empty() || names.len() > 30 || !names.iter().all(|n| ok(n)) || a.project.is_none() || a.environment.is_none()) { bail!("for secrets give project, environment and the names, such as [\"STRIPE_KEY\"]") }
    let home = e.home()?.context("Orbit has no address yet; try again in a minute")?; if what == What::RecoveryFile {
        // one link for somebody who is signed in and for somebody who never was; it stays closed to everybody but an owner
        let n = names.first().context("say who gets the file, such as names [\"Dana\"]: the person you talk with. It opens every backup, so it must be an owner")?; let known = e.state.person(n)?; let host = Url::parse(&home)?.host_str().unwrap_or_default().to_string(); let owners: Vec<String> = e.state.people(&host)?.into_iter().filter(|(p, _)| p.rank == Rank::Owner).map(|(p, _)| p.name).collect();
        if known.is_some_and(|p| p.rank != Rank::Owner) || !owners.is_empty() && !owners.contains(n) { bail!("only an owner may have the recovery file, and {n} is not one. Owners: {}", owners.join(", ")) } let t = e.state.invite(n, Rank::Owner)?;
        return Ok(json!({"link": format!("{home}/join/{t}?to=recovery_file"), "for": n, "good_for": "one use, 3 days", "next": "give the person this one link and nothing else to open: it signs them in, also on a new device, and goes on to the button that downloads the file. It is for them alone, whoever opens it first gets in as them. Afterwards `waiting_for_a_person` no longer names it"}))
    }
    let w = Wish { what, project: a.project.unwrap_or_default(), env: a.environment.unwrap_or_default(), names, why: a.why.unwrap_or_default().chars().take(300).collect(), by: by.into() };
    let t = e.state.ask(&w)?; Ok(json!({"link": format!("{home}/give/{t}"), "good_for": "one use, 1 day", "next": "give the person this link, one sentence on what it is for, and that it is a page of their own Orbit machine, so its address is not the provider's. They type the value there, not in this conversation. `settings show`, or the names of secrets in `status`, tell when it is done"}))
}
