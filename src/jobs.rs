//! Scheduled jobs. Every due moment is recorded before its container starts, so a restart never runs it twice;
//! a moment missed while the server was off runs once. A run neither blocks a deploy nor is stopped by one.
use crate::{engine::{Engine, gone}, state::Release};
use anyhow::{Context, Result, bail};
use bollard::query_parameters::*;
use futures_util::StreamExt;
use std::{sync::Arc, time::Duration};

/// How far back a missed moment is still made up for.
const LOOK_BACK_MIN: i64 = 24 * 60;

fn field(f: &str, v: i64) -> bool {
    f.split(',').any(|p| {
        let (r, step) = p.split_once('/').map_or((p, 1), |(r, s)| (r, s.parse().unwrap_or(1)));
        let (a, b) = if r == "*" { (None, i64::MAX) } else if let Some((a, b)) = r.split_once('-') { (a.parse().ok(), b.parse().unwrap_or(0)) }
            else { let a = r.parse::<i64>().ok(); (a, if p.contains('/') { i64::MAX } else { a.unwrap_or(-1) }) };
        let start = a.unwrap_or(0); v >= start && v <= b && (v - start) % step == 0
    })
}
/// Minutes since 1970, UTC. When both day fields are restricted either may match, as in cron.
fn matches(cron: &str, minute: i64) -> bool {
    let f: Vec<&str> = cron.split_whitespace().collect(); if f.len() != 5 { return false }
    let days = minute.div_euclid(1440); let (m, h) = (minute.rem_euclid(60), minute.rem_euclid(1440) / 60);
    let doe = (days + 719_468).rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); let mp = (5 * doy + 2) / 153;
    let (dom, mon) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let dow = (days + 4).rem_euclid(7);
    // day-of-month steps count from 1, as cron does
    let on_dom = if let Some(s) = f[2].strip_prefix("*/") { (dom - 1) % s.parse::<i64>().unwrap_or(1) == 0 } else { field(f[2], dom) };
    let on_mon = if let Some(s) = f[3].strip_prefix("*/") { (mon - 1) % s.parse::<i64>().unwrap_or(1) == 0 } else { field(f[3], mon) };
    let on_dow = field(f[4], dow) || (dow == 0 && !f[4].starts_with('*') && field(f[4], 7));
    let day = if f[2].starts_with('*') || f[4].starts_with('*') { on_dom && on_dow } else { on_dom || on_dow };
    field(f[0], m) && field(f[1], h) && on_mon && day
}
/// The newest due minute after `after`, up to and including `now`.
fn last_due(cron: &str, after: i64, now: i64) -> Option<i64> { (after.max(now - LOOK_BACK_MIN) + 1..=now).rev().find(|m| matches(cron, *m)) }

pub fn container(r: &Release, service: &str, run: i64) -> String { format!("{}.{}.{service}.run{run}", r.project, r.env) }

pub async fn due(e: &Arc<Engine>) -> Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64 / 60;
    for r in e.state.all_live()? {
        for (n, s) in &r.plan.services {
            let Some(cron) = &s.schedule else { continue };
            // a new job starts counting when its environment first had it, not from the past
            let after = match e.state.last_run_due(&r.project, &r.env, n)? { Some(m) => m, None => e.state.live_minute(r.id)? };
            let Some(m) = last_due(cron, after, now) else { continue };
            if let Err(x) = start(e, &r, n, m, "schedule").await { eprintln!("{}/{} {n}: {x:#}", r.project, r.env) }
        }
    }
    Ok(())
}

/// Records the run, starts its container and follows it in the background. Returns the run's number.
pub async fn start(e: &Arc<Engine>, r: &Release, service: &str, due: i64, by: &str) -> Result<i64> {
    let svc = r.plan.services.get(service).filter(|s| s.schedule.is_some()).with_context(|| format!("`{service}` is not a scheduled job of {}/{}", r.project, r.env))?;
    if let Some(id) = e.state.unfinished_run(&r.project, &r.env, service)? {
        if by == "schedule" { e.state.skip_run(r, service, due, &format!("skipped: run {id} was still going"))?; }
        bail!("run {id} of {service} is still going; nothing was started")
    }
    let id = e.state.add_run(r, service, due, by)?;
    if let Err(x) = e.create(&r.plan, service, svc, &r.images[service], r.id, Some(id)).await {
        e.state.end_run(id, false, &format!("could not start: {x:#}"))?; let _ = e.remove(&container(r, service, id)).await; return Err(x)
    }
    follow(e.clone(), r.clone(), service.into(), id); Ok(id)
}

fn follow(e: Arc<Engine>, r: Release, service: String, id: i64) {
    tokio::spawn(async move { if let Err(x) = finish(&e, &r, &service, id).await { eprintln!("run {id} of {service}: {x:#}") } });
}
async fn finish(e: &Engine, r: &Release, service: &str, id: i64) -> Result<()> {
    let c = container(r, service, id);
    // the wait can break off (a Docker restart); the container's own state is what counts
    let st = loop {
        let _ = e.docker.wait_container(&c, None::<WaitContainerOptions>).next().await;
        match e.docker.inspect_container(&c, None).await {
            Ok(i) => { let s = i.state.unwrap_or_default(); if s.running != Some(true) { break Some(s) } } Err(x) if gone(&x) => break None, Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    let (ok, note) = match st {
        None => (false, "its container disappeared before it finished".into()),
        Some(s) if e.was_memory(&c, &s).await => (false, format!("killed for using more memory than its limit. Last output:\n{}", e.tail(&c).await)),
        Some(s) => { let code = s.exit_code.unwrap_or(-1); (code == 0, format!("exit code {code}. Last output:\n{}", e.tail(&c).await)) }
    };
    e.state.end_run(id, ok, &note)?; e.remove(&c).await
}
/// After a restart of Orbit: pick up runs that were going.
pub fn resume(e: &Arc<Engine>) -> Result<()> {
    for (id, release, service) in e.state.unfinished_runs()? { if let Some(r) = e.state.release(release)? { follow(e.clone(), r, service, id) } }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    // minutes worked out with `date -u -d ... +%s` / 60
    const SAT_26_DEC_2026_0415: i64 = 29_970_975;
    #[test] fn cron_moments() {
        let t = SAT_26_DEC_2026_0415;
        for yes in ["15 4 * * *", "*/5 * * * *", "15 4 26 12 *", "15 4 * * 6", "15 4 1 * 6", "10-20/5 4 * * *", "0,15 0-6 * * *"] { assert!(matches(yes, t), "{yes}") }
        for no in ["16 4 * * *", "15 5 * * *", "15 4 25 * *", "15 4 * * 0", "15 4 * * 7", "15 4 * 11 *", "15 4 1 * 5"] { assert!(!matches(no, t), "{no}") }
        assert!(matches("15 4 * * 0", t + 1440) && matches("15 4 * * 7", t + 1440), "Sunday is 0 and 7");
    }
    #[test] fn a_missed_moment_runs_once() {
        let t = SAT_26_DEC_2026_0415;
        assert_eq!(last_due("15 4 * * *", t - 3000, t + 90), Some(t)); assert_eq!(last_due("15 4 * * *", t, t + 90), None);
        assert_eq!(last_due("*/5 * * * *", t - 60, t + 3), Some(t), "only the newest of many missed");
    }
}
