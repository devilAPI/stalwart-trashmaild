# Installation guide

This guide installs **stalwart-trashmaild** on a Linux host with systemd, next to an
existing Stalwart Mail Server 0.16.x. The installer handles MariaDB/MySQL setup, Stalwart
provisioning, the Rust build, the systemd service and (optionally) nginx + TLS.

> All examples use documentation domains (`example.com`) and placeholder secrets. Never
> commit real credentials or domains to the repository.

## 1. Requirements

| Requirement | Notes |
|---|---|
| Linux with `systemd` | Debian/Ubuntu are the best-tested targets; other systemd distributions work too. |
| Stalwart Mail Server **0.16.x** | Existing installation, reachable via JMAP (`/jmap/`). See [INSTALL_WITH_STALWART.md](INSTALL_WITH_STALWART.md). |
| MariaDB or MySQL server + client | `mysql`/`mariadb` CLI must be installed on the installer host. Server can be local or remote. |
| Rust (stable) | Installer offers to install it via <https://rustup.rs> if `cargo` is missing. |
| nginx + certbot (optional) | Only needed when the installer should configure the reverse proxy on the same host. |
| Python 3.8+ | Used by the installer and helper scripts (standard library only). |
| openssl | Used to hash the Web UI Basic Auth password. |

You do **not** need to install anything into Stalwart itself; the scripts use Stalwart's
JMAP management API.

## 2. Quick install (interactive)

```bash
git clone https://github.com/devilAPI/stalwart-trashmaild.git
cd stalwart-trashmaild
sudo ./install.sh
```

The installer asks for:

1. **Mail domain(s)** for disposable addresses, comma-separated (e.g.
   `trashmail.example.com` or `trashmail.example.com, trashmail.example.org`).
2. The **existing Stalwart domain** that should host the service account
   (e.g. `example.com`).
3. The **Stalwart JMAP URL** (default: `https://mail.<service-domain>/jmap/`).
4. **Directory scope**:
   - `global` — Stalwart Community Edition: one directory for all domains. Existing
     accounts are mirrored into SQL before switching (see the Stalwart guide).
   - `domain` — Stalwart Enterprise Edition: only the trashmail domain(s) use SQL; existing
     accounts and domains are untouched.
5. For `global`: the **Stalwart MySQL/MariaDB database** (name, user, password) used to
   read existing password hashes. Only `SELECT` is needed.
6. **Stalwart admin/recovery credentials** (`username` + hidden password prompt).
7. **MariaDB admin** access for creating the trashmail database and users (auto-detected
   socket + `root`, or TCP).
8. Whether to configure **nginx + Let's Encrypt + Basic Auth** on this host. If yes, an
   email address for Let's Encrypt is requested.

Before anything is changed, a configuration summary is printed and you can abort.

### Non-interactive example

All prompts can be replaced with flags. Passwords are read from files, never from the
command line:

```bash
sudo ./install.sh --non-interactive \
  --mail-domain trashmail.example.com --mail-domain trashmail.example.org \
  --default-domain trashmail.example.com \
  --service-domain example.com \
  --stalwart-url https://mail.example.com/jmap/ \
  --directory-scope global \
  --stalwart-admin-user admin --stalwart-admin-password-file /root/stalwart-admin.cred \
  --registry-db-host 127.0.0.1 --registry-db-name stalwart --registry-db-user readonly \
  --registry-db-password-file /root/stalwart-db.pass \
  --db-admin-socket /run/mysqld/mysqld.sock --db-admin-user root \
  --ttl-min 5 --ttl-max 60 --ttl-step 5 --ttl-default 10 \
  --bind 127.0.0.1:8080 \
  --nginx --nginx-email admin@example.com
```

Useful flags (see `./install.sh --help` for all):

| Flag | Meaning |
|---|---|
| `--mail-domain` | Repeatable or comma-separated list of disposable domains. |
| `--default-domain` | Domain preselected in the UI (default: first mail domain). |
| `--directory-scope global\|domain` | Community global directory vs Enterprise per-domain directory. |
| `--skip-stalwart` | Do not touch Stalwart; configure it later (service starts with placeholder Stalwart credentials). |
| `--database-url` | Use an existing MySQL URL and skip database creation. |
| `--ttl-min`, `--ttl-max`, `--ttl-step`, `--ttl-default` | TTL dropdown/lifetime settings. |
| `--no-custom-ttl` | Only allow the dropdown values (hide "enter my own lifetime"). |
| `--no-custom-prefix`, `--prefix-min-length`, `--prefix-max-length` | Control user-chosen prefixes. |
| `--nginx` / `--no-nginx`, `--nginx-email`, `--nginx-skip-certbot` | Reverse proxy handling. |
| `--dry-run` | Print the plan and a config preview without changing anything. |

### What the installer writes

| Path | Content | Permissions |
|---|---|---|
| `/opt/stalwart-trashmaild/stalwart-trashmaild` | release binary | `0755` |
| `/etc/systemd/system/stalwart-trashmaild.service` | hardened systemd unit | `0644` |
| `/etc/stalwart-trashmaild/config.toml` | complete admin configuration (secrets included) | `root:stalwart-trashmaild`, `0640` |
| `/etc/stalwart-trashmaild/db-app.pass`, `db-ro.pass` | generated DB passwords | `0600` root |
| `/etc/stalwart-trashmaild/service.pass` | generated Stalwart service account password | `0600` root |
| `/etc/stalwart-trashmaild/ui-password` | generated Web UI Basic Auth password (if nginx is configured) | `0600` root |
| `/etc/stalwart-trashmaild/stalwart-ids.json` | created Stalwart object ids (for reference) | `0600` root |
| `/etc/nginx/.htpasswd-stalwart-trashmaild` | Basic Auth hash for user `trashmail` | `0640` root:www-data |

Temporary admin credentials (`stalwart-admin.cred`, `registry-db.pass`, `db-admin.pass`)
are deleted after a successful run.

## 3. After installation

1. **DNS**
   - Point `A`/`AAAA` of the web hostname (the default domain, e.g.
     `trashmail.example.com`) to your reverse proxy.
   - For **each** mail domain, create an `MX` record pointing to your Stalwart host
     (e.g. `MX 10 mail.example.com.`). Alternatively, if the domain has no MX record,
     make sure its A/AAAA records reach an SMTP listener that delivers to Stalwart (see
     the optional stream relay below).
2. **Firewall:** allow inbound `80/443` (web/ACME) and `25` (SMTP) to the corresponding
   hosts. Keep the backend port (`127.0.0.1:8080` by default) private.
3. **Check the service**

   ```bash
   systemctl status stalwart-trashmaild
   journalctl -u stalwart-trashmaild -n 50
   curl -sS http://127.0.0.1:8080/healthz
   ```

4. **Web UI password** (if nginx was configured): the generated password is in
   `/etc/stalwart-trashmaild/ui-password`. Show it once with
   `sudo cat /etc/stalwart-trashmaild/ui-password` and log in at
   `https://trashmail.example.com/` with user `trashmail`.
5. **Smoke test**

   ```bash
   export BASE_URL="https://trashmail.example.com"
   export UI_USER="trashmail"
   export UI_PASS="$(sudo cat /etc/stalwart-trashmaild/ui-password)"
   # If SMTP delivery to the MX is not ready yet: export SKIP_SMTP=1
   bash deploy/scripts/smoke-test.sh
   ```

## 4. Admin configuration

Edit `/etc/stalwart-trashmaild/config.toml` and restart the service
(`sudo systemctl restart stalwart-trashmaild`). The file is documented in
[`deploy/config.example.toml`](../deploy/config.example.toml).

Most important admin settings:

```toml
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
reserved = ["abuse", "admin", "postmaster", "root", "webmaster"]
```

- **Multiple domains:** add all domains to `domains`. They must exist in Stalwart (the
  provisioning script creates them). The UI shows a domain dropdown when there is more
  than one; the API accepts `"domain"` in `POST /address/generate`.
- **TTL dropdown:** options are built from `min_minutes`, `step_minutes`, `max_minutes`
  (the maximum is always included). Example: `5`, step `5`, max `60` → 5, 10, 15, …, 60.
- **Custom TTL:** with `allow_custom = true`, the UI shows a checkbox to enter any whole
  number of minutes between min and max. With `allow_custom = false`, only dropdown values
  are accepted.
- **Custom prefixes:** with `allow_custom = true`, users can enter their own prefix.
  Valid characters are lowercase letters, digits, `.`, `-`, `_`; the prefix must start and
  end with a letter/digit, contain no `..`, and not be in `reserved`.
- **Environment overrides:** every value can be overridden by env vars (`MAIL_DOMAINS`,
  `DEFAULT_DOMAIN`, `MIN_TTL_MINUTES`, `MAX_TTL_MINUTES`, `TTL_STEP_MINUTES`,
  `DEFAULT_TTL_MINUTES`, `ALLOW_CUSTOM_TTL`, `ALLOW_CUSTOM_PREFIX`,
  `PREFIX_MIN_LENGTH`, `PREFIX_MAX_LENGTH`, `PREFIX_RESERVED`, `STALWART_URL`,
  `STALWART_HOST_HEADER`, `STALWART_TLS_INSECURE`, `STALWART_USER`, `STALWART_PASSWORD`,
  `DATABASE_URL`, `BIND_ADDR`, `MAX_ACTIVE_ADDRESSES`, `CLEANUP_*`). Explicit env vars
  override config-file values.

## 5. Manual installation (step by step)

Use this if you prefer not to run `install.sh` or want to understand each step.

### 5.1 Database

```bash
sudo python3 deploy/scripts/setup_db.py \
  --admin-socket /run/mysqld/mysqld.sock --admin-user root \
  --db-host 127.0.0.1 --db-port 3306 --db-name trashmail \
  --app-user trashmail_app --ro-user trashmail_ro \
  --app-host '%' --ro-host '%'
```

- Creates the database, schema, the read/write user and a `SELECT`-only user for
  Stalwart's SQL directory.
- Writes `/etc/stalwart-trashmaild/db-app.pass` and `db-ro.pass`.
- **Restrict `--app-host` and `--ro-host`** to the IPs/hostnames of the app and Stalwart
  hosts in production, and enable TLS for remote database connections if needed.

### 5.2 Stalwart

Follow [INSTALL_WITH_STALWART.md](INSTALL_WITH_STALWART.md) or run the helper scripts
used by the installer:

```bash
# 1) create role, service account, mail domain(s), SQL directory
python3 deploy/stalwart/provision-stalwart.py \
  --url https://mail.example.com/jmap/ --cred-file /root/stalwart-admin.cred \
  --ro-pass-file /etc/stalwart-trashmaild/db-ro.pass \
  --service-pass-file /etc/stalwart-trashmaild/service.pass \
  --service-domain example.com --mail-domain trashmail.example.com \
  --db-host 127.0.0.1 --db-name trashmail --db-ro-user trashmail_ro \
  --directory-scope global --ids-out /etc/stalwart-trashmaild/stalwart-ids.json

# 2) Community Edition only: mirror existing accounts, then switch the global directory
python3 deploy/scripts/sync-directory.py \
  --url https://mail.example.com/jmap/ --cred-file /root/stalwart-admin.cred \
  --registry-db-host 127.0.0.1 --registry-db-name stalwart \
  --registry-db-user readonly --registry-db-password-file /root/stalwart-db.pass \
  --db-host 127.0.0.1 --db-name trashmail --db-user trashmail_app \
  --db-password-file /etc/stalwart-trashmaild/db-app.pass
python3 deploy/stalwart/provision-stalwart.py ... --directory-scope global --switch-directory
```

Use `--directory-scope domain` instead of the sync/switch steps on Stalwart Enterprise
Edition. Remove any temporary recovery admin afterwards.

### 5.3 Build and service

```bash
cargo test
cargo build --release --locked

sudo groupadd --system stalwart-trashmaild
sudo useradd --system --gid stalwart-trashmaild --home-dir /nonexistent \
  --shell /usr/sbin/nologin --no-create-home stalwart-trashmaild
sudo install -d -o root -g stalwart-trashmaild -m 0750 /etc/stalwart-trashmaild
sudo install -d -m 0755 /opt/stalwart-trashmaild
sudo install -m 0755 target/release/stalwart-trashmaild /opt/stalwart-trashmaild/stalwart-trashmaild
sudo install -o root -g stalwart-trashmaild -m 0640 \
  deploy/config.example.toml /etc/stalwart-trashmaild/config.toml
sudoedit /etc/stalwart-trashmaild/config.toml        # fill in real values
sudo install -m 0644 deploy/systemd/stalwart-trashmaild.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now stalwart-trashmaild
```

### 5.4 nginx + TLS + Basic Auth (automated)

On the nginx host, with this repository checked out:

```bash
sudo python3 deploy/scripts/setup_nginx.py \
  --server-name trashmail.example.com --backend 127.0.0.1:8080 \
  --email admin@example.com
```

It writes a temporary HTTP config for the ACME HTTP-01 challenge, runs `certbot certonly
--webroot`, renders `deploy/nginx/trashmail.conf.template` with the real domain/cert
paths, creates the htpasswd entry (`trashmail` + generated password in
`/etc/stalwart-trashmaild/ui-password`, mode 0600), tests and reloads nginx.

Manual alternative:

1. Create the ACME webroot `/var/www/letsencrypt` and obtain a certificate:
   `sudo certbot certonly --webroot -w /var/www/letsencrypt -d trashmail.example.com`.
2. Render `deploy/nginx/trashmail.conf.template` by replacing `__SERVER_NAME__`,
   `__ACME_ROOT__`, `__TLS_CERT__`, `__TLS_KEY__`, `__HTPASSWD_FILE__` and
   `__BACKEND_ADDR__`.
3. Create the htpasswd entry with a **new random password**:
   `H=$(openssl passwd -apr1 "$(openssl rand -base64 24)")` (store the password in a
   password manager, not in the repo) and write `trashmail:$H` to the htpasswd file.
4. Install the site in `sites-available`/`sites-enabled` (or `conf.d`), run `nginx -t` and
   reload nginx.

Auth model of the template:

| Route | Basic Auth | Extra protection |
|---|---|---|
| `/` and other UI routes (incl. `/ui-config`) | yes | — |
| `/address/generate` | **no** | `limit_req` 10 r/m, burst 5 |
| `/address/<...>` | **no** | `limit_req` 120 r/m, burst 60 |
| `/healthz` | no | loopback only |
| `/.well-known/acme-challenge/` | no | ACME HTTP-01 |

### 5.5 Optional: SMTP stream relay for implicit MX / IPv6

If a mail domain has **no explicit MX record**, senders fall back to the domain's A/AAAA
records. If the domain points to the nginx host, nginx can relay port 25 to Stalwart with
the stream module:

1. Install the nginx stream module (e.g. `apt install libnginx-mod-stream` on Debian).
2. Add `stream { include /etc/nginx/stream-enabled/*.conf; }` to `/etc/nginx/nginx.conf`.
3. Copy `deploy/nginx/trashmail-smtp-stream.conf.template` to
   `/etc/nginx/stream-enabled/trashmail-smtp.conf`, replace `__STALWART_SMTP__` with
   `your-stalwart-host:25`, run `nginx -t && systemctl reload nginx`.

An explicit MX record pointing directly at Stalwart is simpler and recommended.

## 6. Operations

- **Logs:** `journalctl -u stalwart-trashmaild -f`; nginx logs in `/var/log/nginx/`.
  Application cleanup logs contain counts rather than addresses. Stalwart's own file logs,
  MariaDB binary logs and backups are separate stores: for absolute untraceability, configure
  their retention/deletion explicitly; do not assume that hard-deleting database rows erases
  those copies.
- **Update:** `git pull`, `cargo test`, `cargo build --release --locked`, copy the binary
  to `/opt/stalwart-trashmaild/stalwart-trashmaild`, `systemctl restart
  stalwart-trashmaild`. Database migrations run automatically on startup.
- **Backups:** `/etc/stalwart-trashmaild`, the `trashmail` database, your Stalwart backup,
  nginx/Let's Encrypt configuration.
- **Rotate UI password:** run `setup_nginx.py` again without `--ui-password-file` after
  deleting `/etc/stalwart-trashmaild/ui-password` (or pass a new
  `--ui-password-file`).
- **Rotate service account password:** edit `/etc/stalwart-trashmaild/service.pass`, run
  the Stalwart provisioning scripts again (they update the account and, in global mode,
  re-sync the SQL hash), then restart the service.
- **After changing mailboxes in Stalwart (Community global mode):** re-run
  `sync-directory.py`; see the Stalwart guide.

## 7. Troubleshooting

| Symptom | Things to check |
|---|---|
| Service exits at startup | `journalctl -u stalwart-trashmaild -n 80`; config syntax/TOML, DB reachability, secrets readable by group `stalwart-trashmaild` (config must be `0640 root:stalwart-trashmaild`, directory `0750`). |
| SMTP says `550 5.1.2 Mailbox does not exist` for a valid address | Is the domain listed in `domains`/created in Stalwart? Is the SQL directory bound (global: `Authentication.directoryId`; Enterprise: `Domain.directoryId`)? Does `trashmail_ro` have `SELECT` and is it reachable from Stalwart? Check Stalwart logs for `MySQL error`/`Access denied`. |
| Existing accounts cannot log in after switching (Community) | The SQL directory is now authoritative for all domains. Re-run `sync-directory.py` with a working admin login / temporary recovery admin; verify `directory_accounts` contains the accounts and hashes. |
| All logins fail after switching (Community) | Common causes: wrong password for `trashmail_ro`, missing `GRANT SELECT` for the source address Stalwart uses, or the default `queryMemberOf` was not cleared (`provision-stalwart.py` sets it to `null`). Restore `Authentication.directoryId = null` via a recovery admin to roll back. |
| UI loads without styling or without settings | The browser needs the Basic Auth credentials for `/ui-config` too; log in via the `/` prompt first and do not block `/ui-config` at the proxy. |
| WebSocket/SSE not needed | The UI polls every 5 seconds via `GET /address/<addr>/messages`. |
| Custom prefix rejected | Check `prefix.allow_custom`, length, characters, reserved list, and whether the prefix is already used in that domain (HTTP 409 `prefix_taken`). |
