# Test protocol and verification record

**Date:** 2026-12-21 (UTC) · **Versions:** stalwart-trashmaild 0.2 strict-cleanup build,
Stalwart 1.3.1, MariaDB 11.8.9, nginx 1.26.3

Real domains, hostnames, IP addresses, account names and credentials are intentionally not
included here. Placeholders such as `trashmail.example.com` and `<addr>` are used below.

## 1. Build and static checks

| Check | Result |
|---|---|
| `cargo test` | **11 passed, 0 failed** |
| New blob tests | Base32 round-trip, BlobId hash/shard decoding, superuser BlobId construction, nested blob-ID collection |
| Existing tests | TTL options/validation, prefix validation, retry backoff, HTML sanitizer and JMAP helpers |
| `cargo build --release --locked` | Successful |
| UI JavaScript | Both inline script blocks pass `node --check` |
| Python helpers | `py_compile` successful for installer and provisioning scripts |
| Shell scripts | `bash -n` successful for installer and smoke test |

## 2. Strict cleanup verification on the live service

A new disposable address was created with a custom prefix and a message containing a text
part and an attachment. Before expiry, the test captured:

- the Stalwart account id,
- the message and attachment BlobIds,
- the decoded SHA-256 blob hash and purge shard,
- the raw `mail_v1` blob and blob-link rows.

The test row was then marked expired to avoid waiting for the normal TTL. The cleanup job
performed the following sequence:

1. Read the queued-message recipients for the expired address (none in this test).
2. Query all messages and collect every BlobId from `textBody`, `htmlBody`, `attachments`
   and `bodyStructure`.
3. Persist the blob hashes and shards in `cleanup_blobs` before destroying the account.
4. Destroy the Stalwart account through the service account and wait until it is absent.
5. Schedule `StoreMaintenance` with `maintenanceType = "purgeBlob"` for the affected shard.
6. Verify every payload with a superuser `Blob/get` request until all hashes are absent.
7. Hard-delete the address and its `cleanup_blobs` rows in one transaction.

Observed result:

```
INFO expired address cleanup completed attempts=1 accounts=1 blobs=1 queued=0
INFO cleanup run finished due=1 cleaned=1 failed=0 accounts_deleted=1 blobs_purged=1 queued_deleted=0
```

After the run:

| Check | Result |
|---|---|
| `disposable_addresses` row | **Deleted** |
| `cleanup_blobs` rows | **Deleted** |
| Stalwart account lookup | **Not found** |
| Raw `mail_v1` blob row for the captured hash | **Deleted** |
| Raw blob-link rows for the captured hash | **Deleted** |
| Raw DB scan for the test address, subject and attachment name in `mail_v1` and `trashmail` | **No matches** |
| Public API for the deleted address | **404** (no tombstone is retained) |
| New cleanup log entries | Contain counts, not the address or local part |

This verifies the strict sequence for messages and attachments: account destruction,
physical blob purge, payload-absence verification, and hard deletion of address traces.

## 3. Earlier feature verification

The following checks were also performed during development:

- Web UI without credentials → 401; wrong credentials → 401; valid credentials → 200.
- `/ui-config` is protected like the UI and returns domains, TTL options and prefix rules.
- TTL values outside the configured range → 400.
- Custom prefix and custom TTL → 201; duplicate prefix in the same domain → 409
  `prefix_taken`; reserved or malformed prefixes → 400.
- Same prefix on two configured domains → allowed, because uniqueness is per domain.
- Unknown domain → 400; unknown address in a configured domain → 404.
- Random generation without a request body → 201 with default domain and TTL.
- Mail delivery through the public IPv6 SMTP path and direct Stalwart SMTP path → accepted;
  the account is provisioned automatically and messages are readable through JMAP.
- HTML sanitizer removes scripts, forms, remote images and event handlers; the UI uses a
  sandboxed iframe with a restrictive CSP.
- UI includes the dark/light switch and self-hosted Manrope/JetBrains Mono fonts. The old
  green-dot/hostname status indicator is not present.
- Rate limiting was observed as HTTP 429 after a burst of generate requests.

## 4. Retry and failure behavior

The cleanup state is deliberately retained only while work is unfinished:

- Blob references are written before account destruction.
- A failed account destroy or purge increments `cleanup_attempts`, sets
  `next_cleanup_attempt_at`, and stores the error for the retry.
- A later run reuses the persisted blob hashes, schedules any needed purge again, and
  verifies absence before hard deletion.
- If account destruction succeeded but blob verification fails, the address row is **not**
  hard-deleted; this prevents silent data loss.
- If no account exists and no blob metadata exists but `mail_seen` is set, cleanup fails
  conservatively instead of assuming that all data is gone.

The earlier v0.1 retry test also demonstrated a failed JMAP attempt followed by a successful
retry with `cleanup_attempts = 2`. The strict v0.2 flow adds physical blob verification and
hard deletion after that verification.

## 5. Legacy data migration

Before enabling the strict build, existing test data was handled separately:

- Unlinked blob rows in `mail_v1` were identified and their shards purged through Stalwart's
  supported `StoreMaintenance` task API.
- Active document and queue links were preserved.
- A final inventory showed no unlinked blob rows.
- Expired and explicitly created probe rows were hard-deleted from `trashmail`.
- The trashmail account query returned no accounts.

The schema migration adds `mail_seen` conservatively for existing rows. Administrators must
review legacy rows before clearing that flag; the strict cleanup refuses to delete a row when
it cannot prove that no payload remains.

## 6. Task-aware multi-message verification

A second strict test used three messages, each with an attachment. The first multi-message
run exposed a race: the account disappeared from JMAP before all blob links had been
removed, so an early shard purge could preserve a payload. The cleanup was changed to wait
for both the DestroyAccount tasks and the purge tasks before checking payload absence.

The final run completed with:

```
INFO expired address cleanup completed attempts=1 accounts=1 blobs=3 queued=0
INFO cleanup run finished due=1 cleaned=1 failed=0 accounts_deleted=1 blobs_purged=3 queued_deleted=0
```

The address and all three `cleanup_blobs` rows were hard-deleted, the trashmail account query
returned no accounts, and a raw scan of `mail_v1` and `trashmail` found no `final-probe`
address or message content. A separate retry of an earlier multi-message probe also completed
with three purged blobs after the task-aware change.

## 7. Queue and logging boundaries

The cleanup implementation also handles queued messages:

- It queries queued messages by recipient and checks the recipient map again.
- Single-recipient trashmail queue entries are destroyed.
- Mixed-recipient entries are updated to retain only the other recipients.
- Queue blob hashes are persisted and included in the same purge/verification step.

The live queue test did not produce a mixed-recipient fixture, so this path is code-reviewed
and syntax-checked but not exercised end-to-end in this run.

**Important limitation:** hard deletion of database rows and blob payloads does not erase
operational logs, MariaDB binary logs, backups, snapshots, or external cache copies. The
current Stalwart file tracer contains recipient addresses from SMTP/delivery events. For
absolute untraceability, those must additionally be disabled or scrubbed with an appropriate
retention policy, and binary logging/backups must be addressed for the trashmail database.
This repository does not silently disable logging for other mail domains. See
`docs/INSTALL.md` for the operational security checklist.

## 8. Not covered

- No real-browser click-through test of the theme switch and new form controls; HTML/JS
  syntax and served-content checks were performed instead.
- No fresh-machine full installer run; installer dry-run and component tests were performed.
- No attachment download endpoint is provided; only metadata is shown.
- Physical media erasure, backup deletion and log/binlog retention require separate operational
  controls and cannot be guaranteed by the application alone.
