# Test protocol and verification record

**Date:** 2026-12-18 (UTC) · **Versions:** stalwart-trashmaild 0.1.0 and 0.2.0 (Rust 1.100.1),
Stalwart 0.16.27, MariaDB 11.8.9, nginx 1.26.3, certbot 4.0.0

All tests were run against a live deployment with real Stalwart, MariaDB, nginx and DNS
records. **Real domains, hostnames, IP addresses, e-mail addresses, object ids and
credentials are intentionally omitted from this repository**; placeholders such as
`trashmail.example.com`, `<addr-A>` and `<web-host>` are used below. The values in the
"Result" columns are the observed outcomes.

## 1. Build and unit tests

| Check | Result |
|---|---|
| `cargo test` (v0.1) | 5 passed, 0 failed (backoff, HTML sanitizer, address/body helpers) |
| `cargo test` (v0.2) | **8 passed, 0 failed** |
| v0.2 tests | `backoff_doubles_and_is_capped`, `ttl_dropdown_options_include_max`, `ttl_validation_respects_custom_switch`, `prefix_validation_rules`, `address_list_formats_name_and_email`, `body_value_selects_first_non_empty_part`, `html_sanitizer_keeps_plain_text_unchanged`, `html_sanitizer_removes_active_content_and_remote_images` |
| `cargo build --release --locked` | success, binary ≈ 6.8 MB |
| UI JavaScript | `node --check` on both `<script>` blocks → OK (v0.2 UI: 123,529 bytes, fonts embedded as base64, no external requests) |
| Python helpers | `python3 -m py_compile` for `install.py`, `setup_db.py`, `setup_nginx.py`, `sync-directory.py`, `provision-stalwart.py` → OK |
| Shell scripts | `bash -n` for `install.sh`, `smoke-test.sh` → OK |

## 2. v0.2 upgrade of a running v0.1 installation

The running service was switched from v0.1 (environment configuration, single domain) to
v0.2 (TOML configuration, multi-domain capable, new service name) without reinstalling
the database or Stalwart:

- New binary installed as `/opt/stalwart-trashmaild/stalwart-trashmaild`, TOML config at
  `/etc/stalwart-trashmaild/config.toml` (`root:stalwart-trashmaild`, `0640`), new unit
  `stalwart-trashmaild.service` active. Old service disabled and removed.
- Startup log: `database schema is up to date`, `HTTP server listening`, `cleanup job started`.
- Database index migration verified in `information_schema.statistics`:
  - before: unique index `uq_disposable_local_part (local_part)`
  - after: unique index `uq_disposable_domain_local (domain, local_part)` plus `PRIMARY (address)`
- `GET /healthz` (loopback) → `200 {"status":"ok"}`.
- No warnings/errors in `journalctl -u stalwart-trashmaild` after the cutover.

## 3. TLS, Web UI protection and UI content

| Test | Expected | Result |
|---|---|---|
| `GET /` without credentials (public HTTPS) | 401 | **401** |
| `GET /` with wrong password | 401 | **401** |
| `GET /` with valid credentials | 200 + UI HTML | **200** |
| `GET /` from an external network (web fetch, IPv4/dual-stack) | 401 | **401 Unauthorized** → public HTTPS reachable |
| `GET /ui-config` without credentials | 401 | **401** |
| `GET /ui-config` with credentials | 200 JSON | **200**: domain list, default domain, TTL min/max/step/default/custom flag/options, prefix settings |
| `GET /healthz` publicly through nginx | not reachable | **403 Forbidden** |
| `GET /address/<unknown>` with invalid address | no Basic Auth challenge | **400** from the backend (API left open by design) |
| ACME certificate | Let's Encrypt certificate issued and renewal works | certificate issued via HTTP-01; `certbot renew --dry-run` → "all simulated renewals succeeded" |
| nginx reload/config test | valid | `nginx -t` successful, service reloaded |

UI content checks on the served `/` HTML:

| Check | Result |
|---|---|
| English UI (`Create an address`, no German leftovers) | PASS |
| Dark/light mode switch present (`id="themeToggle"`) | PASS |
| Status indicator with green dot and hard-coded hostname removed | PASS (no `hostPill`, no `.pill` dot element in header; header contains only brand + theme button) |
| Manrope + JetBrains Mono `@font-face` embedded (no network fonts) | PASS |
| Domain dropdown logic, custom prefix input, TTL dropdown and custom TTL checkbox present | PASS |
| Theme toggle JS logic | Code reviewed + JS syntax checked; sets `data-theme`, persists in `localStorage`, initial theme follows `prefers-color-scheme`. **Not clicked in a real browser** (no browser available on the test hosts). |

## 4. API and v0.2 features (live instance, loopback staging + public checks)

Live v0.2 smoke test (`deploy/scripts/smoke-test.sh`, SMTP via the IPv6 relay): **13/13 PASS**:

- UI 401/401/200, "Trashmail" marker, theme switch present
- `ttl=4` → 400, `ttl=16` → 400 (live config: min 5, max 15, step 5, custom allowed)
- Generate without Basic Auth → 201 (random 16-char prefix, default TTL 10)
- `GET /address/<addr>` → 200; unknown local part in the configured domain → 404
- Test mail sent via public IPv6 SMTP path → listed by `/address/<addr>/messages`
- Detail endpoint → 200 with subject/body; plain-text mail returned as `text` with `html = null`

Feature checks against the live configuration:

| Test | Expected | Result |
|---|---|---|
| `POST /address/generate {"ttl_minutes":7,"prefix":"ui-check-…"}` | 201 (custom prefix + custom TTL) | **201**, custom address with TTL 7, expires in 7 minutes |
| Same prefix, same domain again | 409 | **409 `prefix_taken`** |
| Reserved prefix `admin` | 400 | **400** |
| Prefix too short (`ab`) | 400 | **400** |
| Prefix with trailing hyphen (`abc-`) | 400 | **400** |
| TTL below min (4) | 400 | **400** |
| Many rapid generate requests | 429 | **429** after the burst limit (rate limiter confirmed active) |
| Mail sent to the custom-prefix address via IPv6 SMTP relay | accepted + visible | `account_provisioned = true`, 1 message; detail: subject and text correct |
| TTL expiry + cleanup of the custom-prefix address | account removed, `cleaned_up=1` | **PASS** — see section 6 |

Multi-domain, custom TTL and unknown-domain checks were run on a loopback staging process
using the same binary, database and Stalwart connection with an additional configured
domain (`trashmail.example.org` in the test config; test rows were deleted afterwards):

| Test | Expected | Result |
|---|---|---|
| `/ui-config` | lists 2 domains and TTL options `[5, 10, 15]`, custom allowed, prefix allowed | **PASS** |
| Prefix `multi-test…` on default domain with custom TTL 7 | 201 | **201** |
| Same prefix on the second domain with custom TTL 12 | 201 (unique per domain) | **201** |
| Same prefix again on default domain | 409 | **409** |
| Unknown domain `unknown.example.net` | 400 | **400** |
| TTL above max (16) | 400 | **400** |
| TTL below min (4) | 400 | **400** |
| Empty body `{}` (random prefix, default domain, default TTL) | 201 | **201** |

## 5. Mail delivery, automatic provisioning and reading (v0.1 live run)

A mailbox was provisioned purely by `RCPT TO` through the SQL directory, on two delivery
paths:

| Path | Result |
|---|---|
| Direct SMTP to Stalwart :25 | `MAIL FROM: 250`, `RCPT TO: 250 2.1.5 OK`, `DATA: 250 2.0.0 Message queued` |
| Public IPv6 :25 → nginx stream relay → Stalwart :25 | `RCPT TO: 250`, `DATA: 250 2.0.0 Message queued` |

Two messages were sent to one temporary address (plain text; HTML + text + attachment
`test-anhang.txt` containing a `<script>` tag, a remote tracking `<img>` and a link):

- Stalwart JMAP account query after the first `RCPT TO`: one account for the generated
  address with `usedDiskQuota > 0` and role `User` (auto-provisioned).
- API message list: `account_provisioned: true`, 2 messages with subject, sender, size,
  preview and attachment count.
- Detail of the HTML message: attachment metadata `("test-anhang.txt","text/plain",41)`;
  sanitized HTML retained `<b>`, list and link with `rel="noopener noreferrer nofollow"`;
  `<script>`, `<img>`, `onerror` absent; plain-text alternative present.
- Detail of the plain message: `html = null`, text with preserved line breaks.

## 6. TTL expiry and cleanup

### 6.1 v0.1 timed runs (four addresses)

| Scenario | TTL | Mail? | Observed cleanup | Attempts | Account left in Stalwart? |
|---|---|---|---|---|---|
| Address never provisioned | 5 min | no | marked cleaned on first tick after expiry | 1 | – |
| Address with 2 messages | 15 min | yes | account destroyed via JMAP, row cleaned | 1 | no (`notFound`) |
| Retry scenario (see 6.2) | 5 min | yes | account destroyed on second attempt | 2 | no (`notFound`) |
| Smoke-test address | 5 min | yes | account destroyed via JMAP, row cleaned | 1 | no (`notFound`) |

For the 15-minute address, the test also checked the window **after expiry but before the
cleanup tick**:

- DB still `cleaned_up = 0`, account still present in Stalwart.
- `GET /address/<addr>` → 200 `{"state":"expired","active":false,"expires_in_seconds":0}`.
- `GET /address/<addr>/messages` → **410 `address_expired`** (no mail access any more).
- SMTP `RCPT TO` → **550 5.1.2 Mailbox does not exist** (SQL directory already rejects it).

After cleanup:

- DB: `cleaned_up = 1`, `deleted_at` set, `stalwart_account_id` recorded,
  `last_cleanup_error = NULL`.
- API status → `state = "cleaned_up"`, `/messages` → **410 `address_cleaned_up`**.
- `x:Account/query` for all destroyed ids → empty list; `x:Account/get` → `notFound`.
- SMTP `RCPT TO` for expired addresses → **550 5.1.2 Mailbox does not exist**.

### 6.2 Retry logic proof (v0.1)

A failing cleanup was forced by starting the service with an intentionally wrong Stalwart
password for the cleanup account:

```
WARN cleanup failed, scheduling retry address=<addr-B>@trashmail.example.com
     attempt=1 retry_in_secs=5
     error=JMAP protocol error: session request failed with HTTP 401 Unauthorized ...
INFO cleanup run finished due=1 cleaned=0 failed=1 accounts_deleted=0
```

DB after the failed attempt:

```
cleaned_up=0  cleanup_attempts=1  next_cleanup_attempt_at=<failure time + 5s>
last_cleanup_error="JMAP protocol error: ... HTTP 401 Unauthorized ..."
```

After restoring the correct password and restarting, the immediate run succeeded:

```
INFO expired address cleaned up address=<addr-B>@trashmail.example.com
     stalwart_account_id=Some("<account-id>") attempts=2
INFO cleanup run finished due=1 cleaned=1 failed=0 accounts_deleted=1
```

Final row: `cleaned_up=1`, `cleanup_attempts=2`, `deleted_at` set,
`last_cleanup_error=NULL`; the destroyed account id was confirmed `notFound` in Stalwart.

### 6.3 v0.2 cleanup after the upgrade

Two live v0.2 test addresses (a custom-prefix address with TTL 7 and a smoke-test address
with TTL 5) expired at 14:47:25 and 14:47:40 UTC. The upgraded service cleaned both on its
next run:

```
INFO expired address cleaned up address=<addr-C>@trashmail.example.com ... attempts=1
INFO expired address cleaned up address=<addr-D>@trashmail.example.com ... attempts=1
INFO cleanup run finished due=2 cleaned=2 failed=0 accounts_deleted=2
```

Both rows: `cleaned_up=1`, `cleanup_attempts=1`, `deleted_at` set (14:47:54 UTC),
`stalwart_account_id` recorded, `last_cleanup_error=NULL`; the account list for the
trashmail domain returned no accounts afterwards and the public API reported
`state = cleaned_up` with `410` on `/messages`. This also confirms the v0.2 account lookup
by local part + exact address match works for cleanup.

## 7. Helper scripts and installer checks

| Check | Result |
|---|---|
| `setup_db.py` against a throwaway database on the MariaDB host | **PASS**: tables `disposable_addresses`, `directory_accounts`, `directory_aliases` created; app and read-only users granted; app login check succeeded with `--app-host '%'` |
| `sync-directory.py` (dry-run / local logic) | Python syntax checked; the v0.1 live run mirrored 5 existing accounts + service account and all aliases; v0.2 keeps the same logic (untested against the live Stalwart because no admin login was available during this run) |
| `provision-stalwart.py` | Python syntax checked; multi-domain loop and `--directory-scope domain/global` paths are implemented; the single-domain/global path was executed live in v0.1 |
| `install.py --non-interactive --dry-run` | **PASS**: printed plan + TOML preview with multi-domain, TTL and prefix settings; password line redacted; no changes made |
| `setup_nginx.py` | Python syntax checked and template rendering reviewed; automated nginx/TLS setup was not executed on a fresh host during this run |
| Full fresh-host interactive installer run | **not executed** in this environment (no spare clean machine; the running host was kept productive). Component tests and the live manual upgrade cover the same steps. |

## 8. Security and hygiene checks

- HTML sanitizer unit test: `<script>`, `onclick`, `<img>`, `<form>`, `<input>` removed;
  `<b>` and link with `rel="noopener noreferrer nofollow"` kept.
- HTML from mail is rendered only inside
  `<iframe sandbox="allow-popups allow-popups-to-escape-sandbox">` with CSP
  `default-src 'none'; img-src data:; style-src 'unsafe-inline'`.
- Reserved prefixes (`admin`, `postmaster`, …) are rejected; prefix format and length are
  validated; collisions return 409 only within the same domain.
- Service account login with a wrong password → 401; temporary recovery admin rejected
  after removal → 401; service account via SQL directory → 200.
- Database read-only directory user has only `SELECT` on the `trashmail` database tables.
- Repository hygiene: searched for real domains, IP addresses, hostnames, account names
  and credential literals — none remain in the rewritten repository contents. The Git
  history was replaced by a new root commit and force-pushed, so no previous commit is
  reachable from any branch. GitHub's `delete_repo` scope was not available during this
  run, so GitHub may retain old unreachable commit objects, retrievable by exact SHA,
  until its garbage collection removes them.
- Public repository contains only placeholder domains (`example.com`), placeholder secrets
  (`CHANGE_ME`, `__…__`) and documentation IPs where needed.

## 9. Not covered / known limits

- **Visual browser QA:** the UI was tested via HTTP, HTML/JS syntax checks and API flows,
  not in a real browser. The theme switch, dropdowns and prefix/TTL inputs are implemented
  and syntax-checked but were not clicked through in a browser.
- **Attachment downloads:** only metadata is displayed; no download endpoint.
- **Physical blob purge:** destroying the Stalwart account removes it from the registry and
  APIs immediately; blob storage reclamation depends on Stalwart's own purge tasks.
- **Explicit MX:** the deployment used during testing had no explicit MX record for the
  disposable domain; delivery worked through direct IPv4 DNAT to Stalwart and an IPv6
  nginx stream relay. An explicit MX record pointing to Stalwart is recommended.
- **Rate limit values** are the defaults in the nginx template (10 r/m generate, 120 r/m
  read); tune them for your traffic.
