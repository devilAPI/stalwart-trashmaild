use crate::blob::{self, BlobRef};
use crate::db;
use crate::state::AppState;
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

#[derive(Debug, Default)]
pub struct CleanupStats {
    pub due: usize,
    pub cleaned: usize,
    pub failed: usize,
    pub accounts_deleted: usize,
    pub blobs_purged: usize,
    pub queued_deleted: usize,
}

#[derive(Debug, Default)]
struct CleanupOutcome {
    accounts: usize,
    blobs: usize,
    queued: usize,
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
                accounts_deleted = stats.accounts_deleted,
                blobs_purged = stats.blobs_purged,
                queued_deleted = stats.queued_deleted,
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
        match cleanup_address(state, &row).await {
            Ok(outcome) => {
                stats.cleaned += 1;
                stats.accounts_deleted += outcome.accounts;
                stats.blobs_purged += outcome.blobs;
                stats.queued_deleted += outcome.queued;
                info!(
                    attempts = row.cleanup_attempts + 1,
                    accounts = outcome.accounts,
                    blobs = outcome.blobs,
                    queued = outcome.queued,
                    "expired address cleanup completed"
                );
            }
            Err(err) => {
                stats.failed += 1;
                let failed_attempt = row.cleanup_attempts.saturating_add(1);
                let retry_in_secs = state.cfg.retry_backoff_secs(failed_attempt);
                let next_attempt_at =
                    Utc::now().naive_utc() + ChronoDuration::seconds(retry_in_secs as i64);
                warn!(
                    attempt = failed_attempt,
                    retry_in_secs,
                    "cleanup failed; will retry"
                );
                if let Err(db_err) = db::mark_cleanup_failure(
                    &state.pool,
                    &row.address,
                    &err,
                    next_attempt_at,
                )
                .await
                {
                    error!(error = %db_err, "could not persist cleanup failure");
                }
            }
        }
    }

    Ok(stats)
}

async fn cleanup_address(state: &AppState, row: &db::DisposableAddress) -> Result<CleanupOutcome, String> {
    let mut outcome = CleanupOutcome::default();
    let mut blobs = db::cleanup_blob_hashes(&state.pool, &row.address)
        .await
        .map_err(|err| err.to_string())?;
    let mut mail_seen = row.mail_seen || !blobs.is_empty();
    if mail_seen != row.mail_seen {
        db::mark_mail_seen(&state.pool, &row.address)
            .await
            .map_err(|err| err.to_string())?;
    }

    // Remove queued recipients first. Queue blob references are persisted before changing
    // the queue so a later failure can still be retried and purged.
    outcome.queued = cleanup_queues(state, &row.address, &mut blobs).await?;
    if outcome.queued > 0 && !mail_seen {
        mail_seen = true;
        db::mark_mail_seen(&state.pool, &row.address)
            .await
            .map_err(|err| err.to_string())?;
    }

    let account_ids = state
        .jmap
        .matching_account_ids(&row.address)
        .await
        .map_err(|err| err.to_string())?;
    if !account_ids.is_empty() {
        mail_seen = true;
        db::mark_mail_seen(&state.pool, &row.address)
            .await
            .map_err(|err| err.to_string())?;
        for account_id in &account_ids {
            let captured = state
                .jmap
                .collect_blob_refs(account_id)
                .await
                .map_err(|err| err.to_string())?;
            blobs.extend(captured);
        }
        // Persist all references before destroying anything. If a later step fails, the
        // next run can finish the purge without needing the now-deleted account.
        db::insert_cleanup_blobs(&state.pool, &row.address, &blobs)
            .await
            .map_err(|err| err.to_string())?;
        let destroyed = state
            .jmap
            .destroy_accounts(&account_ids)
            .await
            .map_err(|err| err.to_string())?;
        outcome.accounts = destroyed.len();
        wait_for_account_absence(state, &row.address).await?;
        wait_for_destroy_tasks(state, &account_ids).await?;
    }

    // A hash can occur in several MIME parts. Purge and verify each hash only once.
    let mut unique = BTreeMap::new();
    for blob in blobs {
        unique.entry(blob.hash.clone()).or_insert(blob);
    }
    let blobs: Vec<BlobRef> = unique.into_values().collect();
    if blobs.is_empty() && account_ids.is_empty() && mail_seen {
        return Err(
            "cleanup metadata is missing; refusing to delete the address without blob verification"
                .to_string(),
        );
    }
    if !blobs.is_empty() {
        outcome.blobs = purge_blobs(state, &blobs).await?;
    }

    // Only after account absence and physical blob absence are verified may all traces
    // of the address be removed from our database.
    db::hard_delete_address(&state.pool, &row.address)
        .await
        .map_err(|err| err.to_string())?;
    Ok(outcome)
}

async fn wait_for_account_absence(state: &AppState, address: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = state
            .jmap
            .matching_account_ids(address)
            .await
            .map_err(|err| err.to_string())?;
        if remaining.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("Stalwart account is still present after destroy".to_string());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn wait_for_destroy_tasks(state: &AppState, account_ids: &[String]) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if !state
            .jmap
            .pending_destroy_tasks(account_ids)
            .await
            .map_err(|err| err.to_string())?
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("DestroyAccount task did not complete in time".to_string());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn wait_for_tasks(state: &AppState, task_ids: &[String]) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut pending = false;
        for task_id in task_ids {
            if state
                .jmap
                .task_is_pending(task_id)
                .await
                .map_err(|err| err.to_string())?
            {
                pending = true;
            }
        }
        if !pending {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("blob purge task did not complete in time".to_string());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn purge_blobs(state: &AppState, blobs: &[BlobRef]) -> Result<usize, String> {
    let mut shards = BTreeSet::new();
    for blob in blobs {
        if state
            .jmap
            .blob_exists(&blob.hash)
            .await
            .map_err(|err| err.to_string())?
        {
            shards.insert(blob.shard);
        }
    }
    let mut task_ids = Vec::new();
    for shard in shards {
        task_ids.push(
            state
                .jmap
                .schedule_blob_purge(shard)
                .await
                .map_err(|err| err.to_string())?,
        );
    }
    wait_for_tasks(state, &task_ids).await?;

    let deadline = Instant::now() + Duration::from_secs(state.cfg.cleanup_purge_timeout_secs);
    loop {
        let mut remaining = 0usize;
        for blob in blobs {
            if state
                .jmap
                .blob_exists(&blob.hash)
                .await
                .map_err(|err| err.to_string())?
            {
                remaining += 1;
            }
        }
        if remaining == 0 {
            return Ok(blobs.len());
        }
        if Instant::now() >= deadline {
            return Err(format!("{remaining} blob payload(s) are still present"));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Remove expired recipients from SMTP queue entries. Mixed-recipient messages are updated
/// so other recipients keep their mail; single-recipient trashmail messages are destroyed.
async fn cleanup_queues(
    state: &AppState,
    address: &str,
    blobs: &mut Vec<BlobRef>,
) -> Result<usize, String> {
    let messages = state
        .jmap
        .queued_messages_for_address(address)
        .await
        .map_err(|err| err.to_string())?;
    let mut cleaned = 0usize;
    for message in messages {
        let recipients = message
            .get("recipients")
            .and_then(|value| value.as_object())
            .cloned()
            .unwrap_or_default();
        let mut kept = Map::new();
        let mut matches = false;
        for (recipient, value) in recipients {
            if recipient.eq_ignore_ascii_case(address) {
                matches = true;
            } else {
                kept.insert(recipient, value);
            }
        }
        if !matches {
            continue;
        }

        let id = message
            .get("id")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "queued message has no id".to_string())?;
        let blob_id = message
            .get("blobId")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "queued message has no blob id".to_string())?;
        let reference = blob::blob_ref(blob_id).map_err(|err| err.to_string())?;
        db::insert_cleanup_blobs(&state.pool, address, &[reference.clone()])
            .await
            .map_err(|err| err.to_string())?;
        blobs.push(reference);

        if kept.is_empty() {
            state
                .jmap
                .destroy_queued_message(id)
                .await
                .map_err(|err| err.to_string())?;
        } else {
            state
                .jmap
                .update_queued_recipients(id, Value::Object(kept))
                .await
                .map_err(|err| err.to_string())?;
        }
        cleaned += 1;
    }
    Ok(cleaned)
}
