#!/usr/bin/env python3
"""Install an nginx reverse proxy with Let's Encrypt TLS and Basic Auth for the Web UI.

Runs on the nginx host (Debian/Ubuntu layout, or any nginx with --nginx-conf-dir).
It writes:
  * site config (sites-available/sites-enabled or conf.d)
  * htpasswd file for the Web UI
  * the generated UI password in <state-dir>/ui-password (mode 0600), unless you pass
    --ui-password-file with your own password file.

The API locations (/address/*) are intentionally left without Basic Auth and are
protected by rate limits instead. See deploy/nginx/trashmail.conf.template.
"""
import argparse
import os
import secrets
import shutil
import string
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
TEMPLATE = REPO / "deploy" / "nginx" / "trashmail.conf.template"

HTTP_BOOTSTRAP = """# temporary ACME bootstrap config for {name}
server {{
    listen 80;
    listen [::]:80;
    server_name {name};
    location ^~ /.well-known/acme-challenge/ {{
        root {acme_root};
        default_type text/plain;
    }}
    location / {{
        return 404;
    }}
}}
"""


def run(cmd, check=True, capture=False):
    res = subprocess.run(cmd, text=True, capture_output=capture)
    if check and res.returncode != 0:
        if res.stdout:
            sys.stderr.write(res.stdout)
        if res.stderr:
            sys.stderr.write(res.stderr)
        raise SystemExit(f"command failed: {' '.join(cmd)}")
    return res


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--server-name", required=True, help="public hostname, e.g. trashmail.example.com")
    ap.add_argument("--backend", required=True, help="trashmaild HTTP address, e.g. 127.0.0.1:8080")
    ap.add_argument("--email", default=None, help="email for Let's Encrypt registration (required unless --skip-certbot)")
    ap.add_argument("--skip-certbot", action="store_true", help="do not run certbot; expect existing certificates")
    ap.add_argument("--acme-root", default="/var/www/letsencrypt")
    ap.add_argument("--cert-dir", default=None, help="certificate directory (default: /etc/letsencrypt/live/<server-name>)")
    ap.add_argument("--nginx-conf-dir", default="/etc/nginx")
    ap.add_argument("--htpasswd-file", default="/etc/nginx/.htpasswd-stalwart-trashmaild")
    ap.add_argument("--ui-user", default="trashmail")
    ap.add_argument("--ui-password-file", default=None,
                    help="file containing the Web UI password (default: generate and save in state-dir/ui-password)")
    ap.add_argument("--state-dir", default="/etc/stalwart-trashmaild")
    ap.add_argument("--no-reload", action="store_true")
    args = ap.parse_args()

    if shutil.which("nginx") is None:
        raise SystemExit("nginx is not installed on this host")
    if shutil.which("openssl") is None:
        raise SystemExit("openssl is required to create the htpasswd entry")
    if not args.skip_certbot and not args.email:
        raise SystemExit("--email is required unless --skip-certbot is used")

    nginx_dir = Path(args.nginx_conf_dir)
    cert_dir = Path(args.cert_dir or f"/etc/letsencrypt/live/{args.server_name}")
    cert = cert_dir / "fullchain.pem"
    key = cert_dir / "privkey.pem"
    state = Path(args.state_dir)
    state.mkdir(parents=True, exist_ok=True)
    os.chmod(state, 0o750)

    # --- site path: Debian layout if present, otherwise conf.d ---
    if (nginx_dir / "sites-available").is_dir() and (nginx_dir / "sites-enabled").is_dir():
        site_file = nginx_dir / "sites-available" / "stalwart-trashmaild.conf"
        site_link = nginx_dir / "sites-enabled" / "stalwart-trashmaild.conf"
    else:
        site_file = nginx_dir / "conf.d" / "stalwart-trashmaild.conf"
        site_link = None

    def write_site(content):
        site_file.write_text(content, encoding="utf-8")
        if site_link is not None:
            if site_link.is_symlink() or site_link.exists():
                site_link.unlink()
            site_link.symlink_to(site_file)

    def reload_nginx():
        if args.no_reload:
            return
        if run(["systemctl", "is-active", "--quiet", "nginx"], check=False).returncode == 0:
            run(["systemctl", "reload", "nginx"])
        else:
            run(["systemctl", "enable", "--now", "nginx"], check=False)

    # --- UI password + htpasswd ---
    if args.ui_password_file:
        password = Path(args.ui_password_file).read_text(encoding="utf-8").rstrip("\n")
        if not password:
            raise SystemExit("UI password file is empty")
    else:
        pw_file = state / "ui-password"
        if pw_file.exists() and pw_file.read_text().strip():
            password = pw_file.read_text().strip()
        else:
            alphabet = string.ascii_letters + string.digits
            password = "".join(secrets.choice(alphabet) for _ in range(24))
            fd = os.open(pw_file, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            with os.fdopen(fd, "w") as fh:
                fh.write(password + "\n")
    hashed = run(["openssl", "passwd", "-apr1", password], capture=True).stdout.strip()
    htpasswd = Path(args.htpasswd_file)
    htpasswd.write_text(f"{args.ui_user}:{hashed}\n", encoding="utf-8")
    os.chmod(htpasswd, 0o640)
    try:
        shutil.chown(htpasswd, "root", "www-data")
    except (LookupError, PermissionError):
        pass

    # --- ACME webroot + obtain certificate ---
    acme_root = Path(args.acme_root)
    (acme_root / ".well-known" / "acme-challenge").mkdir(parents=True, exist_ok=True)
    os.chmod(acme_root, 0o755)

    if not (cert.exists() and key.exists()):
        if args.skip_certbot:
            raise SystemExit(f"certificate files not found in {cert_dir} and --skip-certbot was given")
        if shutil.which("certbot") is None:
            raise SystemExit("certbot is not installed on this host")
        write_site(HTTP_BOOTSTRAP.format(name=args.server_name, acme_root=acme_root))
        run(["nginx", "-t"])
        reload_nginx()
        run([
            "certbot", "certonly", "--webroot", "-w", str(acme_root),
            "-d", args.server_name, "--cert-name", args.server_name,
            "--non-interactive", "--agree-tos", "-m", args.email,
        ])
        if not (cert.exists() and key.exists()):
            raise SystemExit("certbot finished but certificate files are missing")

    # --- final TLS config ---
    render = {
        "__SERVER_NAME__": args.server_name,
        "__ACME_ROOT__": str(acme_root),
        "__TLS_CERT__": str(cert),
        "__TLS_KEY__": str(key),
        "__HTPASSWD_FILE__": str(htpasswd),
        "__BACKEND_ADDR__": args.backend,
    }
    content = TEMPLATE.read_text(encoding="utf-8")
    for k, v in render.items():
        content = content.replace(k, v)
    write_site(content)
    run(["nginx", "-t"])
    reload_nginx()

    print(f"nginx site installed: {site_file}")
    print(f"URL: https://{args.server_name}/")
    print(f"Web UI user: {args.ui_user}")
    if args.ui_password_file:
        print(f"Web UI password: read from {args.ui_password_file}")
    else:
        print(f"Web UI password: stored in {state / 'ui-password'} (mode 0600)")
    print("API endpoints /address/* are intentionally NOT behind Basic Auth (rate-limited only).")


if __name__ == "__main__":
    main()
