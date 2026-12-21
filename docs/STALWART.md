# Stalwart configuration reference (v0.16.x)

Stalwart 0.16 keeps its complete configuration in registry objects (stored in its data
store) and manages them through JMAP management objects (`urn:stalwart:jmap`) at `/jmap/`.
The legacy REST API `/api/...` no longer exists in 0.16.

The scripts in `deploy/stalwart/` and `deploy/scripts/` automate everything described
here; the JSON templates are in `deploy/stalwart/`.

## 1. Directory modes

Stalwart 0.16 Community Edition uses exactly **one global directory**
(`Authentication.directoryId`), or the internal directory when it is unset.
`Domain.directoryId` is an Enterprise feature: in Community builds Stalwart ignores it
and always resolves accounts through the global directory. There is no fallback to
internal accounts once a global directory is configured.

| Mode | Edition | What the scripts do | Existing accounts |
|---|---|---|---|
| `domain` | Enterprise | Create SQL Directory, set `Domain.directoryId` on every trashmail domain. | Untouched; internal directory remains for other domains. |
| `global` | Community | Create SQL Directory; mirror existing internal accounts into SQL; set `Authentication.directoryId`. | Mirrored into `directory_accounts` + `directory_aliases` before switching. |

Why mirroring is needed in Community mode: after the switch all logins and recipient
lookups go through the SQL directory. JMAP masks password hashes (`"secret": "****"`), so
`sync-directory.py` reads the Argon2id hashes directly from Stalwart's MySQL/MariaDB
registry table (default table `d`, rows containing `$argon2`) and copies them unchanged
into `directory_accounts.secret`. Stalwart verifies them with the same Argon2id PHC
verifier as before.

## 2. Objects created by `provision-stalwart.py`

All calls use `using: ["urn:ietf:params:jmap:core", "urn:stalwart:jmap"]` and Basic Auth
with a Stalwart admin (or temporary recovery admin). `accountId` is the admin's own
account id from `GET /jmap/session`.

### 2.1 Service role (`x:Role/set`, create)

```json
{
  "description": "Trashmail Service (Cleanup + Reader)",
  "roleIds": { "<default-user-role-id>": true },
  "enabledPermissions": {
    "authenticate": true,
    "sysAccountGet": true,
    "sysAccountQuery": true,
    "sysAccountDestroy": true,
    "impersonate": true,
    "jmapMailboxGet": true,
    "jmapMailboxQuery": true,
    "jmapEmailGet": true,
    "jmapEmailQuery": true,
    "jmapBlobGet": true,
    "fetchAnyBlob": true,
    "taskStoreMaintenance": true,
    "sysTaskCreate": true,
    "sysTaskGet": true,
    "sysTaskQuery": true,
    "sysQueuedMessageGet": true,
    "sysQueuedMessageQuery": true,
    "sysQueuedMessageUpdate": true,
    "sysQueuedMessageDestroy": true
  },
  "disabledPermissions": {}
}
```

- Stalwart v1 requires a account destroyer to hold every permission of the target account.
  Disposable accounts receive the default User role, so the service role inherits that role
  (`roleIds`) in addition to its explicit permissions. The provisioning script discovers the
  default User role id and merges it without removing other administrator-added permissions.
- Cleanup needs `sysAccountGet`, `sysAccountQuery`, `sysAccountDestroy` and `authenticate`.
- Reading a disposable mailbox via JMAP with its `accountId` needs `impersonate` plus the
  `jmap*` read permissions.
- Strict cleanup additionally uses `taskStoreMaintenance`, `sysTaskCreate`, `jmapBlobGet`,
  `fetchAnyBlob`, and the `sysQueuedMessage*` permissions for queue cleanup and verification.
- Accounts are found by `x:Account/query` with `filter: {"name": "<local-part>"}` and the
  exact address is verified via `x:Account/get`. Therefore no `sysDomainQuery` /
  `sysDomainGet` permission is required.

### 2.2 Service account (`x:Account/set`, create)

```json
{
  "@type": "User",
  "name": "trashmail-service",
  "domainId": "<id of the existing service domain, e.g. example.com>",
  "description": "Trashmail cleanup and mailbox reader (service account)",
  "credentials": {
    "0": { "@type": "Password", "secret": "<generated-password>" }
  },
  "aliases": {},
  "memberGroupIds": {},
  "roles": { "@type": "Custom", "roleIds": { "<role-id>": true } },
  "permissions": { "@type": "Inherit" },
  "quotas": {},
  "encryptionAtRest": { "@type": "Disabled" }
}
```

On re-runs the script updates the description, roles and password credential of the
existing service account (so rotating `service.pass` works).

### 2.3 Mail domains (`x:Domain/set`, create; one per `--mail-domain`)

```json
{
  "name": "trashmail.example.com",
  "aliases": {},
  "isEnabled": true,
  "description": "Disposable addresses served by stalwart-trashmaild",
  "certificateManagement": { "@type": "Manual" },
  "dkimManagement": { "@type": "Manual" },
  "dnsManagement": { "@type": "Manual" },
  "subAddressing": { "@type": "Disabled" },
  "allowRelaying": false,
  "catchAllAddress": null,
  "allowScimProvisioning": false
}
```

Note: the 0.16.27 schema uses `isEnabled` (not `enable`).

### 2.4 SQL directory (`x:Directory/set`, create)

Template: `deploy/stalwart/directory-sql.json`.

```json
{
  "@type": "Sql",
  "description": "Trashmail disposable addresses + mirrored local accounts (read-only)",
  "store": {
    "@type": "MySql",
    "host": "<db-host>",
    "port": 3306,
    "database": "trashmail",
    "authUsername": "trashmail_ro",
    "authSecret": { "@type": "Value", "secret": "<ro-password>" }
  },
  "columnEmail": "name",
  "columnSecret": "secret",
  "columnClass": "type",
  "columnDescription": "description",
  "queryLogin": "SELECT email AS name, secret AS secret, description AS description, type AS type FROM directory_accounts WHERE email = ? AND active = 1",
  "queryRecipient": "WITH p AS (SELECT ? AS address) SELECT a.email AS name, a.secret AS secret, a.description AS description, a.type AS type FROM p JOIN directory_accounts a ON a.active = 1 WHERE a.email = p.address OR EXISTS (SELECT 1 FROM directory_aliases al WHERE al.alias = p.address AND al.account_email = a.email) UNION ALL SELECT d.address AS name, '' AS secret, 'Disposable trashmail address' AS description, 'individual' AS type FROM p JOIN disposable_addresses d ON d.address = p.address WHERE d.cleaned_up = 0 AND d.expires_at > UTC_TIMESTAMP(6) LIMIT 1",
  "queryEmailAliases": "SELECT alias AS address FROM directory_aliases WHERE account_email = ?",
  "queryMemberOf": null
}
```

Important details for MariaDB/MySQL:

- Placeholders are `?` and Stalwart binds **exactly one value per query**. Each query
  above contains exactly one `?`. The CTE `p` lets `queryRecipient` reference the same
  address in both `UNION ALL` branches.
- `queryMemberOf` **must be `null`**. If omitted, Stalwart fills in its default
  `SELECT member_of FROM group_members WHERE name = $1`, which fails on MariaDB (no such
  table, `$1` placeholder) and produces HTTP 500 during login/recipient lookup.
- Column mapping: `name` (address), `secret` (hash), `type` (`individual`; only `group`
  is special), `description`.
- Disposable rows return an empty secret and are never returned by `queryLogin`;
  disposable addresses are receive-only.
- The read-only database user only needs `SELECT` on the `trashmail` tables.

### 2.5 Binding the directory

Enterprise (`--directory-scope domain`):

```json
["x:Domain/set", {
  "accountId": "<admin-account-id>",
  "update": {
    "<trashmail-domain-id>": { "directoryId": "<directory-id>" },
    "<second-domain-id>":     { "directoryId": "<directory-id>" }
  }
}, "c0"]
```

Community (`--directory-scope global --switch-directory`):

```json
["x:Authentication/set", {
  "accountId": "<admin-account-id>",
  "update": { "singleton": { "directoryId": "<directory-id>" } }
}, "c0"]
```

Only run the Community update after `sync-directory.py` has populated the SQL mirror.

## 3. Mirrored tables

`directory_accounts`:

| Column | Meaning |
|---|---|
| `email` | primary address (login name), lowercase |
| `secret` | Argon2id PHC hash copied from Stalwart's registry (empty for passwordless rows) |
| `description` | account description |
| `type` | `individual` for users; `group` is treated as a group by Stalwart |
| `active` | `1` = login/recipient lookup allowed |
| `source` | `mirror` or `service` (informational) |

`directory_aliases`:

| Column | Meaning |
|---|---|
| `alias` | full alias address (e.g. `alice@example.org`) |
| `account_email` | owning primary address |

`sync-directory.py` upserts all current Stalwart user accounts and replaces each
account's aliases. Accounts removed from Stalwart are not deleted automatically.

## 4. Recovery admin and later syncs

A temporary recovery admin helps when no administrator can log in:

```dotenv
STALWART_RECOVERY_ADMIN=admin:<temporary-strong-password>
```

Restart Stalwart, run the scripts with a credential file containing
`admin:<temporary-strong-password>`, then remove the variable and restart Stalwart.
Leaving it set keeps a permanent full-access credential active.

After the initial switch, running `sync-directory.py` again (for example after password
changes) requires an admin login: either temporarily re-enable the recovery admin or use
an existing administrator's credentials.

## 5. Database backend note

Automatic hash mirroring is implemented for Stalwart 0.16 with a **MySQL/MariaDB** data
store. The registry table is `d` in the tested 0.16.x schema; verify it in your
installation before switching:

```sql
SELECT table_name FROM information_schema.tables WHERE table_schema = '<stalwart-db>';
-- inspect candidate table columns (k, v) and rows containing $argon2
SELECT COUNT(*) FROM `d` WHERE v LIKE '%$argon2%';
```

For RocksDB, SQLite or PostgreSQL data stores, use Enterprise per-domain directories or
migrate account hashes manually into `directory_accounts` before setting
`Authentication.directoryId`.

## 6. Strict cleanup flow

The Rust cleanup does not rely on account deletion alone:

1. Query all messages and collect BlobIds from `textBody`, `htmlBody`, `attachments` and
   `bodyStructure`; decode each BlobId to its raw hash and purge shard.
2. Persist `(address, blob_hash, shard)` in `cleanup_blobs` before destroying the account.
3. Destroy the account with `x:Account/set` and wait until it is absent.
4. Create `x:Task/set` objects of type `StoreMaintenance` with `maintenanceType =
   "purgeBlob"` and the affected `shardIndex` values.
5. Build superuser BlobIds for the captured hashes and poll `Blob/get` until every payload
   is absent. A remaining payload or timeout is a failed cleanup and is retried.
6. Hard-delete the address and `cleanup_blobs` rows transactionally. No tombstone is kept.

Queued messages are handled similarly: recipients are checked again, single-recipient
trashmail entries are destroyed, mixed entries are updated to preserve other recipients, and
queue blob hashes enter the same purge/verification step.

Stalwart's own file logs, MariaDB binary logs, backups and external caches are separate from
this flow. They must have an appropriate retention/deletion policy for absolute
untraceability; see `docs/TEST_PROTOCOL.md`.
