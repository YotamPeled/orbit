//! Orbit's own login, for the owner and their team, never for the customers of the apps. A person gets an invite link,
//! opens it once and confirms with a passkey. The same login opens dashboards, settings and the private pages of projects.
use crate::{engine::Engine, monitor::secs, state::State};
use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Mutex};
use webauthn_rs::prelude::*;

const STAY: i64 = 30 * 86400;
const INVITE: i64 = 3 * 86400;
/// member: dashboards and private pages. owner: settings and people too.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)] #[serde(rename_all = "lowercase")] pub enum Rank { Member, Owner }
impl Rank { fn word(self) -> &'static str { match self { Rank::Member => "member", Rank::Owner => "owner" } } fn of(s: &str) -> Rank { if s == "owner" { Rank::Owner } else { Rank::Member } } }
#[derive(Debug, Clone, PartialEq)] pub struct Person { pub name: String, pub rank: Rank }

/// The file holds nothing that opens a door by itself.
pub fn sealed(t: &str) -> String { hex::encode(Sha256::digest(t.as_bytes())) }

pub const TABLES: &str = "DROP TABLE IF EXISTS people; DROP TABLE IF EXISTS sessions;
    CREATE TABLE IF NOT EXISTS members(name TEXT PRIMARY KEY, id TEXT NOT NULL, rank TEXT NOT NULL, since INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS passkeys(id TEXT PRIMARY KEY, name TEXT NOT NULL, host TEXT NOT NULL, key TEXT NOT NULL, since INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS invites(token TEXT PRIMARY KEY, name TEXT NOT NULL, rank TEXT NOT NULL, until INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS visits(token TEXT PRIMARY KEY, name TEXT NOT NULL, host TEXT NOT NULL, until INTEGER NOT NULL);";

impl State {
    pub fn person(&self, n: &str) -> Result<Option<Person>> { Ok(self.db().query_row("SELECT name,rank FROM members WHERE name=?1", [n], |r| Ok(Person { name: r.get(0)?, rank: Rank::of(&r.get::<_, String>(1)?) })).optional()?) }
    /// (person, number of passkeys that work at this address)
    pub fn people(&self, host: &str) -> Result<Vec<(Person, i64)>> { let db = self.db(); let mut q = db.prepare("SELECT m.name,m.rank,(SELECT count(*) FROM passkeys p WHERE p.name=m.name AND p.host=?1) FROM members m ORDER BY m.since,m.name")?; Ok(q.query_map([host], |r| Ok((Person { name: r.get(0)?, rank: Rank::of(&r.get::<_, String>(1)?) }, r.get(2)?)))?.collect::<Result<_, _>>()?) }
    pub fn waiting(&self) -> Result<Vec<(String, String)>> { let db = self.db(); let mut q = db.prepare("SELECT name,rank FROM invites WHERE until>?1 ORDER BY name")?; Ok(q.query_map([secs()], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?) }
    /// A new invite for the same name ends the one before. An existing person keeps their rank unless it is given higher rights here.
    pub fn invite(&self, n: &str, rank: Rank) -> Result<String> { check(n)?; let t = crate::secrets::random(); let mut db = self.db(); let x = db.transaction()?; x.execute("DELETE FROM invites WHERE name=?1 OR until<?2", params![n, secs()])?; x.execute("INSERT INTO invites VALUES(?1,?2,?3,?4)", params![sealed(&t), n, rank.word(), secs() + INVITE])?; x.commit()?; Ok(t) }
    pub fn invited(&self, t: &str) -> Result<Option<Person>> { Ok(self.db().query_row("SELECT name,rank FROM invites WHERE token=?1 AND until>?2", params![sealed(t), secs()], |r| Ok(Person { name: r.get(0)?, rank: Rank::of(&r.get::<_, String>(1)?) })).optional()?) }
    /// Uses the invite up: exactly one device gets in with it.
    fn join(&self, t: &str, id: Uuid, host: &str, k: &Passkey) -> Result<Person> {
        let p = self.invited(t)?.context("this invite was used or has run out")?; let mut db = self.db(); let x = db.transaction()?;
        if x.execute("DELETE FROM invites WHERE token=?1", [sealed(t)])? != 1 { bail!("this invite was used or has run out") }
        x.execute("INSERT INTO members VALUES(?1,?2,?3,?4) ON CONFLICT(name) DO UPDATE SET rank=excluded.rank", params![p.name, id.to_string(), p.rank.word(), secs()])?;
        x.execute("INSERT INTO passkeys VALUES(?1,?2,?3,?4,?5)", params![hex::encode(k.cred_id()), p.name, host, serde_json::to_string(k)?, secs()])?; x.commit()?; Ok(p)
    }
    fn member_id(&self, n: &str) -> Result<Uuid> { Ok(self.db().query_row("SELECT id FROM members WHERE name=?1", [n], |r| r.get::<_, String>(0)).optional()?.and_then(|s| s.parse().ok()).unwrap_or_else(Uuid::new_v4)) }
    fn passkeys(&self, id: &str, host: &str) -> Result<Vec<(String, Passkey)>> { let db = self.db(); let mut q = db.prepare("SELECT p.name,p.key FROM passkeys p JOIN members m ON m.name=p.name WHERE m.id=?1 AND p.host=?2")?; let r: Vec<(String, String)> = q.query_map([id, host], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?; r.into_iter().map(|(n, k)| Ok((n, serde_json::from_str(&k)?))).collect() }
    fn keep_passkey(&self, k: &Passkey) -> Result<()> { self.db().execute("UPDATE passkeys SET key=?2 WHERE id=?1", params![hex::encode(k.cred_id()), serde_json::to_string(k)?])?; Ok(()) }
    /// Out at once: open visits, invites and passkeys go too. The last owner cannot be removed from the page, only on the machine.
    pub fn drop_person(&self, n: &str) -> Result<bool> { let mut db = self.db(); let x = db.transaction()?; let mut k = 0; for t in ["visits", "passkeys", "invites", "members"] { k += x.execute(&format!("DELETE FROM {t} WHERE name=?1"), [n])?; } x.commit()?; Ok(k > 0) }
    /// Lost device: everything that person had stops working, the person stays and gets a new invite.
    pub fn forget_devices(&self, n: &str) -> Result<()> { let mut db = self.db(); let x = db.transaction()?; for t in ["visits", "passkeys"] { x.execute(&format!("DELETE FROM {t} WHERE name=?1"), [n])?; } x.commit()?; Ok(()) }
    /// A visit counts at one address only, so a project's page that sees its own cookie cannot use it anywhere else.
    pub fn open_visit(&self, n: &str, host: &str) -> Result<String> { let t = crate::secrets::random(); let db = self.db(); db.execute("DELETE FROM visits WHERE until<?1", [secs()])?; db.execute("INSERT INTO visits VALUES(?1,?2,?3,?4)", params![sealed(&t), n, host, secs() + STAY])?; Ok(t) }
    pub fn visitor(&self, t: &str, host: &str) -> Result<Option<Person>> { Ok(self.db().query_row("SELECT m.name,m.rank FROM visits v JOIN members m ON m.name=v.name WHERE v.token=?1 AND v.host=?2 AND v.until>?3", params![sealed(t), host, secs()], |r| Ok(Person { name: r.get(0)?, rank: Rank::of(&r.get::<_, String>(1)?) })).optional()?) }
    /// Signing out ends the person's visits everywhere, also on private pages.
    pub fn leave(&self, t: &str) -> Result<()> { self.db().execute("DELETE FROM visits WHERE name=(SELECT name FROM visits WHERE token=?1)", [sealed(t)])?; Ok(()) }
}
fn check(n: &str) -> Result<()> { if n.trim() != n || n.is_empty() || n.chars().count() > 60 || n.chars().any(char::is_control) { bail!("give a short name for the person, such as Dana") } Ok(()) }

// Half-finished passkey ceremonies: kept in memory, for ten minutes, and only so many.
enum Half { Join(String, Uuid, PasskeyRegistration), Enter(DiscoverableAuthentication) }
static HALF: Mutex<Option<HashMap<String, (i64, Half)>>> = Mutex::new(None);
fn keep(h: Half) -> Result<String> { let mut g = HALF.lock().unwrap_or_else(|p| p.into_inner()); let m = g.get_or_insert_default(); m.retain(|_, v| v.0 > secs()); if m.len() >= 2000 { bail!("too many people are signing in right now; wait a minute") } let k = crate::secrets::random(); m.insert(k.clone(), (secs() + 600, h)); Ok(k) }
fn take(k: &str) -> Option<Half> { HALF.lock().unwrap_or_else(|p| p.into_inner()).as_mut()?.remove(k).filter(|v| v.0 > secs()).map(|v| v.1) }

/// The part of an address passkeys are tied to, without a port.
pub fn bare(host: &str) -> &str { host.split(':').next().unwrap_or(host) }
fn rules(e: &Engine) -> Result<(Webauthn, String)> { let at = e.home()?.context("Orbit has no address of its own yet")?; let u = Url::parse(&at)?; let h = u.host_str().context("no host")?.to_string(); Ok((WebauthnBuilder::new(&h, &u)?.rp_name("Orbit").build()?, h)) }

#[derive(Deserialize)] pub struct Finish { ticket: String, credential: Value }
pub fn start_join(e: &Engine, token: &str) -> Result<Value> {
    let p = e.state.invited(token)?.context("This invite was already used or has run out. Ask for a new one.")?; let (w, _) = rules(e)?; let id = e.state.member_id(&p.name)?;
    let (c, half) = w.start_passkey_registration(id, &p.name, &p.name, None)?; let mut v = serde_json::to_value(&c)?;
    // the device keeps the name, so that signing in later needs no typing
    v["publicKey"]["authenticatorSelection"]["residentKey"] = json!("required"); v["publicKey"]["authenticatorSelection"]["requireResidentKey"] = json!(true);
    Ok(json!({"ticket": keep(Half::Join(token.into(), id, half))?, "options": v}))
}
pub fn finish_join(e: &Engine, f: Finish) -> Result<String> {
    let Some(Half::Join(token, id, half)) = take(&f.ticket) else { bail!("This took too long. Open the invite link again.") }; let (w, host) = rules(e)?; let c: RegisterPublicKeyCredential = serde_json::from_value(f.credential)?;
    let k = w.finish_passkey_registration(&c, &half).map_err(|_| anyhow::anyhow!("The device's answer could not be checked."))?; let p = e.state.join(&token, id, &host, &k)?; e.state.open_visit(&p.name, &host)
}
pub fn start_enter(e: &Engine) -> Result<Value> { let (w, _) = rules(e)?; let (c, half) = w.start_discoverable_authentication()?; Ok(json!({"ticket": keep(Half::Enter(half))?, "options": {"publicKey": serde_json::to_value(&c)?["publicKey"]}})) }
pub fn finish_enter(e: &Engine, f: Finish) -> Result<String> {
    let Some(Half::Enter(half)) = take(&f.ticket) else { bail!("This took too long. Try again.") }; let (w, host) = rules(e)?; let c: PublicKeyCredential = serde_json::from_value(f.credential)?; let no = "This device is not known here. Ask your agent for a new invite link.";
    let (id, _) = w.identify_discoverable_authentication(&c).map_err(|_| anyhow::anyhow!(no))?; let mut mine = e.state.passkeys(&id.to_string(), &host)?; let name = mine.first().context(no)?.0.clone();
    let r = w.finish_discoverable_authentication(&c, half, &mine.iter().map(|(_, k)| k.into()).collect::<Vec<DiscoverableKey>>()).map_err(|_| anyhow::anyhow!(no))?;
    for (_, k) in &mut mine { if k.update_credential(&r) == Some(true) { e.state.keep_passkey(k)? } } e.state.open_visit(&name, &host)
}

// From Orbit's address to a private page: a ticket for one person, one address and one use, good for a minute.
struct Ticket { until: i64, name: String, host: String, trip: String }
static TICKETS: Mutex<Option<HashMap<String, Ticket>>> = Mutex::new(None);
pub fn ticket(name: &str, host: &str, trip: &str) -> String { let mut g = TICKETS.lock().unwrap_or_else(|p| p.into_inner()); let m = g.get_or_insert_default(); m.retain(|_, t| t.until > secs()); let k = crate::secrets::random(); m.insert(k.clone(), Ticket { until: secs() + 60, name: name.into(), host: host.into(), trip: trip.into() }); k }
/// `trip` proves that the browser that comes back is the one that was sent away.
pub fn use_ticket(k: &str, host: &str, trip: &str) -> Option<String> { let t = TICKETS.lock().unwrap_or_else(|p| p.into_inner()).as_mut()?.remove(k)?; (t.until > secs() && t.host == host && !trip.is_empty() && t.trip == sealed(trip)).then_some(t.name) }

#[derive(Deserialize, Clone, Copy, PartialEq)] #[serde(rename_all = "lowercase")] pub enum Do { List, Invite, Remove }
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Ask { action: Do, name: Option<String>, role: Option<Rank>, #[serde(default)] lost_device: bool }
/// The agent's tool.
pub fn people(e: &Engine, a: Ask) -> Result<Value> {
    let home = e.home()?; let host = home.as_deref().and_then(|h| Url::parse(h).ok()).and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
    match a.action {
        Do::List => Ok(json!({"people": e.state.people(&host)?.into_iter().map(|(p, k)| json!({"name": p.name, "role": p.rank, "devices": k, "note": if k == 0 { Some("cannot sign in at the present address; needs a new invite") } else { None }})).collect::<Vec<_>>(), "invited_not_yet_in": e.state.waiting()?.into_iter().map(|(n, r)| json!({"name": n, "role": r})).collect::<Vec<_>>(), "address": home})),
        Do::Invite => { let n = a.name.context("give the person's name")?; let at = home.context("Orbit has no address yet, so nobody can open a link; see the `settings` tool")?;
            let known = e.state.person(&n)?; let rank = a.role.or(known.as_ref().map(|p| p.rank)).unwrap_or(if e.state.people(&host)?.is_empty() { Rank::Owner } else { Rank::Member }); if a.lost_device { if known.is_none() { bail!("there is no {n}") } e.state.forget_devices(&n)? }
            let t = e.state.invite(&n, rank)?; Ok(json!({"link": format!("{at}/join/{t}"), "for": n, "role": rank, "good_for": "one use, 3 days", "next": "give this link to that person only, exactly as it is: whoever opens it first gets in as them. They confirm with their fingerprint, face or device code; there is no password"})) }
        Do::Remove => { let n = a.name.context("give the person's name")?; if !e.state.drop_person(&n)? { bail!("there is no {n}") } Ok(json!({"removed": n, "note": "signed out everywhere at once"})) }
    }
}
pub fn may_look(a: &Value) -> bool { a["action"] == "list" }

#[cfg(test)]
mod tests {
    use super::*;
    fn st() -> State { State::open(std::path::Path::new(":memory:")).unwrap() }
    fn member(s: &State, n: &str) { s.db().execute("INSERT INTO members VALUES(?1,?2,'member',0)", params![n, Uuid::new_v4().to_string()]).unwrap(); }
    #[test] fn visits_belong_to_one_address_and_end() {
        let s = st(); member(&s, "Dana"); let (a, b) = (s.open_visit("Dana", "orbit.x").unwrap(), s.open_visit("Dana", "admin.x").unwrap()); assert_eq!(s.visitor(&a, "orbit.x").unwrap().unwrap().name, "Dana"); assert!(s.visitor(&a, "admin.x").unwrap().is_none(), "not elsewhere"); assert!(s.visitor("x", "orbit.x").unwrap().is_none());
        s.leave(&a).unwrap(); assert!(s.visitor(&b, "admin.x").unwrap().is_none(), "signing out counts everywhere"); let c = s.open_visit("Dana", "orbit.x").unwrap(); assert!(s.drop_person("Dana").unwrap()); assert!(s.visitor(&c, "orbit.x").unwrap().is_none());
    }
    #[test] fn invites() { let s = st(); let a = s.invite("Dana", Rank::Member).unwrap(); let b = s.invite("Dana", Rank::Owner).unwrap(); assert!(s.invited(&a).unwrap().is_none(), "a new one ends the old one"); assert_eq!(s.invited(&b).unwrap().unwrap().rank, Rank::Owner); s.db().execute("UPDATE invites SET until=1", []).unwrap(); assert!(s.invited(&b).unwrap().is_none()); assert!(s.invite(" ", Rank::Member).is_err()) }
    #[test] fn tickets_work_once_there_and_for_that_browser() { let t = ticket("Dana", "admin.x", &sealed("trip")); assert!(use_ticket(&t, "other.x", "trip").is_none()); let t = ticket("Dana", "admin.x", &sealed("trip")); assert!(use_ticket(&t, "admin.x", "else").is_none()); let t = ticket("Dana", "admin.x", &sealed("trip")); assert_eq!(use_ticket(&t, "admin.x", "trip").as_deref(), Some("Dana")); assert!(use_ticket(&t, "admin.x", "trip").is_none()) }
}
