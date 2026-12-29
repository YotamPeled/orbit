//! Numbers from a project's own database: a named query that Orbit runs on a schedule. Only counts are kept, never rows.
use crate::{database::{name, role}, engine::Engine, serve::utc, state::State};
use anyhow::{Context, Result, bail};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, time::Duration};

const READER: &str = "orbit_reader";
const ROWS: usize = 5000;
const LABELS: usize = 50;

#[derive(Debug, Clone, PartialEq)] pub struct Point { pub at: i64, pub labels: String, pub value: f64 }
#[derive(Debug, Clone)] pub struct Number { pub project: String, pub env: String, pub name: String, pub sql: String, pub minutes: i64, pub dated: String, pub by: String, pub ran: Option<i64>, pub error: Option<String> }

impl State {
    pub fn numbers(&self) -> Result<Vec<Number>> {
        let db = self.db(); let mut q = db.prepare("SELECT project,env,name,sql,minutes,dated,by,ran,error FROM numbers ORDER BY project,env,name")?;
        Ok(q.query_map([], |r| Ok(Number { project: r.get(0)?, env: r.get(1)?, name: r.get(2)?, sql: r.get(3)?, minutes: r.get(4)?, dated: r.get(5)?, by: r.get(6)?, ran: r.get(7)?, error: r.get(8)? }))?.collect::<Result<_, _>>()?)
    }
    pub fn number(&self, p: &str, e: &str, n: &str) -> Result<Option<Number>> { Ok(self.numbers()?.into_iter().find(|x| x.project == p && x.env == e && x.name == n)) }
    /// The definition and its first result go in together. Dated results are the whole truth and replace the old ones; undated ones add a moment.
    fn keep_number(&self, n: &Number, points: &[Point], now: i64) -> Result<()> {
        let mut db = self.db(); let t = db.transaction()?;
        let before: Option<(String, String)> = rusqlite::OptionalExtension::optional(t.query_row("SELECT sql,dated FROM numbers WHERE project=?1 AND env=?2 AND name=?3", params![n.project, n.env, n.name], |r| Ok((r.get(0)?, r.get(1)?))))?;
        t.execute("INSERT INTO numbers(project,env,name,sql,minutes,dated,by,ran) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(project,env,name) DO UPDATE SET sql=excluded.sql,minutes=excluded.minutes,dated=excluded.dated,by=excluded.by,ran=excluded.ran,error=NULL", params![n.project, n.env, n.name, n.sql, n.minutes, n.dated, n.by, now])?;
        // another query means other numbers: the old ones must not stand beside them
        if !n.dated.is_empty() || before.is_some_and(|b| b != (n.sql.clone(), n.dated.clone())) { t.execute("DELETE FROM points WHERE project=?1 AND env=?2 AND name=?3", params![n.project, n.env, n.name])?; }
        for x in points { t.execute("INSERT OR REPLACE INTO points VALUES(?1,?2,?3,?4,?5,?6)", params![n.project, n.env, n.name, x.at, x.labels, x.value])?; }
        t.execute("DELETE FROM points WHERE project=?1 AND env=?2 AND name=?3 AND ?4='' AND at<?5", params![n.project, n.env, n.name, n.dated, now - 400 * 86400])?;
        t.commit()?; Ok(())
    }
    fn number_failed(&self, n: &Number, now: i64, why: &str) -> Result<()> { self.db().execute("UPDATE numbers SET ran=?4, error=?5 WHERE project=?1 AND env=?2 AND name=?3", params![n.project, n.env, n.name, now, why])?; Ok(()) }
    fn forget_number(&self, p: &str, e: &str, n: &str) -> Result<bool> {
        let mut db = self.db(); let t = db.transaction()?; let k = t.execute("DELETE FROM numbers WHERE project=?1 AND env=?2 AND name=?3", params![p, e, n])?; t.execute("DELETE FROM points WHERE project=?1 AND env=?2 AND name=?3", params![p, e, n])?; t.commit()?; Ok(k > 0)
    }
    /// Oldest first.
    pub fn points(&self, p: &str, e: &str, n: &str, from: i64, to: i64) -> Result<Vec<Point>> {
        let db = self.db(); let mut q = db.prepare("SELECT at,labels,value FROM points WHERE project=?1 AND env=?2 AND name=?3 AND at BETWEEN ?4 AND ?5 ORDER BY at,labels")?;
        Ok(q.query_map(params![p, e, n, from, to], |r| Ok(Point { at: r.get(0)?, labels: r.get(1)?, value: r.get(2)? }))?.collect::<Result<_, _>>()?)
    }
}

/// One statement only, so nothing can follow it and change the limits it runs under.
fn wrap(sql: &str) -> Result<String> {
    let s = sql.trim().trim_end_matches(';').trim(); if s.is_empty() { bail!("the query is empty") } if s.contains(';') { bail!("one statement only, without `;` inside") }
    if s.contains("--") || s.contains("/*") { bail!("leave comments out of the query") }
    Ok(format!("SELECT to_jsonb(q) || jsonb_build_object(' at', extract(epoch from (to_jsonb(q)->>'at')::timestamptz)) FROM ({s}) q LIMIT {}", ROWS + 1))
}
/// What came back, checked: the points and how they are dated (`day`, `at`, or not at all).
fn read(out: &str, now: i64) -> Result<(Vec<Point>, String)> {
    let rows: Vec<Map<String, Value>> = out.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).with_context(|| format!("not a row: {}", l.chars().take(200).collect::<String>()))).collect::<Result<_>>()?;
    if rows.len() > ROWS { bail!("more than {ROWS} rows; group them, for example by day") }
    let Some(first) = rows.first() else { return Ok((vec![], String::new())) };
    if !first.contains_key("value") { bail!("the query must return a column named `value`; it returned: {}", first.keys().filter(|k| *k != " at").cloned().collect::<Vec<_>>().join(", ")) }
    let dated = if first.contains_key("day") { "day" } else if first.contains_key("at") { "at" } else { "" }; if first.contains_key("day") && first.contains_key("at") { bail!("return either `day` or `at`, not both") }
    let (mut points, mut kinds, mut seen) = (vec![], BTreeSet::new(), BTreeSet::new());
    for mut r in rows {
        let moment = r.remove(" at").unwrap_or(Value::Null); r.remove("at");
        let value = match r.remove("value") { Some(Value::Number(n)) => n.as_f64().context("not a number")?, Some(Value::Null) => bail!("`value` is empty in a row; use coalesce(…, 0) if empty means zero"), v => bail!("`value` must be a number, it is {}", v.unwrap_or_default()) };
        let at = match dated {
            "day" => { let d = r.remove("day").unwrap_or_default(); let d = d.as_str().unwrap_or_default().to_string(); day(&d).with_context(|| format!("`day` must be a date like 2026-12-27, it is `{d}`; use (created_at AT TIME ZONE 'Asia/Jerusalem')::date"))? }
            "at" => moment.as_f64().context("`at` is empty in a row")? as i64, _ => now };
        for (k, v) in &r { let t = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
            if t.contains('@') || t.chars().count() > 80 { bail!("column `{k}` holds something that looks like an address or a text. Only counts and short group names are stored: group by something else") } }
        let labels = serde_json::to_string(&r)?; kinds.insert(labels.clone());
        if kinds.len() > LABELS { bail!("more than {LABELS} different groups; keep the biggest ones or group by something broader. People must never be a group") }
        if !seen.insert((at, labels.clone())) { bail!("two rows for the same {}; group the query so each comes once", if dated.is_empty() { "group" } else { "time and group" }) }
        points.push(Point { at, labels, value });
    }
    points.sort_by(|a, b| (a.at, &a.labels).cmp(&(b.at, &b.labels)));
    Ok((points, dated.into()))
}
/// Midnight UTC of a written date; used as the name of the day, not as a moment.
pub fn day(s: &str) -> Option<i64> {
    let mut i = s.split('-').map(|x| x.parse::<i64>().ok()); let (y, m, d) = (i.next()??, i.next()??, i.next()??); if i.next().is_some() || s.len() != 10 || !(1..=12).contains(&m) || !(1..=31).contains(&d) { return None }
    let y2 = if m <= 2 { y - 1 } else { y }; let era = y2.div_euclid(400); let yoe = y2 - era * 400; let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let t = (era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468) * 86400; (utc(t as u64).get(..10) == Some(s)).then_some(t)
}

impl Engine {
    async fn read_only(&self, p: &str, e: &str) -> Result<()> {
        let (c, r) = (name(p, e), role(p));
        if self.sql(&c, "postgres", &format!("SELECT 1 FROM pg_roles WHERE rolname='{READER}'")).await?.is_empty() { self.sql(&c, "postgres", &format!("CREATE ROLE {READER} LOGIN CONNECTION LIMIT 3")).await?; }
        for q in [format!("ALTER ROLE {READER} SET default_transaction_read_only=on"), format!("ALTER ROLE {READER} SET statement_timeout='15s'"), format!("GRANT pg_read_all_data TO {READER}"), format!("GRANT CONNECT ON DATABASE \"{r}\" TO {READER}")] { self.sql(&c, "postgres", &q).await?; } Ok(())
    }
    async fn count(&self, p: &str, e: &str, sql: &str, now: i64) -> Result<(Vec<Point>, String)> {
        let q = wrap(sql)?; let (c, r) = (name(p, e), role(p));
        let cmd = ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-U", READER, "-d", &r, "-c", &q]; let go = self.exec(&c, "postgres", &cmd);
        read(&tokio::time::timeout(Duration::from_secs(20), go).await.context("the query took longer than 15 s and was stopped; make it lighter")??, now)
    }
}

/// Runs what is due, one after another, so numbers never crowd a database.
pub async fn due(e: &Engine) -> Result<()> { for n in e.state.numbers()? { if n.ran.is_none_or(|r| crate::monitor::secs() - r >= n.minutes * 60) { again(e, n).await? } } Ok(()) }
/// Counts these again now unless that was done within the last minute: whoever checks a dashboard compares it with the present.
pub async fn fresh(e: &Engine, p: &str, en: &str, names: &BTreeSet<String>) -> Result<()> { for n in e.state.numbers()? { if n.project == p && n.env == en && names.contains(&n.name) && n.ran.is_none_or(|r| crate::monitor::secs() - r >= 60) { again(e, n).await? } } Ok(()) }
async fn again(e: &Engine, n: Number) -> Result<()> {
    let now = crate::monitor::secs(); if e.state.live(&n.project, &n.env)?.is_none() { return Ok(()) }
    match e.count(&n.project, &n.env, &n.sql, now).await {
        // no rows says nothing about how they are dated, so that stays as it was
        Ok((x, d)) => { let n = Number { dated: if x.is_empty() { n.dated.clone() } else { d }, ..n }; e.state.keep_number(&n, &x, now)?; if let Err(x) = publish(&n, &x).await { eprintln!("number {}: {x:#}", n.name) } }
        Err(x) => { eprintln!("number {} of {}/{}: {x:#}", n.name, n.project, n.env); e.state.number_failed(&n, now, &format!("{x:#}").chars().take(400).collect::<String>())? }
    } Ok(())
}
/// Undated numbers also become a measurement, which is what alerts can watch.
async fn publish(n: &Number, points: &[Point]) -> Result<()> {
    if !n.dated.is_empty() || points.is_empty() { return Ok(()) } let q = |s: &str| serde_json::to_string(s);
    let mut t = String::new();
    for x in points { let l: Map<String, Value> = serde_json::from_str(&x.labels)?; let mut s = format!("project={},environment={},name={}", q(&n.project)?, q(&n.env)?, q(&n.name)?);
        for (k, v) in &l { let k: String = k.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect(); if !["project", "environment", "name"].contains(&k.as_str()) { s.push_str(&format!(",g_{k}={}", q(&v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))?)) } }
        t.push_str(&format!("orbit_number{{{s}}} {}\n", x.value)) }
    crate::monitor::store(t).await
}

#[derive(Deserialize, Clone, Copy, PartialEq)] #[serde(rename_all = "lowercase")] pub enum Do { List, Tables, Save, Remove }
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Ask { action: Do, project: String, environment: String, name: Option<String>, sql: Option<String>, minutes: Option<i64> }
pub async fn number(e: &Engine, a: Ask, by: &str) -> Result<Value> {
    let (p, en) = (a.project, a.environment); let live = e.state.live(&p, &en)?.with_context(|| format!("nothing is live for {p}/{en}"))?;
    if a.action != Do::List && a.action != Do::Remove && live.plan.database.is_none() { bail!("{p}/{en} has no database") }
    let show = |x: &[Point]| x.iter().rev().take(10).map(|x| json!({"when": utc(x.at.max(0) as u64), "groups": serde_json::from_str::<Value>(&x.labels).unwrap_or_default(), "value": x.value})).collect::<Vec<_>>();
    match a.action {
        Do::List => { let mut l = vec![]; for n in e.state.numbers()?.into_iter().filter(|n| n.project == p && n.env == en) { let x = e.state.points(&p, &en, &n.name, 0, i64::MAX)?;
            l.push(json!({"name": n.name, "sql": n.sql, "every_minutes": n.minutes, "last_run": n.ran.map(|t| utc(t as u64)), "error": n.error, "stored": x.len(), "newest": show(&x).into_iter().take(3).collect::<Vec<_>>(), "by": n.by})) } Ok(json!({"numbers": l})) }
        Do::Tables => { e.read_only(&p, &en).await?; let o = e.sql(&name(&p, &en), &role(&p), "SELECT table_schema||'.'||table_name||': '||string_agg(column_name||' '||data_type, ', ' ORDER BY ordinal_position) FROM information_schema.columns WHERE table_schema NOT IN ('pg_catalog','information_schema') GROUP BY table_schema,table_name ORDER BY 1 LIMIT 300").await?; Ok(json!({"tables": o.lines().collect::<Vec<_>>()})) }
        Do::Save => {
            let n = a.name.context("give a name")?; if n.is_empty() || n.len() > 60 || !n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') { bail!("a name is lowercase letters, digits and _, like new_accounts_per_day") }
            let sql = a.sql.context("give the query")?; let minutes = a.minutes.unwrap_or(15); if !(1..=1440).contains(&minutes) { bail!("minutes is 1 to 1440") }
            e.read_only(&p, &en).await?; let now = crate::monitor::secs(); let (x, dated) = e.count(&p, &en, &sql, now).await.context("nothing was saved")?;
            let n = Number { project: p, env: en, name: n, sql, minutes, dated, by: by.into(), ran: None, error: None }; let was = e.state.number(&n.project, &n.env, &n.name)?.map(|o| o.sql); e.state.keep_number(&n, &x, now)?; publish(&n, &x).await?;
            Ok(json!({"saved": n.name, "replaced_query": was.filter(|w| *w != n.sql), "rows": x.len(), "sum": x.iter().map(|x| x.value).sum::<f64>(), "newest": show(&x), "note": if x.is_empty() { "THE QUERY RETURNED NOTHING: check table, column and condition before telling anybody it works" } else if n.dated.is_empty() { "one value per run, from now on; alerts can watch it as the metric orbit_number" } else { "the past is filled in; each run replaces all of it with what the database says then. Alerts need a query without day or at" }}))
        }
        Do::Remove => { let n = a.name.context("give the name")?; let o = e.state.number(&p, &en, &n)?.context("there is no such number")?; e.state.forget_number(&p, &en, &n)?; Ok(json!({"removed": n, "sql": o.sql, "note": "panels that show it are now empty"})) }
    }
}
pub fn may_look(a: &Value) -> bool { matches!(a["action"].as_str(), Some("list" | "tables")) }

#[cfg(test)]
mod tests {
    use super::*;
    fn n(dated: &str, sql: &str) -> Number { Number { project: "a".into(), env: "prod".into(), name: "x".into(), sql: sql.into(), minutes: 1, dated: dated.into(), by: "t".into(), ran: None, error: None } }
    #[test] fn days() { assert_eq!(day("1970-01-02"), Some(86400)); assert_eq!(day("2026-12-27"), Some(1_798_329_600)); for x in ["2026-02-30", "2026-1-1", "", "2026-12-27T00"] { assert_eq!(day(x), None, "{x}") } }
    #[test] fn one_statement() { assert!(wrap("select 1 as value;").is_ok()); for q in ["", "select 1; drop table x", "select 1) q; set x=1 --"] { assert!(wrap(q).is_err(), "{q}") } }
    #[test] fn rows() {
        let (p, d) = read("{\"day\":\"2026-12-27\",\"value\":12,\"plan\":\"free\",\" at\":null}\n", 5).unwrap(); assert_eq!((p, d.as_str()), (vec![Point { at: 1_798_329_600, labels: "{\"plan\":\"free\"}".into(), value: 12.0 }], "day"));
        assert_eq!(read("{\"value\":3,\" at\":null}", 77).unwrap().0[0].at, 77);
        for (bad, why) in [("{\"n\":1}", "value"), ("{\"value\":1,\"who\":\"a@b.c\"}", "address"), ("{\"value\":null}", "coalesce"), ("{\"value\":1}\n{\"value\":2}", "two rows"), ("{\"value\":1,\"day\":\"27/12\"}", "date")] { assert!(format!("{:#}", read(bad, 1).unwrap_err()).contains(why), "{bad}") }
    }
    #[test] fn dated_replaces_and_undated_adds() {
        let s = State::open(std::path::Path::new(":memory:")).unwrap(); let p = |at, v| Point { at, labels: "{}".into(), value: v }; let all = |s: &State| s.points("a", "prod", "x", 0, i64::MAX).unwrap().iter().map(|x| (x.at, x.value)).collect::<Vec<_>>();
        s.keep_number(&n("day", "q"), &[p(86400, 5.0), p(172800, 7.0)], 9).unwrap(); s.keep_number(&n("day", "q"), &[p(172800, 6.0)], 10).unwrap(); assert_eq!(all(&s), [(172800, 6.0)], "a deleted account leaves the past too");
        s.keep_number(&n("", "q2"), &[p(100, 1.0)], 100).unwrap(); s.keep_number(&n("", "q2"), &[p(200, 2.0)], 200).unwrap(); assert_eq!(all(&s), [(100, 1.0), (200, 2.0)], "the old query's numbers are gone, the new ones add up");
        assert!(s.forget_number("a", "prod", "x").unwrap()); assert!(all(&s).is_empty());
    }
}
