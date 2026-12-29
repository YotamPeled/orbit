//! Two small web services. One is for people: sign in, look, decide. The other is for the web proxy only: page entries and app events.
use crate::{boards, engine::Engine, events, people::{self, Person, Rank}, settings::{self, Given, What, Wish}};
use anyhow::{Context, Result, bail};
use axum::{Form, Json, Router, body::Bytes, extract::{DefaultBodyLimit, Path, Query, State as With}, http::{HeaderMap, HeaderValue, StatusCode, header}, response::{Html, IntoResponse, Redirect, Response}, routing::{get, post}};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{future::IntoFuture, net::IpAddr, sync::Arc};

pub const PEOPLE: u16 = 7071;
pub const INTAKE: u16 = 7070;
const STAY: i64 = 30 * 86400;
const PAGE: &str = include_str!("../assets/page.html");
type E = Arc<Engine>;

pub async fn serve(e: E, at: IpAddr) -> Result<()> {
    let js = |t: &'static str, keep: bool| get(move || async move { ([(header::CONTENT_TYPE, "text/javascript"), (header::CACHE_CONTROL, if keep { "public, max-age=86400" } else { "no-cache" })], t) });
    let people = Router::new().route("/", get(list)).route("/login", get(login_page)).route("/logout", post(logout)).route("/d/{id}", get(board)).route("/d/{id}/data", get(data)).route("/charts.js", js(crate::draw::CHARTS, true)).route("/page.js", js(include_str!("../assets/page.js"), false)).route("/people.js", js(include_str!("../assets/people.js"), false))
        .route("/join/{token}", get(join_page)).route("/join/{token}/start", post(join_start)).route("/join/finish", post(join_finish)).route("/enter/start", post(enter_start)).route("/enter/finish", post(enter_finish)).route("/enter", get(enter_site)).route("/auth", get(auth)).route("/_orbit/in", get(arrive))
        .route("/settings", get(settings_page)).route("/settings/people", post(change_people)).route("/settings/agents", post(change_agents)).route("/settings/{what}", get(setting_page).post(setting_save)).route("/give/{token}", get(give_page).post(give_save)).route("/telegram/{from}", post(telegram))
        .layer(axum::middleware::map_response(guard)).layer(DefaultBodyLimit::max(64 << 10)).with_state(e.clone());
    let intake = Router::new().route("/ping", get(|| async { "ok" })).route("/_orbit/here", get(here)).route("/_orbit/event", post(event).layer(DefaultBodyLimit::max(4096))).route("/v1/logs", post(visits).layer(DefaultBodyLimit::max(8 << 20))).with_state(e);
    let (a, b) = (tokio::net::TcpListener::bind((at, PEOPLE)).await.context("the pages for people")?, tokio::net::TcpListener::bind((at, INTAKE)).await.context("the event intake")?);
    tokio::try_join!(axum::serve(a, people).into_future(), axum::serve(b, intake).into_future())?; Ok(())
}
/// Nothing from elsewhere runs on these pages and nobody can frame them.
async fn guard(mut r: Response) -> Response { let h = r.headers_mut(); for (k, v) in [("content-security-policy", "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; img-src data:; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"), ("x-content-type-options", "nosniff"), ("referrer-policy", "same-origin")] { h.insert(k, HeaderValue::from_static(v)); } h.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store")); r }

struct Fail(anyhow::Error); impl<T: Into<anyhow::Error>> From<T> for Fail { fn from(x: T) -> Fail { Fail(x.into()) } }
impl IntoResponse for Fail { fn into_response(self) -> Response { eprintln!("web: {:#}", self.0); (StatusCode::INTERNAL_SERVER_ERROR, page("Something went wrong", "<main class=card><h1>Something went wrong</h1><p>Try again. If it stays, ask your agent to look at Orbit's own log.</p></main>")).into_response() } }
/// A refusal the page shows to the person as it is.
fn say(x: anyhow::Error) -> Response { (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{x:#}")}))).into_response() }
fn cookie<'a>(h: &'a HeaderMap, n: &str) -> Option<&'a str> { h.get_all(header::COOKIE).iter().filter_map(|c| c.to_str().ok()).flat_map(|c| c.split(';')).find_map(|c| c.trim().strip_prefix(n)?.strip_prefix('=')) }
const IN: &str = "__Host-orbit"; const TRIP: &str = "__Host-orbit-trip";
fn set_cookie(n: &str, v: &str, age: i64) -> String { format!("{n}={v}; Path=/; Max-Age={age}; Secure; HttpOnly; SameSite=Lax") }
fn head(h: &HeaderMap, k: &str) -> String { h.get(k).and_then(|x| x.to_str().ok()).unwrap_or_default().to_string() }
fn host(h: &HeaderMap) -> String { people::bare(&head(h, "host")).to_string() }
fn person(e: &Engine, h: &HeaderMap) -> Result<Option<Person>> { cookie(h, IN).map(|t| e.state.visitor(t, &host(h))).transpose().map(Option::flatten) }
/// Changes are taken only from Orbit's own pages: a browser names where a request comes from and a page cannot change that.
fn own_page(e: &Engine, h: &HeaderMap) -> Result<bool> { let o = head(h, "origin"); Ok(match e.home()? { Some(home) => o == home, None => false }) }
pub fn esc(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;") }
fn page(title: &str, body: &str) -> Html<String> { Html(PAGE.replace("{{title}}", &esc(title)).replace("{{body}}", body)) }
fn top(p: &Person, here: &str) -> String { let l = |to: &str, n: &str| format!("<a href=\"{to}\"{}>{n}</a>", if to == here { " aria-current=page" } else { "" }); format!("<header class=top><a class=brand href=\"/\"><i></i>Orbit</a><nav>{}{}</nav><form method=post action=/logout><button class=quiet>Sign out {}</button></form></header>", l("/", "Dashboards"), if p.rank == Rank::Owner { l("/settings", "Settings") } else { String::new() }, esc(&p.name)) }

async fn list(With(e): With<E>, h: HeaderMap) -> Result<Response, Fail> {
    let Some(p) = person(&e, &h)? else { return Ok(Redirect::to("/login").into_response()) }; let (mut b, mut last) = (format!("{}<main class=list>", top(&p, "/")), String::new()); let all = e.state.all_boards()?;
    if all.is_empty() { b.push_str("<section class=card><h1>No dashboards yet</h1><p>Every project gets one when it goes live. For more, tell your agent what you want to see, such as <q>new accounts per day</q>.</p></section>") }
    for s in all { let g = format!("{} {}", s.project, s.env); if g != last { if !last.is_empty() { b.push_str("</section>") } let r = e.state.live(&s.project, &s.env)?; let at = match r.as_ref().and_then(|r| r.plan.all_domains().next()) { Some(d) => { let u = e.url(d)?; format!("<a class=site href=\"{u}\" rel=noreferrer>{}</a>", esc(d)) } None => String::new() }; b.push_str(&format!("<section class=card><h2>{} <small>{}</small></h2>{at}", esc(&s.project), esc(&s.env))); last = g } b.push_str(&format!("<a class=row href=\"/d/{}\">{}</a>", esc(&s.id), esc(&s.board.map(|b| b.title).unwrap_or_default()))) } if !last.is_empty() { b.push_str("</section>") }
    b.push_str("</main>"); Ok(page("Dashboards", &b).into_response())
}
async fn board(With(e): With<E>, h: HeaderMap, Path(id): Path<String>) -> Result<Response, Fail> {
    let Some(p) = person(&e, &h)? else { return Ok(Redirect::to(&if plain(&id) { format!("/login?to={id}") } else { "/login".into() }).into_response()) };
    let Some((s, b)) = e.state.board(&id)?.and_then(|s| s.board.clone().map(|b| (s, b))) else { return Ok((StatusCode::NOT_FOUND, page("Not found", &format!("{}<main class=card><p>There is no such dashboard. <a href=\"/\">All dashboards</a></p></main>", top(&p, "")))).into_response()) };
    let mut l = vec!["1h", "24h", "7d", "30d"]; if !l.contains(&b.period.as_str()) { l.push(&b.period) } let o: String = l.iter().map(|p| format!("<option{}>{}</option>", if *p == b.period { " selected" } else { "" }, esc(p))).collect();
    Ok(page(&b.title, &format!("{}<div class=title><div><h1 dir=auto>{}</h1><small>{}/{} · {}</small></div><label>Last <select id=period>{o}</select></label></div><main id=board data-id=\"{}\"></main><script src=/charts.js></script><script src=/page.js></script>", top(&p, ""), esc(&b.title), esc(&s.project), esc(&s.env), esc(&b.timezone), esc(&id))).into_response())
}
#[derive(Deserialize)] struct Over { period: Option<String> }
async fn data(With(e): With<E>, h: HeaderMap, Path(id): Path<String>, Query(o): Query<Over>) -> Result<Response, Fail> {
    if person(&e, &h)?.is_none() { return Ok(StatusCode::UNAUTHORIZED.into_response()) } let Some(s) = e.state.board(&id)?.filter(|s| s.board.is_some()) else { return Ok(StatusCode::NOT_FOUND.into_response()) };
    if o.period.as_deref().is_some_and(|p| boards::period(p).is_err()) { return Ok(StatusCode::BAD_REQUEST.into_response()) } Ok(axum::Json(boards::ordered(boards::look(&e, &s, o.period.as_deref()).await?)).into_response())
}


fn plain(s: &str) -> bool { !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') }
#[derive(Deserialize)] struct To { to: Option<String>, site: Option<String>, trip: Option<String> }
/// Where to go after signing in: one of Orbit's own dashboards, or back to a private page through /enter.
fn onward(q: &To) -> String { match (&q.to, &q.site, &q.trip) { (_, Some(s), Some(t)) => format!("/enter?{}", crate::monitor::form(&[("site", s.clone()), ("trip", t.clone())])), (Some(t), ..) if plain(t) => format!("/d/{t}"), _ => "/".into() } }
async fn login_page(With(e): With<E>, h: HeaderMap, Query(q): Query<To>) -> Result<Response, Fail> {
    if person(&e, &h)?.is_some() { return Ok(Redirect::to(&onward(&q)).into_response()) } let none = e.state.people(&host(&h))?.iter().all(|(_, k)| *k == 0);
    Ok(page("Sign in", &format!("<main class=\"card narrow\"><div class=mark><i></i></div><h1>Sign in to Orbit</h1><p class=bad id=bad hidden></p><button class=big id=enter data-to=\"{}\">Sign in with this device</button><p class=hint>{}</p></main><script src=/people.js></script>", esc(&onward(&q)), if none { "Nobody has access yet. Ask your agent: <q>invite me to Orbit</q>. It gives you a link." } else { "It asks for your fingerprint, face or device code. First time here, or on a new device? Then this button cannot let you in yet. Tell your agent: <q>invite me to Orbit</q>. It gives you a link." })).into_response())
}
async fn logout(With(e): With<E>, h: HeaderMap) -> Result<Response, Fail> { if own_page(&e, &h)? && let Some(t) = cookie(&h, IN) { e.state.leave(t)? } Ok(([(header::SET_COOKIE, set_cookie(IN, "", 0))], Redirect::to("/login")).into_response()) }
#[derive(Deserialize)] struct Goal { to: Option<String> }
async fn join_page(With(e): With<E>, h: HeaderMap, Path(t): Path<String>, Query(q): Query<Goal>) -> Result<Response, Fail> {
    let to = if q.to.as_deref() == Some("recovery_file") { "/settings/recovery_file" } else { "/" }; if to != "/" && person(&e, &h)?.is_some_and(|p| p.rank == Rank::Owner) { return Ok(Redirect::to(to).into_response()) }
    let b = match e.state.invited(&t)? { Some(p) => format!("<main class=\"card narrow\"><div class=mark><i></i></div><h1>Welcome, <span dir=auto>{}</span></h1><p>{}</p><p class=bad id=bad hidden></p><button class=big id=join data-token=\"{}\" data-to=\"{to}\">Join with this device</button><p class=hint>Your device asks for your fingerprint, face or device code. There is no password to remember. This link works once.</p></main><script src=/people.js></script>", esc(&p.name), if p.rank == Rank::Owner { "You are an owner: you see the dashboards and private pages, and decide about settings and people." } else { "You can see the dashboards and the private pages of the projects here." }, esc(&t)),
        None => "<main class=\"card narrow\"><div class=mark><i></i></div><h1>This link no longer works</h1><p>It was already used, replaced by a newer one, or it is older than three days. Ask for a new one.</p><p class=hint>Already joined on this device? <a href=\"/login\">Sign in</a></p></main>".into() }; Ok(page("Join Orbit", &b).into_response())
}
fn entered(r: Result<String>) -> Response { match r { Ok(t) => ([(header::SET_COOKIE, set_cookie(IN, &t, STAY))], Json(json!({"ok": true}))).into_response(), Err(x) => say(x) } }
fn told(r: Result<Value>) -> Response { match r { Ok(v) => Json(v).into_response(), Err(x) => say(x) } }
async fn join_start(With(e): With<E>, Path(t): Path<String>) -> Response { told(people::start_join(&e, &t)) }
async fn join_finish(With(e): With<E>, Json(f): Json<people::Finish>) -> Response { entered(people::finish_join(&e, f)) }
async fn enter_start(With(e): With<E>) -> Response { told(people::start_enter(&e)) }
async fn enter_finish(With(e): With<E>, Json(f): Json<people::Finish>) -> Response { entered(people::finish_enter(&e, f)) }

/// Is this address a private page of something live here? Only then is anybody sent there with a ticket.
fn private_page(e: &Engine, d: &str) -> Result<bool> { Ok(e.state.all_live()?.iter().any(|r| r.plan.domains.iter().any(|x| x == d) && r.plan.private || r.plan.own_domains.get(d).is_some_and(|o| o.private || r.plan.private))) }
/// The proxy asks here before every request to a private page.
async fn auth(With(e): With<E>, h: HeaderMap) -> Result<Response, Fail> {
    let (d, uri) = (head(&h, "x-forwarded-host"), head(&h, "x-forwarded-uri")); let d = people::bare(&d); if let Some(t) = cookie(&h, IN) && let Some(p) = e.state.visitor(t, d)? { return Ok(([("x-orbit-user", p.name.chars().map(|c| if c.is_ascii() { c } else { '?' }).collect::<String>())], "in").into_response()) }
    let Some(home) = e.home()? else { return Ok((StatusCode::SERVICE_UNAVAILABLE, "this page is private and Orbit has no address to sign in at yet").into_response()) };
    // a program or a script gets a plain no; only somebody opening a page is taken to sign in
    if head(&h, "x-forwarded-method") != "GET" || !(head(&h, "sec-fetch-dest") == "document" || head(&h, "sec-fetch-dest").is_empty() && head(&h, "accept").contains("text/html")) { return Ok((StatusCode::UNAUTHORIZED, "private: sign in to Orbit first").into_response()) }
    let trip = crate::secrets::random(); let site = format!("{}{}", e.url(d)?, if uri.starts_with('/') { uri.as_str() } else { "/" });
    Ok(([(header::SET_COOKIE, set_cookie(TRIP, &trip, 600))], Redirect::to(&format!("{home}/enter?{}", crate::monitor::form(&[("site", site), ("trip", people::sealed(&trip))])))).into_response())
}
async fn enter_site(With(e): With<E>, h: HeaderMap, Query(q): Query<To>) -> Result<Response, Fail> {
    let Some(p) = person(&e, &h)? else { return Ok(Redirect::to(&format!("/login?{}", onward(&q).trim_start_matches("/enter?"))).into_response()) }; let (Some(s), Some(trip)) = (&q.site, &q.trip) else { return Ok(Redirect::to("/").into_response()) };
    let u = match reqwest::Url::parse(s) { Ok(u) => u, Err(_) => return Ok(Redirect::to("/").into_response()) }; let d = u.host_str().unwrap_or_default(); if !private_page(&e, d)? { return Ok(Redirect::to("/").into_response()) }
    let path = match u.query() { Some(q) => format!("{}?{q}", u.path()), None => u.path().to_string() }; Ok(Redirect::to(&format!("{}/_orbit/in?{}", e.url(d)?, crate::monitor::form(&[("ticket", people::ticket(&p.name, d, trip)), ("to", path)]))).into_response())
}
#[derive(Deserialize)] struct Arrive { ticket: String, to: String }
/// Runs at the private page's own address.
async fn arrive(With(e): With<E>, h: HeaderMap, Query(a): Query<Arrive>) -> Result<Response, Fail> {
    let d = host(&h); let to = if a.to.starts_with('/') && !a.to.starts_with("//") && !a.to.contains('\\') { a.to } else { "/".into() }; let Some(n) = people::use_ticket(&a.ticket, &d, cookie(&h, TRIP).unwrap_or_default()) else { return Ok(Redirect::to(&to).into_response()) };
    let t = e.state.open_visit(&n, &d)?; let mut r = Redirect::to(&to).into_response(); for c in [set_cookie(TRIP, "", 0), set_cookie(IN, &t, STAY)] { r.headers_mut().append(header::SET_COOKIE, c.parse()?); } Ok(r)
}

// ---- settings
fn owner(e: &Engine, h: &HeaderMap) -> Result<Option<Person>> { Ok(person(e, h)?.filter(|p| p.rank == Rank::Owner)) }
fn no_owner(e: &Engine, h: &HeaderMap) -> Result<Response, Fail> { Ok(match person(e, h)? { None => Redirect::to("/login").into_response(), Some(p) => (StatusCode::FORBIDDEN, page("Settings", &format!("{}<main class=card><h1>Only owners decide about settings</h1><p>Ask one of them.</p></main>", top(&p, "")))).into_response() }) }
async fn settings_page(With(e): With<E>, h: HeaderMap) -> Result<Response, Fail> {
    let Some(p) = owner(&e, &h)? else { return no_owner(&e, &h) }; let s = settings::show(&e).await?; let t = |k: &str| s[k].as_str().unwrap_or_default().to_string(); let good = |x: bool| if x { "ok" } else { "todo" };
    let row = |to: &str, name: &str, state: &str, ok: bool, act: &str| format!("<div class=set><div><b>{name}</b><p><span class=\"dot {}\"></span>{}</p></div><div class=acts>{}</div></div>", good(ok), esc(state), if to.is_empty() { act.to_string() } else { format!("<a class=\"button second\" href=\"/settings/{to}\">{act}</a>") });
    let told = !t("alerts_go_to").starts_with("NOWHERE"); let alerts = if told { format!("Messages go to {}", t("alerts_go_to")) } else { "Nobody is told yet when something breaks".into() }; let away = !t("backup_storage").starts_with("ONLY"); let named = e.cloud()?.is_some() || e.setting(".base")?.is_some_and(|b| !b.is_empty()); let local = e.reach()? == crate::address::Reach::Local;
    let mut b = format!("{}<main class=settings><h1>Settings</h1><p class=hint>Nothing here is needed for a project to run. Your agent can prepare all of it; just ask.</p><section class=card>{}{}{}{}{}</section>", top(&p, "/settings"),
        row("", "Alerts", &alerts, told, "<a class=\"button second\" href=\"/settings/telegram\">Telegram</a> <a class=\"button second\" href=\"/settings/email\">Email</a> <a class=\"button second\" href=\"/settings/webhook\">Other</a>"),
        if local { row("", "Address", "This Orbit runs on your own computer; only you can open its projects", true, "") } else { row("domain", "Your own domain", &if named { format!("Projects get names under {}", e.base()?.unwrap_or_default()) } else if e.base()?.is_some() { "Projects have working addresses made of numbers. Connect your domain for nice ones".into() } else { "Projects have temporary addresses that change after a restart. Connect your domain for lasting ones".into() }, named, if named { "Change" } else { "Connect" }) },
        row("backup_storage", "Backups", &if away { format!("Kept in {}", t("backup_storage")) } else { "Kept on this machine only: they undo mistakes, but are lost together with the machine".into() }, away, if away { "Change" } else { "Add storage" }),
        if away { row("recovery_file", "Recovery file", if e.has_recovery()? { "Somebody has downloaded it. It brings everything back if this machine is lost" } else { "Nobody has it yet: without it the backups cannot be opened if this machine is lost" }, e.has_recovery()?, if e.has_recovery()? { "Make a new one" } else { "Download" }) } else { String::new() },
        row("file_storage", "Files of your apps", &if t("file_storage") == settings::HERE { format!("Kept on {}", settings::HERE) } else { format!("Kept in {}", t("file_storage")) }, true, "Change"));
    b.push_str("<h2>People</h2><section class=card>"); for (x, k) in e.state.people(&host(&h))? { b.push_str(&format!("<div class=set><div><b dir=auto>{}</b><p>{}, {}</p></div><form class=acts method=post action=/settings/people><input type=hidden name=name value=\"{}\"><button class=\"button second\" name=act value=device>New device</button>{}</form></div>", esc(&x.name), if x.rank == Rank::Owner { "owner" } else { "member" }, match k { 0 => "cannot sign in at this address yet".into(), 1 => "1 device".into(), k => format!("{k} devices") }, esc(&x.name), if x.name == p.name { "" } else { " <button class=\"button danger\" name=act value=remove>Remove</button>" })) }
    for (n, r) in e.state.waiting()? { b.push_str(&format!("<div class=set><div><b dir=auto>{}</b><p><span class=\"dot todo\"></span>invited as {r}, has not opened the link yet</p></div></div>", esc(&n))) }
    b.push_str("<form class=\"set add\" method=post action=/settings/people><label>Name <input name=name required maxlength=60 autocomplete=off></label><label>Access <select name=rank><option value=member>can look</option><option value=owner>can look and decide</option></select></label><button class=button name=act value=invite>Invite</button></form></section><h2>Agents</h2><section class=card>");
    for a in s["agents"].as_array().into_iter().flatten() { let n = a["name"].as_str().unwrap_or_default(); b.push_str(&format!("<div class=set><div><b>{}</b><p>{}</p></div><form class=acts method=post action=/settings/agents><input type=hidden name=name value=\"{}\"><button class=\"button danger\">Shut out</button></form></div>", esc(n), if a["role"] == "operate" { "can deploy and change things" } else { "can only look" }, esc(n))) }
    if s["agents"].as_array().is_none_or(Vec::is_empty) { b.push_str("<p class=set>No agent has a key of its own; agents on this machine use Orbit directly.</p>") } b.push_str("</section></main>"); Ok(page("Settings", &b).into_response())
}
#[derive(Deserialize)] struct Change { name: String, act: Option<String>, rank: Option<Rank> }
async fn change_people(With(e): With<E>, h: HeaderMap, Form(c): Form<Change>) -> Result<Response, Fail> {
    let Some(p) = owner(&e, &h)?.filter(|_| own_page(&e, &h).unwrap_or(false)) else { return no_owner(&e, &h) }; let back = || Ok(Redirect::to("/settings").into_response()); if c.act.as_deref() == Some("remove") { if c.name != p.name { e.state.drop_person(&c.name)?; } return back() }
    let name = c.name.trim().to_string(); if name.is_empty() { return back() } let known = e.state.person(&name)?; let t = e.state.invite(&name, known.map(|k| k.rank).or(c.rank).unwrap_or(Rank::Member))?; let u = format!("{}/join/{t}", e.home()?.context("no address")?);
    Ok(page("Invite", &format!("{}<main class=\"card narrow\"><h1>Send this link to <span dir=auto>{}</span></h1><input class=copy readonly value=\"{}\" id=link><button class=big id=copy>Copy link</button><p class=hint>It works once, for three days. Whoever opens it first gets in, so send it to that person only.</p><p><a href=\"/settings\">Back to settings</a></p></main><script src=/people.js></script>", top(&p, ""), esc(&name), esc(&u))).into_response())
}
async fn change_agents(With(e): With<E>, h: HeaderMap, Form(c): Form<Change>) -> Result<Response, Fail> { if owner(&e, &h)?.is_none() || !own_page(&e, &h)? { return no_owner(&e, &h) } let _ = crate::setup::remove_key(&c.name); Ok(Redirect::to("/settings").into_response()) }
fn form_page(e: &Engine, w: &Wish, to: &str, before: &str, note: &str) -> Result<String> {
    let f: String = w.what.fields(&w.names).iter().map(|f| format!("<label>{}{}<input name=\"{}\" type={} autocomplete=off autocapitalize=off spellcheck=false{}></label>", esc(&f.label), if f.hint.is_empty() { String::new() } else { format!("<small>{}</small>", esc(&f.hint)) }, esc(&f.name), if f.hidden { "password" } else { "text" }, if f.optional { "" } else { " required" })).collect();
    Ok(format!("{before}<main class=\"card form\"><h1>{}</h1>{note}<p>{}</p><p class=bad id=bad hidden></p><form id=give data-to=\"{}\">{f}<button class=big>{}</button></form><div id=after hidden></div></main><script src=/people.js></script>", w.what.title(), w.what.about(e)?, esc(to), w.what.button()))
}
fn wish(what: What) -> Wish { Wish { what, project: String::new(), env: String::new(), names: vec![], why: String::new(), by: "settings".into() } }
async fn setting_page(With(e): With<E>, h: HeaderMap, Path(w): Path<What>) -> Result<Response, Fail> { let Some(p) = owner(&e, &h)?.filter(|_| w != What::Secret) else { return no_owner(&e, &h) }; let to = format!("/settings/{}", serde_json::to_value(w)?.as_str().unwrap_or_default()); Ok(page(w.title(), &form_page(&e, &wish(w), &to, &top(&p, "/settings"), "<p><a class=back href=\"/settings\">← Settings</a></p>")?).into_response()) }
async fn setting_save(With(e): With<E>, h: HeaderMap, Path(w): Path<What>, Json(g): Json<Given>) -> Result<Response, Fail> { if owner(&e, &h)?.is_none() || w == What::Secret || !own_page(&e, &h)? { return Ok(say(anyhow::anyhow!("Sign in again."))) } Ok(saved(settings::apply(&e, &wish(w), &g).await, w, true)) }
fn saved(r: Result<(bool, String)>, w: What, signed_in: bool) -> Response { match r {
    // only an owner who is signed in gets further from here; everybody else would stand before a closed door
    Ok((true, t)) if w == What::BackupStorage => Json(json!({"done": t + if signed_in { " <a class=button href=\"/settings/recovery_file\">Get the recovery file</a>" } else { " Tell your agent now that the storage is saved, and it gives you the link to that file." }})).into_response(),
    Ok((true, t)) => Json(json!({"done": t})).into_response(), Ok((false, bot)) => Json(json!({"telegram": bot})).into_response(), Err(x) => { eprintln!("setting {w:?}: refused"); say(x) } } }
async fn give_page(With(e): With<E>, Path(t): Path<String>) -> Result<Response, Fail> {
    let b = match e.state.asked(&t)? { Some(w) => { let mut n = String::new(); if w.what == What::Secret { n.push_str(&format!("<p class=for>For <b>{}</b> ({})</p>", esc(&w.project), esc(&w.env))) } if !w.why.is_empty() { n.push_str(&format!("<blockquote dir=auto>{}<footer>your agent, {}</footer></blockquote>", esc(&w.why), esc(&w.by))) } form_page(&e, &w, &format!("/give/{t}"), "", &n)? } None => "<main class=\"card narrow\"><h1>This link no longer works</h1><p>It was already used, or it is older than a day. Ask your agent for a new one.</p></main>".into() }; Ok(page("Orbit", &b).into_response())
}
async fn give_save(With(e): With<E>, h: HeaderMap, Path(t): Path<String>, Json(g): Json<Given>) -> Result<Response, Fail> { let Some(w) = e.state.asked(&t)?.filter(|_| own_page(&e, &h).unwrap_or(false)) else { return Ok(say(anyhow::anyhow!("This link was already used or has run out. Ask your agent for a new one."))) }; let r = settings::apply(&e, &w, &g).await; if matches!(r, Ok((true, _))) { e.state.answered(&t)? } Ok(saved(r, w.what, owner(&e, &h)?.is_some())) }
/// Has the person pressed Start in Telegram yet? Asked by the page every few seconds.
async fn telegram(With(e): With<E>, h: HeaderMap, Path(from): Path<String>) -> Result<Response, Fail> { let link = e.state.asked(&from)?.is_some_and(|w| w.what == What::Telegram); if !link && owner(&e, &h)?.is_none() || !own_page(&e, &h)? { return Ok(say(anyhow::anyhow!("Sign in again."))) } Ok(match settings::telegram_found(&e).await { Ok(true) => { if link { e.state.answered(&from)? } Json(json!({"done": "Connected. A test message is in your Telegram."})).into_response() } Ok(false) => Json(json!({"wait": true})).into_response(), Err(x) => say(x) }) }

/// Private values go to curl through its input, where no list of programs shows them.
pub async fn curl(conf: &str, args: &[&str]) -> Result<Vec<u8>> {
    let mut p = tokio::process::Command::new("curl").args(["-qsS", "--max-filesize", "5000000", "-K", "-"]).args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true).spawn()?;
    { use tokio::io::AsyncWriteExt; p.stdin.take().context("no input")?.write_all(conf.as_bytes()).await?; } let o = p.wait_with_output().await?; if !o.status.success() { bail!("{}", String::from_utf8_lossy(&o.stderr).trim().chars().take(200).collect::<String>()) } Ok(o.stdout)
}
/// Lets Orbit see that a name leads to this very machine.
async fn here(With(e): With<E>, h: HeaderMap) -> Response { if !from_proxy(&e, &h) { return StatusCode::FORBIDDEN.into_response() } match e.intake_key() { Ok(k) => people::sealed(&k)[..16].to_string().into_response(), Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response() } }
/// Only the proxy knows the key, so an app on this server cannot write events in another one's name.
fn from_proxy(e: &Engine, h: &HeaderMap) -> bool { e.intake_key().is_ok_and(|k| h.get("x-orbit-key").is_some_and(|x| Sha256::digest(x.as_bytes()) == Sha256::digest(k.as_bytes()))) }
async fn event(With(e): With<E>, h: HeaderMap, b: Bytes) -> Response {
    if !from_proxy(&e, &h) { return StatusCode::FORBIDDEN.into_response() } let t = |k: &str| h.get(k).and_then(|x| x.to_str().ok()).unwrap_or_default();
    match events::from_page(&e, t("x-orbit-env"), t("user-agent"), &b).await { Ok(()) => StatusCode::NO_CONTENT.into_response(), Err(x) => (StatusCode::BAD_REQUEST, format!("{x:#}")).into_response() }
}
async fn visits(With(e): With<E>, h: HeaderMap, b: Bytes) -> Response {
    if !from_proxy(&e, &h) { return StatusCode::FORBIDDEN.into_response() } match events::from_proxy(&b).await { Ok(()) => StatusCode::OK.into_response(), Err(x) => { eprintln!("page entries: {x:#}"); StatusCode::SERVICE_UNAVAILABLE.into_response() } }
}
