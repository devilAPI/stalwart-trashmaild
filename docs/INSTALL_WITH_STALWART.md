# Installing next to an existing Stalwart server

This guide is for admins who already run **Stalwart Mail Server 0.16.x** with real
mailboxes and want to add disposable addresses without breaking existing mail.

> Examples use `example.com` / `trashmail.example.com`; replace them with your own names.
> Always back up Stalwart before changing directories or authentication settings.

## 1. What will change in Stalwart?

Stalwart 0.16 stores all configuration as registry objects and manages them through JMAP
(`urn:stalwart:jmap` under `/jmap/`). The provisioning scripts add:

| Object | Purpose |
|---|---|
| Role `Trashmail Service (Cleanup + Reader)` | Minimal permissions for the service account. |
| Account `trashmail-service@<service-domain>` | Used by stalwart-trashmaild for cleanup and reading messages. |
| Domain `trashmail.example.com` (and any additional mail domains) | Local domains for disposable addresses. |
| Directory `Trashmail disposable addresses + mirrored local accounts (read-only)` | SQL directory pointing at the `trashmail` database. |
| Directory binding | Either `Domain.directoryId` (Enterprise) or `Authentication.directoryId` (Community). |

Existing domains, mailboxes, aliases and DKIM keys are **not** modified — except for
Community Edition, where the global directory changes (see next section).

### Service account permissions

| Permission | Why |
|---|---|
| `authenticate` | Service account login. |
| `sysAccountGet`, `sysAccountQuery`, `sysAccountDestroy` | Cleanup: find the disposable account and destroy it. |
| Default User role inheritance | Required by Stalwart v1's rule that a destroyer holds every permission of the target account; provisioning discovers and merges this role. |
| `impersonate` | Let the service read a disposable account's mailbox over JMAP using its `accountId`. |
| `jmapMailboxGet`, `jmapMailboxQuery`, `jmapEmailGet`, `jmapEmailQuery` | Read mailbox/message data for the web UI. |
| `taskStoreMaintenance`, `sysTaskCreate`, `sysTaskGet`, `sysTaskQuery` | Schedule and inspect targeted blob-purge tasks. |
| `jmapBlobGet`, `fetchAnyBlob` | Verify that captured payload blobs are physically absent using superuser BlobIds. |
| `sysQueuedMessageGet`, `sysQueuedMessageQuery`, `sysQueuedMessageUpdate`, `sysQueuedMessageDestroy` | Remove expired trashmail recipients from SMTP queue entries while preserving other recipients. |

No domain-management permission is required at runtime.

## 2. Choose your directory mode

### Option A — Stalwart Enterprise Edition (`--directory-scope domain`)

Per-domain directories are an Enterprise feature in Stalwart 0.16. The script sets
`Domain.directoryId` on the new trashmail domain(s) only. Existing domains keep using the
internal directory and existing accounts are **not touched**. This is the simplest and
safest path.

### Option B — Stalwart Community Edition (`--directory-scope global`)

Community Edition ignores `Domain.directoryId` and uses a single global directory from
`Authentication.directoryId` (or the internal directory when it is unset). There is no
fallback to local accounts once a global directory is set. Therefore:

1. Existing local accounts must be mirrored into the SQL directory (`directory_accounts`
   and `directory_aliases`) **before** switching.
2. JMAP intentionally masks password hashes. The mirror script reads the Argon2id hashes
   directly from Stalwart's MySQL/MariaDB data store (table `d` by default) and copies
   them verbatim, so existing passwords keep working.
3. Because authentication then comes from SQL, later password changes made in the
   Stalwart UI must be re-synchronised (re-run `sync-directory.py`), or accounts must be
   managed in the SQL tables directly.

Requirements for Option B:

- Stalwart's data store must be **MySQL/MariaDB** (typical for Stalwart 0.16 setups with a
  MySQL store), and you need a database user that can `SELECT` from the registry table.
- Verify the registry table name in your installation. For Stalwart 0.16.x MySQL stores
  the registry values are in table `d`; adjust `--registry-table` if your schema differs.
  The script looks for rows containing `$argon2` and maps them by account local part.
- If Stalwart uses RocksDB, SQLite or PostgreSQL for its data store, automatic mirroring
  is not supported. Options: use Enterprise per-domain directories, or export/migrate
  existing account hashes manually into `directory_accounts` before switching.

> **Backup first.** Create a database dump of Stalwart's data store and a copy of its
> configuration/environment directory before proceeding.

## 3. Prepare a temporary admin login (if needed)

If you don't have a working Stalwart admin login, start Stalwart temporarily with a
recovery admin (example uses Stalwart's script-based Linux layout; adjust paths for your
installation):

```bash
# In the Stalwart environment file (e.g. /etc/stalwart/stalwart.env or your own env file):
STALWART_RECOVERY_ADMIN=admin:<temporary-strong-password>
# Restart Stalwart, then verify you can log in via JMAP (see below).
```

The recovery admin works in normal operation as well (HTTPS with the configured hostname).
Remove the variable and restart Stalwart again after the installation is complete.

Test the admin login from the installer host:

```bash
printf 'admin:%s' '<temporary-strong-password>' > /root/stalwart-admin.cred
chmod 600 /root/stalwart-admin.cred

curl -sS --fail --user "$(cat /root/stalwart-admin.cred)" \
  https://mail.example.com/jmap/session | head -c 200
```

If your internal admin account works, use it instead of a recovery admin. In that case the
credential file simply contains `your-admin-user:your-password`.

## 4. Create the trashmail database

```bash
sudo python3 deploy/scripts/setup_db.py \
  --admin-socket /run/mysqld/mysqld.sock --admin-user root \
  --db-name trashmail --app-user trashmail_app --ro-user trashmail_ro \
  --app-host '<app-or-%>' --ro-host '<stalwart-host-or-%>' \
  --state-dir /etc/stalwart-trashmaild
```

This creates the schema (`disposable_addresses`, `directory_accounts`,
`directory_aliases`), a read/write user for the Rust service, and a `SELECT`-only user for
Stalwart's SQL directory. If Stalwart connects from another IP, ensure the read-only user's
host pattern matches it and that MariaDB/MySQL listens on a reachable address.

## 5. Provision Stalwart objects

Create the service account password file first (or let `install.sh` do it):

```bash
openssl rand -hex 32 > /etc/stalwart-trashmaild/service.pass
chmod 600 /etc/stalwart-trashmaild/service.pass
```

### Enterprise: per-domain directory

```bash
python3 deploy/stalwart/provision-stalwart.py \
  --url https://mail.example.com/jmap/ --cred-file /root/stalwart-admin.cred \
  --ro-pass-file /etc/stalwart-trashmaild/db-ro.pass \
  --service-pass-file /etc/stalwart-trashmaild/service.pass \
  --service-domain example.com \
  --mail-domain trashmail.example.com --mail-domain trashmail.example.org \
  --db-host <db-host-as-seen-from-stalwart> --db-port 3306 --db-name trashmail \
  --db-ro-user trashmail_ro \
  --directory-scope domain
```

This creates the role, service account, mail domains and SQL directory, and sets
`Domain.directoryId` for each trashmail domain. Existing domains are untouched.

### Community: global directory

**Step 1 – create objects, do not switch yet:**

```bash
python3 deploy/stalwart/provision-stalwart.py \
  --url https://mail.example.com/jmap/ --cred-file /root/stalwart-admin.cred \
  --ro-pass-file /etc/stalwart-trashmaild/db-ro.pass \
  --service-pass-file /etc/stalwart-trashmaild/service.pass \
  --service-domain example.com \
  --mail-domain trashmail.example.com --mail-domain trashmail.example.org \
  --db-host <db-host-as-seen-from-stalwart> --db-port 3306 --db-name trashmail \
  --db-ro-user trashmail_ro \
  --directory-scope global \
  --ids-out /etc/stalwart-trashmaild/stalwart-ids.json
```

**Step 2 – mirror existing accounts + hashes:**

```bash
printf '%s\n' '<stalwart-db-password>' > /root/stalwart-db.pass
chmod 600 /root/stalwart-db.pass

python3 deploy/scripts/sync-directory.py \
  --url https://mail.example.com/jmap/ --cred-file /root/stalwart-admin.cred \
  --service-account trashmail-service \
  --registry-db-host 127.0.0.1 --registry-db-port 3306 \
  --registry-db-user <readonly-db-user> --registry-db-name <stalwart-db-name> \
  --registry-db-password-file /root/stalwart-db.pass --registry-table d \
  --db-host <db-host> --db-port 3306 --db-name trashmail \
  --db-user trashmail_app --db-password-file /etc/stalwart-trashmaild/db-app.pass
```

Check the output: it lists every mirrored account and alias count (never hashes). If an
account has no password hash in the registry, it is skipped with a warning; create such
accounts manually in `directory_accounts` before switching. Verify with a read-only query:

```sql
SELECT email, active, source FROM directory_accounts ORDER BY email;
SELECT alias, account_email FROM directory_aliases ORDER BY account_email;
```

**Step 3 – switch the global directory:**

```bash
python3 deploy/stalwart/provision-stalwart.py ...same arguments as step 1... \
  --directory-scope global --switch-directory
```

Immediately test that the service account can log in and that an existing user can still
authenticate with their normal password (IMAP/JMAP or webmail). If something is wrong,
roll back by setting `Authentication.directoryId` to `null` with the recovery admin (or
restore the backup) — existing local accounts and mailboxes are still present.

**Step 4 – remove the recovery admin:**

Delete `STALWART_RECOVERY_ADMIN` from Stalwart's environment file, restart Stalwart, and
confirm that the temporary password is rejected while the service account still works.

## 6. Install and configure stalwart-trashmaild

Use the interactive installer (it repeats the steps above only if you let it) or configure
the service manually as described in [INSTALL.md](INSTALL.md).

A configuration for the example above (`/etc/stalwart-trashmaild/config.toml`):

```toml
bind = "127.0.0.1:8080"
database_url = "mysql://trashmail_app:<app-password>@127.0.0.1:3306/trashmail"

domains = ["trashmail.example.com", "trashmail.example.org"]
default_domain = "trashmail.example.com"

[ttl]
min_minutes = 5
max_minutes = 60
step_minutes = 5
default_minutes = 10
allow_custom = true

[prefix]
allow_custom = true
min_length = 3
max_length = 24

[stalwart]
url = "https://mail.example.com/jmap/"
host_header = ""
tls_insecure = false
user = "trashmail-service@example.com"
password = "<service-password>"

[limits]
max_active_addresses = 5000

[cleanup]
interval_secs = 60
batch_size = 50
retry_base_secs = 5
retry_max_secs = 300
```

If Stalwart's admin/JMAP listener uses a self-signed certificate on a private address
(for example `https://10.0.0.20/jmap/`), set `host_header` to Stalwart's configured
hostname (e.g. `mail.example.com`) and `tls_insecure = true` only if the certificate
cannot be validated. Prefer a valid certificate.

The service can now start. Email to a generated address should be accepted once the
domain resolves to Stalwart and `queryRecipient` returns the active row.

## 7. DNS and MX for each mail domain

For **every** domain in `domains`:

1. Create an `MX` record pointing to your Stalwart host (recommended), e.g.
   `trashmail.example.com. 300 IN MX 10 mail.example.com.`
2. Make sure `mail.example.com` resolves (`A`/`AAAA`) to Stalwart and that port 25 reaches
   Stalwart from the internet (NAT/firewall).
3. Optional: publish SPF/DMARC for the trashmail domain (inbound-only use needs no SPF).
4. Point the **web** hostname (the default domain, or a separate hostname in front of the
   reverse proxy) at your reverse proxy and configure TLS + Basic Auth. The web server
   does not have to be the same host as Stalwart.

If you cannot set an explicit MX record and the trashmail domain's A/AAAA points to your
nginx host, you can relay port 25 there with
[`deploy/nginx/trashmail-smtp-stream.conf.template`](../deploy/nginx/trashmail-smtp-stream.conf.template).
An explicit MX is simpler and recommended.

## 8. Reverse proxy

Use [`deploy/scripts/setup_nginx.py`](../deploy/scripts/setup_nginx.py) on the nginx host
or copy [`deploy/nginx/trashmail.conf.template`](../deploy/nginx/trashmail.conf.template)
and replace the placeholders. Key points:

- `/` (UI) and `/ui-config` require Basic Auth.
- `/address/*` must stay without Basic Auth and should be rate-limited (the template
  includes limits).
- The backend must be reachable from nginx (e.g. `127.0.0.1:8080` if on the same host).
- For multiple mail domains, the UI still runs under one web hostname; users pick the
  e-mail domain inside the UI.

## 9. Verify

```bash
curl -sS http://127.0.0.1:8080/healthz             # on the app host
curl -sS https://trashmail.example.com/            # 401 without credentials
```

Run `deploy/scripts/smoke-test.sh` with `BASE_URL`, `UI_USER`, `UI_PASS` and
`SMTP_HOST` exported. Then:

1. Create an address with a custom prefix, a multi-domain selection and a custom TTL.
2. Send a test mail; verify it appears in the UI and `GET /address/<addr>/messages`.
3. Wait for expiry (or use a short TTL), then verify:
   - SMTP replies `550` for the expired address,
   - API returns `410` for `/messages`,
   - `x:Account/query` in Stalwart no longer returns the account,
   - `disposable_addresses` and `cleanup_blobs` rows are hard-deleted after account and
     payload-absence verification; deleted addresses return `404` rather than a tombstone.

## 10. Rollback

- **Before switching (Community):** existing accounts were never affected. Delete the new
  objects if desired (Directory, Domain(s), service account, role) — or simply do not set
  `Authentication.directoryId`.
- **After switching (Community):** restore `Authentication.directoryId = null` with a
  recovery admin (or from backup). Existing local accounts, passwords and mailboxes are
  still in Stalwart; the SQL mirror tables can remain for later. Remove the recovery admin
  again after rolling back.
- **Enterprise:** unset `Domain.directoryId` for the trashmail domains and delete the new
  Domain/Directory objects; existing domains were never changed.

## 11. Day-2 notes

- **New or changed accounts in Community global mode:** manage them in
  `directory_accounts` (email, Argon2id hash, description, type, active, source) and
  `directory_aliases`, or update them in Stalwart and re-run `sync-directory.py` with a
  working admin/recovery login.
- **Removed accounts:** `sync-directory.py` upserts current accounts and replaces their
  aliases, but does not delete rows for accounts removed from Stalwart. Remove stale rows
  manually if needed.
- **Password resets for existing users:** after switching, Stalwart's internal password
  reset no longer affects SQL-directory accounts.
- **Service account rotation:** update `service.pass`, re-run provisioning (and sync in
  Community mode), update `config.toml`, restart the service.
- **Adding another disposable domain later:** add it to `domains` in `config.toml`, run
  `provision-stalwart.py` again with the new `--mail-domain`, restart the service, and
  configure MX/DNS for the new domain.
