---
name: orbit-prepare
description: Get a project ready for Orbit - find out what it needs, package it when it has no Dockerfile, and write or change orbit.yaml. Use before the first deploy and whenever its services, port, memory, domain, database, files or secrets change.
---

# Preparing a project

## 1. Read before writing

Find in the code, not by asking: what starts it; the port it listens on and whether it obeys `PORT`; every environment variable it reads; its database (a driver in the dependencies, a schema, migrations); where it writes files; background workers and scheduled tasks; what already holds data (`*.db`, `uploads/`, a dump, a connection string in `.env`).

These differ from a laptop and break later if nobody looks:
- It must listen on `0.0.0.0`, not on `localhost`.
- Everything written inside the container is gone at the next deploy. Uploads go to `files` or a volume, a SQLite file into a volume of kind `data`.
- **SQLite:** keep it, in a volume. Its folder must be writable for the account in the container. Do not move an app to PostgreSQL unless the person asks.
- **PostgreSQL:** `database:` gives every service DATABASE_URL and PG* variables. Migrations run in the start command, before the server starts, unless the app does it itself.
- **MySQL, MongoDB, Redis:** Orbit does not manage these. They can run as a service of the project from their official image with a volume of kind `data`; their files are copied hourly, which for a busy MySQL or MongoDB is not a safe backup. Say so. Redis used only as a cache needs no volume.
- Development servers (`npm run dev`, `flask run`, `manage.py runserver`) are not for production: build, and start the real server.

## 2. Package it if there is no Dockerfile

Write the plainest one that works, with the versions the project states (`.nvmrc`, `engines`, `.python-version`, `go.mod`); `.dockerignore` with `.git`, `.env*`, `node_modules` and the like. Never copy `.env` into an image. Build in one stage and run in a small second one when there is a build step. Run as a normal user where the base image has one (`USER node`); create and give it the folders it writes to, because a volume takes its owner from the folder in the image. Do not run a build on the person's computer to test it: `orbit build` does it on the machine that will run it, and shows the end of the output when it fails.

A public service needs a health path that answers 200 when it can serve. If there is none, `/` will do when it needs no login and does not redirect elsewhere; a small `/healthz` that touches the database is better, if the person agrees to a change in the code.

## 3. orbit.yaml, at the root of the repository

```yaml
project: shop
database: {postgres: 18}          # only if the app uses one
files: [uploads]                  # only if the app can store in S3: gives S3_ENDPOINT, S3_BUCKET, S3_ACCESS_KEY_ID, ... (below)
volumes: {media: data}            # a folder that survives deploys. data = backed up, cache = can be made again
services:
  web:
    image: shop-web               # any name, no version; `orbit build shop-web:VERSION` makes it
    port: 8080
    routes: [/]                   # public paths; without routes only sibling services reach it, as http://web:8080
    health: /healthz              # required for public services
    memory: 256MB                 # hard limit; this is the default. Java, or a large Node app: 512MB and more
    env: {LOG_LEVEL: info}        # plain settings
    secrets: [SESSION_KEY]        # names only, never values
    mounts: {media: /app/media}
  worker:                         # no port: stopped before its new copy starts, so it never runs twice
    image: shop-web
    command: [python, worker.py]
  cleanup:                        # runs and ends; UTC, five cron fields
    image: shop-web
    command: [python, cleanup.py]
    schedule: 15 4 * * *
environments:
  prod: {}                        # no `domains`: Orbit gives an address
  # prod: {domains: [shop.example.com], redirects: {www.shop.example.com: shop.example.com}}
  # own_domains: {admin.shop.example.com: {service: admin, private: true}}    a domain that leads to one service only
  dev:                            # names only what differs from above
    private: true                 # only people who can sign in to Orbit get in
    services: {web: {memory: 128MB}}
```

- Leave out what the app does not need. Unknown fields are refused, and a refusal lists every problem at once.
- Orbit sets these; do not list them: DATABASE_URL and PG*, the S3_* and AWS_* variables, `PORT`, and `ORBIT_URL`, the project's own address (map it if the app wants another name, for example in the start command: `BASE_URL=$ORBIT_URL`; it is empty on a first deploy with a temporary address).
- `files`: the app gets S3_ENDPOINT, S3_REGION, S3_ACCESS_KEY_ID, S3_SECRET_ACCESS_KEY (also under their AWS_ names), S3_BUCKET (the first) and S3_BUCKET_NAME for each. The client must use path-style addresses (`forcePathStyle: true`, `addressing_style: path`). For links a browser opens, sign with S3_PUBLIC_ENDPOINT instead of S3_ENDPOINT; with a temporary address there is none, so let the app pass the files through. An app that only knows folders uses a volume.
- A private value goes in `secrets`: a random one from the `secret` tool, one in a file with `orbit secrets`, one only the person has through a link from `settings`.
- `private: true` is for the team, not for the app's customers. An app behind it gets the person's name in the header `X-Orbit-User`.
- A scheduled job ends with exit code 0 when it worked. It never runs twice at once, and one run makes up for moments missed while the machine was off. After deploying one, start it once with the `run` tool and read its output.
- On somebody's own computer every environment gets a `NAME.localhost` address, whatever domains it names.
- Another PostgreSQL version cannot be chosen later by a deploy. `tracing: true` on a service sets the OTEL_* variables, for apps with an OpenTelemetry library.

Done when the image builds, and `orbit deploy ENV VERSION` shows a plan without refusals.
