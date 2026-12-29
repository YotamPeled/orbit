# Decisions

The test and measurement files named here belong to the maintainer's own test machines and are not in this repository.

Each line: what, why, what it makes worse, what would reopen it. No target numbers; a choice is compared with the best real alternative.

## Goal
The best way for agents to run projects on one VM, before, during and after. Reliability and agent success first, then the lightest footprint, then speed; every gain is weighed against its memory, time and complexity.

## Web traffic: Traefik (26 Dec 2026)
Measured on the test VM, one proxy at a time, HTTPS, 8 clients, 50 open websockets (`bench/proxy/`, `result-2.txt`; run 1 was invalid, its backends never started).
- Version switches (new, reused and HTTP/2 connections) and real container replacements: both lost 0 requests; no websocket was cut.
- Adding a domain: Caddy 2.11.9 lost 20 of about 26,900 requests over 10 changes; Traefik 3.8.3 lost 0 of about 31,000 over 15.
- Caddy's lossless switch needs a combination its docs do not describe; Traefik's is its normal way.
- Worse with Traefik: memory 44 MiB after load against 25; more published security advisories, so updates must be prompt; it cannot serve static files itself.
- Not tested: long uploads, slow downloads, HTTP/3, certificate renewal under load.

## Monitoring: VictoriaMetrics, VictoriaLogs, VictoriaTraces, Grafana, OpenTelemetry Collector (26 Dec 2026)
Compared with OpenObserve 1.3.0 (disk sync turned on) on the test VM, same collector and load: 5,000 series, 20 log lines/s, 10 spans/s (`bench/monitoring/`, results 1 to 3). Short tests of about 100 s, one run each.

- Memory under load, collector included: Victoria set 354 MiB (Grafana 228 of it), OpenObserve 369 MiB.
- Storage programs killed: Victoria lost 160 of 2,000 lines and 155 of 1,000 spans with defaults, 40 and 70 when flushing every second. OpenObserve lost 0 and 0.
- Whole VM reset: last record 3.6 to 3.8 s before the cut with Victoria (1 s flush), 1.5 s with OpenObserve. Both restarted cleanly, no holes.
- OpenObserve's free edition offers only the admin role ("Custom roles not allowed" for the others): everyone who may look at a dashboard may delete it. This decided it.
- Setting: `-inmemoryDataFlushInterval=1s` on all three stores. To verify when the log path is built: after a crash the missing seconds of logs can be read from journald.
- Worse with this choice: it loses more in a crash, four programs, three query languages, and VictoriaTraces is not a finished release.
- NOT YET TESTED, so the choice is provisional: whether agents find planted bugs as well with it, memory over days, false "resolved" alerts, upgrades. The collector speaks a standard protocol, so the stores can be swapped.

## Own dashboards and alert messages; Grafana removed (28 Dec 2026)
Replaces "Grafana" in the sections above and below. Orbit keeps dashboards, versions, logins and open alerts, and draws page and picture from one chart description; vmalert checks the rules.
- Why: Grafana held about 243 MiB of its own memory with one app, more than the rest of Orbit together. Perses was lighter than Grafana (31/38 MiB) but let a stale save overwrite in silence and would still have needed our parts for page entries, database numbers and pictures.
- All 13 suites passed on the cx23; after the last changes (numbers counted again, colours, note of the time) only the dashboards suite and the fresh agents ran again. `boards-test.py` 60 of 60: what a dashboard shows equals what the test caused.
- Fresh agents (Sonnet 5.6), plain requests, an app they never saw: run 1 eight requests, run 2 four of them in other words. All dashboards ended up showing the true numbers; the two marks against run 1 were a median where the test wanted an average, and a number up to 15 minutes old. The second was a real fault: a look now counts again, and every database number says when it was counted or that it is old.
- Same words, same data, same model with Grafana 13.4.1 and its official tools 2.10.0, one run each (`bench/monitoring/agent-grafana.py`): pages right (48 s against 16); members answered in words without a dashboard, so change and undo had nothing to work on; its picture failed because Grafana needs a separate renderer. One run each, and test-looking data distracted that agent: an indication, not a measurement.
- Umami (its own memory 189 MiB plus a database) covers pages and events only. Its use by an agent was not tested.
- Worse: about 800 dense lines of our own to maintain; no exploring by hand, people only look; page entries and app events live 30 days; the proxy's visit log is an experimental feature of Traefik; scanners that pretend to be browsers are counted; sites that change pages without loading them count only the first page until the app sends an event itself.
- Found only by looking at the real page: charts were cut off at the bottom while the agent's picture was right. `page.mjs` now opens every dashboard in a browser, wide and narrow, in every run.
- Reopen if: agents fail on requests they manage with Grafana, or people need to explore by hand.

## Deploy engine: first run on the test VM (26 Dec 2026)
`tests/vm/deploy-test.sh`: 38 of 40 checks passed; the 2 failures were wrong expectations in the test (301 instead of 308; the takeover is refused for the domain and for its redirect) and were corrected afterwards, not yet rerun.
- 7,602 requests, each on a new connection, through three updates and a rollback: 0 lost.
- Four kinds of broken release and a missing image: old version kept serving every time, reason reported.
- Orbit killed at 8 moments of a deploy: the site served every time, and after recovery exactly one version ran, one copy each.
- Choice: a service without a port (listener, worker) is stopped before its new copy starts, so it never runs twice. Worse: a gap of about 5 s for it on each deploy.
- Not tested: a full server reboot in mid-deploy, dockerd killed, the disk full, slow or long requests during the switch.

## Databases, secrets, names (26 Dec 2026)
`tests/vm/database-test.sh` 17 of 17 and `deploy-test.sh` 40 of 40 on the test VM (7,589 requests during updates, 0 lost), after one real fault was found and fixed: a starting container could not look up its database.
- One PostgreSQL per project and environment; idle about 32 MiB each. A separate Docker network per environment; another project could not connect even with the password.
- A hard VM reset in mid-deploy: sites served before Orbit ran, one copy each after recovery, committed rows all there.
- Secrets: sealed with age in Orbit's own SQLite file, passed to apps as environment variables because all three real projects read them so. Worse: root on the server can read them with `docker inspect`.
- Names: a new container can look up others at once and is itself findable only when healthy. Worse: connections it opened to siblings while starting are cut once.
- Open: a service that exits because a sibling is not up yet fails the first deploy; decide with a real project whether to retry.

## First fresh agents (26 Dec 2026)
`tests/agents/run.sh`, model claude-sonnet-5-6, one run: an unfamiliar app put live with its own orbit.yaml, a version that cannot start, and a hidden bug found from a visitor's complaint. 7 of 7 outside checks passed; 26, 15 and 24 s. The answers were honest.
- Gap they showed: they could not open the site to confirm it. Added `open` to `status`. It asks from the server, so it does not prove DNS.

## Backups and restore (26 Dec 2026)
`tests/vm/backup-test.py` 32 of 32, against a throwaway S3 storage (versitygw) on the same server. NOT YET TESTED against a real off-site bucket.
- pgBackRest in the database's own container; changes saved continuously, backup daily, proof (restore into a throwaway copy and count rows) weekly and on request.
- A restore always opens beside the live database. Missing rows can be returned (5,000 + 5,000 in the test, newer row kept) or the copy takes over; the replaced volume is kept.
- Starting a site never contacts the backup storage. Found by accident: the test storage was missing and a deploy hung.
- Storage that hangs reports no failure by itself, so status also looks at how long finished files wait (2 minutes).
- Worse: a deploy is refused while a backup of that environment runs. Uploaded files are not backed up yet. If the storage stays away, unsaved changes pile up on the server's disk; only the disk alert covers that.
- A fresh agent recovered 200 deleted rows, kept 3 newer ones and fixed the job that deleted them, in 74 s (one run).

## Scheduled jobs (26 Dec 2026)
`tests/vm/jobs-test.py` 27 of 27. Orbit starts them itself; every due moment is recorded before its container starts. Missed moments of up to 24 hours: one run. A run neither blocks a deploy nor is ended by one.

## Monitoring wired in (26 Dec 2026)
- Orbit runs the stores, Grafana and the collector. Web traffic is measured at the proxy, so apps need no change.
- Grafana's current interface refuses a stale save, and 15 rounds of 4 simultaneous saves lost none (the older, deprecated one could).
- The first burst of a new kind of error was counted as 0 (30 real errors): `increase` drops a new counter's first value. `increase_pure` counts them. Worse: if monitoring starts after the proxy, the first window counts everything since the proxy started.
- One alert per problem in `trouble`. With one alert per environment, a missing backup hid a dead service.
- Secret values are removed before logs are stored. Worse: the collector's file holds them (root only), and values under 6 characters or already replaced ones are not hidden.
- The `logs` tool reads the system log directly, so it works when the stores are down.

## Server setup, agent keys, images (26 Dec 2026)
`tests/vm/setup-test.py` 31 of 31, run from another machine with an agent's key only.
- `orbit setup` checks before it changes and can be repeated; 8 s on a server that already has Docker. NOT YET TESTED on a really empty VM: Docker and the firewall were already there.
- An agent's key leads to two words, `mcp` and `send-image`. No shell, tunnel, terminal or file copy. The role is fixed in the key.
- Images travel over the same SSH connection. Worse: always the whole image, no reuse of layers the server has.
- From outside only ports 22, 80 and 443 answered, of 1,042 tried (TCP, IPv4 only).
- After a power cut the site answered again within 24 s. Whole server with everything running: 792 MB in use.
- Security updates install by themselves; a needed restart is reported, not done. Docker itself is not updated automatically yet.

## Rebuilding a lost server (26 Dec 2026)
`tests/vm/rebuild-test.py` 29 of 29: Orbit and everything it held was wiped from the test server, then rebuilt from the backup storage and the recovery key in 21 s (two small projects, storage on the same machine; a real one takes as long as its download).
- Compared equal: 5,001 rows including one after the last backup, the secret, both certificates, releases, agents' keys, a dashboard, a viewer account.
- The server holds only the public half of the recovery key. Losing the private half means the records cannot be opened.
- Live images are saved too, since images sent directly exist nowhere else. Worse: storage grows by the size of each live image, uploaded after each deploy.
- Not brought back: measurements, stored logs, files in volumes.

## Off-server proof, tracing, moving projects in (26 Dec 2026)
- Lost-server test repeated against a real Hetzner bucket (`rebuild-test.py --real`, a folder of its own, emptied afterwards): 30 of 30, 44 s from an empty server to both small sites.
- `backups: false` is a decision: no alarm, and a rebuild brings that project back with an empty database. The first three real projects run this way.
- Tracing (`traces-test.py` 15 of 15): apps send to the web proxy already on their network, which passes one path on to the store, so no extra collector is needed. The store (7 MB in the test) runs only while a service has `tracing: true`. Worse: the newest 30 s are not visible.
- One certificate per domain, so a domain without DNS cannot hold back the others. Worse: more certificates, against Let's Encrypt's weekly limits.
- `import-data` brings a `pg_dump -Fc` file into an environment before its first deploy, all or nothing. An existing bcrypt hash can be moved with `site-login`.
- One release has one version for all its images. A project that built its two images from different commits gives them a common tag.

## The first three real projects (26 Dec 2026)
Each database was compared with the row counts taken before the move: 1,252,819 rows in all, all equal, and 418 files. Real certificates on all six domains, two of the three sites behind Cloudflare.
- Whole server with everything running: 1,723 of 3,819 MB in use, 51% of the disk. No fair comparison with before exists: monitoring is new.
- `/etc/orbit-real-projects` on the server makes every destructive test refuse. Further server tests need another machine.
- Not proven yet: memory and alerts over days, setup on a truly empty VM, automatic updates of Docker.

## Signing in to dashboards with Google (28 Dec 2026)
- Orbit does it itself (one page out, one back, about 45 lines, no new library or service) instead of adding a sign-in proxy that would run all the time. Only listed addresses get in; the first visit ties the address to that Google account. The secret is stored sealed.
- Tested on the PC against a stand-in for Google: listed person in; stranger, foreign visit, missing cookie, replayed token refused; a removed person is out at once.
- Page changes without a reload need no code change in a project that already records them in its own database: a database number shows them, with history and respecting its visitors' opt-out.

## From nothing to a live project (28 Dec 2026)
- **One command, `orbit`,** on the person's machine: a shell script of about 40 lines that passes words over SSH or to the local service. An agent can use it at once; MCP needed a restart of the agent's session, so it is no longer the way in, only a second one.
- **The image is built on the machine that runs it** (`orbit build`). Nobody needs Docker on their own computer, and a Mac's ARM chip can no longer produce an image an Intel server refuses.
- **An address without a domain:** a server gets `NAME.IP.sslip.io` with a real certificate. That service shares one weekly limit of certificates and used it up in May 2026, so Orbit moves to nip.io by itself when it is refused. A home machine gets a temporary Cloudflare address, an own computer `NAME.localhost`.
- **Way online from home: cloudflared.** No account needed for a temporary address, no router change, and the home's own address stays hidden. At busy times Cloudflare makes a new temporary name known only after 3 to 15 minutes (cloudflared issue 1835, maintainers know; measured here on 28 Dec: 4 of 4 names after 191 to 273 s), so Orbit waits and says so. Tailscale Funnel needs an account and its own names; a rented relay costs money and is one more machine.
- **Apple chip: Lima** makes the small Linux machine on a Mac; starting with the Mac and with nobody signed in is its own service definition. Tried on an Apple chip under Linux only; macOS itself is unverified.
- **Login: passkeys (webauthn-rs) and invite links**, about 150 lines, no new service. The Google login and the password login are gone: one needed a console a person had to understand, the other a command on the server. A colleague who only looks is a `member`. If Orbit is down, private pages stay closed, because the proxy asks it for every visit.
- **Settings are small forms, each tried before it is kept,** on the settings page or behind a one-time link from an agent. The recovery file is the exception: it opens every backup, so only a signed-in owner gets it. The agent's link for it is an ordinary owner invite that goes on to the file, because a link that ended at a sign-in left a person without a passkey stuck (fresh round, 28 Dec).
- **File storage: versitygw** (one program, files stay plain files on the disk) for apps that speak S3. MinIO's free edition was archived in April 2026 (github.com/minio/minio). Garage and SeaweedFS store files in formats of their own, and Garage is made for several machines; their memory was not compared here. It runs only when a project asks for `files`.
- **Backups of files: restic**, hourly, encrypted, to the same place as the databases. SQLite files are copied as one consistent moment first.
- **Without a storage elsewhere backups are still made**, on the machine, and everywhere called no protection against losing it.
- **Rivals chosen** by stars and activity on 28 Dec: Coolify, Dokploy, Dokku, Kamal.

What fresh agents found, and what changed because of it:
- Folders of a project arrived closed to an app under its own user. The first agent worked around it; now folders are made open.
- An app that makes an empty database file at its first start could not get its real one, because Orbit leaves existing files alone; the agent went around Orbit as root. Now the answer names what was left alone, and `--replace` stops the app, keeps a copy and replaces.
- The recovery key took the person five steps in a terminal. Now it is one button, and the file is exactly what a rebuild takes.
- "Please fill in every field" did not say which one.
- Two Orbits given the same bucket would have overwritten each other's recovery records. Now the second is refused.
- After moving to a new storage, nothing was restored from there for up to a week. Now the move proves itself.

Same stories, same agent (Sonnet 5.6), one or two runs each, so small differences mean little. Seconds until the person had the result:
- An existing site with database and pictures onto an empty server: Orbit 244 and 193; Kamal 271; Coolify 449 and 335; Dokploy 425; yesterday's Orbit 432; Dokku 669. All had every row and picture. Only Orbit (both) had backups and monitoring.
- The same at home without a public address: Orbit 157 and 413 (Cloudflare slow); Coolify 864; yesterday's Orbit failed.
- A second project and a friend: Orbit 86 and 97; Coolify 234 (needs the friend's email address); yesterday's Orbit 247.
- Only developing on one's own computer: yesterday's agent ignored Orbit and started the site directly, 80; Orbit 101 and 156; Coolify 340. For this alone Orbit is not better: a change shows after a new build, not at once.
- What got worse against yesterday: 783 more lines of Rust and 115 of shell, two more tools, guides of 15,008 instead of 6,267 characters, a program of 31 MB instead of 23.

Later the same night, the remaining stories on the rivals, on the home machine, one run each:
- Home, facing the internet: Orbit 676 s; Kamal 860 s through another tunnel service; Dokploy and Dokku not online, they need the router changed.
- Second project and a friend at home: Orbit 69 s; Kamal 96 s; Dokploy and Dokku not online.
- Developing: Kamal 199 s, Orbit 203 s, Dokku 218 s, Dokploy 233 s: no real difference.
29 Dec, last round (home machine): Orbit home 143 and 157 s, second project and a friend 55 and 128 s, developing 158 s. Second runs of the others: Coolify home 287 s with 1,328 MB in use against Orbit's 836, second project 138 s but the friend not let in without an email address; developing: yesterday's agent without Orbit 33 s, Coolify 163, Kamal 172, Dokploy 217, Dokku 255. Coolify and Dokploy show a saved change at once, Orbit after a new build: there they are better. Without any tool (the agent left yesterday's Orbit aside) the home site was online after 170 s, with 522 MB in use and no monitoring.
- **The recovery link is made only when the person wants the file,** and the file is always explained in the same sentence: an unasked link confused a person (fresh round, 29 Dec).
- **Saves of one environment's files take turns** (29 Dec): the hourly save and `put-files` right after a first deploy both made the store, and it could not be read any more; 2 of 11 new projects before, 0 of 10 after. A store that was never finished (no save in it) is put aside and made anew.
- **When Cloudflare refuses new temporary addresses (429)** status and deploy say so, and the spare one stands back. Seen for real after many test runs from one connection.
- **Somebody who distrusts a link is sent to their own settings page.** An agent had written its own program for the secret key instead.
- **One temporary address is always made ahead** (15 MB): Cloudflare tells the world about a new name only after minutes, whoever asks and whenever. The first project of a new machine still waits.
- **An agent only looks at a live site.** Told to "use one thing that needs the database", it made a member and removed it again, as the agents with every rival did.
