# stalwart-trashmaild

A self-hosted disposable e-mail service for **Stalwart Mail Server 0.16.x**: a small Rust
service (Axum) that creates temporary addresses, lets users read their mail in a clean web
UI, and deletes everything automatically when the timer runs out.

- **Repository:** <https://github.com/devilAPI/stalwart-trashmaild>
- **License:** MIT (bundled fonts: SIL Open Font License, see `ui/fonts/`)
- **Status:** v0.2 — multi-domain, custom prefixes, configurable TTL, dark/light theme, one-command installer

## Features

- Temporary addresses with a configurable lifetime (default 5–60 minutes) and an
  admin-defined dropdown step, plus an optional "enter my own time" input.
- Users can pick a domain from a dropdown when multiple domains are configured, and
  optionally choose their own prefix (`your-name@trashmail.example.com`) or let the
  service generate a random 16-character prefix.
- Stalwart provisions a mailbox on first delivery through an SQL directory (no IMAP
  password needed for disposable accounts).
- Background cleanup deletes expired accounts via JMAP (`x:Account/set` → `destroy`),
  which cascades to mailboxes, messages and attachments. Failures are retried with
  exponential backoff and verified before being marked as cleaned up.
- Web UI: inbox polling, message list, safe HTML rendering in a sandboxed frame,
  attachment metadata, dark/light mode switch, self-hosted fonts. No external CDNs.
- Simple TOML admin configuration (`/etc/stalwart-trashmaild/config.toml`) with a
  commented example in [`deploy/config.example.toml`](deploy/config.example.toml).
- Installer (`./install.sh`) for Linux + systemd, plus a dedicated guide for people who
  already run Stalwart: [`docs/INSTALL_WITH_STALWART.md`](docs/INSTALL_WITH_STALWART.md).
- Optional nginx template with Let's Encrypt TLS, Basic Auth for the UI, rate limits for
  the API, and an optional SMTP stream relay template.

## Quick start

> Requirements: Linux with systemd, MariaDB/MySQL (server + client), and an existing
> Stalwart 0.16.x installation. Rust is installed automatically via rustup if missing.
> nginx + certbot are optional (the installer can configure them on the same host).

```bash
git clone https://github.com/devilAPI/stalwart-trashmaild.git
cd stalwart-trashmaild
sudo ./install.sh
```

The interactive installer asks for your domains, Stalwart URL and admin credentials,
offers to create the database, builds and installs the service, provisions Stalwart, and
optionally configures nginx + TLS + Basic Auth. It prints a summary and stores generated
secrets in `/etc/stalwart-trashmaild/` (root-only).

**Already running Stalwart with existing mailboxes?** Read
[`docs/INSTALL_WITH_STALWART.md`](docs/INSTALL_WITH_STALWART.md) first. Stalwart
Community Edition has a single global directory, so existing accounts are mirrored into
SQL before switching; Stalwart Enterprise Edition can bind only the trashmail domains.
Back up Stalwart before changing anything.

More installation details and a manual walkthrough: [`docs/INSTALL.md`](docs/INSTALL.md).

## How it works

```
                 HTTPS (TLS, Basic Auth, rate limits)
  Browser / API ───────────────────────────────────────────► nginx (optional, your host)
                                                                  │
                                                                  ▼
  Sender ──SMTP:25──► Stalwart Mail Server 0.16.x ──JMAP──► stalwart-trashmaild
                           │  ▲                              │        │
             SQL directory │  │ account destroy              │        │
                           ▼  │                              ▼        ▼
                     MariaDB/MySQL  ◄──────────────────────────  cleanup job
                (trashmail DB + directory tables)
```

1. `POST /address/generate` stores a new address in `disposable_addresses` with an
   `expires_at` timestamp.
2. Stalwart asks the SQL directory (`queryRecipient`) whether a recipient exists. Only
   unexpired, not-yet-cleaned rows match, so Stalwart automatically creates a local
   account for accepted mail.
3. The web UI reads messages through the service account using JMAP (and the
   `impersonate` permission).
4. Every 60 seconds (configurable) the cleanup job looks for expired rows, collects all
   message/attachment blob references, destroys the corresponding Stalwart account, runs
   targeted blob purges, verifies payload absence, and hard-deletes the address and its
   cleanup-tracking rows. Failed attempts are retried with backoff.

Detailed design: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) and
[`docs/STALWART.md`](docs/STALWART.md).

## Runtime sizing

The reference LXC runtime profile is **128 MB RAM, 1 CPU core and 256 MB swap**. The Rust
service uses only a small amount of memory at idle and during normal cleanup, so this is a
practical minimum for continuous operation. Compilation and dependency builds can require
considerably more RAM and CPU; temporarily raise the LXC resources for builds if needed.

Apply a profile on the Proxmox host with:

```bash
pct set <ctid> --memory 128 --cores 1 --swap 256
pct reboot <ctid>
```

## Configuration

The service is configured by a single TOML file, `/etc/stalwart-trashmaild/config.toml`
(pass `--config <path>` to override). Environment variables still override individual
values, which is handy for development.

```toml
bind = "127.0.0.1:8080"
database_url = "mysql://trashmail_app:CHANGE_ME@127.0.0.1:3306/trashmail"

domains = ["trashmail.example.com", "trashmail.example.org"]
default_domain = "trashmail.example.com"

[ttl]
min_minutes = 5          # first dropdown option
max_minutes = 60         # last dropdown option (max TTL)
step_minutes = 5         # dropdown step
default_minutes = 10
allow_custom = true      # show "I'd like to enter my own lifetime" (any whole minute in range)

[prefix]
allow_custom = true      # let users choose their own prefix
min_length = 3
max_length = 24
reserved = ["abuse", "admin", "hostmaster", "noreply", "postmaster", "root", "webmaster"]

[stalwart]
url = "https://mail.example.com/jmap/"
host_header = ""
tls_insecure = false
user = "trashmail-service@example.com"
password = "CHANGE_ME"

[limits]
max_active_addresses = 5000
```

See [`deploy/config.example.toml`](deploy/config.example.toml) for all options and
comments. After editing the config, run `sudo systemctl restart stalwart-trashmaild`.

- `domains`: one or more domains users can generate addresses for. If more than one is
  listed, the UI shows a domain dropdown.
- `ttl`: the UI builds the lifetime dropdown from `min_minutes`, `step_minutes` and
  `max_minutes` (`min`, `min+step`, …, `max`). With `allow_custom = true`, users can tick
  "I'd like to enter my own lifetime" and type any whole number of minutes in range.
  With `allow_custom = false`, only the dropdown values are accepted by the API.
- `prefix`: with `allow_custom = true`, users can enter their own prefix (letters, digits,
  dots, hyphens, underscores; must start/end with a letter or digit; reserved names are
  rejected; collisions per domain return HTTP 409). Leave empty for a random prefix.

## API

Base URL: your public HTTPS URL (e.g. `https://trashmail.example.com`). API endpoints are
intentionally **not** behind Basic Auth (so API clients work without the UI password) and
are rate-limited by the provided nginx template instead.

| Method | Path | Description |
|---|---|---|
| `POST` | `/address/generate` | Create an address. Body is optional/partial: `{"ttl_minutes": 15, "domain": "trashmail.example.org", "prefix": "my-tag"}`. Returns `201`. |
| `GET` | `/address/{address}` | Status: `active` or `expired` for known addresses, 404 otherwise. Successfully cleaned addresses are hard-deleted and therefore unknown. |
| `GET` | `/address/{address}/messages` | Message list, newest first (max 100). `410` if expired/cleaned, `404` if unknown. |
| `GET` | `/address/{address}/messages/{id}` | Message detail with plain text, sanitized HTML and attachment metadata. |
| `GET` | `/healthz` | Health check (loopback only through the nginx template). |
| `GET` | `/` | Web UI (Basic Auth when using the nginx template). |
| `GET` | `/ui-config` | Non-secret UI settings (domains, TTL options, prefix rules). Protected like the UI. |

Example:

```bash
curl -sS -X POST https://trashmail.example.com/address/generate \
  -H 'Content-Type: application/json' \
  -d '{"ttl_minutes": 15, "domain": "trashmail.example.com", "prefix": "my-tag"}'

curl -sS https://trashmail.example.com/address/my-tag@trashmail.example.com/messages
```

Response of `POST /address/generate`:

```json
{
  "address": "my-tag@trashmail.example.com",
  "local_part": "my-tag",
  "domain": "trashmail.example.com",
  "created_at": "2026-01-01T12:00:00Z",
  "expires_at": "2026-01-01T12:15:00Z",
  "expires_in_seconds": 900,
  "ttl_minutes": 15,
  "active": true,
  "state": "active"
}
```

Error format: `{"error": {"code": "prefix_taken", "message": "..."}}`.

## Security notes

- Addresses are bearer tokens: anyone who knows the address can read its inbox. Random
  prefixes use 16 characters of `[a-z0-9]` (~83 bits).
- The unauthenticated generate endpoint is protected by nginx rate limits (default
  10 requests/minute, burst 5), `max_active_addresses`, and a 60-second cleanup job.
- User-chosen prefixes are validated and cannot be reserved role names.
- Mail HTML is sanitized with `ammonia` (scripts, forms, frames, remote images and event
  handlers removed) and rendered in a sandboxed iframe with a restrictive CSP.
- The nginx template protects only the web UI with Basic Auth. Use a long random password
  (the installer generates one if you do not provide one) and keep the config/secret files
  root-only.
- The Stalwart service account inherits the default User role required by Stalwart's
  account-destruction permission checks, plus explicit cleanup, blob-purge, blob-read and
  queued-message permissions. It is not given domain or tenant administration rights.
- Secrets are generated by the installer and never committed to this repository.

## Testing

- Rust unit tests: `cargo test` (11 tests: blob decoding/encoding, TTL options/validation,
  prefix validation, backoff, sanitizer and JMAP helpers).
- End-to-end smoke test: [`deploy/scripts/smoke-test.sh`](deploy/scripts/smoke-test.sh)
  (UI auth, TTL validation, generate, unknown address, mail delivery, list, detail, theme
  switch presence).
- Full verification record: [`docs/TEST_PROTOCOL.md`](docs/TEST_PROTOCOL.md).

## Repository layout

```
install.sh / install.py        interactive installer for Linux + systemd
Cargo.toml / Cargo.lock        Rust crate `stalwart-trashmaild` (edition 2021)
src/                           Axum service, TOML/env config, MariaDB layer, JMAP client, cleanup
ui/index.html                  embedded web UI (English, dark/light theme, Manrope + JetBrains Mono)
ui/fonts/                      font license texts (fonts are embedded as base64 in index.html)
migrations/0001_init.sql       database schema (also applied/migrated on startup)
deploy/
  config.example.toml          commented admin configuration template
  systemd/stalwart-trashmaild.service
  nginx/                       reverse-proxy template + optional SMTP stream relay template
  stalwart/                    Stalwart object templates + provision-stalwart.py
  scripts/                     setup_db.py, sync-directory.py, setup_nginx.py, smoke-test.sh
docs/
  INSTALL.md                   generic installation guide (manual + installer, nginx/TLS)
  INSTALL_WITH_STALWART.md     guide for existing Stalwart installations (Community/Enterprise)
  STALWART.md                  Stalwart objects, SQL directory queries, service permissions
  ARCHITECTURE.md              components, data flows, schema, cleanup state machine
  TEST_PROTOCOL.md             verification results
```

## Design decisions and limits

- **Database:** MariaDB/MySQL, because Stalwart 0.16 supports it as a SQL directory backend
  and both the app and Stalwart must query the same tables. SQLite is not shared across
  hosts.
- **Stalwart Community vs Enterprise:** Community Edition only supports one global
  directory. Switching to the SQL directory there means existing internal accounts must be
  mirrored into `directory_accounts` (including their Argon2id hashes); the tools for this
  are included, see [`docs/INSTALL_WITH_STALWART.md`](docs/INSTALL_WITH_STALWART.md).
  Enterprise Edition can bind only the trashmail domain(s) via `Domain.directoryId`.
- **Attachments:** the UI shows attachment names/types/sizes but does not download them.
- **Physical blob cleanup:** before destroying an account, the service collects all message
  and attachment BlobIds, destroys the account, schedules Stalwart's targeted `purgeBlob`
  maintenance for the affected shards, and verifies payload absence with superuser
  `Blob/get` requests. Only then are the address and cleanup-tracking rows hard-deleted.
- **Reverse proxy required:** the Rust service speaks plain HTTP and should listen on
  loopback or a private network only. Use nginx/Caddy/Traefik with TLS in front.
- **Untraceability scope:** successful cleanup hard-deletes the address and blob-tracking
  rows instead of keeping tombstones. Operational logs, MariaDB binary logs, backups and
  external cache copies are separate stores; for absolute untraceability they need their
  own retention/deletion policy. See `docs/TEST_PROTOCOL.md`.
- **No delivery guarantee:** disposable mail is best-effort; do not use it for important or
  sensitive communication.

## License

MIT — see [LICENSE](LICENSE). Embedded fonts are licensed under the SIL Open Font License
(see `ui/fonts/`).
