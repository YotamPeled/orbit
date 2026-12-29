//! Dashboards: what is saved, its versions, and what each panel shows right now. People look, agents change.
use crate::{engine::Engine, monitor::{form, hash, http, secs, slug}, numbers::day, serve::utc, state::{Release, State}};
use anyhow::{Context, Result, bail};
use jiff::{Timestamp, ToSpan, tz::TimeZone};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)] #[serde(rename_all = "lowercase")] pub enum Show { Line, Bar, Number, Table, Logs }
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)] #[serde(rename_all = "lowercase")] pub enum Per { Hour, Day }
/// Exactly one of metrics, events, number and logs says where the data comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] #[serde(deny_unknown_fields)]
pub struct Panel { pub title: String, pub show: Show, #[serde(skip_serializing_if = "Option::is_none")] pub metrics: Option<String>, #[serde(skip_serializing_if = "Option::is_none")] pub events: Option<String>, #[serde(skip_serializing_if = "Option::is_none")] pub number: Option<String>, #[serde(skip_serializing_if = "Option::is_none")] pub logs: Option<String>, #[serde(skip_serializing_if = "Option::is_none")] pub per: Option<Per>, #[serde(skip_serializing_if = "Option::is_none")] pub unit: Option<String> }
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct Board { pub title: String, pub period: String, pub timezone: String, pub panels: Vec<Panel> }
#[derive(Debug, Clone)] pub struct Saved { pub id: String, pub version: i64, pub project: String, pub env: String, pub board: Option<Board>, pub by: String, pub message: String, pub at: String }

#[derive(Debug, Clone, Serialize)] #[serde(tag = "kind", rename_all = "lowercase")]
pub enum View { Chart { option: Value }, Number { text: String }, Table { columns: Vec<String>, rows: Vec<Vec<String>> }, Logs { lines: Vec<String> }, Empty { why: String } }
#[derive(Debug, Clone, Serialize)] pub struct Shown { pub title: String, /** When a number from the database was counted. */ pub note: String, #[serde(flatten)] pub view: View, #[serde(skip)] pub facts: Value }

impl State {
    fn boards(&self, filter: &str, p: &[&dyn rusqlite::ToSql]) -> Result<Vec<Saved>> {
        let db = self.db(); let mut q = db.prepare(&format!("SELECT id,version,project,env,body,by,message,at FROM boards b WHERE {filter} ORDER BY project,env,id,version DESC"))?;
        let r = q.query_map(p, |r| Ok((Saved { id: r.get(0)?, version: r.get(1)?, project: r.get(2)?, env: r.get(3)?, board: None, by: r.get(5)?, message: r.get(6)?, at: r.get(7)? }, r.get::<_, Option<String>>(4)?)))?;
        r.map(|x| { let (mut s, b) = x?; s.board = b.map(|b| serde_json::from_str(&b)).transpose()?; Ok(s) }).collect()
    }
    pub fn all_boards(&self) -> Result<Vec<Saved>> { self.boards("version=(SELECT max(version) FROM boards WHERE id=b.id) AND body IS NOT NULL", params![]) }
    /// The newest version; a removed one has no board.
    pub fn board(&self, id: &str) -> Result<Option<Saved>> { Ok(self.boards("id=?1 AND version=(SELECT max(version) FROM boards WHERE id=?1)", params![id])?.pop()) }
    fn board_history(&self, id: &str) -> Result<Vec<Saved>> { self.boards("id=?1", params![id]) }
    /// `read` is the version the change was made from, 0 for a new one. The database itself lets only one change per version through.
    fn save_board(&self, id: &str, read: i64, p: &str, e: &str, b: Option<&Board>, by: &str, message: &str) -> Result<i64> {
        let mut db = self.db(); let t = db.transaction()?; let now: Option<i64> = t.query_row("SELECT max(version) FROM boards WHERE id=?1", [id], |r| r.get(0)).optional()?.flatten();
        if now.unwrap_or(0) != read { bail!("somebody changed this dashboard since you read it (it is at version {}, you read {read}). Nothing was saved: get it again and repeat your change on the new version", now.unwrap_or(0)) }
        t.execute("INSERT INTO boards(id,version,project,env,body,by,message) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![id, read + 1, p, e, b.map(serde_json::to_string).transpose()?, by, message])?; t.commit()?; Ok(read + 1)
    }
}

/// Seconds of "30m", "24h" or "7d".
pub fn period(s: &str) -> Result<i64> { let (n, u) = s.split_at(s.len() - s.chars().next_back().map_or(0, char::len_utf8)); let k = match u { "m" => 60, "h" => 3600, "d" => 86400, _ => bail!("a period is like 30m, 24h or 7d, not `{s}`") }; let x = n.parse::<i64>().ok().and_then(|n| n.checked_mul(k)).context("a period is like 30m, 24h or 7d")?; if !(600..=400 * 86400).contains(&x) { bail!("a period is 10m to 400d") } Ok(x) }
fn zone(s: &str) -> Result<TimeZone> { TimeZone::get(s).with_context(|| format!("`{s}` is not a time zone; use a name like Asia/Jerusalem")) }

impl Board {
    fn check(&self) -> Result<()> {
        period(&self.period)?; zone(&self.timezone)?; if self.title.trim().is_empty() { bail!("give a title") } if self.panels.is_empty() || self.panels.len() > 24 { bail!("1 to 24 panels") }
        for p in &self.panels { let of = [&p.metrics, &p.events, &p.number, &p.logs].iter().filter(|x| x.is_some()).count(); let t = &p.title;
            if of != 1 { bail!("panel `{t}`: give exactly one of metrics, events, number, logs") } if (p.show == Show::Logs) != p.logs.is_some() { bail!("panel `{t}`: `logs` and show: logs go together") }
            if p.events.as_ref().is_some_and(|q| !q.contains("stats")) { bail!("panel `{t}`: an events query ends in `| stats …`, like `event:page_open | stats by (page) count() opened`") }
            if p.events.is_some() && p.show == Show::Line && p.per.is_none() { bail!("panel `{t}`: a line of events needs `per`: hour or day") } } Ok(())
    }
}

type Series = Vec<(String, Vec<Option<f64>>)>;
/// Bars by name or by day, or lines over moments. Plain data only, so page and picture cannot differ.
pub fn bars(names: &[String], s: &[(String, Vec<Option<f64>>)], unit: &str, line: bool) -> Value { chart(json!({"type": "category", "data": names}), s.iter().map(|(n, v)| json!({"name": n, "type": if line { "line" } else { "bar" }, "stack": if line { Value::Null } else { json!("all") }, "barMaxWidth": 48, "data": v})).collect(), s.len() > 1, unit) }
fn lines(at: &[i64], s: &Series, unit: &str) -> Value { chart(json!({"type": "time"}), s.iter().map(|(n, v)| json!({"name": n, "type": "line", "showSymbol": v.iter().flatten().count() < 3 || at.len() < 3, "lineStyle": {"width": 1.5}, "data": at.iter().zip(v).map(|(t, v)| json!([t * 1000, v])).collect::<Vec<_>>()})).collect(), s.len() > 1, unit) }
fn chart(x: Value, mut s: Vec<Value>, legend: bool, unit: &str) -> Value {
    s.sort_by_key(|x| x["name"].as_str().unwrap_or_default().to_string()); // by name, so one service has one colour in every chart
    json!({"useUTC": true, "animation": false, "textStyle": {"fontFamily": "Liberation Sans, Arial, sans-serif"}, "color": ["#2f6fde", "#e07b39", "#2e9e5b", "#a259c4", "#c9a227", "#d64545", "#3aa6b9", "#7a7f87"], "tooltip": {"trigger": "axis", "confine": true}, "legend": {"show": legend, "bottom": 0, "type": "scroll", "icon": "roundRect"},
        "grid": {"left": 56, "right": 16, "top": 26, "bottom": if legend { 52 } else { 28 }}, "xAxis": x, "yAxis": {"type": "value", "name": unit, "nameTextStyle": {"align": "left"}}, "series": s})
}
/// Values and unit as a person reads them.
fn scale(unit: &str, s: &mut Series) -> String {
    let top = s.iter().flat_map(|x| &x.1).flatten().fold(0f64, |a, b| a.max(b.abs()));
    let (k, u) = match unit { "bytes" => if top >= 1e9 { (1e9, "GB") } else if top >= 1e6 { (1e6, "MB") } else { (1e3, "KB") }, "seconds" if top < 1.0 => (1e-3, "ms"), "seconds" if top >= 7200.0 => (3600.0, "hours"), "seconds" if top >= 120.0 => (60.0, "minutes"), u => (1.0, u) };
    for v in s.iter_mut().flat_map(|x| &mut x.1).flatten() { *v = (*v / k * 1000.0).round() / 1000.0 } u.into()
}
/// The name a query gives its result, as in `count() opened`.
fn counted(p: &Panel) -> Option<String> { let w = p.events.as_ref()?.rsplit('|').next()?.rsplit(')').next()?.trim().trim_start_matches("as ").trim(); (!w.is_empty() && w.chars().all(|c| c.is_alphanumeric() || c == '_')).then(|| w.replace('_', " ")) }
fn plain(v: f64) -> String { let s = if v.fract() == 0.0 { format!("{v:.0}") } else if v.abs() >= 100.0 { format!("{v:.0}") } else { format!("{v:.2}") }; let (sign, r) = s.strip_prefix('-').map_or(("", s.as_str()), |r| ("-", r)); let (i, f) = r.split_once('.').map_or((r, String::new()), |(i, f)| (i, format!(".{f}")));
    let g = i.as_bytes().rchunks(3).rev().map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(","); format!("{sign}{g}{f}") }

/// What came out of a store: one value per group and bucket. Buckets are days (named), moments, or a single total.
struct Table { days: Vec<String>, at: Vec<i64>, groups: BTreeMap<String, Vec<Option<f64>>> }
impl Table {
    fn put(&mut self, g: String, i: usize, v: f64) { let n = self.days.len().max(self.at.len()).max(1); if let Some(x) = self.groups.entry(g).or_insert_with(|| vec![None; n]).get_mut(i) { *x = Some(v) } }
    /// Largest first; the rest is counted, not dropped in silence.
    fn series(&self, most: usize) -> (Series, usize) { let mut s: Series = self.groups.iter().map(|(a, b)| (a.clone(), b.clone())).collect(); let sum = |x: &[Option<f64>]| x.iter().flatten().sum::<f64>(); s.sort_by(|a, b| sum(&b.1).total_cmp(&sum(&a.1))); let n = s.len(); s.truncate(most); (s, n - n.min(most)) }
}
fn group(l: &Value) -> String { let v: Vec<String> = l.as_object().into_iter().flatten().filter(|(k, _)| !["project", "environment", "__name__"].contains(&k.as_str())).map(|(_, v)| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect(); v.join(" · ") }
fn sample(v: &Value) -> Option<f64> { v.as_str()?.parse::<f64>().ok().filter(|x| x.is_finite()) }

/// The days a period touches in a time zone: name, first moment, last moment. A day may have 23 or 25 hours.
fn days(tz: &TimeZone, now: i64, secs: i64) -> Result<Vec<(String, i64, i64)>> {
    let today = Timestamp::from_second(now)?.to_zoned_datetime(tz.clone()).date(); let n = ((secs + 86399) / 86400).max(1);
    (0..n).rev().map(|i| { let d = today.checked_sub(i.days())?; let a = d.to_zoned_datetime(tz.clone())?.timestamp().as_second(); let b = d.checked_add(1.day())?.to_zoned_datetime(tz.clone())?.timestamp().as_second(); Ok((d.to_string(), a, b.min(now))) }).collect()
}

async fn stats(q: &str, from: i64, to: i64, step: Option<i64>) -> Result<Vec<Value>> {
    let mut f = vec![("query", q.to_string()), ("start", from.to_string()), ("end", to.to_string())]; let path = if let Some(s) = step { f.push(("step", format!("{s}s"))); "stats_query_range" } else { f.push(("time", to.to_string())); "stats_query" };
    let r = http().post(format!("http://127.0.0.1:9428/select/logsql/{path}")).header("content-type", "application/x-www-form-urlencoded").body(form(&f)).send().await.context("the event store does not answer; this does not mean zero")?;
    let ok = r.status().is_success(); let t = r.text().await?; if !ok { bail!("the events query was refused: {}", t.chars().take(400).collect::<String>()) } let v: Value = serde_json::from_str(&t)?; Ok(v["data"]["result"].as_array().cloned().unwrap_or_default())
}

async fn table(e: &Engine, s: &Saved, p: &Panel, tz: &TimeZone, now: i64, secs: i64) -> Result<Table> {
    let total = matches!(p.show, Show::Number | Show::Table) && p.per.is_none() || p.show == Show::Bar && p.per.is_none(); let mut t = Table { days: vec![], at: vec![], groups: BTreeMap::new() };
    if let Some(n) = &p.number {
        let d = e.state.number(&s.project, &s.env, n)?.with_context(|| format!("there is no number `{n}`; make it with the number tool"))?;
        if d.dated == "day" {
            let l = days(tz, now, secs)?; let from = l.first().and_then(|x| day(&x.0)).unwrap_or(0); let x = e.state.points(&s.project, &s.env, n, from, i64::MAX)?; if !total { t.days = l.iter().map(|x| x.0.clone()).collect() }
            for x in x { let g = group(&serde_json::from_str(&x.labels)?); if total { let v = x.value + t.groups.get(&g).and_then(|v| v[0]).unwrap_or(0.0); t.put(g, 0, v) } else if let Some(i) = t.days.iter().position(|d| day(d) == Some(x.at)) { t.put(g, i, x.value) } }
        } else {
            let x = e.state.points(&s.project, &s.env, n, now - secs, now)?; if !total { t.at = x.iter().map(|x| x.at).collect::<BTreeSet<_>>().into_iter().collect() }
            for x in x { let g = group(&serde_json::from_str(&x.labels)?); if total { let v = if d.dated == "at" { x.value + t.groups.get(&g).and_then(|v| v[0]).unwrap_or(0.0) } else { x.value }; t.put(g, 0, v) } else if let Ok(i) = t.at.binary_search(&x.at) { t.put(g, i, x.value) } }
        }
        if let Some(x) = d.error && t.groups.is_empty() { bail!("the last run failed: {x}") } return Ok(t)
    }
    let own = |q: &str| format!("{{project=\"{}\",environment=\"{}\",service=\"events\"}} {q}", s.project, s.env);
    // a query with several results names each of them
    let names = |r: &[Value]| r.iter().map(|x| x["metric"]["__name__"].as_str().unwrap_or("").to_string()).collect::<BTreeSet<_>>().len() > 1;
    let label = |x: &Value, many: bool| { let g = group(&x["metric"]); let n = x["metric"]["__name__"].as_str().unwrap_or(""); if many { if g.is_empty() { n.into() } else { format!("{g} · {n}") } } else { g } };
    if p.per == Some(Per::Day) && !total {
        let l = days(tz, now, secs)?; t.days = l.iter().map(|x| x.0.clone()).collect(); let mut got = vec![];
        for c in l.chunks(6) { got.extend(futures_util::future::try_join_all(c.iter().map(|(_, a, b)| async move { match (&p.events, &p.metrics) { (Some(q), _) => stats(&own(q), *a, *b, None).await, (_, Some(q)) => e.prom("query", &[("query", q.replace("[W]", &format!("[{}s]", (b - a).max(60)))), ("time", b.to_string())]).await, _ => Ok(vec![]) } })).await?) }
        let many = names(&got.concat()); for (i, r) in got.iter().enumerate() { for x in r { if let Some(v) = sample(&x["value"][1]) { t.put(label(x, many), i, v) } } } return Ok(t)
    }
    let r = match (&p.events, &p.metrics) {
        (Some(q), _) if total => stats(&own(q), now - secs, now, None).await?, (_, Some(q)) if total => e.prom("query", &[("query", q.replace("[W]", &format!("[{secs}s]"))), ("time", now.to_string())]).await?,
        (Some(q), _) => { t.at = (((now - secs) / 3600)..=(now / 3600)).map(|x| x * 3600).collect(); stats(&own(q), now - secs, now, Some(3600)).await? }
        // whole hours are measured at their end and named by their start; the present one is measured until now
        (_, Some(q)) if p.per == Some(Per::Hour) => { let last = now / 3600 * 3600; let n = secs / 3600; t.at = (0..=n).rev().map(|i| last - i * 3600).collect(); let ask = |w: i64| q.replace("[W]", &format!("[{}s]", w.max(60)));
            let (whole, rest) = ([("query", ask(3600)), ("start", (last - (n - 1).max(0) * 3600).to_string()), ("end", last.to_string()), ("step", "3600".into()), ("nocache", "1".into())], [("query", ask(now - last)), ("time", now.to_string())]); let (mut r, part) = tokio::try_join!(e.prom("query_range", &whole), e.prom("query", &rest))?;
            for y in r.iter_mut().flat_map(|x| x["values"].as_array_mut().into_iter().flatten()) { y[0] = json!(y[0].as_f64().unwrap_or(0.0) - 3600.0) } r.extend(part.into_iter().map(|x| json!({"metric": x["metric"], "values": [[last, x["value"][1]]]}))); r }
        // up to this very moment, not to the last round step
        (_, Some(q)) => { let step = (secs / 180).max(15); let n = secs / step; t.at = (0..=n).rev().map(|i| now - i * step).collect(); e.prom("query_range", &[("query", q.replace("[W]", &format!("[{}s]", step.max(60)))), ("start", (now - n * step).to_string()), ("end", now.to_string()), ("step", step.to_string()), ("nocache", "1".into())]).await? }
        _ => vec![] };
    let many = names(&r) && p.events.is_some();
    for x in &r { let g = label(x, many); if total { if let Some(v) = sample(&x["value"][1]) { t.put(g, 0, v) } } else { for y in x["values"].as_array().into_iter().flatten() { if let (Some(a), Some(v)) = (y[0].as_f64(), sample(&y[1])) && let Ok(i) = t.at.binary_search(&(a as i64)) { t.put(g.clone(), i, v) } } } }
    Ok(t)
}

/// Takes away what stands before the first value that is not zero.
fn blank(t: &mut Table) { let n = t.days.len().max(t.at.len()); let first = (0..n).find(|i| t.groups.values().any(|v| v[*i].is_some_and(|x| x != 0.0))).unwrap_or(n); for v in t.groups.values_mut() { for x in &mut v[..first] { *x = None } } }
/// Numbers first, then charts and tables, then logs; otherwise as they were given. For the page and the picture.
pub fn ordered(mut v: Vec<Shown>) -> Vec<Shown> { v.sort_by_key(|p| match p.view { View::Number { .. } => 0, View::Logs { .. } => 2, _ => 1 }); v }

async fn show(e: &Engine, s: &Saved, p: &Panel, tz: &TimeZone, now: i64, secs: i64) -> Result<Shown> {
    let number = match &p.number { Some(n) => e.state.number(&s.project, &s.env, n)?, _ => None };
    let note = number.as_ref().map(|n| if n.error.is_some() { "OLD: the last count failed".to_string() } else { n.ran.and_then(|t| Timestamp::from_second(t).ok()).map(|t| format!("counted {}", t.to_zoned_datetime(tz.clone()).strftime("%H:%M"))).unwrap_or_default() }).unwrap_or_default();
    let done = |view, mut facts: Value| { if let Some(x) = number.as_ref().and_then(|n| n.error.as_ref()) { facts["error"] = json!(format!("the last count failed, so this is old: {x}")) } Ok(Shown { title: p.title.clone(), note: note.clone(), view, facts }) };
    if let Some(q) = &p.logs { let l = crate::monitor::lines(&format!("{{project=\"{}\",environment=\"{}\"}} {q}", s.project, s.env), now - secs, now, 60).await?; let n = l.len(); let l: Vec<String> = l.into_iter().map(|(t, m)| format!("{} {m}", Timestamp::from_second(t).map(|t| t.to_zoned_datetime(tz.clone()).strftime("%m-%d %H:%M:%S").to_string()).unwrap_or_default())).collect();
        return if n == 0 { done(View::Empty { why: "no line matches in this period".into() }, json!({"has_data": false})) } else { done(View::Logs { lines: l }, json!({"has_data": true, "lines": n})) } }
    let mut t = table(e, s, p, tz, now, secs).await?;
    // a count of nothing is 0 also when the event is misspelt or never sent; only an event that was seen once makes a true zero
    if let Some(q) = &p.events && t.groups.values().flatten().flatten().all(|v| *v == 0.0) {
        let what = q.split('|').next().unwrap_or("*"); let r = stats(&format!("{{project=\"{}\",environment=\"{}\",service=\"events\"}} {what} | stats count() n", s.project, s.env), now - 30 * 86400, now, None).await?;
        if r.first().and_then(|x| sample(&x["value"][1])).unwrap_or(0.0) == 0.0 { return done(View::Empty { why: "Nothing like this was recorded in the last 30 days: it did not happen yet, or it is not sent. This is not a measured zero".into() }, json!({"has_data": false, "never_seen": what.trim()})) } }
    // before the first event of its kind nothing was measured, so those days and hours stay empty instead of showing 0
    if let Some(q) = &p.events && !(t.days.is_empty() && t.at.is_empty()) {
        let start = t.at.first().copied().or(days(tz, now, secs)?.first().map(|d| d.1)).unwrap_or(now - secs); let r = if start > now - 30 * 86400 { stats(&format!("{{project=\"{}\",environment=\"{}\",service=\"events\"}} {} | stats count() n", s.project, s.env, q.split('|').next().unwrap_or("*")), now - 30 * 86400, start, None).await? } else { vec![] };
        if r.first().and_then(|x| sample(&x["value"][1])).unwrap_or(0.0) == 0.0 { blank(&mut t) }
    }
    let (mut g, more) = t.series(if p.show == Show::Table { 200 } else { 12 }); let sum: f64 = t.groups.values().flatten().flatten().sum();
    if g.is_empty() { return done(View::Empty { why: "no data in this period. That is not the same as zero".into() }, json!({"has_data": false})) }
    let raw: Vec<Value> = g.iter().take(8).map(|(n, v)| json!({"group": n, "newest": v.iter().rev().flatten().next(), "sum": v.iter().flatten().sum::<f64>(), "points": v.iter().flatten().count()})).collect(); let facts = json!({"has_data": true, "groups": raw, "sum_of_all": sum, "groups_left_out": more});
    let unit = scale(p.unit.as_deref().unwrap_or(""), &mut g); let named = |n: &str| if n.is_empty() { p.title.clone() } else { n.into() };
    let view = match p.show {
        Show::Number => { let v: f64 = g.iter().flat_map(|x| x.1.iter().rev().flatten().next()).sum(); View::Number { text: format!("{}{}{unit}", plain(v), if unit.is_empty() || unit == "%" { "" } else { " " }) } }
        Show::Table => { let k = if t.days.is_empty() { t.at.iter().map(|x| utc(*x as u64)).collect() } else { t.days.clone() }; if k.is_empty() { View::Table { columns: vec!["".into(), if !unit.is_empty() { unit.clone() } else { counted(p).unwrap_or("value".into()) }], rows: g.iter().map(|(n, v)| vec![named(n), v[0].map_or("–".into(), plain)]).collect() } }
            else { View::Table { columns: std::iter::once("".into()).chain(g.iter().take(6).map(|x| named(&x.0))).collect(), rows: k.iter().enumerate().rev().map(|(i, d)| std::iter::once(d.clone()).chain(g.iter().take(6).map(|x| x.1[i].map_or("–".into(), plain))).collect()).collect() } } }
        _ if !t.days.is_empty() => View::Chart { option: bars(&t.days.iter().map(|d| d[5..].to_string()).collect::<Vec<_>>(), &g.iter().map(|(n, v)| (named(n), v.clone())).collect::<Vec<_>>(), &unit, p.show == Show::Line) },
        _ if t.at.is_empty() => { // steps of a funnel read in their own order, everything else by size
            if g.iter().all(|x| x.0.split(' ').next().is_some_and(|w| w.trim_end_matches('.').parse::<f64>().is_ok())) { g.sort_by(|a, b| { let k = |s: &str| s.split(' ').next().and_then(|w| w.trim_end_matches('.').parse::<f64>().ok()).unwrap_or(0.0); k(&a.0).total_cmp(&k(&b.0)) }) }
            View::Chart { option: bars(&g.iter().map(|x| named(&x.0)).collect::<Vec<_>>(), &[(p.title.clone(), g.iter().map(|x| x.1[0]).collect())], &unit, false) } }
        // moments are moved to the dashboard's time zone, so everybody reads the same hours
        _ => { let at: Vec<i64> = t.at.iter().map(|x| x + Timestamp::from_second(*x).map(|t| tz.to_offset(t).seconds() as i64).unwrap_or(0)).collect(); let g: Series = g.iter().map(|(n, v)| (named(n), v.clone())).collect();
            let mut o = lines(&at, &g, &unit); if p.show == Show::Bar { for s in o["series"].as_array_mut().into_iter().flatten() { s["type"] = json!("bar"); s["stack"] = json!("all") } } View::Chart { option: o } }
    };
    done(view, facts)
}
/// Everything on a dashboard now. A panel that fails says so in its place and does not take the others with it.
pub async fn look(e: &Engine, s: &Saved, over: Option<&str>) -> Result<Vec<Shown>> {
    let b = s.board.as_ref().context("this dashboard was removed")?; let secs_ = period(over.unwrap_or(&b.period))?; let tz = zone(&b.timezone)?; let now = secs();
    Ok(futures_util::future::join_all(b.panels.iter().map(|p| async { show(e, s, p, &tz, now, secs_).await.unwrap_or_else(|x| Shown { title: p.title.clone(), note: String::new(), view: View::Empty { why: format!("{x:#}") }, facts: json!({"has_data": false, "error": format!("{x:#}")}) }) })).await)
}
async fn report(e: &Engine, s: &Saved, over: Option<&str>) -> Result<Value> {
    let used: BTreeSet<String> = s.board.iter().flat_map(|b| &b.panels).filter_map(|p| p.number.clone()).collect(); crate::numbers::fresh(e, &s.project, &s.env, &used).await?;
    let v = look(e, s, over).await?; let b = s.board.as_ref().context("removed")?; let empty: Vec<&str> = v.iter().filter(|x| x.facts["has_data"] != true || x.facts["error"].is_string()).map(|x| x.title.as_str()).collect(); let (title, about, w) = (b.title.clone(), format!("{}/{} · last {} · {}", s.project, s.env, over.unwrap_or(&b.period), b.timezone), ordered(v.clone()));
    let png = tokio::task::spawn_blocking(move || crate::draw::picture(&title, &about, &w)).await?;
    let mut o = json!({"panels": v.iter().map(|x| { let mut f = Map::new(); f.insert("title".into(), json!(x.title)); f.extend(x.facts.as_object().cloned().unwrap_or_default()); Value::Object(f) }).collect::<Vec<_>>(), "ready": empty.is_empty(), "next": if empty.is_empty() { "look at the picture, and compare the numbers with a source you trust before you report".to_string() } else { format!("NOT READY: nothing to show, or only old numbers, in {}. Find out why, or tell the person exactly which part has no data yet", empty.join(", ")) }});
    match png { Ok(p) => o["picture"] = json!(base64::Engine::encode(&base64::prelude::BASE64_STANDARD, p)), Err(x) => o["picture_error"] = json!(format!("{x:#}")) } Ok(o)
}

#[derive(Deserialize, Clone, Copy, PartialEq)] #[serde(rename_all = "lowercase")] pub enum Do { List, Get, Look, Save, History, Restore, Remove }
#[derive(Deserialize)] #[serde(deny_unknown_fields)] pub struct Ask { action: Do, project: String, environment: Option<String>, id: Option<String>, title: Option<String>, panels: Option<Vec<Panel>>, period: Option<String>, timezone: Option<String>, version: Option<i64>, message: Option<String> }
pub fn may_look(a: &Value) -> bool { matches!(a["action"].as_str(), Some("list" | "get" | "look" | "history")) }
pub async fn dashboard(e: &Engine, a: Ask, by: &str) -> Result<Value> {
    let link = |id: &str| -> Result<String> { Ok(e.home()?.map(|h| format!("{h}/d/{id}")).unwrap_or("Orbit has no address yet; try again in a minute".into())) };
    let of = |id: Option<&str>| -> Result<Saved> { let id = id.context("give the dashboard's id; list shows them")?; e.state.board(id)?.filter(|s| s.project == a.project && a.environment.as_ref().is_none_or(|x| *x == s.env)).with_context(|| format!("{} has no dashboard `{id}`", a.project)) };
    let message = a.message.as_deref().unwrap_or("");
    match a.action {
        Do::List => Ok(json!({"dashboards": e.state.all_boards()?.into_iter().filter(|s| s.project == a.project && a.environment.as_ref().is_none_or(|x| *x == s.env)).map(|s| Ok(json!({"id": s.id, "environment": s.env, "title": s.board.map(|b| b.title), "version": s.version, "link": link(&s.id)?}))).collect::<Result<Vec<_>>>()?})),
        Do::Get => { let s = of(a.id.as_deref())?; Ok(json!({"id": s.id, "version": s.version, "last_change": {"by": s.by, "why": s.message, "at": s.at}, "dashboard": s.board, "link": link(&s.id)?, "next": "to change it, save with this id and version and all panels it should have"})) }
        Do::Look => { let s = of(a.id.as_deref())?; let mut r = report(e, &s, a.period.as_deref()).await?; r["link"] = json!(link(&s.id)?); Ok(r) }
        Do::History => { let s = of(a.id.as_deref())?; Ok(json!({"versions": e.state.board_history(&s.id)?.into_iter().map(|v| json!({"version": v.version, "at": v.at, "by": v.by, "why": v.message, "title": v.board.as_ref().map(|b| &b.title), "panels": v.board.as_ref().map(|b| b.panels.iter().map(|p| &p.title).collect::<Vec<_>>()), "removed": v.board.is_none()})).collect::<Vec<_>>()})) }
        Do::Remove => { let s = of(a.id.as_deref())?; if s.board.is_none() { bail!("it is removed already") } let v = e.state.save_board(&s.id, s.version, &s.project, &s.env, None, by, if message.is_empty() { "removed" } else { message })?; Ok(json!({"removed": s.id, "note": format!("restore version {} brings it back", v - 1)})) }
        Do::Restore => { let s = of(a.id.as_deref())?; let want = a.version.context("give the version from history")?; let old = e.state.board_history(&s.id)?.into_iter().find(|v| v.version == want).and_then(|v| v.board).context("the history has no such version")?;
            e.state.save_board(&s.id, s.version, &s.project, &s.env, Some(&old), by, &format!("back to version {want}"))?; let s = of(Some(&s.id))?; let mut r = report(e, &s, None).await?; r["id"] = json!(s.id); r["version"] = json!(s.version); r["link"] = json!(link(&s.id)?); Ok(r) }
        Do::Save => {
            let old = a.id.is_some().then(|| of(a.id.as_deref())).transpose()?; let was = old.as_ref().and_then(|s| s.board.clone());
            let (id, env, read) = match &old { Some(s) => (s.id.clone(), s.env.clone(), a.version.context("give the version you read with get, so nobody's change is overwritten")?),
                None => { let en = a.environment.clone().context("give the environment")?; if e.state.live(&a.project, &en)?.is_none() { bail!("nothing is live for {}/{en}", a.project) } let t = a.title.as_deref().context("give a title")?; let id = uid(&a.project, &en, t);
                    let there = e.state.board(&id)?; if there.as_ref().is_some_and(|x| x.board.is_some()) { return Ok(json!({"error": format!("there already is a dashboard `{t}` with id {id}"), "changed_anything": false, "next": "get it, then save with its id and version"})) } (id, en, there.map_or(0, |x| x.version)) } };
            let b = Board { title: a.title.clone().or(was.as_ref().map(|b| b.title.clone())).context("give a title")?, period: a.period.clone().or(was.as_ref().map(|b| b.period.clone())).unwrap_or("24h".into()), timezone: a.timezone.clone().or(was.as_ref().map(|b| b.timezone.clone())).unwrap_or("UTC".into()), panels: a.panels.clone().or(was.map(|b| b.panels)).context("give the panels")? };
            b.check().context("nothing was saved")?; let trial = Saved { id: id.clone(), version: read, project: a.project.clone(), env: env.clone(), board: Some(b.clone()), by: by.into(), message: String::new(), at: String::new() };
            let r = report(e, &trial, None).await?; let wrong: Vec<String> = r["panels"].as_array().into_iter().flatten().filter_map(|p| p["error"].as_str().map(|x| format!("panel `{}`: {x}", p["title"].as_str().unwrap_or_default()))).collect(); if !wrong.is_empty() { bail!("nothing was saved. {}", wrong.join("; ")) }
            let v = e.state.save_board(&id, read, &a.project, &env, Some(&b), by, message)?; let mut r = r; r["id"] = json!(id); r["version"] = json!(v); r["link"] = json!(link(&id)?); Ok(r)
        }
    }
}
/// Short, fixed by project, environment and name, so the same name cannot be made twice.
fn uid(p: &str, e: &str, t: &str) -> String { format!("{}-{}", slug(t), hash(&format!("{p}/{e}/{}", t.to_lowercase()))) }

/// Every environment starts with one. Made once: later changes stay, and one that was removed stays removed.
pub fn first(e: &Engine, r: &Release) -> Result<()> {
    let id = uid(&r.project, &r.env, "overview"); if e.state.board(&id)?.is_some() { return Ok(()) } let s = format!("project=\"{}\",environment=\"{}\"", r.project, r.env);
    let m = |t: &str, q: String, unit: &str| Panel { title: t.into(), show: Show::Line, metrics: Some(q), events: None, number: None, logs: None, per: None, unit: Some(unit.into()) }; let ev = |t: &str, show, q: &str, per| Panel { title: t.into(), show, metrics: None, events: Some(q.into()), number: None, logs: None, per, unit: None };
    let mut v = vec![]; if r.plan.all_domains().next().is_some() { v = vec![ev("Pages opened, by hour", Show::Bar, "event:page_open | stats count() opened", Some(Per::Hour)), ev("Most opened pages", Show::Table, "event:page_open | stats by (page) count() opened", None),
        m("Requests per minute", format!("sum by (service) (increase_pure(traefik_service_requests_total{{{s}}}[5m])) / 5"), ""), m("Server errors", format!("sum by (service) (increase_pure(traefik_service_requests_total{{{s},code=~\"5..\"}}[W])) or 0 * sum by (service) (increase_pure(traefik_service_requests_total{{{s}}}[W]))"), ""), m("Response time, slowest 5 of 100", format!("histogram_quantile(0.95, sum by (service, le) (increase_pure(traefik_service_request_duration_seconds_bucket{{{s}}}[10m])))"), "seconds")] }
    v.extend([m("Memory", format!("max by (service) (container_memory_anon_bytes{{{s}}})"), "bytes"), m("Processor, percent of one core", format!("100 * sum by (service) (rate(container_cpu_usage_nanoseconds_total{{{s}}}[5m])) / 1e9"), "%"), Panel { title: "Newest log lines".into(), show: Show::Logs, metrics: None, events: None, number: None, logs: Some("-service:events".into()), per: None, unit: None }]);
    e.state.save_board(&id, 0, &r.project, &r.env, Some(&Board { title: format!("{} {}", r.project, r.env), period: "24h".into(), timezone: "UTC".into(), panels: v }), "orbit", "made by Orbit")?; Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn b(t: &str) -> Board { Board { title: t.into(), period: "24h".into(), timezone: "Asia/Jerusalem".into(), panels: vec![Panel { title: "x".into(), show: Show::Number, metrics: Some("up".into()), events: None, number: None, logs: None, per: None, unit: None }] } }
    #[test] fn versions() {
        let s = State::open(std::path::Path::new(":memory:")).unwrap(); let save = |read, x: Option<&Board>| s.save_board("i", read, "a", "prod", x, "t", "m");
        assert_eq!(save(0, Some(&b("1"))).unwrap(), 1); assert_eq!(save(1, Some(&b("2"))).unwrap(), 2); assert!(format!("{}", save(1, Some(&b("old"))).unwrap_err()).contains("somebody changed")); assert!(save(0, Some(&b("new"))).is_err());
        assert_eq!(s.board("i").unwrap().unwrap().board, Some(b("2"))); save(2, None).unwrap(); assert!(s.all_boards().unwrap().is_empty()); assert_eq!(s.board_history("i").unwrap().iter().map(|v| v.version).collect::<Vec<_>>(), [3, 2, 1]);
    }
    #[test] fn a_day_is_the_persons_day() {
        let tz = zone("Asia/Jerusalem").unwrap(); // 2026-12-27 22:30 UTC is already the 28th in Israel
        let d = days(&tz, 1_798_410_600, 2 * 86400).unwrap(); assert_eq!((d[0].0.as_str(), d[1].0.as_str(), d[1].1, d[1].2), ("2026-12-27", "2026-12-28", 1_798_408_800, 1_798_410_600));
        let long = days(&tz, Timestamp::from_second(0).unwrap().as_second() + 1_792_972_800, 3 * 86400).unwrap(); assert!(long.iter().any(|x| x.2 - x.1 == 25 * 3600) || long.iter().all(|x| x.2 - x.1 <= 86400));
    }
    #[test] fn checks() { assert!(b("t").check().is_ok()); let mut x = b("t"); x.panels[0].events = Some("a".into()); assert!(x.check().is_err()); let mut x = b("t"); x.timezone = "Israel time".into(); assert!(x.check().is_err()); for p in ["", "5", "1m", "9y", "500d", "é"] { assert!(period(p).is_err(), "{p}") } assert_eq!(period("7d").unwrap(), 604_800) }
    #[test] fn before_the_first_is_unknown() { let mut t = Table { days: vec!["a".into(), "b".into(), "c".into()], at: vec![], groups: BTreeMap::from([("".into(), vec![Some(0.0), Some(4.0), Some(0.0)])]) }; blank(&mut t); assert_eq!(t.groups[""], [None, Some(4.0), Some(0.0)], "a zero after the first is real"); }
    #[test] fn names_what_is_counted() { let p = |q: &str| Panel { events: Some(q.into()), ..b("t").panels[0].clone() }; assert_eq!(counted(&p("a | stats by (page) count() opened")).as_deref(), Some("opened")); assert_eq!(counted(&p("a | stats count()")), None); }
    #[test] fn reads_well() { assert_eq!([plain(1234567.0), plain(-1500.0), plain(0.5), plain(12.0)], ["1,234,567", "-1,500", "0.50", "12"]); let mut s = vec![("a".into(), vec![Some(0.25)])]; assert_eq!(scale("seconds", &mut s), "ms"); assert_eq!(s[0].1[0], Some(250.0)); }
}
