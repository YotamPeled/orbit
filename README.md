# Orbit

Tell your agent:

> Get Orbit from https://github.com/YotamPeled/orbit and read its `skills/orbit/SKILL.md`. Then put my project online with it.

Orbit runs your projects on a machine of yours: a small server, a Mac Mini at home, or just the computer you work on. Your agent does the work. You say what you want, and look at the result.

**What you get.** Each project has an address with a certificate, a PostgreSQL database and file storage if it needs them, backups, measurements, alerts on your phone and dashboards. A new version replaces the old one only once it works, and lost data can be brought back from an earlier moment. One file in the project, `orbit.yaml`, says how it runs in development and in production.

**What you need.** One of these:

- a server with Ubuntu 24.04 or 26.04 and 2 GB of memory or more, from any provider (about 5 euros a month);
- a Mac or a Linux computer that stays on. No change in your router is needed: visitors come through a free Cloudflare tunnel;
- your own computer, to develop.

A domain is optional. Without one, projects on a server get a working address made of numbers, and projects at home a temporary one. With a domain in a free Cloudflare account, Orbit makes the names itself.

**What it will ask of you.** Access to the machine, once. Your private keys for other services, if your project uses any: you type them on a page that goes straight to your machine, never into the chat. Everything else (alerts, a domain, storage for backups) can wait, and has a page of its own.

**Who can see what.** Your projects are public unless you mark them private. Dashboards, settings and private pages open only for people you invite; they sign in with their fingerprint, face or device code.

## By hand

```sh
sh install.sh --on root@SERVER    # a server
sh install.sh --online            # this Mac or Linux computer, reachable from the internet
sh install.sh                     # this computer, for developing
orbit help
```

Repeating `install.sh` upgrades; `--back` returns to the version before. On a Mac, Orbit lives in a small Linux machine of its own (made with [Lima](https://lima-vm.io)) and starts with the Mac.

## Limits

One machine per Orbit; it is not a cluster. Linux containers only. The managed database is PostgreSQL. Backups on the machine itself undo mistakes, but only a storage elsewhere (any S3) protects against losing it.

Built from source with `./build.sh` (needs Docker). Why things are as they are: [DECISIONS.md](DECISIONS.md). License: [Apache-2.0](LICENSE). Orbit 1, which ran on Kubernetes, stays available under the tag `v1.1.0`.
