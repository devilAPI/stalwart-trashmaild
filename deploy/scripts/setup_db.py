#!/usr/bin/env python3
"""Create the trashmail database, least-privilege users and schema (MariaDB/MySQL).

Requires the `mysql` or `mariadb` command-line client on the machine that runs it.
Secret files are written to --state-dir with mode 0600 and are never printed.

Example (local MariaDB, root via unix socket, app and Stalwart on other hosts):
  sudo python3 deploy/scripts/setup_db.py \
      --admin-socket /run/mysqld/mysqld.sock --admin-user root \
      --app-host '%' --ro-host '%'
"""
import argparse
import os
import secrets
import shutil
import subprocess
import sys
from pathlib import Path

MYSQL_BIN = os.environ.get("MYSQL_BIN") or shutil.which("mariadb") or shutil.which("mysql") or "mysql"
SCHEMA = Path(__file__).resolve().parents[2] / "migrations" / "0001_init.sql"


def run_mysql(args, env, sql, database=None):
    cmd = [MYSQL_BIN]
    if args.admin_socket:
        cmd += ["--socket", args.admin_socket]
    else:
        cmd += ["-h", args.db_host, "-P", str(args.db_port)]
    cmd += ["-u", args.admin_user]
    if database:
        cmd += [database]
    return subprocess.run(cmd, input=sql, text=True, capture_output=True, env=env)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--db-host", default="127.0.0.1")
    ap.add_argument("--db-port", type=int, default=3306)
    ap.add_argument("--db-socket", default=None, help="socket for the application user check")
    ap.add_argument("--admin-socket", default=None, help="socket for the admin connection (e.g. /run/mysqld/mysqld.sock)")
    ap.add_argument("--admin-user", default="root")
    ap.add_argument("--admin-password-file", default=None)
    ap.add_argument("--db-name", default="trashmail")
    ap.add_argument("--app-user", default="trashmail_app")
    ap.add_argument("--ro-user", default="trashmail_ro")
    ap.add_argument("--app-host", action="append", default=None,
                    help="host pattern for the app user (repeatable; default: %%)")
    ap.add_argument("--ro-host", action="append", default=None,
                    help="host pattern for the read-only user (repeatable; default: %%)")
    ap.add_argument("--state-dir", default="/etc/stalwart-trashmaild")
    ap.add_argument("--no-schema", action="store_true", help="only create database and users")
    args = ap.parse_args()

    app_hosts = args.app_host or ["%"]
    ro_hosts = args.ro_host or ["%"]
    state = Path(args.state_dir)
    state.mkdir(parents=True, exist_ok=True)
    os.chmod(state, 0o750)

    def load_or_create(name):
        p = state / name
        if p.exists() and p.read_text().strip():
            return p, p.read_text().strip()
        value = secrets.token_hex(24)
        fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as fh:
            fh.write(value + "\n")
        return p, value

    app_pw_file, app_pw = load_or_create("db-app.pass")
    ro_pw_file, ro_pw = load_or_create("db-ro.pass")

    env = dict(os.environ)
    if args.admin_password_file:
        env["MYSQL_PWD"] = Path(args.admin_password_file).read_text().strip()

    db = "`" + args.db_name.replace("`", "``") + "`"
    lines = [
        f"CREATE DATABASE IF NOT EXISTS {db} CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;"
    ]
    for host in app_hosts:
        lines += [
            f"CREATE USER IF NOT EXISTS '{args.app_user}'@'{host}' IDENTIFIED BY '{app_pw}';",
            f"ALTER USER '{args.app_user}'@'{host}' IDENTIFIED BY '{app_pw}';",
            f"GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, ALTER, INDEX, DROP, REFERENCES ON {db}.* TO '{args.app_user}'@'{host}';",
        ]
    for host in ro_hosts:
        lines += [
            f"CREATE USER IF NOT EXISTS '{args.ro_user}'@'{host}' IDENTIFIED BY '{ro_pw}';",
            f"ALTER USER '{args.ro_user}'@'{host}' IDENTIFIED BY '{ro_pw}';",
            f"GRANT SELECT ON {db}.* TO '{args.ro_user}'@'{host}';",
        ]
    lines += ["FLUSH PRIVILEGES;"]
    res = run_mysql(args, env, "\n".join(lines) + "\n")
    if res.returncode != 0:
        sys.stderr.write(res.stderr)
        raise SystemExit(res.returncode)

    if not args.no_schema:
        res = run_mysql(args, env, SCHEMA.read_text(encoding="utf-8"), database=args.db_name)
        if res.returncode != 0:
            sys.stderr.write(res.stderr)
            raise SystemExit(res.returncode)

    # Verify the application credentials work over the configured socket/TCP endpoint.
    check_cmd = [MYSQL_BIN]
    if args.db_socket:
        check_cmd += ["--socket", args.db_socket]
    else:
        check_cmd += ["-h", args.db_host, "-P", str(args.db_port)]
    check_cmd += ["-u", args.app_user, "-N", "-B", "-e", "SELECT 1", args.db_name]
    check_env = dict(os.environ)
    check_env["MYSQL_PWD"] = app_pw
    check = subprocess.run(check_cmd, text=True, capture_output=True, env=check_env)
    if check.returncode != 0:
        sys.stderr.write(check.stderr)
        raise SystemExit("database setup finished, but the application login check failed")

    print(f"Database '{args.db_name}' is ready.")
    print(f"  app user : {args.app_user} @ {', '.join(app_hosts)}  (password file: {app_pw_file})")
    print(f"  ro user  : {args.ro_user} @ {', '.join(ro_hosts)}  (password file: {ro_pw_file})")
    print("Restrict the host patterns (e.g. to the app and Stalwart IPs) in production.")


if __name__ == "__main__":
    main()
