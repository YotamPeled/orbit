//! What visitors do: pages opened, seen by the web proxy, and events an app's pages send. One shape, one place that
//! cleans them. Nothing here keeps an address, a name, a browser or the part of an address after "?".
use crate::{engine::Engine, monitor::secs};
use anyhow::{Result, bail};
use opentelemetry_proto::tonic::{collector::logs::v1::ExportLogsServiceRequest, common::v1::{KeyValue, any_value}};
use prost::Message;
use serde_json::{Map, Value, json};

/// The event Orbit records by itself for every opened page.
pub const OPENED: &str = "page_open";
const MAX_FIELDS: usize = 12;

/// Only the path, with whatever could name a person or open a door taken out.
fn page(s: &str) -> String {
    let p = s.split(['?', '#']).next().unwrap_or_default(); let p = p.split_once("://").map_or(p, |(_, r)| r.find('/').map_or("/", |i| &r[i..]));
    let mut o: String = p.split('/').map(|x| if private(x) || token(x) { "[hidden]" } else { x }).collect::<Vec<_>>().join("/").chars().filter(|c| !c.is_control()).take(200).collect();
    if !o.starts_with('/') { o.insert(0, '/') } if o.len() > 1 && o.ends_with('/') { o.pop(); } o
}
fn private(s: &str) -> bool { s.contains('@') || s.to_ascii_lowercase().contains("%40") }
/// Long, unbroken and with digits in it: a reset link or a session, not a title. UUIDs and titles with dashes stay.
fn token(s: &str) -> bool { s.len() >= 24 && s.chars().any(|c| c.is_ascii_digit()) && s.split('-').any(|x| x.len() >= 20) }
/// Programs that say what they are.
fn bot(agent: &str) -> bool { let a = agent.to_ascii_lowercase(); a.is_empty() || ["bot", "crawl", "spider", "slurp", "preview", "headless", "curl/", "wget", "python-", "go-http", "monitor", "orbit-health"].iter().any(|x| a.contains(x)) }

/// An event as an app's page sent it, checked and cleaned.
fn clean(body: &[u8]) -> Result<Map<String, Value>> {
    let Value::Object(m) = serde_json::from_slice(body)? else { bail!("expected a JSON object") }; let mut o = Map::new(); if m.len() > MAX_FIELDS { bail!("at most {MAX_FIELDS} fields") }
    let word = |s: &str| !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    match m.get("event").and_then(Value::as_str) { Some(OPENED) => bail!("`{OPENED}` is recorded by itself"), Some(n) if word(n) => {} _ => bail!("`event` is missing; use lowercase letters, digits and _, like onboarding_step") }
    for (k, v) in m {
        if !word(&k) || ["project", "environment", "service", "at"].contains(&k.as_str()) { bail!("`{}` cannot be a field name", k.chars().take(40).collect::<String>()) }
        let v = match (k.as_str(), v) {
            ("page", Value::String(s)) => json!(page(&s)),
            ("visitor", Value::String(s)) if (8..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => json!(s), ("visitor", _) => bail!("`visitor` must be a random id of 8 to 40 letters and digits"),
            (_, Value::Number(n)) => Value::Number(n), (_, Value::Bool(b)) => json!(b),
            (_, Value::String(s)) if s.chars().count() <= 80 && !private(&s) && !token(&s) => json!(s), _ => bail!("`{k}` must be a number, yes/no or a short text that names no person") };
        o.insert(k, v);
    } Ok(o)
}

/// Pages opened, out of the proxy's visit log: (project, environment, event).
fn opened(body: &[u8]) -> Result<Vec<(String, String, Map<String, Value>)>> {
    // the proxy packs what it sends; the limit keeps a small packet from becoming a huge one
    let mut plain = vec![]; let body = if body.starts_with(&[0x1f, 0x8b]) { std::io::Read::read_to_end(&mut std::io::Read::take(flate2::read::GzDecoder::new(body), 64 << 20), &mut plain)?; &plain[..] } else { body };
    let q = ExportLogsServiceRequest::decode(body)?; let mut out = vec![];
    for r in q.resource_logs.iter().flat_map(|r| &r.scope_logs).flat_map(|s| &s.log_records) {
        let get = |k: &str| text(&r.attributes, k); if get("request_Sec-Fetch-Dest") != "document" || !get("request_Sec-Purpose").is_empty() || get("RequestMethod") != "GET" || !["200", "304"].contains(&get("DownstreamStatus").as_str()) || bot(&get("request_User-Agent")) { continue }
        // a file, an icon or data is no page; an unchanged page comes without its kind
        let kind = get("downstream_Content-Type"); if !(kind.starts_with("text/html") || kind.is_empty() && get("DownstreamStatus") == "304") { continue }
        let s = get("ServiceName"); let mut n = s.trim_end_matches("@file").split('_'); let (Some(p), Some(e), Some(v), None) = (n.next(), n.next(), n.next(), n.next()) else { continue }; if p == "orbit" { continue }
        let mut m = Map::new(); m.insert("event".into(), json!(OPENED)); m.insert("page".into(), json!(page(&get("RequestPath")))); m.insert("from_service".into(), json!(v));
        m.insert("at".into(), json!((if r.time_unix_nano > 0 { r.time_unix_nano } else { r.observed_time_unix_nano }) / 1_000_000)); out.push((p.into(), e.into(), m));
    } Ok(out)
}
fn text(a: &[KeyValue], k: &str) -> String { match a.iter().find(|x| x.key == k).and_then(|x| x.value.as_ref()).and_then(|v| v.value.as_ref()) { Some(any_value::Value::StringValue(s)) => s.clone(), Some(any_value::Value::IntValue(i)) => i.to_string(), _ => String::new() } }

fn line(p: &str, e: &str, mut m: Map<String, Value>) -> String { m.entry("at").or_insert_with(|| json!(secs() * 1000)); m.insert("project".into(), json!(p)); m.insert("environment".into(), json!(e)); m.insert("service".into(), json!("events")); let n = m["event"].clone(); m.insert("Line".into(), n); Value::Object(m).to_string() + "\n" }
pub async fn from_proxy(body: &[u8]) -> Result<()> { let l: String = opened(body)?.into_iter().map(|(p, e, m)| line(&p, &e, m)).collect(); if l.is_empty() { return Ok(()) } crate::monitor::store_events(l).await }
/// `of` is project/environment, written by the proxy, never by the visitor. The reason for a refusal is for the developer's console.
pub async fn from_page(e: &Engine, of: &str, agent: &str, body: &[u8]) -> Result<()> {
    let Some((p, en)) = of.split_once('/') else { bail!("unknown site") }; if e.state.live(p, en)?.is_none() { bail!("unknown site") } let m = clean(body)?; if bot(agent) { return Ok(()) } crate::monitor::store_events(line(p, en, m)).await
}

#[cfg(test)]
mod tests {
    use super::*; use opentelemetry_proto::tonic::{common::v1::AnyValue, logs::v1::{LogRecord, ResourceLogs, ScopeLogs}};
    #[test] fn pages_lose_what_is_private() {
        for (a, b) in [("/post/7?token=abc", "/post/7"), ("https://x.y/a/#me", "/a"), ("/", "/"), ("", "/"), ("/u/dana@mail.com/x", "/u/[hidden]/x"), ("/u/dana%40mail.com", "/u/[hidden]"), ("/reset/9f8a7b6c5d4e3f2a1b0c9d8e7f6a", "/reset/[hidden]"),
            ("/p/6f1c2b1e-1c1d-4a53-9a52-0b1f3c5d7e9f", "/p/6f1c2b1e-1c1d-4a53-9a52-0b1f3c5d7e9f"), ("/blog/how-to-build-a-site-in-2026", "/blog/how-to-build-a-site-in-2026")] { assert_eq!(page(a), b, "{a}") }
    }
    #[test] fn events_are_checked() {
        let m = clean(br#"{"event":"onboarding_step","page":"/welcome?x=1","step":2,"visitor":"a1b2c3d4e5"}"#).unwrap(); assert_eq!((&m["page"], &m["step"]), (&json!("/welcome"), &json!(2)));
        for bad in [r#"{"page":"/"}"#, r#"{"event":"page_open"}"#, r#"{"event":"Sign Up"}"#, r#"{"event":"x","who":"a@b.c"}"#, r#"{"event":"x","visitor":"dana"}"#, r#"{"event":"x","project":"other"}"#, r#"{"event":"x","a":{"b":1}}"#, "[]", "x"] { assert!(clean(bad.as_bytes()).is_err(), "{bad}") }
    }
    #[test] fn only_people_opening_pages_count() {
        let rec = |dest: &str, status: i64, agent: &str, purpose: &str, svc: &str| { let s = |k: &str, v: any_value::Value| KeyValue { key: k.into(), value: Some(AnyValue { value: Some(v) }), ..Default::default() }; let t = |x: &str| any_value::Value::StringValue(x.into());
            LogRecord { time_unix_nano: 5_000_000, attributes: vec![s("request_Sec-Fetch-Dest", t(dest)), s("DownstreamStatus", any_value::Value::IntValue(status)), s("request_User-Agent", t(agent)), s("request_Sec-Purpose", t(if purpose == "file" { "" } else { purpose })), s("RequestMethod", t("GET")), s("ServiceName", t(svc)), s("RequestPath", t("/a?secret=1")), s("downstream_Content-Type", t(if purpose == "file" { "image/png" } else { "text/html; charset=utf-8" }))], ..Default::default() } };
        let (f, w) = ("Mozilla/5.0 Firefox/150", "alpha_prod_web@file");
        let q = ExportLogsServiceRequest { resource_logs: vec![ResourceLogs { scope_logs: vec![ScopeLogs { log_records: vec![rec("document", 200, f, "", w), rec("image", 200, f, "", w), rec("document", 404, f, "", w), rec("document", 302, f, "", w), rec("document", 200, "Googlebot/2.1", "", w), rec("document", 200, "", "", w), rec("document", 200, f, "prefetch", w), rec("document", 200, f, "file", w), rec("document", 200, f, "", "orbit_dashboards@file")], ..Default::default() }], ..Default::default() }] };
        let o = opened(&q.encode_to_vec()).unwrap(); assert_eq!(o.len(), 1); let mut z = flate2::write::GzEncoder::new(vec![], Default::default()); std::io::Write::write_all(&mut z, &q.encode_to_vec()).unwrap(); assert_eq!(opened(&z.finish().unwrap()).unwrap(), o, "packed is the same");
        let l: Value = serde_json::from_str(&line(&o[0].0, &o[0].1, o[0].2.clone())).unwrap(); assert_eq!((&l["event"], &l["Line"], &l["service"]), (&json!(OPENED), &json!(OPENED), &json!("events"))); assert_eq!((o[0].0.as_str(), o[0].1.as_str(), &o[0].2["page"], &o[0].2["at"]), ("alpha", "prod", &json!("/a"), &json!(5)));
    }
}
