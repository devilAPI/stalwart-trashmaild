use crate::blob::BlobRef;
use anyhow::Result;
use chrono::NaiveDateTime;
use sqlx::mysql::{MySqlPool, MySqlRow};
use sqlx::Row;

/// Column definitions shared by all queries; keep in sync with migrations/0001_init.sql.
pub async fn migrate(pool: &MySqlPool) -> Result<()> {
    let statements = [
        r#"
        CREATE TABLE IF NOT EXISTS disposable_addresses (
            address VARCHAR(320) NOT NULL,
            local_part VARCHAR(64) NOT NULL,
            domain VARCHAR(255) NOT NULL,
            created_at DATETIME(6) NOT NULL,
            expires_at DATETIME(6) NOT NULL,
            cleaned_up TINYINT(1) NOT NULL DEFAULT 0,
            mail_seen TINYINT(1) NOT NULL DEFAULT 0,
            cleanup_attempts INT UNSIGNED NOT NULL DEFAULT 0,
            last_cleanup_attempt_at DATETIME(6) NULL,
            next_cleanup_attempt_at DATETIME(6) NULL,
            last_cleanup_error VARCHAR(1024) NULL,
            stalwart_account_id VARCHAR(255) NULL,
            deleted_at DATETIME(6) NULL,
            PRIMARY KEY (address),
            UNIQUE KEY uq_disposable_domain_local (domain, local_part),
            KEY idx_disposable_cleanup_due (cleaned_up, expires_at, next_cleanup_attempt_at),
            KEY idx_disposable_expires (expires_at)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
        "#,
        r#"
        CREATE TABLE IF NOT EXISTS cleanup_blobs (
            address VARCHAR(320) NOT NULL,
            blob_hash CHAR(64) NOT NULL,
            shard TINYINT UNSIGNED NOT NULL,
            PRIMARY KEY (address, blob_hash),
            KEY idx_cleanup_blobs_address (address)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
        "#,
        r#"
        CREATE TABLE IF NOT EXISTS directory_accounts (
            email VARCHAR(320) NOT NULL,
            secret VARCHAR(512) NOT NULL DEFAULT '',
            description VARCHAR(512) NULL,
            type VARCHAR(32) NOT NULL DEFAULT 'individual',
            active TINYINT(1) NOT NULL DEFAULT 1,
            source VARCHAR(32) NOT NULL DEFAULT 'mirror',
            created_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
            updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6),
            PRIMARY KEY (email),
            KEY idx_directory_accounts_active (active)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
        "#,
        r#"
        CREATE TABLE IF NOT EXISTS directory_aliases (
            alias VARCHAR(320) NOT NULL,
            account_email VARCHAR(320) NOT NULL,
            PRIMARY KEY (alias),
            KEY idx_directory_aliases_account (account_email)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci
        "#,
    ];

    for stmt in statements {
        sqlx::query(stmt).execute(pool).await?;
    }

    // Upgrade older single-domain installations: local parts are now unique per domain.
    let old_unique: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.statistics \
         WHERE table_schema = DATABASE() AND table_name = 'disposable_addresses' \
           AND index_name = 'uq_disposable_local_part'",
    )
    .fetch_one(pool)
    .await?;
    if old_unique > 0 {
        sqlx::query("ALTER TABLE disposable_addresses DROP INDEX uq_disposable_local_part")
            .execute(pool)
            .await?;
    }
    let new_unique: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.statistics \
         WHERE table_schema = DATABASE() AND table_name = 'disposable_addresses' \
           AND index_name = 'uq_disposable_domain_local'",
    )
    .fetch_one(pool)
    .await?;
    if new_unique == 0 {
        sqlx::query(
            "ALTER TABLE disposable_addresses \
             ADD UNIQUE KEY uq_disposable_domain_local (domain, local_part)",
        )
        .execute(pool)
        .await?;
    }
    let mail_seen_column: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.columns \
         WHERE table_schema = DATABASE() AND table_name = 'disposable_addresses' \
           AND column_name = 'mail_seen'",
    )
    .fetch_one(pool)
    .await?;
    if mail_seen_column == 0 {
        sqlx::query(
            "ALTER TABLE disposable_addresses \
             ADD COLUMN mail_seen TINYINT(1) NOT NULL DEFAULT 0 AFTER cleaned_up",
        )
        .execute(pool)
        .await?;
        // Existing rows are conservatively marked as possibly provisioned. Administrators
        // can clear this flag only after verifying that no account or blob remains.
        sqlx::query("UPDATE disposable_addresses SET mail_seen = 1")
            .execute(pool)
            .await?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct DisposableAddress {
    pub address: String,
    pub local_part: String,
    pub domain: String,
    pub created_at: NaiveDateTime,
    pub expires_at: NaiveDateTime,
    pub cleaned_up: bool,
    pub mail_seen: bool,
    pub cleanup_attempts: u32,
    pub last_cleanup_attempt_at: Option<NaiveDateTime>,
    pub next_cleanup_attempt_at: Option<NaiveDateTime>,
    pub last_cleanup_error: Option<String>,
    pub stalwart_account_id: Option<String>,
    pub deleted_at: Option<NaiveDateTime>,
    pub expired: bool,
}

impl DisposableAddress {
    fn from_row(row: &MySqlRow) -> Result<Self, sqlx::Error> {
        let cleaned_up: i8 = row.try_get("cleaned_up")?;
        let mail_seen: i8 = row.try_get("mail_seen")?;
        let expired: i8 = row.try_get("expired")?;
        let cleanup_attempts: u32 = row.try_get::<u32, _>("cleanup_attempts")?;
        Ok(Self {
            address: row.try_get("address")?,
            local_part: row.try_get("local_part")?,
            domain: row.try_get("domain")?,
            created_at: row.try_get("created_at")?,
            expires_at: row.try_get("expires_at")?,
            cleaned_up: cleaned_up != 0,
            mail_seen: mail_seen != 0,
            cleanup_attempts,
            last_cleanup_attempt_at: row.try_get("last_cleanup_attempt_at")?,
            next_cleanup_attempt_at: row.try_get("next_cleanup_attempt_at")?,
            last_cleanup_error: row.try_get("last_cleanup_error")?,
            stalwart_account_id: row.try_get("stalwart_account_id")?,
            deleted_at: row.try_get("deleted_at")?,
            expired: expired != 0,
        })
    }
}

const ADDRESS_COLUMNS: &str = "address, local_part, domain, created_at, expires_at, cleaned_up, mail_seen, \
    cleanup_attempts, last_cleanup_attempt_at, next_cleanup_attempt_at, last_cleanup_error, \
    stalwart_account_id, deleted_at, (expires_at <= UTC_TIMESTAMP(6)) AS expired";

pub async fn find_address(pool: &MySqlPool, address: &str) -> Result<Option<DisposableAddress>, sqlx::Error> {
    let sql = format!("SELECT {ADDRESS_COLUMNS} FROM disposable_addresses WHERE address = ?");
    let row = sqlx::query(&sql).bind(address).fetch_optional(pool).await?;
    match row {
        Some(row) => Ok(Some(DisposableAddress::from_row(&row)?)),
        None => Ok(None),
    }
}

pub async fn db_now(pool: &MySqlPool) -> Result<NaiveDateTime, sqlx::Error> {
    sqlx::query_scalar("SELECT UTC_TIMESTAMP(6)").fetch_one(pool).await
}

pub async fn count_active(pool: &MySqlPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM disposable_addresses WHERE cleaned_up = 0 AND expires_at > UTC_TIMESTAMP(6)",
    )
    .fetch_one(pool)
    .await
}

pub async fn insert_address(
    pool: &MySqlPool,
    address: &str,
    local_part: &str,
    domain: &str,
    ttl_minutes: i64,
) -> Result<DisposableAddress, sqlx::Error> {
    let now = db_now(pool).await?;
    let expires_at = now + chrono::Duration::minutes(ttl_minutes);
    sqlx::query(
        "INSERT INTO disposable_addresses (address, local_part, domain, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(address)
    .bind(local_part)
    .bind(domain)
    .bind(now)
    .bind(expires_at)
    .execute(pool)
    .await?;
    find_address(pool, address)
        .await?
        .ok_or(sqlx::Error::RowNotFound)
}

pub async fn mark_mail_seen(pool: &MySqlPool, address: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE disposable_addresses SET mail_seen = 1 WHERE address = ?")
        .bind(address)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn due_for_cleanup(
    pool: &MySqlPool,
    limit: i64,
) -> Result<Vec<DisposableAddress>, sqlx::Error> {
    // Only active/expired rows are processed. Legacy tombstones are migrated separately
    // after their residual blobs have been verified and purged.
    let sql = format!(
        "SELECT {ADDRESS_COLUMNS} FROM disposable_addresses \
         WHERE cleaned_up = 0 AND expires_at <= UTC_TIMESTAMP(6) \
           AND (next_cleanup_attempt_at IS NULL OR next_cleanup_attempt_at <= UTC_TIMESTAMP(6)) \
         ORDER BY expires_at ASC LIMIT ?"
    );
    let rows = sqlx::query(&sql).bind(limit).fetch_all(pool).await?;
    rows.iter().map(DisposableAddress::from_row).collect()
}

pub async fn insert_cleanup_blobs(
    pool: &MySqlPool,
    address: &str,
    blobs: &[BlobRef],
) -> Result<(), sqlx::Error> {
    if blobs.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for blob in blobs {
        sqlx::query(
            "INSERT INTO cleanup_blobs (address, blob_hash, shard) VALUES (?, ?, ?) \
             ON DUPLICATE KEY UPDATE shard = VALUES(shard)",
        )
        .bind(address)
        .bind(&blob.hash)
        .bind(blob.shard)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn cleanup_blob_hashes(
    pool: &MySqlPool,
    address: &str,
) -> Result<Vec<BlobRef>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT blob_hash, shard FROM cleanup_blobs WHERE address = ? ORDER BY blob_hash",
    )
    .bind(address)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(BlobRef {
                hash: row.try_get("blob_hash")?,
                shard: row.try_get::<u8, _>("shard")?,
            })
        })
        .collect()
}

/// Hard-delete all traces of a successfully cleaned address. The transaction ensures that
/// a failure cannot leave an address row without its retry/blob metadata (or vice versa).
pub async fn hard_delete_address(pool: &MySqlPool, address: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM cleanup_blobs WHERE address = ?")
        .bind(address)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM disposable_addresses WHERE address = ?")
        .bind(address)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn mark_cleanup_failure(
    pool: &MySqlPool,
    address: &str,
    error: &str,
    next_attempt_at: NaiveDateTime,
) -> Result<(), sqlx::Error> {
    let truncated: String = error.chars().take(1000).collect();
    sqlx::query(
        "UPDATE disposable_addresses SET \
            cleanup_attempts = cleanup_attempts + 1, \
            last_cleanup_attempt_at = UTC_TIMESTAMP(6), \
            next_cleanup_attempt_at = ?, \
            last_cleanup_error = ? \
         WHERE address = ?",
    )
    .bind(next_attempt_at)
    .bind(truncated)
    .bind(address)
    .execute(pool)
    .await?;
    Ok(())
}
