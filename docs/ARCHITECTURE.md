# Architecture

## Overview

```
                    ┌──────────────────────────────────────────────┐
  Browser / API ───►│ reverse proxy (optional): TLS, Basic Auth,    │
                    │ rate limits; API locations /address/* open    │
                    └──────────────────────┬───────────────────────┘
                                           │ HTTP (plain, private)
                                           ▼
                    ┌──────────────────────────────────────────────┐
                    │ stalwart-trashmaild (Rust, Axum, systemd)    │
                    │  • HTTP API + embedded web UI                │
                    │  • TOML config (+ env overrides)             │
                    │  • cleanup job (every 60 s, retry/backoff)   │
                    └───────┬──────────────────────────┬───────────┘
                            │ MariaDB/MySQL            │ JMAP (HTTPS, Basic Auth)
                            ▼                          ▼
                 ┌─────────────────────┐    ┌──────────────────────────┐
                 │ MariaDB / MySQL     │◄───│ Stalwart Mail Server     │
                 │ DB `trashmail`      │SQL │ 0.16.x                   │
                 │  disposable_addresses│dir │  • SMTP receptions       │
                 │  directory_accounts │    │  • SQL directory lookup  │
                 │  directory_aliases  │    │  • mailboxes and storage │
                 └─────────────────────┘    └────────────▲─────────────┘
                                                         │ SMTP :25
                                                    mail senders
```

| Component | Role |
|---|---|
| `stalwart-trashmaild` | Rust service (Tokio + Axum + sqlx + reqwest); binary installed as `/opt/stalwart-trashmaild/stalwart-trashmaild`. |
| MariaDB / MySQL | Stores disposable addresses, cleanup state, and the SQL directory tables (`trashmail` database). |
| Stalwart 0.16.x | Receives mail, provisions local accounts for valid disposable recipients via the SQL directory, stores mailboxes/messages, deletes accounts through JMAP. |
| nginx (optional) | TLS termination, Let's Encrypt, Basic Auth for the UI, rate limits for the API, optional SMTP stream relay for implicit-MX/IPv6 setups. |

## Request flows

### Generate an address

`POST /address/generate` (JSON body optional):

```json
{ "ttl_minutes": 15, "domain": "trashmail.example.org", "prefix": "my-tag" }
```

1. `ttl_minutes` defaults to `ttl.default_minutes`. Validation: within
   `[ttl.min_minutes, ttl.max_minutes]`; if `ttl.allow_custom = false`, it must be one of
   the dropdown options (`min`, `min+step`, …, `max`).
2. `domain` defaults to `default_domain` and must be listed in `domains`.
3. `prefix` (optional, trimmed, lowercased): only if `prefix.allow_custom`:
   - length `prefix.min_length ..= prefix.max_length`,
   - ASCII lowercase letters, digits, `.`, `-`, `_`,
   - must start and end with a letter or digit, no consecutive dots,
   - must not be in `prefix.reserved`.
   Custom prefixes that already exist in the selected domain return `409 prefix_taken`.
   Empty prefix → random 16 characters `[a-z0-9]` (36^16 ≈ 2^82.7), up to 6 attempts on
   collision.
4. Capacity guard: active rows (`cleaned_up = 0 AND expires_at > UTC_TIMESTAMP(6)`) must
   be below `limits.max_active_addresses`.
5. Insert with database UTC time (`UTC_TIMESTAMP(6)`); `expires_at = created_at + ttl`.
   Timestamps are returned as RFC 3339 UTC.

Unique key: `(domain, local_part)`, so identical prefixes can exist on different domains.
Older installations with a unique key on `local_part` alone are migrated automatically on
startup (`db::migrate` drops `uq_disposable_local_part` and adds
`uq_disposable_domain_local`).

### Incoming mail and automatic provisioning

1. Stalwart's SMTP server receives `RCPT TO:<local@domain>`.
2. For local domains it calls the SQL directory's `queryRecipient` with the full address.
3. The query returns a row if:
   - it matches a mirrored/service account primary address or alias in
     `directory_accounts`/`directory_aliases` (`active = 1`), or
   - it matches a `disposable_addresses` row with `cleaned_up = 0` and
     `expires_at > UTC_TIMESTAMP(6)` (empty secret, type `individual`).
4. For a disposable address Stalwart creates a local account on first delivery and
   accepts the message. No password is set, so disposable accounts are receive-only.
5. Once expired, `queryRecipient` no longer returns the row → SMTP rejects with `550`
   even if the cleanup job has not deleted the account yet.

### Reading messages

`GET /address/{address}` returns `active` or `expired` for known addresses. Successfully cleaned
addresses are hard-deleted and therefore return `404`; no tombstone is retained.

`GET /address/{address}/messages` and `GET /address/{address}/messages/{id}`:

1. Require an active row (`410` for expired/cleaned, `404` for unknown).
2. Find the Stalwart account via JMAP:
   - `x:Account/query` with `filter: {"name": "<local-part>"}` (service account's own
     `accountId`),
   - `x:Account/get` for those ids and filter by `emailAddress == address` — this makes
     identical prefixes on multiple domains safe.
3. Use the target `accountId` with `Email/query` (newest 100, sorted by `receivedAt`) and
   `Email/get`. Reading another account's data is authorized by the service role's
   `impersonate` plus `jmapMailbox*/jmapEmail*` permissions.
4. Detail: `Email/get` with `bodyValues`, `fetchTextBodyValues`,
   `fetchHTMLBodyValues`, `maxBodyValueBytes = 262144`.
   - HTML is sanitized with `ammonia`: scripts, forms, inputs, iframes, objects, media,
     SVG/MathML, remote images and event handlers removed; links get
     `rel="noopener noreferrer nofollow"`.
   - A "HTML body" without any tags (synthetic plain-text body produced by Stalwart) is
     dropped so the UI renders plain text with preserved line breaks.
   - The UI shows sanitized HTML only in
     `<iframe sandbox="allow-popups allow-popups-to-escape-sandbox">` with CSP
     `default-src 'none'; img-src data:; style-src 'unsafe-inline'`.
   - Attachments are listed with name, MIME type and size; no download is offered.

### UI configuration

`GET /ui-config` (protected like the UI page) exposes non-secret settings so the static
embedded UI can build its controls:

```json
{
  "domains": ["trashmail.example.com", "trashmail.example.org"],
  "default_domain": "trashmail.example.com",
  "ttl": {
    "min_minutes": 5, "max_minutes": 60, "step_minutes": 5,
    "default_minutes": 10, "allow_custom": true,
    "options": [5, 10, 15, 20, 25, 30, 35, 40, 45, 50, 55, 60]
  },
  "prefix": { "allow_custom": true, "min_length": 3, "max_length": 24 }
}
```

The UI:

- builds the TTL dropdown from `ttl.options`; when `allow_custom` is true, shows the
  checkbox "I'd like to enter my own lifetime" and a number input (whole minutes,
  `min..=max`);
- shows a domain dropdown when `domains.length > 1`;
- shows a custom-prefix input when `prefix.allow_custom`; the `@domain` suffix follows the
  selected domain;
- has a dark/light mode switch (persisted in `localStorage`, defaults to the OS
  `prefers-color-scheme`);
- embeds the Manrope and JetBrains Mono WOFF2 fonts as base64 (SIL OFL, license texts in
  `ui/fonts/`), so no external requests are made.

## Database schema (`trashmail`)

`disposable_addresses`:

| Column | Type | Purpose |
|---|---|---|
| `address` | VARCHAR(320) PK | full lowercase address |
| `local_part`, `domain` | VARCHAR | parts; `UNIQUE (domain, local_part)` |
| `created_at`, `expires_at` | DATETIME(6) UTC | lifetime |
| `cleaned_up` | TINYINT(1) | Legacy flag; new successful cleanups are hard-deleted instead of tombstoned |
| `mail_seen` | TINYINT(1) | Conservative marker used to refuse deletion when provisioning metadata is uncertain |
| `cleanup_attempts` | INT UNSIGNED | number of cleanup attempts |
| `last_cleanup_attempt_at`, `next_cleanup_attempt_at` | DATETIME(6) | retry scheduling |
| `last_cleanup_error` | VARCHAR(1024) | last error (truncated; removed on success) |
| `stalwart_account_id` | VARCHAR(255) | destroyed account id(s); removed on success |
| `deleted_at` | DATETIME(6) | legacy cleanup timestamp; removed on success |

Indexes: `(cleaned_up, expires_at, next_cleanup_attempt_at)` for due selection,
`(expires_at)`. The separate `cleanup_blobs` table stores `(address, blob_hash, shard)` while
a cleanup is unfinished; those rows are deleted in the same transaction as the address.

`directory_accounts`: `email` PK, `secret`, `description`, `type`, `active`, `source`,
timestamps. `directory_aliases`: `alias` PK, `account_email`.

## Cleanup state machine

```
                expires_at <= now
 [active] ──────────────────────────► [due: cleaned_up=0, next_attempt NULL/<=now]
                                              │
                 capture all message/attachment BlobIds and queue blob references
                                              │
                         destroy Stalwart account (JMAP)
                          │ success                         │ error
                          ▼                                 ▼
   verify account absence             attempts+1, last_error,
                          │                              next_attempt = now + backoff
                          ▼                              (5s, 10s, 20s, 40s, 80s, 160s, 300s)
   schedule targeted purgeBlob tasks for affected shards       │
                          │                              (next tick >= next_attempt)
                          ▼
   verify every payload absent with superuser Blob/get
                          │
                          ▼
             hard-delete address + cleanup_blobs transactionally
```

- **Due selection:** `cleaned_up = 0 AND expires_at <= UTC_TIMESTAMP(6) AND
  (next_cleanup_attempt_at IS NULL OR next_cleanup_attempt_at <= UTC_TIMESTAMP(6))`,
  ordered by `expires_at`, limited by `cleanup.batch_size`.
- **Delete and purge:** query accounts by local part, verify the exact `emailAddress`, collect
  all message/attachment BlobIds, and call `x:Account/set {destroy: [...]}`. If destruction or
  account-absence verification fails, the run is retried.
- **Physical purge:** schedule Stalwart's `StoreMaintenance`/`purgeBlob` task for each affected
  hash shard and wait for task completion, then poll superuser `Blob/get` until every payload
  is absent. A timeout or any remaining payload is a cleanup failure, not a successful deletion.
- **Task completion:** wait for DestroyAccount tasks to finish before scheduling blob purges,
  and wait for each purge task to finish before checking payload absence. This avoids
  purging while Stalwart is still unlinking the account's blobs.
- **Idempotent:** blob references are persisted before destruction. If the account was deleted
  but a later step failed, the next run reuses those references and finishes verification.
- **Hard deletion:** only after account absence and payload absence are verified are the
  address and `cleanup_blobs` rows deleted transactionally. There are no new tombstones;
  deleted addresses become unknown (404). Legacy tombstones require a separate reviewed
  migration.
- **Scheduling:** the task starts immediately at boot and then runs every
  `cleanup.interval_secs`. A failed row is not retried before `next_cleanup_attempt_at`.

## Configuration model

`src/config.rs` loads a TOML file (`--config <path>`, `$TRASHMAIL_CONFIG`, or
`/etc/stalwart-trashmaild/config.toml` if present). Explicit environment variables
override individual values; without a TOML file the service falls back to environment-only
configuration (`MAIL_DOMAIN`/`MAIL_DOMAINS`, `DATABASE_URL`, `STALWART_*`, TTL/prefix env
vars, cleanup env vars). Startup fails with a clear error on invalid values (missing
domains, default domain not in list, invalid TTL range, etc.).

The systemd unit runs the service as `stalwart-trashmaild` with
`ProtectSystem=strict`, `NoNewPrivileges=true`, empty capability bounds and no home
access. `config.toml` is `0640 root:stalwart-trashmaild`; other generated secrets are
`0600 root` inside a `0750 root:stalwart-trashmaild` directory.

## Security summary

- Address knowledge grants inbox access (bearer token model); random prefixes are ~83-bit.
- Generate API is unauthenticated by design; mitigated by nginx rate limits, active
  address cap and cleanup. Basic Auth protects only the UI routes.
- HTML mail is sanitized server-side and isolated in a sandboxed iframe with CSP.
- The DB user for the SQL directory is `SELECT`-only. Disposable rows cannot log in
  (`queryLogin` only reads `directory_accounts`).
- Service account permissions cover account lookup/destroy, impersonation, JMAP reads,
  targeted blob purge and queued-message cleanup; domain and tenant administration are not granted.
- Application logs no longer contain addresses. Stalwart's own file logs, MariaDB binary logs,
  backups and external caches are separate stores and need their own retention/deletion policy
  for absolute untraceability; see `docs/TEST_PROTOCOL.md`.
- Secrets are generated at install time, never committed.
