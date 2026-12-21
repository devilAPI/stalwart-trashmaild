-- Trashmail schema for MariaDB / MySQL (utf8mb4).
-- Executed automatically by trashmaild on startup (CREATE TABLE IF NOT EXISTS).
-- Datetime columns hold UTC.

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
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- Read-only mirror of the pre-existing Stalwart internal accounts. Stalwart's
-- Community edition only supports one global authentication directory, so the
-- SQL directory must be able to resolve these accounts as well (see README).
CREATE TABLE IF NOT EXISTS cleanup_blobs (
    address VARCHAR(320) NOT NULL,
    blob_hash CHAR(64) NOT NULL,
    shard TINYINT UNSIGNED NOT NULL,
    PRIMARY KEY (address, blob_hash),
    KEY idx_cleanup_blobs_address (address)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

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
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS directory_aliases (
    alias VARCHAR(320) NOT NULL,
    account_email VARCHAR(320) NOT NULL,
    PRIMARY KEY (alias),
    KEY idx_directory_aliases_account (account_email)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
