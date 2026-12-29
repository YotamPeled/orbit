//! What Orbit remembers: releases, which one is live, and jobs with their steps. One SQLite file.
use crate::spec::Plan;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path, sync::{Mutex, MutexGuard}};

pub struct State(Mutex<Connection>);

#[derive(Debug, Clone, Serialize)]
pub struct Release {
    pub id: i64,
    pub project: String,
    pub env: String,
    pub plan: Plan,
    /// service -> exact image (content id), so a rollback runs the same bytes
    pub images: BTreeMap<String, String>,
    pub version: String,
    pub status: String,
    pub created: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub id: i64,
    pub project: String,
    pub env: String,
    pub what: String,
    /// running | done | failed
    pub state: String,
    pub steps: Vec<String>,
    pub result: Option<String>,
    pub by: String,
    pub created: String,
}

impl State {
    pub fn open(path: &Path) -> Result<State> {
        let c = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS releases(id INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT NOT NULL, env TEXT NOT NULL, plan TEXT NOT NULL,
              images TEXT NOT NULL, version TEXT NOT NULL, status TEXT NOT NULL, created TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')));
            CREATE TABLE IF NOT EXISTS live(project TEXT NOT NULL, env TEXT NOT NULL, release INTEGER NOT NULL REFERENCES releases(id), PRIMARY KEY(project,env));
            CREATE TABLE IF NOT EXISTS jobs(id INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT NOT NULL, env TEXT NOT NULL, what TEXT NOT NULL, state TEXT NOT NULL,
              steps TEXT NOT NULL DEFAULT '[]', result TEXT, by TEXT NOT NULL, created TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')));
            CREATE TABLE IF NOT EXISTS secrets(id INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT NOT NULL, env TEXT NOT NULL, name TEXT NOT NULL, sealed BLOB NOT NULL,
              created TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')));
            CREATE TABLE IF NOT EXISTS databases(project TEXT NOT NULL, env TEXT NOT NULL, volume TEXT NOT NULL, PRIMARY KEY(project,env));
            CREATE TABLE IF NOT EXISTS backups(id INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT NOT NULL, env TEXT NOT NULL, kind TEXT NOT NULL, ok INTEGER NOT NULL, note TEXT NOT NULL,
              at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')));
            CREATE TABLE IF NOT EXISTS runs(id INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT NOT NULL, env TEXT NOT NULL, service TEXT NOT NULL, release INTEGER NOT NULL, due INTEGER NOT NULL, by TEXT NOT NULL,
              state TEXT NOT NULL, note TEXT NOT NULL DEFAULT '', started TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')), ended TEXT);
            CREATE TABLE IF NOT EXISTS numbers(project TEXT NOT NULL, env TEXT NOT NULL, name TEXT NOT NULL, sql TEXT NOT NULL, minutes INTEGER NOT NULL, dated TEXT NOT NULL, by TEXT NOT NULL, ran INTEGER, error TEXT, PRIMARY KEY(project,env,name));
            CREATE TABLE IF NOT EXISTS points(project TEXT NOT NULL, env TEXT NOT NULL, name TEXT NOT NULL, at INTEGER NOT NULL, labels TEXT NOT NULL, value REAL NOT NULL, PRIMARY KEY(project,env,name,at,labels)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS boards(id TEXT NOT NULL, version INTEGER NOT NULL, project TEXT NOT NULL, env TEXT NOT NULL, body TEXT, by TEXT NOT NULL, message TEXT NOT NULL, at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ','now')), PRIMARY KEY(id,version));
            CREATE TABLE IF NOT EXISTS alerts(id TEXT PRIMARY KEY, project TEXT NOT NULL, env TEXT NOT NULL, title TEXT NOT NULL, query TEXT NOT NULL, below INTEGER NOT NULL, bound REAL NOT NULL, minutes INTEGER NOT NULL, message TEXT NOT NULL, quiet TEXT NOT NULL, by TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS open_alerts(key TEXT PRIMARY KEY, id TEXT NOT NULL, labels TEXT NOT NULL, since INTEGER NOT NULL, told INTEGER, seen INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS saved_images(id TEXT PRIMARY KEY);
            CREATE UNIQUE INDEX IF NOT EXISTS one_run_per_moment ON runs(project,env,service,due) WHERE by='schedule';
            CREATE UNIQUE INDEX IF NOT EXISTS one_run_at_a_time ON runs(project,env,service) WHERE state='running';
            CREATE UNIQUE INDEX IF NOT EXISTS one_job_per_env ON jobs(project,env) WHERE state='running';")?;
        c.execute_batch(crate::people::TABLES)?; c.execute_batch(crate::settings::TABLES)?; Ok(State(Mutex::new(c)))
    }
    pub(crate) fn db(&self) -> MutexGuard<'_, Connection> { self.0.lock().unwrap_or_else(|p| p.into_inner()) }

    /// The database itself refuses a second running job for the same environment.
    pub fn start_job(&self, project: &str, env: &str, what: &str, by: &str) -> Result<i64> {
        let db = self.db();
        match db.execute("INSERT INTO jobs(project,env,what,state,by) VALUES(?1,?2,?3,'running',?4)", params![project, env, what, by]) {
            Ok(_) => Ok(db.last_insert_rowid()),
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::ConstraintViolation => {
                let id: i64 = db.query_row("SELECT id FROM jobs WHERE project=?1 AND env=?2 AND state='running'", params![project, env], |r| r.get(0))?;
                bail!("job {id} is already changing {project}/{env}; nothing was started. Follow it with wait")
            }
            Err(e) => Err(e.into()),
        }
    }
    pub fn step(&self, job: i64, text: &str) -> Result<()> {
        self.db().execute("UPDATE jobs SET steps=json_insert(steps,'$[#]',?2) WHERE id=?1", params![job, text])?; Ok(())
    }
    pub fn end_job(&self, job: i64, ok: bool, result: &str) -> Result<()> {
        self.db().execute("UPDATE jobs SET state=?2, result=?3 WHERE id=?1", params![job, if ok { "done" } else { "failed" }, result])?; Ok(())
    }
    pub fn job(&self, id: i64) -> Result<Option<Job>> { Ok(self.jobs("id=?1", params![id])?.pop()) }
    /// Newest first.
    pub fn recent_jobs(&self, project: &str, env: &str, limit: usize) -> Result<Vec<Job>> { let mut j = self.jobs("project=?1 AND env=?2", params![project, env])?; j.reverse(); j.truncate(limit); Ok(j) }
    pub fn running_jobs(&self) -> Result<Vec<Job>> { self.jobs("state='running'", params![]) }
    fn jobs(&self, filter: &str, p: &[&dyn rusqlite::ToSql]) -> Result<Vec<Job>> {
        let db = self.db();
        let mut q = db.prepare(&format!("SELECT id,project,env,what,state,steps,result,created,by FROM jobs WHERE {filter} ORDER BY id"))?;
        let rows = q.query_map(p, |r| Ok((Job { id: r.get(0)?, project: r.get(1)?, env: r.get(2)?, what: r.get(3)?, state: r.get(4)?, steps: vec![], result: r.get(6)?, created: r.get(7)?, by: r.get(8)? }, r.get::<_, String>(5)?)))?;
        rows.map(|r| { let (mut j, s) = r?; j.steps = serde_json::from_str(&s)?; Ok(j) }).collect()
    }

    pub fn add_release(&self, plan: &Plan, images: &BTreeMap<String, String>, version: &str) -> Result<i64> {
        let db = self.db();
        db.execute("INSERT INTO releases(project,env,plan,images,version,status) VALUES(?1,?2,?3,?4,?5,'starting')",
            params![plan.project, plan.env, serde_json::to_string(plan)?, serde_json::to_string(images)?, version])?;
        Ok(db.last_insert_rowid())
    }
    /// The single moment at which a release becomes the live one.
    pub fn go_live(&self, id: i64) -> Result<()> {
        let mut db = self.db(); let t = db.transaction()?;
        t.execute("UPDATE releases SET status='replaced' WHERE id IN (SELECT l.release FROM live l JOIN releases r ON r.project=l.project AND r.env=l.env WHERE r.id=?1)", [id])?;
        t.execute("INSERT INTO live SELECT project,env,id FROM releases WHERE id=?1 ON CONFLICT(project,env) DO UPDATE SET release=excluded.release", [id])?;
        t.execute("UPDATE releases SET status='live' WHERE id=?1", [id])?;
        t.commit()?; Ok(())
    }
    /// Only for addresses Orbit gave by itself; everything else about a release stays as it was made.
    pub fn set_plan(&self, id: i64, p: &Plan) -> Result<()> { self.db().execute("UPDATE releases SET plan=?2 WHERE id=?1", params![id, serde_json::to_string(p)?])?; Ok(()) }
    pub fn fail_release(&self, id: i64) -> Result<()> { self.db().execute("UPDATE releases SET status='failed' WHERE id=?1 AND status='starting'", [id])?; Ok(()) }
    pub fn live(&self, project: &str, env: &str) -> Result<Option<Release>> {
        Ok(self.releases("id=(SELECT release FROM live WHERE project=?1 AND env=?2)", params![project, env], 1)?.pop())
    }
    /// Nothing is live there any more. Releases, secrets and the place of the data stay on record.
    pub fn retire(&self, p: &str, e: &str) -> Result<()> {
        let mut db = self.db(); let t = db.transaction()?; t.execute("UPDATE releases SET status='removed' WHERE id=(SELECT release FROM live WHERE project=?1 AND env=?2)", params![p, e])?; t.execute("DELETE FROM live WHERE project=?1 AND env=?2", params![p, e])?; t.commit()?; Ok(())
    }
    /// (project, environment, volume) of databases that nothing uses
    pub fn kept_data(&self) -> Result<Vec<(String, String, String)>> { let db = self.db(); let mut q = db.prepare("SELECT d.project,d.env,d.volume FROM databases d LEFT JOIN live l ON l.project=d.project AND l.env=d.env WHERE l.release IS NULL")?; Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?) }
    pub fn forget_volume(&self, p: &str, e: &str) -> Result<()> { self.db().execute("DELETE FROM databases WHERE project=?1 AND env=?2", params![p, e])?; Ok(()) }
    pub fn all_live(&self) -> Result<Vec<Release>> { self.releases("id IN (SELECT release FROM live)", params![], 10_000) }
    pub fn release(&self, id: i64) -> Result<Option<Release>> { Ok(self.releases("id=?1", params![id], 1)?.pop()) }
    pub fn history(&self, project: &str, env: &str, limit: usize) -> Result<Vec<Release>> { self.releases("project=?1 AND env=?2", params![project, env], limit) }
    pub fn fail_unfinished(&self) -> Result<usize> { Ok(self.db().execute("UPDATE releases SET status='failed' WHERE status='starting'", [])?) }
    /// Newest first.
    fn releases(&self, filter: &str, p: &[&dyn rusqlite::ToSql], limit: usize) -> Result<Vec<Release>> {
        let db = self.db();
        let mut q = db.prepare(&format!("SELECT id,project,env,plan,images,version,status,created FROM releases WHERE {filter} ORDER BY id DESC LIMIT {limit}"))?;
        let rows = q.query_map(p, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?;
        rows.map(|r| { let (id, project, env, plan, images, version, status, created) = r?;
            Ok(Release { id, project, env, plan: serde_json::from_str(&plan)?, images: serde_json::from_str(&images)?, version, status, created }) }).collect()
    }
    /// Every value ever set is kept, sealed, so a mistake can be undone; the newest counts.
    pub fn put_secret(&self, project: &str, env: &str, name: &str, sealed: &[u8]) -> Result<()> {
        self.db().execute("INSERT INTO secrets(project,env,name,sealed) VALUES(?1,?2,?3,?4)", params![project, env, name, sealed])?; Ok(())
    }
    pub fn secret(&self, project: &str, env: &str, name: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.db().query_row("SELECT sealed FROM secrets WHERE project=?1 AND env=?2 AND name=?3 ORDER BY id DESC LIMIT 1", params![project, env, name], |r| r.get(0)).optional()?)
    }
    pub fn environments_with_secrets(&self) -> Result<Vec<(String, String)>> { let db = self.db(); let mut q = db.prepare("SELECT DISTINCT project, env FROM secrets")?; Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?) }
    /// (name, when last set)
    pub fn secret_names(&self, project: &str, env: &str) -> Result<Vec<(String, String)>> {
        let db = self.db(); let mut q = db.prepare("SELECT name, max(created) FROM secrets WHERE project=?1 AND env=?2 GROUP BY name ORDER BY name")?;
        Ok(q.query_map(params![project, env], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)
    }
    /// Which volume holds the live data. Changing this row is the moment a restored copy becomes the live one.
    pub fn volume(&self, p: &str, e: &str) -> Result<Option<String>> { Ok(self.db().query_row("SELECT volume FROM databases WHERE project=?1 AND env=?2", params![p, e], |r| r.get(0)).optional()?) }
    pub fn set_volume(&self, p: &str, e: &str, v: &str) -> Result<()> { self.db().execute("INSERT INTO databases VALUES(?1,?2,?3) ON CONFLICT(project,env) DO UPDATE SET volume=excluded.volume", params![p, e, v])?; Ok(()) }
    pub fn note_backup(&self, p: &str, e: &str, kind: &str, ok: bool, note: &str) -> Result<()> { self.db().execute("INSERT INTO backups(project,env,kind,ok,note) VALUES(?1,?2,?3,?4,?5)", params![p, e, kind, ok, note])?; Ok(()) }
    /// Newest record of a kind: (when, note)
    pub fn last_backup(&self, p: &str, e: &str, kinds: &str, ok: bool) -> Result<Option<(String, String)>> {
        Ok(self.db().query_row("SELECT at,note FROM backups WHERE project=?1 AND env=?2 AND instr(' '||?3||' ',' '||kind||' ')>0 AND ok=?4 ORDER BY id DESC LIMIT 1", params![p, e, kinds, ok], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
    }
    /// Seconds since then, or None when it never happened.
    pub fn age(&self, p: &str, e: &str, kinds: &str, ok: bool) -> Result<Option<i64>> {
        Ok(self.db().query_row("SELECT unixepoch('now')-unixepoch(max(at)) FROM backups WHERE project=?1 AND env=?2 AND instr(' '||?3||' ',' '||kind||' ')>0 AND ok=?4", params![p, e, kinds, ok], |r| r.get(0))?)
    }
    pub fn add_run(&self, r: &Release, service: &str, due: i64, by: &str) -> Result<i64> {
        let db = self.db(); db.execute("INSERT INTO runs(project,env,service,release,due,by,state) VALUES(?1,?2,?3,?4,?5,?6,'running')", params![r.project, r.env, service, r.id, due, by])?; Ok(db.last_insert_rowid())
    }
    pub fn skip_run(&self, r: &Release, service: &str, due: i64, note: &str) -> Result<()> {
        self.db().execute("INSERT INTO runs(project,env,service,release,due,by,state,note,ended) VALUES(?1,?2,?3,?4,?5,'schedule','skipped',?6,strftime('%Y-%m-%dT%H:%M:%SZ','now'))", params![r.project, r.env, service, r.id, due, note])?; Ok(())
    }
    pub fn end_run(&self, id: i64, ok: bool, note: &str) -> Result<()> {
        self.db().execute("UPDATE runs SET state=?2, note=?3, ended=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE id=?1", params![id, if ok { "done" } else { "failed" }, note])?; Ok(())
    }
    pub fn last_run_due(&self, p: &str, e: &str, service: &str) -> Result<Option<i64>> { Ok(self.db().query_row("SELECT max(due) FROM runs WHERE project=?1 AND env=?2 AND service=?3 AND by='schedule'", params![p, e, service], |r| r.get(0))?) }
    pub fn live_minute(&self, release: i64) -> Result<i64> { Ok(self.db().query_row("SELECT unixepoch(created)/60 FROM releases WHERE id=?1", [release], |r| r.get(0))?) }
    pub fn unfinished_run(&self, p: &str, e: &str, service: &str) -> Result<Option<i64>> { Ok(self.db().query_row("SELECT id FROM runs WHERE project=?1 AND env=?2 AND service=?3 AND state='running'", params![p, e, service], |r| r.get(0)).optional()?) }
    /// (run, release, service)
    pub fn unfinished_runs(&self) -> Result<Vec<(i64, i64, String)>> {
        let db = self.db(); let mut q = db.prepare("SELECT id,release,service FROM runs WHERE state='running'")?; Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?)
    }
    /// Newest first: (run, state, started, ended, by, note)
    #[allow(clippy::type_complexity)]
    pub fn runs(&self, p: &str, e: &str, service: &str, limit: usize) -> Result<Vec<(i64, String, String, Option<String>, String, String)>> {
        let db = self.db(); let mut q = db.prepare("SELECT id,state,started,ended,by,note FROM runs WHERE project=?1 AND env=?2 AND service=?3 ORDER BY id DESC LIMIT ?4")?;
        Ok(q.query_map(params![p, e, service, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_, _>>()?)
    }
    /// Changes whenever a rebuilt server would come out different.
    pub fn fingerprint(&self) -> Result<String> { Ok(self.db().query_row("SELECT (SELECT count(*) FROM boards)||'/'||(SELECT coalesce(group_concat(id||query||bound||minutes||message||quiet),'') FROM alerts)||'/'||(SELECT coalesce(group_concat(project||env||name||sql||minutes),'') FROM numbers)||'/'||(SELECT coalesce(group_concat(id||name),'') FROM passkeys)||'/'||(SELECT coalesce(max(id),0) FROM releases)||'/'||(SELECT coalesce(max(id),0) FROM secrets)||'/'||(SELECT coalesce(group_concat(project||env||release),'') FROM live)||'/'||(SELECT coalesce(group_concat(volume),'') FROM databases)", [], |r| r.get(0))?) }
    /// A whole and consistent copy, taken while in use.
    pub fn copy_to(&self, f: &Path) -> Result<()> { self.db().execute("VACUUM INTO ?1", [f.to_string_lossy()])?; Ok(()) }
    pub fn saves(&self) -> Result<i64> { Ok(self.db().query_row("SELECT count(*) FROM backups WHERE project='.server' AND kind='records'", [], |r| r.get(0))?) }
    pub fn releases_made(&self) -> Result<i64> { Ok(self.db().query_row("SELECT count(*) FROM releases", [], |r| r.get(0))?) }
    pub fn saved_images(&self) -> Result<Vec<String>> { let db = self.db(); let mut q = db.prepare("SELECT id FROM saved_images")?; Ok(q.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?) }
    pub fn image_saved(&self, id: &str, yes: bool) -> Result<()> { self.db().execute(if yes { "INSERT OR IGNORE INTO saved_images VALUES(?1)" } else { "DELETE FROM saved_images WHERE id=?1" }, [id])?; Ok(()) }
    /// Who already answers on this domain, apart from the given environment.
    pub fn domain_owner(&self, domain: &str, project: &str, env: &str) -> Result<Option<String>> {
        Ok(self.db().query_row("SELECT r.project||'/'||r.env FROM live l JOIN releases r ON r.id=l.release, json_each(json_extract(r.plan,'$.domains')) d WHERE d.value=?1 AND NOT (r.project=?2 AND r.env=?3)
            UNION SELECT r.project||'/'||r.env FROM live l JOIN releases r ON r.id=l.release, json_each(json_extract(r.plan,'$.redirects')) d WHERE d.key=?1 AND NOT (r.project=?2 AND r.env=?3)
            UNION SELECT r.project||'/'||r.env FROM live l JOIN releases r ON r.id=l.release, json_each(coalesce(json_extract(r.plan,'$.own_domains'),'{}')) d WHERE d.key=?1 AND NOT (r.project=?2 AND r.env=?3) LIMIT 1", params![domain, project, env], |r| r.get(0)).optional()?)
    }
}
