#!/usr/bin/env python3
"""Mirror existing Stalwart internal accounts into the trashmail SQL directory tables.

Why this is needed (Community Edition)
--------------------------------------
Stalwart Community Edition 0.16 has exactly one global authentication directory
(`Authentication.directoryId`). Pointing Stalwart at the SQL directory that serves
disposable addresses therefore also moves the pre-existing accounts to SQL. Enterprise
Edition users can skip this script and use `provision-stalwart.py --directory-scope domain`.

JMAP masks password hashes. This script reads the Argon2id hashes directly from the
Stalwart registry table in its MySQL/MariaDB database (default table: `d`) and copies
them verbatim, so existing passwords keep working. No hash is printed or persisted
outside the destination database.

Only READ access to Stalwart's database is needed. The destination tables are
`directory_accounts` and `directory_aliases` in the trashmail database.
"""
import argparse
import base64
import json
import os
import re
import shutil
import ssl
import subprocess
import sys
import urllib.request

MYSQL_BIN = os.environ.get("MYSQL_BIN") or shutil.which("mariadb") or shutil.which("mysql") or "mysql"


def jmap_call(url, host, cred, calls, ctx, timeout=30):
    body = json.dumps({
        "using": ["urn:ietf:params:jmap:core", "urn:stalwart:jmap"],
        "methodCalls": calls,
    }).encode()
    req = urllib.request.Request(url, data=body, method="POST")
    req.add_header("Content-Type", "application/json")
    if host:
        req.add_header("Host", host)
    req.add_header("Authorization", "Basic " + base64.b64encode(cred.encode()).decode())
    with urllib.request.urlopen(req, context=ctx, timeout=timeout) as resp:
        data = json.loads(resp.read())
    if "methodResponses" not in data:
        raise RuntimeError(f"unexpected JMAP response: {data}")
    return data["methodResponses"]


def mysql_env(password_file):
    env = dict(os.environ)
    if password_file:
        env["MYSQL_PWD"] = open(password_file, encoding="utf-8").read().strip()
    return env


def mysql_base(host, port, socket, user):
    cmd = [MYSQL_BIN]
    if socket:
        cmd += ["--socket", socket]
    else:
        cmd += ["-h", host, "-P", str(port)]
    cmd += ["-u", user]
    return cmd


def read_registry_hashes(args, env):
    table = args.registry_table
    if not re.fullmatch(r"[A-Za-z0-9_]+", table):
        raise SystemExit("invalid --registry-table")
    query = f'SELECT HEX(k), HEX(v) FROM `{table}` WHERE v LIKE "%$argon2%";'
    cmd = mysql_base(args.registry_db_host, args.registry_db_port, args.registry_db_socket,
                     args.registry_db_user) + ["-N", "-B", "-e", query, args.registry_db_name]
    res = subprocess.run(cmd, env=env, capture_output=True, text=True)
    if res.returncode != 0:
        raise SystemExit("reading Stalwart registry failed:\n" + res.stderr.strip())
    found = {}
    for line in res.stdout.splitlines():
        parts = line.strip().split("\t")
        if len(parts) != 2:
            continue
        try:
            value = bytes.fromhex(parts[1])
        except ValueError:
            continue
        strings = [m.group().decode("ascii") for m in re.finditer(rb"[\x20-\x7e]{2,}", value)]
        hash_match = re.search(rb"\$argon2(?:id|i|d)\$[A-Za-z0-9$+,=./-]+", value)
        if not strings or not hash_match:
            continue
        local_name = strings[0]
        candidate = hash_match.group().decode("ascii")
        if local_name in found and found[local_name] != candidate:
            raise RuntimeError(f"multiple different hashes found for account {local_name!r}")
        found[local_name] = candidate
    return found


def sql_str(value):
    if value is None:
        return "NULL"
    return "'" + str(value).replace("\\", "\\\\").replace("'", "''") + "'"


def build_sql(accounts, domains, hashes, service_local_name):
    lines = ["START TRANSACTION;"]
    summary = []
    for account in accounts:
        if account.get("@type") != "User":
            continue
        name = account.get("name", "")
        domain_name = domains.get(account.get("domainId"), "")
        if not name or not domain_name:
            continue
        email = f"{name}@{domain_name}".lower()
        secret = hashes.get(name)
        if not secret:
            print(f"WARNING: no registry password hash found for {email}; skipping", file=sys.stderr)
            continue
        description = account.get("description")
        if not description and name == service_local_name:
            description = "Trashmail cleanup and mailbox reader (service account)"
        source = "service" if name == service_local_name else "mirror"
        lines.append(
            "INSERT INTO directory_accounts (email, secret, description, type, active, source) VALUES ("
            f"{sql_str(email)}, {sql_str(secret)}, {sql_str(description)}, 'individual', 1, {sql_str(source)}) "
            "ON DUPLICATE KEY UPDATE secret=VALUES(secret), description=VALUES(description), "
            "type=VALUES(type), active=1, source=VALUES(source);"
        )
        lines.append(f"DELETE FROM directory_aliases WHERE account_email = {sql_str(email)};")
        alias_count = 0
        for alias in (account.get("aliases") or {}).values():
            alias_domain = domains.get(alias.get("domainId"), "")
            alias_name = alias.get("name", "")
            if alias_name and alias_domain and alias.get("enabled", True):
                alias_email = f"{alias_name}@{alias_domain}".lower()
                lines.append(
                    "INSERT INTO directory_aliases (alias, account_email) VALUES "
                    f"({sql_str(alias_email)}, {sql_str(email)}) "
                    "ON DUPLICATE KEY UPDATE account_email=VALUES(account_email);"
                )
                alias_count += 1
        summary.append((email, alias_count))
    lines.append("COMMIT;")
    return "\n".join(lines) + "\n", summary


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--url", required=True, help="Stalwart JMAP base URL, e.g. https://mail.example.com/jmap/")
    ap.add_argument("--host", default=None, help="optional Host header")
    ap.add_argument("--insecure", action="store_true", help="do not verify the TLS certificate of --url")
    ap.add_argument("--cred-file", required=True, help="file containing '<admin>:<password>'")
    ap.add_argument("--service-account", default="trashmail-service", help="local part of the service account")
    ap.add_argument("--registry-db-host", default="127.0.0.1")
    ap.add_argument("--registry-db-port", type=int, default=3306)
    ap.add_argument("--registry-db-socket", default=None)
    ap.add_argument("--registry-db-user", required=True)
    ap.add_argument("--registry-db-password-file", required=True)
    ap.add_argument("--registry-db-name", required=True, help="Stalwart's data store database (MySQL/MariaDB)")
    ap.add_argument("--registry-table", default="d", help="Stalwart registry table (default: d)")
    ap.add_argument("--db-host", default="127.0.0.1")
    ap.add_argument("--db-port", type=int, default=3306)
    ap.add_argument("--db-socket", default=None)
    ap.add_argument("--db-user", required=True, help="trashmail app user (read/write on the trashmail database)")
    ap.add_argument("--db-password-file", required=True)
    ap.add_argument("--db-name", default="trashmail")
    ap.add_argument("--dry-run", action="store_true", help="prepare and summarize, but do not write to the database")
    args = ap.parse_args()

    ctx = ssl._create_unverified_context() if args.insecure else ssl.create_default_context()
    url = args.url.rstrip("/") + "/"
    cred = open(args.cred_file, encoding="utf-8").read().strip()

    req = urllib.request.Request(url + "session", method="GET")
    if args.host:
        req.add_header("Host", args.host)
    req.add_header("Authorization", "Basic " + base64.b64encode(cred.encode()).decode())
    with urllib.request.urlopen(req, context=ctx, timeout=30) as resp:
        session = json.loads(resp.read())
    accounts = list((session.get("accounts") or {}).keys())
    if not accounts:
        raise SystemExit("admin session exposes no account id")
    admin_account_id = next(iter((session.get("primaryAccounts") or {}).values()), accounts[0])

    dom = jmap_call(url, args.host, cred, [["x:Domain/get", {"accountId": admin_account_id, "ids": None}, "0"]], ctx)[0]
    if dom[0] == "error":
        raise SystemExit(f"x:Domain/get failed: {dom[1]}")
    domains = {d["id"]: d["name"] for d in dom[1]["list"]}

    acc = jmap_call(url, args.host, cred, [["x:Account/get", {"accountId": admin_account_id, "ids": None}, "0"]], ctx)[0]
    if acc[0] == "error":
        raise SystemExit(f"x:Account/get failed: {acc[1]}")
    accounts_list = acc[1]["list"]

    registry_env = mysql_env(args.registry_db_password_file)
    hashes = read_registry_hashes(args, registry_env)
    sql, summary = build_sql(accounts_list, domains, hashes, args.service_account)
    print(f"Prepared directory rows for {len(summary)} account(s):", file=sys.stderr)
    for email, alias_count in summary:
        print(f"  - {email} ({alias_count} aliases)", file=sys.stderr)
    if args.dry_run:
        print("Dry run: no changes written.", file=sys.stderr)
        return

    target_env = mysql_env(args.db_password_file)
    cmd = mysql_base(args.db_host, args.db_port, args.db_socket, args.db_user) + [args.db_name]
    res = subprocess.run(cmd, input=sql, text=True, capture_output=True, env=target_env)
    if res.returncode != 0:
        sys.stderr.write(res.stderr)
        raise SystemExit(res.returncode)
    print("Directory tables updated.", file=sys.stderr)


if __name__ == "__main__":
    main()
