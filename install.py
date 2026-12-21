#!/usr/bin/env python3
"""Interactive installer for stalwart-trashmaild on a Linux host with systemd.

What it does
------------
  1. creates a MariaDB/MySQL database + least-privilege users (or uses --database-url)
  2. optionally provisions an existing Stalwart 0.16.x server via JMAP
     (service role/account, one or more trashmail domains, SQL directory)
  3. builds the Rust service, writes /etc/stalwart-trashmaild/config.toml and installs
     the systemd service /opt/stalwart-trashmaild/stalwart-trashmaild
  4. optionally configures nginx + Let's Encrypt + Basic Auth on this host

Run `sudo ./install.sh` for the interactive guide or `./install.sh --help` for flags.
Everything is idempotent; secrets are generated locally and never stored in the repo.
"""
import argparse
import getpass
import grp
import json
import os
import secrets
import shutil
import string
import subprocess
import sys
import time
import urllib.parse
from pathlib import Path

REPO = Path(__file__).resolve().parent
STATE_DEFAULT = "/etc/stalwart-trashmaild"
PREFIX_DEFAULT = "/opt/stalwart-trashmaild"
SERVICE_NAME = "stalwart-trashmaild"
SERVICE_USER = "stalwart-trashmaild"
DEFAULT_RESERVED = [
    "abuse", "admin", "administrator", "hostmaster", "noreply", "no-reply",
    "postmaster", "root", "security", "webmaster",
]


def eprint(*a):
    print(*a, file=sys.stderr)


def run(cmd, env=None, check=True, capture=False, cwd=None):
    pretty = " ".join(str(c) for c in cmd)
    if check:
        print(f"  $ {pretty}")
    res = subprocess.run([str(c) for c in cmd], env=env, text=True, capture_output=capture, cwd=cwd)
    if check and res.returncode != 0:
        if capture:
            if res.stdout:
                eprint(res.stdout.rstrip())
            if res.stderr:
                eprint(res.stderr.rstrip())
        raise SystemExit(f"command failed ({res.returncode}): {pretty}")
    return res


def ask(prompt, default=None, required=False):
    suffix = f" [{default}]" if default not in (None, "") else ""
    while True:
        val = input(f"{prompt}{suffix}: ").strip()
        if not val and default is not None:
            return default
        if val or not required:
            return val
        print("  This value is required.")


def ask_yes_no(prompt, default=True):
    hint = "[Y/n]" if default else "[y/N]"
    val = input(f"{prompt} {hint}: ").strip().lower()
    if not val:
        return default
    return val in ("y", "yes")


def ask_secret(prompt):
    return getpass.getpass(f"{prompt}: ")


def write_private(path: Path, content: str):
    path.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(content)


def find_socket():
    for p in ("/run/mysqld/mysqld.sock", "/var/run/mysqld/mysqld.sock", "/run/mysql/mysql.sock", "/tmp/mysql.sock"):
        if Path(p).exists():
            return p
    return None


def ttl_options(min_minutes, max_minutes, step):
    values, v = [], min_minutes
    while v <= max_minutes:
        values.append(v)
        nxt = v + step
        if nxt <= v:
            break
        v = nxt
    if not values or values[-1] != max_minutes:
        values.append(max_minutes)
    return values


def parse_args():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--non-interactive", action="store_true", help="never prompt; required values must be flags")
    ap.add_argument("--dry-run", action="store_true", help="print the plan and exit without changing anything")
    ap.add_argument("--mail-domain", action="append", help="disposable mail domain (repeatable or comma separated)")
    ap.add_argument("--default-domain", help="default domain for the web UI (default: first mail domain)")
    ap.add_argument("--service-domain", help="existing Stalwart domain for the service account, e.g. example.com")
    ap.add_argument("--service-account", default="trashmail-service", help="service account local part")
    ap.add_argument("--stalwart-url", help="Stalwart JMAP base URL (default: https://mail.<service-domain>/jmap/)")
    ap.add_argument("--stalwart-host", default=None, help="optional Host header override")
    ap.add_argument("--stalwart-insecure", action="store_true", help="do not verify the Stalwart TLS certificate")
    ap.add_argument("--stalwart-admin-user", default=None, help="Stalwart admin/recovery username")
    ap.add_argument("--stalwart-admin-password-file", default=None)
    ap.add_argument("--skip-stalwart", action="store_true", help="do not touch Stalwart; configure it later")
    ap.add_argument("--directory-scope", choices=("global", "domain"), default=None,
                    help="global = Community Edition (default directory); domain = Enterprise Edition (per-domain directory)")
    ap.add_argument("--registry-db-host", default=None)
    ap.add_argument("--registry-db-port", type=int, default=3306)
    ap.add_argument("--registry-db-socket", default=None)
    ap.add_argument("--registry-db-name", default=None)
    ap.add_argument("--registry-db-user", default=None)
    ap.add_argument("--registry-db-password-file", default=None)
    ap.add_argument("--registry-table", default="d")
    ap.add_argument("--database-url", default=None, help="use an existing MySQL URL and skip database creation")
    ap.add_argument("--db-host", default=None, help="database host as seen by the app (default: 127.0.0.1)")
    ap.add_argument("--db-port", type=int, default=None)
    ap.add_argument("--db-name", default=None)
    ap.add_argument("--db-admin-socket", default=None)
    ap.add_argument("--db-admin-user", default=None)
    ap.add_argument("--db-admin-password-file", default=None)
    ap.add_argument("--db-app-user", default="trashmail_app")
    ap.add_argument("--db-ro-user", default="trashmail_ro")
    ap.add_argument("--db-app-host", default="%", help="MariaDB host pattern for the app user (default %%; restrict in production)")
    ap.add_argument("--db-ro-host", default="%", help="MariaDB host pattern for the read-only user (default %%)")
    ap.add_argument("--ttl-min", type=int, default=None, help="minimum TTL in minutes (default 5)")
    ap.add_argument("--ttl-max", type=int, default=None, help="maximum TTL in minutes (default 60)")
    ap.add_argument("--ttl-step", type=int, default=None, help="TTL dropdown step in minutes (default 5)")
    ap.add_argument("--ttl-default", type=int, default=None, help="default TTL in minutes")
    ap.add_argument("--no-custom-ttl", action="store_true", help="only allow the dropdown TTL values")
    ap.add_argument("--no-custom-prefix", action="store_true", help="disable user-chosen prefixes")
    ap.add_argument("--prefix-min-length", type=int, default=3)
    ap.add_argument("--prefix-max-length", type=int, default=24)
    ap.add_argument("--bind", default=None, help="HTTP bind address (default: 127.0.0.1:8080)")
    ap.add_argument("--nginx", dest="nginx", action="store_true", default=None, help="configure nginx + TLS on this host")
    ap.add_argument("--no-nginx", dest="nginx", action="store_false", help="skip nginx configuration")
    ap.add_argument("--nginx-email", default=None, help="email for Let's Encrypt")
    ap.add_argument("--nginx-skip-certbot", action="store_true", help="use existing certificates in /etc/letsencrypt/live/<domain>")
    ap.add_argument("--state-dir", default=STATE_DEFAULT)
    ap.add_argument("--prefix", default=PREFIX_DEFAULT, help="installation directory (default /opt/stalwart-trashmaild)")
    ap.add_argument("--install-rust", action="store_true", help="allow installing Rust via rustup if cargo is missing")
    return ap.parse_args()


def collect(args):
    cfg = vars(args).copy()
    dry = args.dry_run
    interactive = not args.non_interactive
    state = Path(cfg["state_dir"])

    # --- domains ---
    raw_domains = args.mail_domain
    if not raw_domains and interactive:
        raw_domains = [ask("Disposable mail domain(s), comma separated (e.g. trashmail.example.com, trashmail.example.org)", required=True)]
    if not raw_domains:
        raise SystemExit("--mail-domain is required in non-interactive mode")
    domains = []
    for raw in raw_domains:
        for part in raw.split(","):
            d = part.strip().lower().rstrip(".")
            if d and d not in domains:
                domains.append(d)
    if not domains:
        raise SystemExit("at least one --mail-domain is required")
    cfg["domains"] = domains
    cfg["default_domain"] = (args.default_domain or (ask("Default domain", domains[0]) if interactive else domains[0])).lower().strip().rstrip(".")
    if cfg["default_domain"] not in domains:
        raise SystemExit("--default-domain must be one of --mail-domain")
    cfg["mail_domain"] = cfg["default_domain"]

    cfg["service_domain"] = args.service_domain or (ask("Existing Stalwart domain for the service account (e.g. example.com)", required=True) if interactive else None)
    if not cfg["service_domain"]:
        raise SystemExit("--service-domain is required in non-interactive mode")
    cfg["service_domain"] = cfg["service_domain"].lower().strip().rstrip(".")

    default_url = f"https://mail.{cfg['service_domain']}/jmap/"
    if cfg["stalwart_url"] is None:
        cfg["stalwart_url"] = ask("Stalwart JMAP base URL", default_url) if interactive else default_url
    cfg["stalwart_url"] = cfg["stalwart_url"].rstrip("/") + "/"

    # --- Stalwart provisioning ---
    if not cfg["skip_stalwart"]:
        if not cfg["directory_scope"]:
            if interactive:
                print("\nHow should Stalwart use the SQL directory?")
                print("  1) global - Stalwart Community Edition: one directory for all domains.")
                print("             Existing mail accounts are mirrored into SQL first (default).")
                print("  2) domain - Stalwart Enterprise Edition: only the trashmail domain(s) use SQL.")
                choice = ask("Choose 1 or 2", default="1")
                cfg["directory_scope"] = "domain" if choice.strip() == "2" else "global"
            else:
                cfg["directory_scope"] = "global"

        if cfg["directory_scope"] == "global" and not cfg["registry_db_name"]:
            if interactive:
                print("\nStalwart's own database is read once to mirror existing accounts (password hashes).")
                cfg["registry_db_name"] = ask("Stalwart database name (MySQL/MariaDB)", required=True)
            else:
                raise SystemExit("--registry-db-name is required for --directory-scope global")
        if cfg["directory_scope"] == "global":
            if args.registry_db_host is None and not args.registry_db_socket and interactive:
                cfg["registry_db_host"] = ask("Stalwart database host", "127.0.0.1")
            if cfg["registry_db_user"] is None:
                if not interactive:
                    raise SystemExit("--registry-db-user is required for --directory-scope global")
                cfg["registry_db_user"] = ask("Stalwart database user (SELECT on the registry table)", required=True)
            if cfg["registry_db_password_file"] is None:
                p = state / "registry-db.pass"
                if interactive:
                    pw = ask_secret("Stalwart database password (leave empty if none)")
                    if not dry:
                        write_private(p, pw + "\n")
                else:
                    if not dry and not p.exists():
                        write_private(p, "\n")
                cfg["registry_db_password_file"] = str(p)
                cfg["_tmp_registry_pw"] = str(p)

        if cfg["stalwart_admin_user"] is None:
            cfg["stalwart_admin_user"] = ask("Stalwart admin/recovery username", "admin") if interactive else "admin"
        if cfg["stalwart_admin_password_file"] is None:
            if not interactive:
                raise SystemExit("--stalwart-admin-password-file is required in non-interactive mode")
            pw = ask_secret("Stalwart admin/recovery password")
            p = state / "stalwart-admin.cred"
            if not dry:
                write_private(p, f"{cfg['stalwart_admin_user']}:{pw}\n")
            cfg["stalwart_admin_password_file"] = str(p)
            cfg["_tmp_admin_cred"] = str(p)
        else:
            cred_path = Path(cfg["stalwart_admin_password_file"])
            if not dry and ":" not in cred_path.read_text(encoding="utf-8"):
                write_private(cred_path, f"{cfg['stalwart_admin_user']}:{cred_path.read_text(encoding='utf-8').strip()}\n")

    # --- database ---
    if not cfg["database_url"]:
        if cfg["db_host"] is None:
            cfg["db_host"] = "127.0.0.1"
        if cfg["db_port"] is None:
            cfg["db_port"] = 3306
        if cfg["db_name"] is None:
            cfg["db_name"] = ask("Database name for stalwart-trashmaild", "trashmail") if interactive else "trashmail"
        if cfg["db_admin_user"] is None:
            cfg["db_admin_user"] = ask("MariaDB admin user (needs CREATE USER/GRANT)", "root") if interactive else "root"
        if cfg["db_admin_socket"] is None and cfg["db_admin_password_file"] is None:
            auto = find_socket()
            if interactive:
                val = ask("MariaDB admin socket (empty = use TCP host 127.0.0.1)", auto or "")
                if val:
                    cfg["db_admin_socket"] = val
            elif auto:
                cfg["db_admin_socket"] = auto
        if cfg["db_admin_password_file"] is None and interactive:
            pw = ask_secret("MariaDB admin password (leave empty for unix_socket auth / TCP without password)")
            if pw:
                p = state / "db-admin.pass"
                if not dry:
                    write_private(p, pw + "\n")
                cfg["db_admin_password_file"] = str(p)
                cfg["_tmp_db_admin_pw"] = str(p)

    # --- TTL / prefix admin settings ---
    ttl_min = args.ttl_min if args.ttl_min is not None else 5
    ttl_max = args.ttl_max if args.ttl_max is not None else 60
    ttl_step = args.ttl_step if args.ttl_step is not None else 5
    if ttl_min < 1 or ttl_max > 10080 or ttl_min > ttl_max or ttl_step < 1:
        raise SystemExit("invalid TTL settings: require 1 <= min <= max <= 10080 and step >= 1")
    options = ttl_options(ttl_min, ttl_max, ttl_step)
    ttl_default = args.ttl_default if args.ttl_default is not None else next((v for v in options if v >= 10), options[0])
    if ttl_default < ttl_min or ttl_default > ttl_max:
        raise SystemExit("--ttl-default must be within --ttl-min and --ttl-max")
    if args.no_custom_ttl and ttl_default not in options:
        raise SystemExit("--ttl-default must be one of the dropdown options when --no-custom-ttl is used")
    cfg["ttl"] = {
        "min_minutes": ttl_min, "max_minutes": ttl_max, "step_minutes": ttl_step,
        "default_minutes": ttl_default, "allow_custom": not args.no_custom_ttl, "options": options,
    }
    if not (1 <= args.prefix_min_length <= args.prefix_max_length <= 64):
        raise SystemExit("require 1 <= --prefix-min-length <= --prefix-max-length <= 64")
    cfg["prefix_cfg"] = {
        "allow_custom": not args.no_custom_prefix,
        "min_length": args.prefix_min_length,
        "max_length": args.prefix_max_length,
        "reserved": DEFAULT_RESERVED,
    }

    if cfg["bind"] is None:
        cfg["bind"] = "127.0.0.1:8080"

    # --- nginx ---
    if cfg["nginx"] is None:
        if args.non_interactive:
            cfg["nginx"] = False
        else:
            has_nginx = shutil.which("nginx") is not None
            cfg["nginx"] = ask_yes_no("Configure nginx + Let's Encrypt on this host now?", default=has_nginx)
    if cfg["nginx"]:
        if not cfg["nginx_email"]:
            if not interactive:
                raise SystemExit("--nginx-email is required with --nginx in non-interactive mode")
            cfg["nginx_email"] = ask("Email for Let's Encrypt", required=True)
        cfg["nginx_server_name"] = cfg["default_domain"]
        host, _, port = cfg["bind"].rpartition(":")
        if not host or host in ("0.0.0.0", "::", "[::]"):
            host = "127.0.0.1"
        cfg["nginx_backend"] = f"{host}:{port}"

    cfg["_interactive"] = interactive
    return cfg


def print_summary(cfg):
    print("\nConfiguration summary")
    print("---------------------")
    print(f"  mail domains        : {', '.join(cfg['domains'])} (default: {cfg['default_domain']})")
    for key in ("service_domain", "stalwart_url", "directory_scope", "db_host", "db_port", "db_name", "bind", "state_dir", "prefix"):
        val = cfg.get(key)
        if val not in (None, ""):
            print(f"  {key:20s}: {val}")
    if cfg.get("database_url"):
        print(f"  {'database':20s}: existing DATABASE_URL")
    t = cfg["ttl"]
    print(f"  TTL                 : {t['min_minutes']}..{t['max_minutes']} min, step {t['step_minutes']}, default {t['default_minutes']}, custom={'yes' if t['allow_custom'] else 'no'}")
    print(f"  TTL dropdown        : {', '.join(str(v) for v in t['options'])}")
    p = cfg["prefix_cfg"]
    print(f"  custom prefix       : {'yes' if p['allow_custom'] else 'no'} ({p['min_length']}..{p['max_length']} chars)")
    if cfg.get("nginx"):
        print(f"  nginx server_name   : {cfg['nginx_server_name']}")
        print(f"  nginx backend       : {cfg['nginx_backend']}")


def ensure_prereqs(cfg):
    if cfg["dry_run"]:
        print("  [dry-run] would check prerequisites: systemd, cargo/rustc, mysql/mariadb client")
        cfg["_cargo"] = shutil.which("cargo") or "cargo"
        return
    problems = []
    if not shutil.which("systemctl"):
        problems.append("systemd (systemctl) is required")
    if not cfg.get("database_url") and not (shutil.which("mysql") or shutil.which("mariadb")):
        problems.append("mysql/mariadb command-line client is required (e.g. apt install default-mysql-client)")
    cargo = shutil.which("cargo")
    if not cargo:
        rustup_bin = Path.home() / ".cargo" / "bin" / "cargo"
        if rustup_bin.exists():
            cargo = str(rustup_bin)
    if not cargo:
        install = cfg["install_rust"] or (cfg["_interactive"] and ask_yes_no("Rust toolchain not found. Install it with rustup now?", default=True))
        if install:
            if cfg["dry_run"]:
                print("  [dry-run] would install Rust via https://sh.rustup.rs")
            else:
                script = run(["bash", "-c", "curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs"], capture=True).stdout
                res = subprocess.run(["sh", "-s", "--", "-y", "--profile", "minimal", "--default-toolchain", "stable"],
                                     input=script, text=True)
                if res.returncode != 0:
                    raise SystemExit("rustup installation failed")
            cargo = str(Path.home() / ".cargo" / "bin" / "cargo")
        else:
            problems.append("Rust/cargo is required (install from https://rustup.rs or pass --install-rust)")
    if problems:
        raise SystemExit("Missing prerequisites:\n  - " + "\n  - ".join(problems))
    cfg["_cargo"] = cargo


def step_db(cfg):
    print("\n[1/5] Database")
    state = Path(cfg["state_dir"])
    if cfg.get("database_url"):
        print("  Using --database-url; skipping database creation.")
        cfg["db_app_pass_file"] = None
        return
    if not cfg["dry_run"]:
        state.mkdir(parents=True, exist_ok=True)
        os.chmod(state, 0o750)
    cmd = [
        sys.executable, str(REPO / "deploy" / "scripts" / "setup_db.py"),
        "--db-host", cfg["db_host"], "--db-port", str(cfg["db_port"]), "--db-name", cfg["db_name"],
        "--app-user", cfg["db_app_user"], "--ro-user", cfg["db_ro_user"],
        "--app-host", cfg["db_app_host"], "--ro-host", cfg["db_ro_host"],
        "--state-dir", str(state),
    ]
    if cfg.get("db_admin_socket"):
        cmd += ["--admin-socket", cfg["db_admin_socket"]]
    if cfg.get("db_admin_user"):
        cmd += ["--admin-user", cfg["db_admin_user"]]
    if cfg.get("db_admin_password_file"):
        cmd += ["--admin-password-file", cfg["db_admin_password_file"]]
    if cfg["dry_run"]:
        print("  [dry-run] would run: " + " ".join(cmd))
    else:
        run(cmd)
    cfg["db_app_pass_file"] = str(state / "db-app.pass")
    cfg["db_ro_pass_file"] = str(state / "db-ro.pass")
    app_pw = (state / "db-app.pass").read_text().strip() if (state / "db-app.pass").exists() else "CHANGE_ME"
    cfg["database_url"] = f"mysql://{urllib.parse.quote(cfg['db_app_user'])}:{urllib.parse.quote(app_pw)}@{cfg['db_host']}:{cfg['db_port']}/{cfg['db_name']}"


def step_stalwart(cfg):
    print("\n[2/5] Stalwart provisioning")
    state = Path(cfg["state_dir"])
    if not cfg["dry_run"]:
        state.mkdir(parents=True, exist_ok=True)
        os.chmod(state, 0o750)
    service_pw_file = state / "service.pass"
    if not cfg["dry_run"] and (not service_pw_file.exists() or not service_pw_file.read_text().strip()):
        alphabet = string.ascii_letters + string.digits
        write_private(service_pw_file, "".join(secrets.choice(alphabet) for _ in range(40)) + "\n")
    cfg["service_pass_file"] = str(service_pw_file)
    if cfg.get("skip_stalwart"):
        print("  Skipping Stalwart (--skip-stalwart). Configure it later using docs/INSTALL_WITH_STALWART.md.")
        return

    admin_cred = cfg["stalwart_admin_password_file"]
    ids_file = state / "stalwart-ids.json"
    base = [
        sys.executable, str(REPO / "deploy" / "stalwart" / "provision-stalwart.py"),
        "--url", cfg["stalwart_url"], "--cred-file", admin_cred,
        "--ro-pass-file", cfg["db_ro_pass_file"], "--service-pass-file", str(service_pw_file),
        "--service-domain", cfg["service_domain"], "--service-account", cfg["service_account"],
        "--directory-scope", cfg["directory_scope"],
        "--db-host", cfg["db_host"], "--db-port", str(cfg["db_port"]), "--db-name", cfg["db_name"],
        "--db-ro-user", cfg["db_ro_user"], "--ids-out", str(ids_file),
    ]
    for domain in cfg["domains"]:
        base += ["--mail-domain", domain]
    if cfg.get("stalwart_host"):
        base += ["--host", cfg["stalwart_host"]]
    if cfg.get("stalwart_insecure"):
        base += ["--insecure"]

    if cfg["dry_run"]:
        print("  [dry-run] would run: " + " ".join(base))
        if cfg["directory_scope"] == "global":
            print("  [dry-run] would mirror existing accounts via sync-directory.py, then re-run with --switch-directory")
        return

    run(base)
    if cfg["directory_scope"] == "global":
        sync = [
            sys.executable, str(REPO / "deploy" / "scripts" / "sync-directory.py"),
            "--url", cfg["stalwart_url"], "--cred-file", admin_cred,
            "--service-account", cfg["service_account"],
            "--registry-db-host", cfg.get("registry_db_host") or "127.0.0.1",
            "--registry-db-port", str(cfg["registry_db_port"]),
            "--registry-db-user", cfg["registry_db_user"],
            "--registry-db-password-file", cfg["registry_db_password_file"],
            "--registry-db-name", cfg["registry_db_name"],
            "--registry-table", cfg["registry_table"],
            "--db-host", cfg["db_host"], "--db-port", str(cfg["db_port"]),
            "--db-user", cfg["db_app_user"], "--db-password-file", cfg["db_app_pass_file"],
            "--db-name", cfg["db_name"],
        ]
        if cfg.get("registry_db_socket"):
            sync += ["--registry-db-socket", cfg["registry_db_socket"]]
        if cfg.get("stalwart_host"):
            sync += ["--host", cfg["stalwart_host"]]
        if cfg.get("stalwart_insecure"):
            sync += ["--insecure"]
        run(sync)
        run(base + ["--switch-directory"])


def toml_str(value):
    return json.dumps(str(value))


def toml_list(values):
    return "[" + ", ".join(toml_str(v) for v in values) + "]"


def render_config(cfg):
    t, p = cfg["ttl"], cfg["prefix_cfg"]
    stalwart_user = f"{cfg['service_account']}@{cfg['service_domain']}"
    service_pw = ""
    if cfg.get("service_pass_file") and Path(cfg["service_pass_file"]).exists():
        service_pw = Path(cfg["service_pass_file"]).read_text().strip()
    if cfg.get("skip_stalwart"):
        service_pw = "CHANGE_ME"
    return f"""# stalwart-trashmaild configuration (generated by install.py)
bind = {toml_str(cfg['bind'])}
database_url = {toml_str(cfg['database_url'])}

domains = {toml_list(cfg['domains'])}
default_domain = {toml_str(cfg['default_domain'])}

[ttl]
min_minutes = {t['min_minutes']}
max_minutes = {t['max_minutes']}
step_minutes = {t['step_minutes']}
default_minutes = {t['default_minutes']}
allow_custom = {'true' if t['allow_custom'] else 'false'}

[prefix]
allow_custom = {'true' if p['allow_custom'] else 'false'}
min_length = {p['min_length']}
max_length = {p['max_length']}
reserved = {toml_list(p['reserved'])}

[stalwart]
url = {toml_str(cfg['stalwart_url'])}
host_header = {toml_str(cfg.get('stalwart_host') or '')}
tls_insecure = {'true' if cfg.get('stalwart_insecure') else 'false'}
user = {toml_str(stalwart_user)}
password = {toml_str(service_pw)}

[limits]
max_active_addresses = 5000

[cleanup]
interval_secs = 60
batch_size = 50
retry_base_secs = 5
retry_max_secs = 300
purge_timeout_secs = 60
"""


def step_app(cfg):
    print("\n[3/5] Build, configure & install service")
    state = Path(cfg["state_dir"])
    prefix = Path(cfg["prefix"])
    config_path = state / "config.toml"
    cargo = cfg.get("_cargo") or "cargo"
    env = dict(os.environ)
    env["PATH"] = str(Path(cargo).parent) + os.pathsep + env.get("PATH", "")

    if cfg["dry_run"]:
        print(f"  [dry-run] would run: {cargo} build --release --locked  (in {REPO})")
        print(f"  [dry-run] would create user {SERVICE_USER}, install binary to {prefix / SERVICE_NAME}")
        print(f"  [dry-run] would write {config_path} (root:{SERVICE_USER}, 0640) and enable {SERVICE_NAME}.service")
        print("  [dry-run] config preview:")
        for line in render_config(cfg).splitlines():
            if "password" in line.lower():
                print("    password = \"***\"")
            else:
                print("    " + line)
        return

    if os.geteuid() != 0:
        raise SystemExit("installing the service requires root (run with sudo)")
    run([cargo, "build", "--release", "--locked"], cwd=str(REPO), env=env)
    binary = REPO / "target" / "release" / SERVICE_NAME
    if not binary.exists():
        raise SystemExit(f"build finished but {binary} is missing")

    if run(["getent", "group", SERVICE_USER], check=False, capture=True).returncode != 0:
        run(["groupadd", "--system", SERVICE_USER])
    if run(["id", SERVICE_USER], check=False, capture=True).returncode != 0:
        run(["useradd", "--system", "--gid", SERVICE_USER, "--home-dir", "/nonexistent",
             "--shell", "/usr/sbin/nologin", "--no-create-home", SERVICE_USER])
    gid = grp.getgrnam(SERVICE_USER).gr_gid

    state.mkdir(parents=True, exist_ok=True)
    os.chown(state, 0, gid)
    os.chmod(state, 0o750)
    prefix.mkdir(parents=True, exist_ok=True)
    shutil.copy2(binary, prefix / SERVICE_NAME)
    os.chmod(prefix / SERVICE_NAME, 0o755)

    write_private(config_path, render_config(cfg))
    os.chown(config_path, 0, gid)
    os.chmod(config_path, 0o640)

    unit_path = Path("/etc/systemd/system") / f"{SERVICE_NAME}.service"
    shutil.copy2(REPO / "deploy" / "systemd" / f"{SERVICE_NAME}.service", unit_path)
    os.chmod(unit_path, 0o644)
    run(["systemctl", "daemon-reload"])
    run(["systemctl", "enable", SERVICE_NAME])
    run(["systemctl", "restart", SERVICE_NAME])
    time.sleep(2)
    res = run(["systemctl", "is-active", SERVICE_NAME], check=False, capture=True)
    print(f"  service {SERVICE_NAME}: {res.stdout.strip() or 'unknown'}")
    if res.returncode != 0:
        eprint(f"  WARNING: service is not active; inspect: journalctl -u {SERVICE_NAME} -n 50")


def step_nginx(cfg):
    print("\n[4/5] Reverse proxy")
    if not cfg.get("nginx"):
        print("  Skipped. See docs/INSTALL.md for a manual nginx/TLS setup.")
        return
    cmd = [
        sys.executable, str(REPO / "deploy" / "scripts" / "setup_nginx.py"),
        "--server-name", cfg["nginx_server_name"], "--backend", cfg["nginx_backend"],
        "--email", cfg["nginx_email"], "--state-dir", cfg["state_dir"],
    ]
    if cfg.get("nginx_skip_certbot"):
        cmd += ["--skip-certbot"]
    if cfg["dry_run"]:
        print("  [dry-run] would run: " + " ".join(cmd))
    else:
        if os.geteuid() != 0:
            raise SystemExit("nginx setup requires root")
        run(cmd)


def cleanup_temps(cfg):
    for key in ("_tmp_admin_cred", "_tmp_registry_pw", "_tmp_db_admin_pw"):
        p = cfg.get(key)
        if p and not cfg["dry_run"] and Path(p).exists():
            try:
                Path(p).unlink()
            except OSError:
                pass


def print_done(cfg):
    print("\n[5/5] Done")
    state = Path(cfg["state_dir"])
    print(f"  service        : systemctl status {SERVICE_NAME}")
    print(f"  binary         : {Path(cfg['prefix']) / SERVICE_NAME}")
    print(f"  config         : {state / 'config.toml'}  (root:{SERVICE_USER}, 0640)")
    if cfg.get("nginx"):
        print(f"  Web UI         : https://{cfg['default_domain']}/  (user: trashmail)")
        pw_file = state / "ui-password"
        if pw_file.exists():
            print(f"  Web UI password: {pw_file}  (root-only, mode 0600)")
            print(f"                   view with: sudo cat {pw_file}")
    else:
        print(f"  Web UI         : put a TLS reverse proxy in front of http://{cfg['bind']}/")
    print("\nNext steps:")
    print(f"  * DNS: point the A/AAAA record of {cfg['default_domain']} at this host / reverse proxy.")
    print(f"  * DNS: create an MX record for each mail domain ({', '.join(cfg['domains'])}) that points to your Stalwart host.")
    print(f"  * If you skipped nginx: configure a TLS reverse proxy and Basic Auth for the Web UI; see docs/INSTALL.md.")
    print("  * Open ports 80/443 (web) and 25 (SMTP) in your firewall.")
    print("  * Verify with deploy/scripts/smoke-test.sh; details in docs/TEST_PROTOCOL.md.")
    print("  * Admin settings (domains, TTL steps/limits, custom prefix, cleanup): edit")
    print(f"    {state / 'config.toml'} and run: systemctl restart {SERVICE_NAME}")


def main():
    args = parse_args()
    cfg = collect(args)
    print_summary(cfg)
    if cfg["_interactive"] and not args.dry_run:
        if not ask_yes_no("Proceed with this configuration?", default=True):
            raise SystemExit("Aborted.")
    ensure_prereqs(cfg)
    step_db(cfg)
    step_stalwart(cfg)
    step_app(cfg)
    step_nginx(cfg)
    cleanup_temps(cfg)
    print_done(cfg)


if __name__ == "__main__":
    main()
