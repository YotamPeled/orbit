//! `orbit.yaml`: how one project runs. Parsing, per-environment merge, and every rule that can be
//! checked without looking at the server.
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub project: String,
    pub services: BTreeMap<String, Service>,
    #[serde(default)]
    pub database: Option<Database>,
    /// Named persistent folders that services may mount: `data` is backed up, `cache` can be rebuilt.
    #[serde(default)]
    pub volumes: BTreeMap<String, Keep>,
    /// Places for files that people upload or the app makes: the services get the usual S3 variables. Backed up.
    #[serde(default)]
    pub files: Vec<String>,
    pub environments: BTreeMap<String, Environment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep { Data, Cache }

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    /// Image name without a version: the release brings the version.
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Port the app listens on. With `routes` it is public; without, siblings reach it by name.
    #[serde(default)]
    pub port: Option<u16>,
    /// Public paths, longest match first. `/` is everything else.
    #[serde(default)]
    pub routes: Vec<String>,
    #[serde(default)]
    pub health: Option<String>,
    #[serde(default)]
    pub memory: Option<String>,
    /// Five-field cron line (UTC): a job that runs and ends, not a service that stays up.
    #[serde(default)]
    pub schedule: Option<String>,
    /// Seconds the app gets to finish its work after being told to stop.
    #[serde(default)]
    pub drain: Option<u32>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Names only. The values live on the server.
    #[serde(default)]
    pub secrets: BTreeSet<String>,
    /// volume name -> path inside the container
    #[serde(default)]
    pub mounts: BTreeMap<String, String>,
    /// Give the service the standard OpenTelemetry settings, so its library can send traces.
    #[serde(default)]
    pub tracing: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    pub postgres: u16,
    #[serde(default)]
    pub memory: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    #[serde(default)]
    pub domains: Vec<String>,
    /// from-domain -> to-domain, permanent
    #[serde(default)]
    pub redirects: BTreeMap<String, String>,
    /// Only people who can sign in to Orbit get in.
    #[serde(default)]
    pub private: bool,
    /// A domain that leads to one service only, such as an admin page: it answers there on every path.
    #[serde(default)]
    pub own_domains: BTreeMap<String, OwnDomain>,
    /// Every environment with a database is backed up unless this says false.
    #[serde(default)]
    pub backups: Option<bool>,
    /// Differences from the shared part. Only the fields named here change.
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnDomain { pub service: String, #[serde(default)] pub private: bool }

/// One environment, merged and checked: what a deploy works from and a release records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub project: String,
    pub env: String,
    pub services: BTreeMap<String, Service>,
    pub database: Option<Database>,
    pub volumes: BTreeMap<String, Keep>,
    pub domains: Vec<String>,
    pub redirects: BTreeMap<String, String>,
    pub private: bool,
    #[serde(default)]
    pub own_domains: BTreeMap<String, OwnDomain>,
    #[serde(default = "yes")]
    pub backups: bool,
    /// No domain was named, so Orbit gives the environment an address by itself.
    #[serde(default)]
    pub auto: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}
fn yes() -> bool { true }
impl Plan {
    pub fn all_domains(&self) -> impl Iterator<Item = &String> { self.domains.iter().chain(self.own_domains.keys()) }
    pub fn traces(&self) -> bool { self.services.values().any(|s| s.tracing == Some(true)) }
    /// Public addresses go through it, and so do traces.
    pub fn needs_proxy(&self) -> bool { self.auto || !self.files.is_empty() || self.all_domains().next().is_some() || self.traces() }
    pub fn asks_login(&self) -> bool { self.private || self.own_domains.values().any(|o| o.private) }
}

pub const DEFAULT_MEMORY: &str = "256MB";
/// Given to every service of a project that has a database.
pub const DATABASE_ENV: [&str; 6] = ["DATABASE_URL", "PGHOST", "PGPORT", "PGUSER", "PGPASSWORD", "PGDATABASE"];
pub const DEFAULT_DRAIN: u32 = 10;

pub fn bytes(s: &str) -> Result<i64> {
    let t = s.trim();
    let (n, unit) = t.split_at(t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len()));
    let k = match unit.trim() { "MB" => 1i64 << 20, "GB" => 1 << 30, _ => bail!("memory `{s}`: write it like 256MB or 1GB") };
    match n.parse::<i64>().ok().and_then(|n| n.checked_mul(k)) {
        Some(b) if b >= 16 << 20 => Ok(b),
        _ => bail!("memory `{s}`: write it like 256MB or 1GB, at least 16MB"),
    }
}

fn name_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.starts_with(|c: char| c.is_ascii_lowercase())
        && !s.ends_with('-') && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
fn domain_ok(s: &str) -> bool {
    s.len() <= 253 && s.contains('.') && s.split('.').all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-')
        && l.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
}
fn env_ok(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
/// Safe in a URL and inside the proxy's rule language.
fn path_ok(s: &str) -> bool {
    s.starts_with('/') && !s.contains("..") && !s.contains("//") && s.chars().all(|c| c.is_ascii_alphanumeric() || "/-_.~".contains(c))
}
fn image_ok(s: &str) -> bool {
    !s.is_empty() && !s.contains('@') && !s.rsplit('/').next().unwrap_or("").contains(':')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "/-_.:".contains(c))
}
fn cron_ok(s: &str) -> bool {
    let ranges = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)];
    let f: Vec<&str> = s.split_whitespace().collect();
    f.len() == 5 && f.iter().zip(ranges).all(|(f, (lo, hi))| f.split(',').all(|p| {
        let (r, step) = p.split_once('/').map_or((p, None), |(r, s)| (r, Some(s)));
        let num = |x: &str| x.parse::<u32>().ok().filter(|n| (lo..=hi).contains(n));
        step.is_none_or(|s| s.parse::<u32>().is_ok_and(|n| n > 0 && n <= hi))
            && (r == "*" || match r.split_once('-') { Some((a, b)) => matches!((num(a), num(b)), (Some(a), Some(b)) if a <= b), None => num(r).is_some() })
    }))
}

impl Service {
    fn overlay(&mut self, o: &Service) {
        macro_rules! take { ($($f:ident),*) => { $(if o.$f.is_some() { self.$f = o.$f.clone(); })* } }
        take!(image, command, port, health, memory, schedule, drain, tracing);
        if !o.routes.is_empty() { self.routes = o.routes.clone(); }
        self.env.extend(o.env.clone());
        self.secrets.extend(o.secrets.iter().cloned());
        self.mounts.extend(o.mounts.clone());
    }
}

impl File {
    pub fn parse(text: &str) -> Result<File> {
        if text.len() > 128 * 1024 { bail!("orbit.yaml is larger than 128 KB") }
        serde_saphyr::from_str(text).map_err(|e| anyhow::anyhow!("orbit.yaml: {e}"))
    }

    /// Returns every problem at once, so an agent fixes the file in one round.
    pub fn plan(&self, env: &str) -> Result<Plan, Vec<String>> {
        let mut bad = vec![];
        let Some(e) = self.environments.get(env) else {
            return Err(vec![format!("environment `{env}` is not in orbit.yaml; it has: {}", self.environments.keys().cloned().collect::<Vec<_>>().join(", "))]);
        };
        let name_rule = "lowercase letters, digits and `-`, starting with a letter, at most 32";
        for (what, n) in [("project", &self.project)].into_iter().chain(self.environments.keys().map(|k| ("environment", k)))
            .chain(self.services.keys().map(|k| ("service", k))).chain(self.volumes.keys().map(|k| ("volume", k))).chain(self.files.iter().map(|k| ("files", k))) {
            if !name_ok(n) { bad.push(format!("{what} name `{n}`: use {name_rule}")) }
        }
        let mut services = self.services.clone();
        for (n, o) in &e.services {
            match services.get_mut(n) { Some(s) => s.overlay(o), None => bad.push(format!("environments.{env}.services.{n}: no such service in `services`")) }
        }
        if services.is_empty() { bad.push("services: at least one is needed".into()) }
        if services.contains_key("database") { bad.push("services.database: this name is taken by the project's database".into()) }
        if !self.files.is_empty() {
            if services.contains_key("files") { bad.push("services.files: this name is taken by the project's file storage".into()) }
            for (i, f) in self.files.iter().enumerate() { if self.files[..i].contains(f) || self.volumes.contains_key(f) { bad.push(format!("files: `{f}` is used twice")) } }
            for (n, s) in &services { for k in s.env.keys().chain(&s.secrets).filter(|k| crate::files::ENV.contains(&k.as_str()) || k.starts_with("S3_BUCKET_")) { bad.push(format!("services.{n}: `{k}` is set by Orbit when the project has files; remove it")) } }
        }
        let mut routes: BTreeMap<&str, &str> = BTreeMap::new();
        let mut used = BTreeSet::new();
        for (n, s) in &services {
            let mut p = |m: String| bad.push(format!("services.{n}: {m}"));
            match &s.image { None => p("`image` is missing".into()), Some(i) if !image_ok(i) => p(format!("image `{i}`: write the name without a version; the release brings it")), _ => {} }
            if let Some(m) = &s.memory && let Err(e) = bytes(m) { p(e.to_string()) }
            if s.port == Some(0) { p("port 0 is not a port".into()) }
            if s.command.as_ref().is_some_and(|c| c.is_empty()) { p("command is empty".into()) }
            if s.drain.is_some_and(|d| d > 900) { p("drain is at most 900 seconds".into()) }
            if !s.routes.is_empty() && s.port.is_none() { p("`routes` needs a `port`".into()) }
            if s.health.is_some() && s.port.is_none() { p("`health` needs a `port`".into()) }
            if !s.routes.is_empty() && s.health.is_none() { p("a public service needs `health`: a path that answers 200 when it can serve".into()) }
            if let Some(h) = &s.health && !path_ok(h) { p(format!("health `{h}` is not a plain path")) }
            if let Some(c) = &s.schedule {
                if !cron_ok(c) { p(format!("schedule `{c}`: five cron fields, UTC, like `15 4 * * *`")) }
                if s.port.is_some() || !s.routes.is_empty() { p("a scheduled job has no `port` or `routes`".into()) }
            }
            for r in &s.routes {
                if !path_ok(r) || (r.len() > 1 && r.ends_with('/')) { p(format!("route `{r}`: a plain path like / or /api")) }
                if let Some(other) = routes.insert(r, n) { p(format!("route `{r}` is already taken by service `{other}`")) }
            }
            for k in s.env.keys().chain(&s.secrets) { if !env_ok(k) { p(format!("`{k}` is not a variable name")) } }
            for k in s.secrets.iter().filter(|k| s.env.contains_key(*k)) { p(format!("`{k}` is in both env and secrets")) }
            for (v, path) in &s.mounts {
                used.insert(v.clone());
                if !self.volumes.contains_key(v) { p(format!("mounts `{v}`, which is not in the project's `volumes`")) }
                if !path_ok(path) || path.len() < 2 || ["/proc", "/sys", "/dev", "/etc", "/run", "/var/run"].iter().any(|x| path == x || path.starts_with(&format!("{x}/"))) { p(format!("mount path `{path}` is not allowed")) }
            }
        }
        for v in self.volumes.keys().filter(|v| !used.contains(*v)) { bad.push(format!("volumes: `{v}` is not mounted by any service")) }
        if let Some(d) = &self.database {
            for (n, s) in &services { for k in s.env.keys().chain(&s.secrets).filter(|k| DATABASE_ENV.contains(&k.as_str())) { bad.push(format!("services.{n}: `{k}` is set by Orbit when the project has a database; remove it")) } }
            if !(16..=19).contains(&d.postgres) { bad.push(format!("database.postgres: {} is not offered; use 16, 17, 18 or 19", d.postgres)) }
            if let Some(m) = &d.memory && let Err(e) = bytes(m) { bad.push(format!("database: {e}")) }
        }
        let mut seen = BTreeSet::new();
        for d in e.domains.iter().chain(e.redirects.keys()).chain(e.own_domains.keys()) {
            if !domain_ok(d) { bad.push(format!("domain `{d}`: a plain lowercase name like app.example.com")) }
            if !seen.insert(d) { bad.push(format!("domain `{d}` is listed twice")) }
        }
        for (from, to) in &e.redirects { if !e.domains.contains(to) { bad.push(format!("redirects.{from}: target `{to}` is not in this environment's domains")) } }
        for (d, o) in &e.own_domains { match services.get(&o.service) {
            None => bad.push(format!("own_domains.{d}: there is no service `{}`", o.service)),
            Some(s) if s.port.is_none() || s.health.is_none() => bad.push(format!("own_domains.{d}: service `{}` needs `port` and `health`, like every public service", o.service)), _ => {}
        } }
        if !e.domains.is_empty() && routes.is_empty() { bad.push(format!("environments.{env}: it has `domains`, but no service has `routes`")) }
        // one domain claimed by two environments would let dev take prod's traffic
        for (other, o) in self.environments.iter().filter(|(k, _)| *k != env) {
            for d in o.domains.iter().chain(o.redirects.keys()).chain(o.own_domains.keys()).filter(|d| seen.contains(d)) { bad.push(format!("domain `{d}` is also in environment `{other}`")) }
        }
        let auto = e.domains.is_empty() && !routes.is_empty(); if !bad.is_empty() { return Err(bad) }
        Ok(Plan { project: self.project.clone(), env: env.into(), services, database: self.database.clone(), volumes: self.volumes.clone(), domains: e.domains.clone(), redirects: e.redirects.clone(), private: e.private, own_domains: e.own_domains.clone(), backups: e.backups.unwrap_or(true), auto, files: self.files.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: &str = "project: shop\nservices:\n  web: {image: ghcr.io/x/web, port: 80, routes: [/], health: /ok, env: {A: one, B: two}}\nenvironments:\n  prod: {domains: [shop.example.com]}\n  dev: {domains: [dev.example.com], private: true, services: {web: {memory: 64MB, env: {B: dev}}}}\n";
    fn problems(y: &str, env: &str) -> String { File::parse(y).unwrap().plan(env).unwrap_err().join("\n") }

    #[test] fn dev_changes_only_what_it_names() {
        let f = File::parse(BASE).unwrap();
        let (d, p) = (f.plan("dev").unwrap(), f.plan("prod").unwrap());
        assert_eq!(d.services["web"].env, BTreeMap::from([("A".into(), "one".into()), ("B".into(), "dev".into())]));
        assert_eq!((d.services["web"].memory.as_deref(), d.private), (Some("64MB"), true));
        assert_eq!((p.services["web"].env["B"].as_str(), p.services["web"].memory.as_deref(), p.private), ("two", None, false));
    }
    #[test] fn a_misspelled_field_is_refused_and_named() {
        let e = File::parse(&BASE.replace("health:", "helth:")).unwrap_err().to_string();
        assert!(e.contains("helth"), "{e}");
    }
    #[test] fn all_problems_come_at_once() {
        let e = problems(&BASE.replace("ghcr.io/x/web", "ghcr.io/x/web:v1").replace("64MB", "64").replace("shop.example.com", "Shop"), "dev");
        assert!(e.contains("without a version") && e.contains("memory `64`"), "{e}");
    }
    #[test] fn the_proxy_rule_cannot_be_escaped() {
        for r in ["/`) || Host(`other.com", "/a b", "/../x", "api"] {
            assert!(problems(&BASE.replace("[/]", &format!("['{r}']")), "prod").contains("route"), "{r}");
        }
    }
    #[test] fn dev_cannot_claim_prods_domain() {
        assert!(problems(&BASE.replace("dev.example.com", "shop.example.com"), "dev").contains("also in environment `prod`"));
    }
    #[test] fn a_domain_of_its_own_needs_a_public_service_and_is_nobody_elses() {
        let y = BASE.replace("prod: {domains: [shop.example.com]", "prod: {own_domains: {admin.example.com: {service: X, private: true}}, domains: [shop.example.com]");
        let p = File::parse(&y.replace("service: X", "service: web")).unwrap().plan("prod").unwrap(); assert!(p.asks_login() && !p.private && p.all_domains().count() == 2);
        assert!(problems(&y, "prod").contains("no service `X`")); assert!(problems(&y.replace("service: X", "service: web").replace("dev.example.com", "admin.example.com"), "dev").contains("also in environment `prod`"));
    }
    #[test] fn system_folders_cannot_be_mounted() {
        let y = BASE.replace("services:\n  web: {", "volumes: {v: data}\nservices:\n  web: {mounts: {v: /proc/x}, ");
        assert!(problems(&y, "prod").contains("not allowed"));
    }
    #[test] fn cron() {
        for ok in ["15 4 * * *", "*/5 0-6 1,15 * 1-5"] { assert!(cron_ok(ok), "{ok}") }
        for no in ["* * * *", "60 * * * *", "*/0 * * * *", "5-1 * * * *", "@daily", "0 24 * * *"] { assert!(!cron_ok(no), "{no}") }
    }
    #[test] fn sizes() {
        assert_eq!(bytes("256MB").unwrap(), 268_435_456);
        assert_eq!(bytes("1GB").unwrap(), 1_073_741_824);
        for no in ["256", "8MB", "-1GB", "1TB", "99999999999999GB"] { assert!(bytes(no).is_err(), "{no}") }
    }
    #[test] fn real_projects_fit() {
        for f in std::fs::read_dir("tests/projects").into_iter().flatten().flatten() {
            let t = std::fs::read_to_string(f.path()).unwrap();
            let p = File::parse(&t).unwrap().plan("prod").unwrap_or_else(|e| panic!("{f:?}: {e:#?}"));
            assert!(p.services.len() > 1, "{f:?}");
        }
    }
}
