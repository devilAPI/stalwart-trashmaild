#!/usr/bin/env python3
"""Idempotently provision the Stalwart objects required by stalwart-trashmaild (v0.16.x).

Objects managed:
  * Role "Trashmail Service (Cleanup + Reader)" + service account <name>@<service-domain>
  * Mail domain for disposable addresses (default: trashmail.<service-domain>)
  * SQL Directory pointing at the MariaDB/MySQL `trashmail` database (read-only user)
  * Directory binding:
      --directory-scope domain  -> sets Domain.directoryId (Stalwart Enterprise Edition;
                                   existing domains/accounts are NOT touched)
      --directory-scope global  -> sets Authentication.directoryId with --switch-directory
                                   (Community Edition has only this global directory, so all
                                   existing accounts must be mirrored into the SQL tables
                                   BEFORE switching; see sync-directory.py)

Typical order for Community Edition:
  1. provision-stalwart.py ... --directory-scope global             # create objects
  2. sync-directory.py ...                                          # mirror existing accounts
  3. provision-stalwart.py ... --directory-scope global --switch-directory

For Enterprise Edition:
  1. provision-stalwart.py ... --directory-scope domain              # done, isolated per domain
"""
import argparse
import base64
import json
import os
import ssl
import sys
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))


def read(path):
    return open(path, encoding="utf-8").read().strip()


class Jmap:
    def __init__(self, url, host, cred):
        self.url = url.rstrip("/") + "/"
        self.host = host
        self.cred = cred
        self.ctx = ssl._create_unverified_context()

    def _headers(self, req):
        if self.host:
            req.add_header("Host", self.host)
        req.add_header("Authorization", "Basic " + base64.b64encode(self.cred.encode()).decode())

    def session(self):
        req = urllib.request.Request(self.url + "session", method="GET")
        self._headers(req)
        with urllib.request.urlopen(req, context=self.ctx, timeout=30) as r:
            return json.loads(r.read())

    def call(self, calls):
        req = urllib.request.Request(self.url, method="POST")
        self._headers(req)
        req.add_header("Content-Type", "application/json")
        body = json.dumps({"using": ["urn:ietf:params:jmap:core", "urn:stalwart:jmap"], "methodCalls": calls}).encode()
        with urllib.request.urlopen(req, data=body, context=self.ctx, timeout=30) as r:
            data = json.loads(r.read())
        responses = data.get("methodResponses")
        if not responses:
            raise RuntimeError(f"unexpected JMAP response: {data}")
        first = responses[0]
        if first[0] == "error":
            raise RuntimeError(f"JMAP error: {first[1]}")
        return first[1]

    def get_all(self, object_type):
        return self.call([[f"x:{object_type}/get", {"accountId": self.account_id, "ids": None}, "0"]])["list"]


def find_domain(j, name):
    res = j.call([["x:Domain/query", {"accountId": j.account_id, "filter": {"name": name}}, "0"]])
    ids = res.get("ids") or []
    return ids[0] if ids else None


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--url", required=True, help="Stalwart JMAP base URL, e.g. https://mail.example.com/jmap/")
    ap.add_argument("--host", default=None, help="optional Host header (needed when --url uses an IP address)")
    ap.add_argument("--insecure", action="store_true", help="do not verify the TLS certificate of --url")
    ap.add_argument("--cred-file", required=True, help="file containing '<admin>:<password>'")
    ap.add_argument("--ro-pass-file", required=True, help="password file for the read-only SQL directory user")
    ap.add_argument("--service-pass-file", required=True, help="password file for the service account")
    ap.add_argument("--service-domain", required=True, help="existing Stalwart domain for the service account")
    ap.add_argument("--service-account", default="trashmail-service", help="local part of the service account")
    ap.add_argument("--mail-domain", action="append", required=True,
                    help="disposable mail domain (repeatable), e.g. trashmail.example.com")
    ap.add_argument("--db-host", required=True, help="database host as seen from Stalwart")
    ap.add_argument("--db-port", type=int, default=3306)
    ap.add_argument("--db-name", default="trashmail")
    ap.add_argument("--db-ro-user", default="trashmail_ro")
    ap.add_argument("--directory-scope", choices=("global", "domain"), default="global",
                    help="domain = Enterprise per-domain directory; global = Community default directory")
    ap.add_argument("--switch-directory", action="store_true",
                    help="global scope only: actually set Authentication.directoryId (run sync first!)")
    ap.add_argument("--ids-out", default=None, help="write resulting object ids as JSON")
    args = ap.parse_args()

    if args.insecure:
        j = Jmap(args.url, args.host, read(args.cred_file))
    else:
        j = Jmap(args.url, args.host, read(args.cred_file))
        j.ctx = ssl.create_default_context()
    sess = j.session()
    accounts = list((sess.get("accounts") or {}).keys())
    if not accounts:
        raise SystemExit("admin session exposes no account id")
    j.account_id = next(iter((sess.get("primaryAccounts") or {}).values()), accounts[0])

    ids = {}
    service_domain_id = find_domain(j, args.service_domain)
    if not service_domain_id:
        raise SystemExit(f"domain {args.service_domain} does not exist in Stalwart")
    ids["service_domain_id"] = service_domain_id

    # --- Role ---
    # Stalwart v1 requires a account destroyer to hold every permission of the target
    # account. Disposable accounts receive the default User role, so inherit that role
    # in addition to the explicit cleanup/task/blob/queue permissions.
    authentication = j.call([["x:Authentication/get", {"accountId": j.account_id, "ids": ["singleton"]}, "0"]])["list"][0]
    default_user_roles = list((authentication.get("defaultUserRoleIds") or {}).keys())
    if not default_user_roles:
        raise SystemExit("Stalwart has no default User role; strict cleanup cannot be configured")
    user_role_id = default_user_roles[0]
    role_tpl = json.load(open(os.path.join(HERE, "role-trashmail-service.json")))
    role_tpl["roleIds"] = {user_role_id: True}
    role_id = None
    existing_role = None
    for role in j.get_all("Role"):
        if role.get("description") == role_tpl["description"]:
            role_id = role["id"]
            existing_role = role
            break
    if not role_id:
        role_id = j.call([["x:Role/set", {"accountId": j.account_id, "create": {"r": role_tpl}}, "0"]])["created"]["r"]["id"]
        print(f"created role {role_id}", file=sys.stderr)
    else:
        # Preserve permissions added by administrators while ensuring the strict cleanup
        # permissions and the default User role are present.
        merged = dict(existing_role or {})
        merged["roleIds"] = dict((existing_role or {}).get("roleIds") or {})
        merged["roleIds"][user_role_id] = True
        merged["enabledPermissions"] = dict((existing_role or {}).get("enabledPermissions") or {})
        merged["enabledPermissions"].update(role_tpl["enabledPermissions"])
        j.call([["x:Role/set", {"accountId": j.account_id, "update": {role_id: {
            "roleIds": merged["roleIds"],
            "enabledPermissions": merged["enabledPermissions"],
        }}}, "0"]])
        print(f"updated role {role_id}", file=sys.stderr)
    ids["role_id"] = role_id
    ids["user_role_id"] = user_role_id

    # --- Service account ---
    service_password = read(args.service_pass_file)
    res = j.call([["x:Account/query", {
        "accountId": j.account_id,
        "filter": {"name": args.service_account, "domainId": service_domain_id},
        "limit": 10,
    }, "0"]])
    existing = res.get("ids") or []
    if existing:
        account_id = existing[0]
        j.call([["x:Account/set", {"accountId": j.account_id, "update": {
            account_id: {
                "description": "Trashmail cleanup and mailbox reader (service account)",
                "roles": {"@type": "Custom", "roleIds": {role_id: True}},
                "credentials": {"0": {"@type": "Password", "secret": service_password}},
            }
        }}, "0"]])
        print(f"service account exists {account_id} (role and password ensured)", file=sys.stderr)
    else:
        tpl = json.load(open(os.path.join(HERE, "account-trashmail-service.json")))
        tpl["name"] = args.service_account
        tpl["domainId"] = service_domain_id
        tpl["credentials"]["0"]["secret"] = service_password
        tpl["roles"]["roleIds"] = {role_id: True}
        account_id = j.call([["x:Account/set", {"accountId": j.account_id, "create": {"a": tpl}}, "0"]])["created"]["a"]["id"]
        print(f"created service account {account_id}", file=sys.stderr)
    ids["account_id"] = account_id
    ids["service_username"] = f"{args.service_account}@{args.service_domain}"

    # --- Mail domains (one or more) ---
    domain_tpl = json.load(open(os.path.join(HERE, "domain-trashmail.json")))
    mail_domains = []
    for raw in args.mail_domain:
        for part in raw.split(","):
            name = part.strip().lower().rstrip(".")
            if name and name not in mail_domains:
                mail_domains.append(name)
    if not mail_domains:
        raise SystemExit("at least one --mail-domain is required")
    domain_ids = {}
    for name in mail_domains:
        existing_id = find_domain(j, name)
        if not existing_id:
            tpl = dict(domain_tpl)
            tpl["name"] = name
            existing_id = j.call([["x:Domain/set", {"accountId": j.account_id, "create": {"d": tpl}}, "0"]])["created"]["d"]["id"]
            print(f"created mail domain {name} ({existing_id})", file=sys.stderr)
        else:
            print(f"mail domain exists {name} ({existing_id})", file=sys.stderr)
        domain_ids[name] = existing_id
    ids["trashmail_domains"] = domain_ids

    # --- SQL directory ---
    directory_tpl = json.load(open(os.path.join(HERE, "directory-sql.json")))
    directory_tpl["store"]["host"] = args.db_host
    directory_tpl["store"]["port"] = args.db_port
    directory_tpl["store"]["database"] = args.db_name
    directory_tpl["store"]["authUsername"] = args.db_ro_user
    directory_tpl["store"]["authSecret"]["secret"] = read(args.ro_pass_file)

    directory_id = None
    for directory in j.get_all("Directory"):
        if directory.get("description") == directory_tpl["description"]:
            directory_id = directory["id"]
            break
    if not directory_id:
        directory_id = j.call([["x:Directory/set", {"accountId": j.account_id, "create": {"dir": directory_tpl}}, "0"]])["created"]["dir"]["id"]
        print(f"created directory {directory_id}", file=sys.stderr)
    else:
        update = {k: v for k, v in directory_tpl.items() if k != "@type"}
        j.call([["x:Directory/set", {"accountId": j.account_id, "update": {directory_id: update}}, "0"]])
        print(f"updated directory {directory_id}", file=sys.stderr)
    ids["directory_id"] = directory_id

    if args.ids_out:
        with open(args.ids_out, "w", encoding="utf-8") as fh:
            json.dump(ids, fh, indent=2)
            fh.write("\n")

    if args.directory_scope == "domain":
        # Enterprise Edition: bind only the trashmail domains to the SQL directory.
        update = {did: {"directoryId": directory_id} for did in domain_ids.values()}
        j.call([["x:Domain/set", {"accountId": j.account_id, "update": update}, "0"]])
        print("Domain.directoryId updated for all trashmail domains (Enterprise per-domain directory; existing accounts untouched)", file=sys.stderr)
    elif args.switch_directory:
        print("WARNING: switching Authentication.directoryId; all domains now authenticate via SQL", file=sys.stderr)
        j.call([["x:Authentication/set", {"accountId": j.account_id, "update": {"singleton": {"directoryId": directory_id}}}, "0"]])
        print("Authentication.directoryId updated", file=sys.stderr)
    else:
        print("Directory created/updated. Authentication.directoryId NOT changed yet. "
              "Run sync-directory.py, then re-run with --switch-directory.", file=sys.stderr)

    print(json.dumps(ids, indent=2))


if __name__ == "__main__":
    main()
