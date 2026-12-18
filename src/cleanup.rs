use crate::db;
use crate::state::AppState;
use chrono::{Duration as ChronoDuration, Utc};
use std::time::Duration;
use tracing::{error, info, warn};

#[derive(Debug, Default)]
pub struct CleanupStats {
    pub due: usize,
    pub cleaned: usize,
    pub failed: usize,
    pub account_deleted: usize,
}

/// Runs the cleanup job immediately and then every `CLEANUP_INTERVAL_SECS` seconds.
pub async fn cleanup_loop(state: AppState) {
    let interval_secs = state.cfg.cleanup_interval_secs.max(1);
    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    info!(
        interval_secs,
        batch_size = state.cfg.cleanup_batch_size,
        retry_base_secs = state.cfg.cleanup_retry_base_secs,
        retry_max_secs = state.cfg.cleanup_retry_max_secs,
        "cleanup job started"
    );

    loop {
        ticker.tick().await;
        match run_once(&state).await {
            Ok(stats) if stats.due > 0 => info!(
                due = stats.due,
                cleaned = stats.cleaned,
                failed = stats.failed,
                accounts_deleted = stats.account_deleted,
                "cleanup run finished"
            ),
            Ok(_) => {}
            Err(err) => error!(error = %err, "cleanup run failed (database unavailable?)"),
        }
    }
}

/// One cleanup pass over all due addresses (bounded by `CLEANUP_BATCH_SIZE`).
pub async fn run_once(state: &AppState) -> Result<CleanupStats, sqlx::Error> {
    let due = db::due_for_cleanup(&state.pool, state.cfg.cleanup_batch_size).await?;
    let mut stats = CleanupStats {
        due: due.len(),
        ..Default::default()
    };

    for row in due {
        match state.jmap.delete_account_if_exists(&row.address).await {
            Ok(account_id) => {
                if let Err(err) = db::mark_cleaned(&state.pool, &row.address, account_id.as_deref()).await {
                    // The Stalwart account is gone; the row stays due and the next run will
                    // simply find no account and mark it cleaned (idempotent retry).
                    error!(
                        address = %row.address,
                        error = %err,
                        "account deleted in Stalwart but database update failed; will retry"
                    );
                    stats.failed += 1;
                    continue;
                }
                stats.cleaned += 1;
                if account_id.is_some() {
                    stats.account_deleted += 1;
                }
                info!(
                    address = %row.address,
                    local_part = %row.local_part,
                    stalwart_account_id = ?account_id,
                    attempts = row.cleanup_attempts + 1,
                    "expired address cleaned up"
                );
            }
            Err(err) => {
                stats.failed += 1;
                let failed_attempt = row.cleanup_attempts.saturating_add(1);
                let retry_in_secs = state.cfg.retry_backoff_secs(failed_attempt);
                let next_attempt_at =
                    Utc::now().naive_utc() + ChronoDuration::seconds(retry_in_secs as i64);
                warn!(
                    address = %row.address,
                    attempt = failed_attempt,
                    retry_in_secs,
                    error = %err,
                    "cleanup failed, scheduling retry"
                );
                if let Err(db_err) = db::mark_cleanup_failure(
                    &state.pool,
                    &row.address,
                    &err.to_string(),
                    next_attempt_at,
                )
                .await
                {
                    error!(
                        address = %row.address,
                        error = %db_err,
                        "could not persist cleanup failure"
                    );
                }
            }
        }
    }

    Ok(stats)
}
