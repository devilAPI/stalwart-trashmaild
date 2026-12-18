#!/usr/bin/env bash
# End-to-end smoke test against a running deployment.
#
# Required environment:
#   BASE_URL   public base URL, e.g. https://trashmail.example.com
#   UI_USER    Web UI Basic Auth user
#   UI_PASS    Web UI Basic Auth password
# Optional:
#   SMTP_HOST  SMTP host for the mail delivery test (required unless SKIP_SMTP=1)
#   SMTP_PORT  SMTP port (default 25)
#   SKIP_SMTP=1  skip mail delivery and message reading tests
#   TTL_MINUTES  lifetime for the generated test address (default 5)
#
# The script only creates one address and reads/checks it; TTL expiry and cleanup happen
# asynchronously in the background (see docs/TEST_PROTOCOL.md).
set -euo pipefail

: "${BASE_URL:?set BASE_URL (e.g. https://trashmail.example.com)}"
: "${UI_USER:?set UI_USER for the Web UI Basic Auth}"
: "${UI_PASS:?set UI_PASS for the Web UI Basic Auth}"
SKIP_SMTP="${SKIP_SMTP:-0}"
if [ "$SKIP_SMTP" != "1" ]; then
  : "${SMTP_HOST:?set SMTP_HOST or SKIP_SMTP=1}"
fi
SMTP_PORT="${SMTP_PORT:-25}"
TTL_MINUTES="${TTL_MINUTES:-5}"
BASE_URL="${BASE_URL%/}"
TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

pass=0; fail=0
check() { # description expected actual
  if [ "$2" = "$3" ]; then echo "PASS  $1 (HTTP $3)"; pass=$((pass+1));
  else echo "FAIL  $1 (expected $2, got $3)"; fail=$((fail+1)); fi
}
curl_api() { curl -sS -m 20 "$@"; }

# --- Web UI Basic Auth ---
code=$(curl_api -o /dev/null -w '%{http_code}' "$BASE_URL/")
check "GET / without credentials -> 401" 401 "$code"
code=$(curl_api -o /dev/null -w '%{http_code}' -u "${UI_USER}:definitely-not-the-password" "$BASE_URL/")
check "GET / with wrong credentials -> 401" 401 "$code"
code=$(curl_api -o "$TMPDIR/ui.html" -w '%{http_code}' -u "${UI_USER}:${UI_PASS}" "$BASE_URL/")
check "GET / with valid credentials -> 200" 200 "$code"
if grep -q "Trashmail" "$TMPDIR/ui.html"; then echo "PASS  UI HTML contains Trashmail"; pass=$((pass+1)); else echo "FAIL  UI HTML marker missing"; fail=$((fail+1)); fi
if grep -q 'id="themeToggle"' "$TMPDIR/ui.html"; then echo "PASS  dark/light theme switch present"; pass=$((pass+1)); else echo "FAIL  dark/light theme switch missing"; fail=$((fail+1)); fi

# --- API validation ---
code=$(curl_api -o /dev/null -w '%{http_code}' -X POST "$BASE_URL/address/generate" \
  -H 'Content-Type: application/json' -d '{"ttl_minutes":4}')
check "POST /address/generate ttl=4 -> 400" 400 "$code"
code=$(curl_api -o /dev/null -w '%{http_code}' -X POST "$BASE_URL/address/generate" \
  -H 'Content-Type: application/json' -d '{"ttl_minutes":16}')
check "POST /address/generate ttl=16 -> 400" 400 "$code"

# --- Generate (no Basic Auth) ---
code=$(curl_api -o "$TMPDIR/gen.json" -w '%{http_code}' -X POST "$BASE_URL/address/generate" \
  -H 'Content-Type: application/json' -d "{\"ttl_minutes\":${TTL_MINUTES}}")
check "POST /address/generate (no Basic Auth) -> 201" 201 "$code"
ADDR=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["address"])' "$TMPDIR/gen.json")
EXPIRES=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["expires_at"])' "$TMPDIR/gen.json")
echo "      generated: $ADDR (TTL ${TTL_MINUTES} min, expires $EXPIRES)"

code=$(curl_api -o "$TMPDIR/addr.json" -w '%{http_code}' "$BASE_URL/address/${ADDR}")
check "GET /address/<addr> (no Basic Auth) -> 200" 200 "$code"
DOMAIN="${ADDR#*@}"
code=$(curl_api -o /dev/null -w '%{http_code}' "$BASE_URL/address/doesnotexist000000@${DOMAIN}")
check "GET unknown address in configured domain -> 404" 404 "$code"

if [ "$SKIP_SMTP" = "1" ]; then
  echo "-----"
  echo "Skipped SMTP/message tests (SKIP_SMTP=1). Checks passed=$pass failed=$fail"
  [ "$fail" -eq 0 ]
  exit 0
fi

# --- Send a test mail ---
cat > "$TMPDIR/send.py" <<'PY'
import smtplib, sys
from email.message import EmailMessage
rcpt, host, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
m = EmailMessage()
m["From"] = "Smoke Test <smoke@example.org>"
m["To"] = rcpt
m["Subject"] = "Trashmail Smoke Test"
m.set_content("Automated smoke-test message.\n")
with smtplib.SMTP(host, port, local_hostname="smoke.example.org", timeout=20) as s:
    s.send_message(m)
print("sent")
PY
python3 "$TMPDIR/send.py" "$ADDR" "$SMTP_HOST" "$SMTP_PORT" >/dev/null
echo "      SMTP test mail sent via ${SMTP_HOST}:${SMTP_PORT}"

ok=0
for _ in 1 2 3 4 5 6 7 8; do
  sleep 2
  code=$(curl_api -o "$TMPDIR/msgs.json" -w '%{http_code}' "$BASE_URL/address/${ADDR}/messages")
  n=$(python3 -c 'import json,sys; print(len(json.load(open(sys.argv[1])).get("messages",[])))' "$TMPDIR/msgs.json" 2>/dev/null || echo 0)
  if [ "$n" -ge 1 ]; then ok=1; break; fi
done
if [ "$ok" = 1 ]; then echo "PASS  message delivered and listed via API"; pass=$((pass+1)); else echo "FAIL  message not listed"; fail=$((fail+1)); fi
MSG_ID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["messages"][0]["id"])' "$TMPDIR/msgs.json" 2>/dev/null || true)
code=$(curl_api -o "$TMPDIR/msg.json" -w '%{http_code}' "$BASE_URL/address/${ADDR}/messages/${MSG_ID}")
check "GET message detail -> 200" 200 "$code"
python3 - "$TMPDIR/msg.json" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
assert m.get("subject") == "Trashmail Smoke Test", m
assert "smoke-test" in (m.get("text") or "").lower(), m
print("PASS  message subject/body readable via JMAP-backed API")
PY
pass=$((pass+1))

echo "-----"
echo "Generated address : $ADDR"
echo "Expires at (UTC)  : $EXPIRES"
echo "Checks passed=$pass failed=$fail"
[ "$fail" -eq 0 ]
