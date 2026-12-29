//! Alerts. vmalert only says which conditions hold. Orbit keeps the alerts, remembers what is open and writes to people,
//! so that "over" is said only when a measurement shows it, never because measurements stopped.
use crate::{engine::Engine, monitor::{http, hash, number, round, secs, slug}, serve::utc, state::State};
use anyhow::{Context, Result, bail};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, path::Path};

pub const URL: &str = "http://127.0.0.1:8880";
/// Whose alerts Orbit itself keeps; nobody can remove them.
pub const OWN: &str = "orbit";
/// Without any measurement an alert stays open this long, then people are told that nothing is known any more.
const SILENT: i64 = 3600;
const AGAIN: i64 = 12 * 3600;

#[derive(Debug, Clone, PartialEq)] pub struct Rule { pub id: String, pub project: String, pub env: String, pub title: String, pub query: String, pub below: bool, pub limit: f64, pub minutes: i64, pub message: String, pub quiet: String, pub by: String }
#[derive(Debug, Clone, PartialEq)] struct Open { key: String, id: String, labels: String, since: i64, told: Option<i64>, seen: i64 }

impl State {
    pub fn alerts(&self) -> Result<Vec<Rule>> { let db = self.db(); let mut q = db.prepare("SELECT id,project,env,title,query,below,bound,minutes,message,quiet,by FROM alerts ORDER BY project,env,title")?;
        Ok(q.query_map([], |r| Ok(Rule { id: r.get(0)?, project: r.get(1)?, env: r.get(2)?, title: r.get(3)?, query: r.get(4)?, below: r.get(5)?, limit: r.get(6)?, minutes: r.get(7)?, message: r.get(8)?, quiet: r.get(9)?, by: r.get(10)? }))?.collect::<Result<_, _>>()?) }
    fn put_alert(&self, r: &Rule) -> Result<()> { self.db().execute("INSERT OR REPLACE INTO alerts(id,project,env,title,query,below,bound,minutes,message,quiet,by) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)", params![r.id, r.project, r.env, r.title, r.query, r.below, r.limit, r.minutes, r.message, r.quiet, r.by])?; Ok(()) }
    fn drop_alert(&self, id: &str) -> Result<()> { let mut db = self.db(); let t = db.transaction()?; t.execute("DELETE FROM alerts WHERE id=?1", [id])?; t.execute("DELETE FROM open_alerts WHERE id=?1", [id])?; t.commit()?; Ok(()) }
    fn open_alerts(&self) -> Result<Vec<Open>> { let db = self.db(); let mut q = db.prepare("SELECT key,id,labels,since,told,seen FROM open_alerts ORDER BY since,key")?; Ok(q.query_map([], |r| Ok(Open { key: r.get(0)?, id: r.get(1)?, labels: r.get(2)?, since: r.get(3)?, told: r.get(4)?, seen: r.get(5)? }))?.collect::<Result<_, _>>()?) }
    fn put_open(&self, o: &Open) -> Result<()> { self.db().execute("INSERT OR REPLACE INTO open_alerts VALUES(?1,?2,?3,?4,?5,?6)", params![o.key, o.id, o.labels, o.since, o.told, o.seen])?; Ok(()) }
    fn close(&self, key: &str) -> Result<()> { self.db().execute("DELETE FROM open_alerts WHERE key=?1", [key])?; Ok(()) }
}

/// What Orbit watches without being asked. Each gives a value also when all is well, so an end can be seen.
fn own() -> Vec<Rule> {
    let r = |id: &str, title: &str, q: &str, limit, minutes, message: &str| Rule { id: id.into(), project: OWN.into(), env: String::new(), title: title.into(), query: q.into(), below: false, limit, minutes, message: message.into(), quiet: "keep".into(), by: OWN.into() };
    let n = |c: &str| format!("sum by (project, environment) (increase_pure(traefik_service_requests_total{{{c}project!=\"\"}}[5m]))");
    vec![r("orbit-trouble", "Trouble", "max by (project, environment, problem) (orbit_trouble)", 0.0, 1, "Something Orbit watches is wrong. `status` names it in `trouble`."),
        r("orbit-disk", "Disk almost full", "100 * max(system_filesystem_utilization_ratio{mountpoint=\"/\"})", 85.0, 5, "The server's disk is filling up."),
        r("orbit-memory", "Memory almost full", "100 * max(system_memory_utilization_ratio{state=\"used\"})", 90.0, 5, "The server is running out of memory."),
        r("orbit-errors", "Many errors", &format!("100 * {0} * ({0} > bool 5) / clamp_min({1}, 1)", n("code=~\"5..\","), n("")), 5.0, 2, "More than 5 of 100 requests end in a server error.")]
}
fn over(r: &Rule, v: f64) -> bool { if r.below { v < r.limit } else { v > r.limit } }
/// JSON is YAML, so nothing in a query can break the file.
fn file(rules: &[Rule]) -> String {
    let mut l = vec![]; for r in rules { let hold = format!("{}m", r.minutes); let labels = json!({"orbit_id": r.id});
        l.push(json!({"alert": r.id, "expr": format!("({}) {} {}", r.query, if r.below { "<" } else { ">" }, r.limit), "for": hold, "labels": labels}));
        if r.quiet == "alert" { l.push(json!({"alert": r.id, "expr": format!("absent({})", r.query), "for": hold, "labels": {"orbit_id": r.id, "no_data": "yes"}})) } }
    json!({"groups": [{"name": "orbit", "interval": "15s", "concurrency": 2, "rules": l}]}).to_string()
}
/// Labels of a series without the ones the checker adds.
fn who(l: &Value) -> Map<String, Value> { l.as_object().into_iter().flatten().filter(|(k, _)| !["__name__", "alertname", "alertgroup", "orbit_id"].contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect() }
fn key(id: &str, l: &Map<String, Value>) -> String { format!("{id}{}", Value::Object(l.clone())) }

#[derive(Debug, PartialEq)] enum Next { Wait, Tell, Over, Unknown }
/// What to do with an open alert: `firing` now, the present `value` if one was measured, and how long nothing was.
fn next(r: &Rule, o: &Open, firing: bool, value: Option<f64>, now: i64) -> Next {
    if firing { return if o.told.is_none_or(|t| now - t >= AGAIN) { Next::Tell } else { Next::Wait } }
    match value { Some(v) if !over(r, v) => Next::Over, Some(_) => Next::Wait, None if r.quiet == "ok" => Next::Over, None if now - o.seen > SILENT => Next::Unknown, None => Next::Wait }
}

impl Engine {
    pub fn write_rules(&self, dir: &Path) -> Result<()> { std::fs::create_dir_all(dir)?; std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o755))?; let mut r = own(); r.extend(self.state.alerts()?); let (f, t) = (dir.join("rules.yml"), file(&r)); if std::fs::read_to_string(&f).unwrap_or_default() != t { let n = dir.join(".new"); std::fs::write(&n, t)?; std::fs::set_permissions(&n, std::os::unix::fs::PermissionsExt::from_mode(0o644))?; std::fs::rename(n, f)? } Ok(()) }
}
async fn ask(path: &str) -> Result<Value> { let r = http().get(format!("{URL}{path}")).send().await.context("the alert checker does not answer")?; if !r.status().is_success() { bail!("the alert checker answered {}", r.status()) } Ok(r.json().await?) }

/// One round: what holds now, what is new, what is over, and the messages about it. A message that fails is tried again next time.
pub async fn round_trip(e: &Engine) -> Result<()> {
    let now = secs(); let a = ask("/api/v1/alerts").await?; let mut rules: BTreeMap<String, Rule> = own().into_iter().map(|r| (r.id.clone(), r)).collect(); rules.extend(e.state.alerts()?.into_iter().map(|r| (r.id.clone(), r)));
    let mut firing: BTreeMap<String, (String, Map<String, Value>, f64)> = BTreeMap::new();
    for x in a["data"]["alerts"].as_array().into_iter().flatten().filter(|x| x["state"] == "firing") { if let Some(id) = x["labels"]["orbit_id"].as_str() { let l = who(&x["labels"]); firing.insert(key(id, &l), (id.into(), l, x["value"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0.0))); } }
    let mut open: BTreeMap<String, Open> = e.state.open_alerts()?.into_iter().map(|o| (o.key.clone(), o)).collect();
    for (k, (id, l, _)) in &firing { if rules.contains_key(id) { let o = open.entry(k.clone()).or_insert_with(|| Open { key: k.clone(), id: id.clone(), labels: Value::Object(l.clone()).to_string(), since: now, told: None, seen: now }); o.seen = now; e.state.put_open(o)?; } }
    let target = e.setting(".notify")?; let mut asked: BTreeMap<String, Result<Vec<Value>>> = BTreeMap::new(); let mut wrong = vec![];
    for (k, mut o) in open {
        let Some(r) = rules.get(&o.id) else { e.state.close(&k)?; continue }; let l: Map<String, Value> = serde_json::from_str(&o.labels)?; let is = firing.get(&k); let mut value = is.map(|x| x.2);
        if is.is_none() { if !asked.contains_key(&o.id) { let v = e.prom("query", &[("query", r.query.clone())]).await; asked.insert(o.id.clone(), v); }
            // a failed question is no answer: the alert stays as it is
            let Some(Ok(got)) = asked.get(&o.id) else { continue };
            let nothing = l.contains_key("no_data"); value = if nothing { (!got.is_empty()).then_some(if r.below { f64::INFINITY } else { f64::NEG_INFINITY }) } else { got.iter().find(|s| who(&s["metric"]) == l).and_then(number).filter(|v| v.is_finite()) };
            if value.is_some() && !nothing { o.seen = now; e.state.put_open(&o)?; } }
        let what = next(r, &o, is.is_some(), value, now); if what == Next::Wait { continue }
        let sent = match &target { Some(t) if what == Next::Tell || o.told.is_some() => send(t, r, &l, &what, value, o.since, now).await, _ => Ok(()) };
        if let Err(x) = sent { wrong.push(format!("{x:#}")); continue }
        if what == Next::Tell { o.told = Some(now); e.state.put_open(&o)? } else { e.state.close(&k)? }
    }
    if let Some(x) = wrong.first() { bail!("an alert message could not be sent and will be tried again: {x}") } Ok(())
}

fn words(r: &Rule, l: &Map<String, Value>, what: &Next, value: Option<f64>, since: i64, now: i64) -> (String, String) {
    let at = l.iter().filter(|(k, _)| k.as_str() != "no_data").filter_map(|(k, v)| v.as_str().map(|v| if ["project", "environment", "service", "problem"].contains(&k.as_str()) { v.to_string() } else { format!("{k} {v}") })).collect::<Vec<_>>().join(", "); let place = if r.project == OWN { String::new() } else { format!("{}/{}", r.project, r.env) }; let at = [place, at].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(": ");
    let v = value.filter(|v| v.is_finite()).map(|v| format!("Now {} (limit: {} {}). ", round(v), if r.below { "below" } else { "above" }, r.limit)).unwrap_or_default(); let mins = (now - since) / 60;
    match what { Next::Over => (format!("OVER: {}", r.title), format!("{at}\n{v}It lasted {mins} min.")), Next::Unknown => (format!("UNKNOWN: {}", r.title), format!("{at}\nNo measurement for an hour, so nobody knows whether this is over.")), _ => (format!("ALERT: {}", r.title), format!("{at}\n{}{}", if l.contains_key("no_data") { "The measurement it watches has stopped. ".into() } else { v }, r.message)) }
}
async fn send(target: &str, r: &Rule, l: &Map<String, Value>, what: &Next, value: Option<f64>, since: i64, now: i64) -> Result<()> {
    let (title, text) = words(r, l, what, value, since, now); let mut labels = l.clone(); labels.insert("alertname".into(), json!(r.title)); let b = json!({"alerts": [{"status": match what { Next::Tell => "firing", Next::Over => "resolved", _ => "unknown" }, "labels": labels, "value": value.filter(|v| v.is_finite()), "startsAt": utc(since as u64)}], "title": title, "message": text}); deliver(target, &title, &text, &b).await
}
/// `b` is what another program gets; people get title and text.
pub async fn deliver(target: &str, title: &str, text: &str, b: &Value) -> Result<()> {
    let t: Value = serde_json::from_str(target)?; let s = |k: &str| t["settings"][k].as_str().map(str::to_string).or_else(|| t["settings"][k].as_i64().map(|n| n.to_string())); let need = |k: &str| s(k).with_context(|| format!("the notify target has no `{k}`"));
    let q = |x: &str| x.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "");
    // addresses and passwords go to curl through its input, where no list of programs shows them
    let conf = match t["type"].as_str().unwrap_or_default() {
        "telegram" => format!("url = \"{}/bot{}/sendMessage\"\ndata-urlencode = \"chat_id={}\"\ndata-urlencode = \"text={}\"\n", crate::settings::telegram_api(), q(&need("bottoken")?), q(&need("chatid")?), q(&format!("{title}\n{text}"))),
        "webhook" => format!("url = \"{}\"\nheader = \"content-type: application/json\"\ndata-raw = \"{}\"\n", q(&need("url")?), q(&b.to_string())),
        "email" => { let (from, to) = (need("from")?, need("to")?); let one = |x: &str| x.replace(['\r', '\n'], " "); let f = format!("From: {}\r\nTo: {}\r\nSubject: {}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n", one(&from), one(&to), one(title), text); let w = std::env::temp_dir().join(format!("orbit-mail-{}", hash(&f))); std::fs::write(&w, f)?; format!("url = \"{}\"\nssl-reqd\nuser = \"{}:{}\"\nmail-from = \"{}\"\nmail-rcpt = \"{}\"\nupload-file = \"{}\"\n", q(&need("server")?), q(&s("user").unwrap_or_default()), q(&s("password").unwrap_or_default()), q(&from), q(&to), w.display()) }
        x => bail!("unknown kind of notify target `{x}`") };
    let mut c = tokio::process::Command::new("curl").args(["-qsSf", "-m", "20", "-o", "/dev/null", "-K", "-"]).stdin(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true).spawn()?;
    { use tokio::io::AsyncWriteExt; let mut i = c.stdin.take().context("no input")?; i.write_all(conf.as_bytes()).await?; } let o = c.wait_with_output().await?;
    if let Some(f) = conf.lines().find_map(|l| l.strip_prefix("upload-file = \"")) { let _ = std::fs::remove_file(f.trim_end_matches('"')); }
    if !o.status.success() { bail!("{}", String::from_utf8_lossy(&o.stderr).trim().chars().take(200).collect::<String>()) } Ok(())
}

#[derive(Deserialize, Clone, Copy, PartialEq)] #[serde(rename_all = "lowercase")] pub enum Do { List, Save, Remove }
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Ask { action: Do, project: Option<String>, environment: Option<String>, id: Option<String>, title: Option<String>, query: Option<String>, above: Option<f64>, below: Option<f64>, minutes: Option<i64>, message: Option<String>, when_no_data: Option<String> }
pub fn may_look(a: &Value) -> bool { a["action"] == "list" }
pub async fn alert(e: &Engine, a: Ask, by: &str) -> Result<Value> {
    let nowhere = "NOWHERE: give the person a link from `settings` ask telegram, email or webhook";
    match a.action {
        Do::List => {
            let open = e.state.open_alerts()?; let live = ask("/api/v1/rules").await; let mut health: BTreeMap<String, String> = BTreeMap::new();
            for r in live.as_ref().ok().and_then(|v| v["data"]["groups"].as_array()).into_iter().flatten().flat_map(|g| g["rules"].as_array().into_iter().flatten()) { if let Some(x) = r["lastError"].as_str().filter(|x| !x.is_empty()) { health.insert(r["name"].as_str().unwrap_or_default().into(), x.chars().take(300).collect()); } }
            let l: Vec<Value> = own().into_iter().chain(e.state.alerts()?).filter(|r| r.project == OWN || a.project.as_ref().is_none_or(|p| *p == r.project)).map(|r| json!({"id": r.id, "title": r.title, "of": if r.project == OWN { OWN.into() } else { format!("{}/{}", r.project, r.env) }, "query": r.query, "when": format!("{} {} for {} min", if r.below { "below" } else { "above" }, r.limit, r.minutes), "message": r.message, "error": health.get(&r.id),
                "firing_for": open.iter().filter(|o| o.id == r.id).map(|o| json!({"labels": serde_json::from_str::<Value>(&o.labels).unwrap_or_default(), "since": utc(o.since as u64), "people_told": o.told.is_some()})).collect::<Vec<_>>()})).collect();
            Ok(json!({"alerts": l, "checker": match &live { Ok(_) => "working".to_string(), Err(x) => format!("{x:#}") }, "messages_go_to": e.setting(".notify")?.and_then(|t| serde_json::from_str::<Value>(&t).ok()).map(|t| t["type"].clone()).unwrap_or(json!(nowhere))}))
        }
        Do::Save => {
            let (p, en) = (a.project.context("give the project")?, a.environment.context("give the environment")?); if e.state.live(&p, &en)?.is_none() { bail!("nothing is live for {p}/{en}") }
            let (t, q) = (a.title.context("give a title")?, a.query.context("give a query")?); let (below, limit) = match (a.above, a.below) { (Some(x), None) => (false, x), (None, Some(x)) => (true, x), _ => bail!("give either above or below") };
            let quiet = a.when_no_data.unwrap_or("keep".into()); if !["keep", "alert", "ok"].contains(&quiet.as_str()) { bail!("when_no_data is keep, alert or ok") } let minutes = a.minutes.unwrap_or(5).clamp(0, 1440);
            let now = e.prom("query", &[("query", q.clone())]).await.context("nothing was saved")?; let s = secs(); let past = e.prom("query_range", &[("query", q.clone()), ("start", (s - 86400).to_string()), ("end", s.to_string()), ("step", "60".into())]).await?;
            let r = Rule { id: format!("{}-{}", slug(&t), hash(&format!("{p}/{en}/{}", t.to_lowercase()))), project: p, env: en, message: a.message.unwrap_or_default(), title: t, query: q, below, limit, minutes, quiet, by: by.into() };
            let times: usize = past.iter().map(|x| fired(x["values"].as_array().into_iter().flatten().filter_map(|x| Some((x[0].as_f64()? as i64, over(&r, x[1].as_str()?.parse().ok()?)))), minutes)).sum(); let was = e.state.alerts()?.into_iter().find(|x| x.id == r.id);
            // another condition starts afresh; only new words keep what is open
            if was.as_ref().is_some_and(|w| (&w.query, w.below, w.limit) != (&r.query, r.below, r.limit)) { e.state.drop_alert(&r.id)? } e.state.put_alert(&r)?; if let Some(d) = e.routes_dir.parent() { e.write_rules(&d.join("alerts"))? }
            Ok(json!({"id": r.id, "saved": true, "replaced": was.map(|w| json!({"query": w.query, "limit": w.limit, "minutes": w.minutes})), "values_now": now.iter().take(10).map(|v| json!({"labels": v["metric"], "value": number(v).map(round), "over_the_limit": number(v).map(|x| over(&r, x))})).collect::<Vec<_>>(), "would_have_fired_in_last_24h": times,
                "note": if now.is_empty() { "THE QUERY HAS NO DATA NOW, so this alert cannot fire yet: check names and labels with metrics" } else { "it takes effect within half a minute; list shows its state" }, "messages": if e.setting(".notify")?.is_some() { "will be sent" } else { "NOBODY IS TOLD: give the person a link from `settings` ask telegram, email or webhook" }}))
        }
        Do::Remove => { let id = a.id.context("give the alert's id")?; if own().iter().any(|r| r.id == id) { bail!("this alert belongs to Orbit itself and stays") } let o = e.state.alerts()?.into_iter().find(|r| r.id == id).context("there is no such alert")?; if a.project.is_some_and(|p| p != o.project) { bail!("this alert belongs to {}", o.project) }
            e.state.drop_alert(&id)?; if let Some(d) = e.routes_dir.parent() { e.write_rules(&d.join("alerts"))? } Ok(json!({"removed": id, "was": o.title, "query": o.query, "limit": o.limit, "minutes": o.minutes})) }
    }
}
/// How many separate times a condition held for at least `mins` minutes without a break.
fn fired(points: impl Iterator<Item = (i64, bool)>, mins: i64) -> usize {
    let (mut n, mut since, mut last, mut on) = (0, None, 0, false);
    for (t, bad) in points { if !bad || t - last > 180 { since = None; on = false } if bad { let s = *since.get_or_insert(t); if !on && t - s >= mins * 60 { n += 1; on = true } } last = t } n
}

#[cfg(test)]
mod tests {
    use super::*;
    fn r(below: bool, quiet: &str) -> Rule { Rule { quiet: quiet.into(), below, limit: 5.0, query: "a{b=\"c\"}\n# x".into(), ..own().remove(0) } }
    #[test] fn counts_separate_times() {
        let s = |v: &[u8]| v.iter().enumerate().map(|(i, b)| (i as i64 * 60, *b == 1)).collect::<Vec<_>>();
        assert_eq!(fired(s(&[0, 1, 1, 1, 1, 0, 1, 1, 0]).into_iter(), 3), 1); assert_eq!(fired(s(&[1, 1, 0, 1, 1]).into_iter(), 1), 2); assert_eq!(fired(s(&[1, 0, 1]).into_iter(), 0), 2); assert_eq!(fired([(0, true), (60, true), (6000, true)].into_iter(), 2), 0, "a hole in the data is not a long failure");
    }
    #[test] fn over_only_when_measured() {
        let o = Open { key: "k".into(), id: "i".into(), labels: "{}".into(), since: 0, told: Some(1000), seen: 1000 }; let k = r(false, "keep");
        assert_eq!(next(&k, &o, true, Some(9.0), 1015), Next::Wait); assert_eq!(next(&k, &o, false, None, 1100), Next::Wait, "no data is not an end"); assert_eq!(next(&k, &o, false, Some(9.0), 1100), Next::Wait, "still too high"); assert_eq!(next(&k, &o, false, Some(5.0), 1100), Next::Over);
        assert_eq!(next(&k, &o, false, None, 1000 + SILENT + 1), Next::Unknown); assert_eq!(next(&r(false, "ok"), &o, false, None, 1100), Next::Over); assert_eq!(next(&r(true, "keep"), &o, false, Some(4.0), 1100), Next::Wait); assert_eq!(next(&k, &o, true, Some(9.0), 1000 + AGAIN), Next::Tell); assert_eq!(next(&k, &Open { told: None, ..o }, true, Some(9.0), 5), Next::Tell);
    }
    #[test] fn queries_cannot_break_the_file() { let v: Value = serde_json::from_str(&file(&[r(false, "alert")])).unwrap(); let l = v["groups"][0]["rules"].as_array().unwrap(); assert_eq!(l.len(), 2); assert_eq!(l[0]["expr"], "(a{b=\"c\"}\n# x) > 5") }
}
