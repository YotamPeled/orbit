---
name: orbit-machine
description: The machine under Orbit - let another agent in or shut one out, upgrade Orbit or go back, storage for backups, rebuild a machine that was lost, move to another one. Use when status shows trouble under `server`, or for "the server is gone", "give my colleague's agent access", "update Orbit".
---

# The machine itself

Daily work needs none of this. These commands run on the machine as its administrator: `ssh root@SERVER orbit ...`; on a Mac `~/.local/share/orbit/lima/bin/limactl shell orbit sudo orbit ...`; on somebody's own Linux computer `sudo /usr/local/lib/orbit/orbit ...`. A private value never goes on a command line or into the conversation.

- **Another agent:** `orbit agent-key NAME --role operate < key.pub`; `investigate` for one that only looks. One key each, so history says who did what. On its computer `~/.ssh/config` needs a host `orbit` with user `orbit-agent` and that key, and `~/.config/orbit/orbit` the word `ssh`. `orbit remove-agent NAME` shuts it out at once, open connections included; if a key may have leaked, do this first and investigate after. Owners can also do it on the settings page.
- **Upgrade:** run `install.sh` of the newer copy again, the same way as the first time. Projects stay up. `install.sh` with `--back` returns to the version before, with Orbit's records as they were then; projects deployed since would be forgotten.
- **Several machines:** `install.sh --name home` makes a second one; then `orbit @home status`.
- **A server that already runs other things** keeps its firewall, SSH and system settings; Orbit sees this by itself. It needs ports 80 and 443 free if it has a public address.
- **Backups away from the machine:** any S3 storage, through `settings` ask backup_storage. Then the recovery file: `orbit call settings '{"action":"ask","what":"recovery_file","names":["Dana"]}'` gives one link that signs that owner in and goes on to the download. Hand it over in the first answer after the storage is saved, and check the backups after that, so that nobody waits for it. At any other time make this link only when the person wants the file now; naming the file, always say in the same sentence that it is the key to their backups, needed only if this machine is lost. Both are needed; the file is kept somewhere else than on this machine. Never open it in the conversation.
- `orbit heartbeat`: an outside service that notices when the whole machine is silent; its https address comes on standard input.

## A lost machine

1. Be sure the old one is off for good. Two machines writing to the same backups damage them.
2. Install Orbit on the new one.
3. The person puts their recovery file on this computer: `ssh root@NEW orbit rebuild < file`, then deletes the file. It brings back records, secrets, agents' keys, people, certificates, dashboards, images, files (up to an hour old) and every database up to its last saved change, usually less than two minutes before the loss.
4. Domains in Cloudflare that Orbit made move by themselves with the next deploy; others the person points at the new address.
5. Prove it: `status` without trouble, each site opened from outside, row counts or a known recent record in each database, `backup` once per project.

Not brought back: measurements and stored logs, databases with `backups: false`, everything of a machine whose backups were kept only on itself.
