use crate::config::Config;
use crate::db::{self, DisposableAddress};
use crate::error::AppError;
use crate::jmap::JmapError;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{NaiveDateTime, SecondsFormat, Utc};
use rand::distributions::{Alphanumeric, DistString};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{error, info};

const RANDOM_LOCAL_LEN: usize = 16;

#[derive(Debug, Deserialize)]
struct GenerateRequest {
    #[serde(default)]
    ttl_minutes: Option<i64>,
    /// One of the configured domains; defaults to the configured default domain.
    #[serde(default)]
    domain: Option<String>,
    /// Optional user-chosen prefix (local part). Empty/omitted = random prefix.
    #[serde(default)]
    prefix: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AddressResponse {
    address: String,
    local_part: String,
    domain: String,
    created_at: String,
    expires_at: String,
    expires_in_seconds: i64,
    ttl_minutes: i64,
    active: bool,
    state: &'static str,
}

#[derive(Debug, Serialize)]
pub struct UiConfigResponse {
    domains: Vec<String>,
    default_domain: String,
    ttl: UiTtl,
    prefix: UiPrefix,
}

#[derive(Debug, Serialize)]
pub struct UiTtl {
    min_minutes: i64,
    max_minutes: i64,
    step_minutes: i64,
    default_minutes: i64,
    allow_custom: bool,
    options: Vec<i64>,
}

#[derive(Debug, Serialize)]
pub struct UiPrefix {
    allow_custom: bool,
    min_length: usize,
    max_length: usize,
}

pub async fn ui_index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("../ui/index.html"),
    )
        .into_response()
}

/// Public (non-secret) UI settings. Protected by the same Basic Auth as the UI page.
pub async fn ui_config(State(state): State<AppState>) -> Json<UiConfigResponse> {
    let cfg = &state.cfg;
    Json(UiConfigResponse {
        domains: cfg.domains.clone(),
        default_domain: cfg.default_domain.clone(),
        ttl: UiTtl {
            min_minutes: cfg.ttl.min_minutes,
            max_minutes: cfg.ttl.max_minutes,
            step_minutes: cfg.ttl.step_minutes,
            default_minutes: cfg.ttl.default_minutes,
            allow_custom: cfg.ttl.allow_custom,
            options: cfg.ttl.options(),
        },
        prefix: UiPrefix {
            allow_custom: cfg.prefix.allow_custom,
            min_length: cfg.prefix.min_length,
            max_length: cfg.prefix.max_length,
        },
    })
}

pub async fn health(State(state): State<AppState>) -> Response {
    match sqlx::query_scalar::<_, i64>("SELECT 1").fetch_one(&state.pool).await {
        Ok(_) => (StatusCode::OK, Json(json!({ "status": "ok" }))).into_response(),
        Err(err) => {
            error!(error = %err, "health check: database unavailable");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "degraded", "database": "unavailable" })),
            )
                .into_response()
        }
    }
}

pub async fn generate_address(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Response, AppError> {
    let req: GenerateRequest = if body.iter().all(|b| b.is_ascii_whitespace()) {
        GenerateRequest { ttl_minutes: None, domain: None, prefix: None }
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| AppError::bad_request(format!("invalid JSON body: {e}")))?
    };

    let cfg = &state.cfg;
    let ttl_minutes = req.ttl_minutes.unwrap_or(cfg.ttl.default_minutes);
    cfg.ttl.validate(ttl_minutes).map_err(AppError::bad_request)?;

    let domain = req
        .domain
        .unwrap_or_else(|| cfg.default_domain.clone())
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if !cfg.domains.iter().any(|d| d == &domain) {
        return Err(AppError::bad_request(format!(
            "domain is not configured; available domains: {}",
            cfg.domains.join(", ")
        )));
    }

    let active = db::count_active(&state.pool).await?;
    if active >= cfg.max_active_addresses {
        return Err(AppError::service_unavailable(
            "capacity_exceeded",
            "maximum number of active addresses reached, please try again later",
        ));
    }

    // --- User-chosen prefix ---
    if let Some(raw) = req.prefix.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        if !cfg.prefix.allow_custom {
            return Err(AppError::bad_request("custom prefixes are disabled by the administrator"));
        }
        let local_part = cfg.validate_prefix(raw).map_err(AppError::bad_request)?;
        let address = format!("{local_part}@{domain}");
        return match db::insert_address(&state.pool, &address, &local_part, &domain, ttl_minutes).await {
            Ok(row) => {
                info!(address = %row.address, ttl_minutes, custom_prefix = true, "generated disposable address");
                Ok((StatusCode::CREATED, Json(address_response(&row))).into_response())
            }
            Err(err) if is_unique_violation(&err) => Err(AppError::conflict(
                "prefix_taken",
                "this prefix is already in use for the selected domain, please choose another one",
            )),
            Err(err) => Err(err.into()),
        };
    }

    // --- Random prefix: 16 characters from [a-z0-9] => 36^16 (~2^82.7) possibilities ---
    let mut last_err = None;
    for _ in 0..6 {
        let local_part = Alphanumeric
            .sample_string(&mut rand::thread_rng(), RANDOM_LOCAL_LEN)
            .to_ascii_lowercase();
        let address = format!("{local_part}@{domain}");
        match db::insert_address(&state.pool, &address, &local_part, &domain, ttl_minutes).await {
            Ok(row) => {
                info!(address = %row.address, ttl_minutes, custom_prefix = false, "generated disposable address");
                return Ok((StatusCode::CREATED, Json(address_response(&row))).into_response());
            }
            Err(err) if is_unique_violation(&err) => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err.into()),
        }
    }
    error!(error = ?last_err, "could not generate unique local part after retries");
    Err(AppError::internal("could not generate a unique address"))
}

pub async fn get_address(
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> Result<Json<AddressResponse>, AppError> {
    let address = normalize_address(&state.cfg, &address)?;
    let row = db::find_address(&state.pool, &address)
        .await?
        .ok_or_else(|| AppError::not_found("address not found"))?;
    Ok(Json(address_response(&row)))
}

pub async fn list_messages(
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> Result<Response, AppError> {
    let address = normalize_address(&state.cfg, &address)?;
    let row = load_active(&state, &address).await?;
    let listing = state
        .jmap
        .list_messages(&row.address)
        .await
        .map_err(|err| jmap_error("list messages", &row.address, err))?;
    let body = json!({
        "address": row.address,
        "expires_at": fmt_ts(row.expires_at),
        "account_provisioned": listing.account_provisioned,
        "messages": listing.messages,
    });
    Ok(Json(body).into_response())
}

pub async fn get_message(
    State(state): State<AppState>,
    Path((address, message_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let address = normalize_address(&state.cfg, &address)?;
    if message_id.is_empty()
        || message_id.len() > 128
        || !message_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(AppError::bad_request("invalid message id"));
    }
    let row = load_active(&state, &address).await?;
    let message = state
        .jmap
        .get_message(&row.address, &message_id)
        .await
        .map_err(|err| jmap_error("get message", &row.address, err))?
        .ok_or_else(|| AppError::not_found("message not found"))?;
    Ok(Json(message).into_response())
}

pub async fn fallback() -> AppError {
    AppError::not_found("route not found")
}

async fn load_active(state: &AppState, address: &str) -> Result<DisposableAddress, AppError> {
    let row = db::find_address(&state.pool, address)
        .await?
        .ok_or_else(|| AppError::not_found("address not found"))?;
    if row.cleaned_up {
        return Err(AppError::gone(
            "address_cleaned_up",
            "address has expired and has already been deleted",
        ));
    }
    if row.expired {
        return Err(AppError::gone(
            "address_expired",
            "address has expired and is being deleted",
        ));
    }
    Ok(row)
}

fn normalize_address(cfg: &Config, raw: &str) -> Result<String, AppError> {
    let normalized = raw.trim().to_ascii_lowercase();
    let Some((local, domain)) = normalized.rsplit_once('@') else {
        return Err(AppError::bad_request("invalid address"));
    };
    let valid_local = !local.is_empty()
        && local.len() <= 64
        && local
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_'));
    if !valid_local || !cfg.domains.iter().any(|d| d == domain) {
        return Err(AppError::bad_request("invalid address"));
    }
    Ok(normalized)
}

fn address_response(row: &DisposableAddress) -> AddressResponse {
    let remaining = (row.expires_at - Utc::now().naive_utc()).num_seconds().max(0);
    let ttl_minutes = (row.expires_at - row.created_at).num_minutes().max(1);
    let state = if row.cleaned_up {
        "cleaned_up"
    } else if row.expired {
        "expired"
    } else {
        "active"
    };
    AddressResponse {
        address: row.address.clone(),
        local_part: row.local_part.clone(),
        domain: row.domain.clone(),
        created_at: fmt_ts(row.created_at),
        expires_at: fmt_ts(row.expires_at),
        expires_in_seconds: remaining,
        ttl_minutes,
        active: state == "active",
        state,
    }
}

fn fmt_ts(dt: NaiveDateTime) -> String {
    dt.and_utc().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Database(db_err) => db_err.is_unique_violation(),
        _ => false,
    }
}

fn jmap_error(operation: &str, address: &str, err: JmapError) -> AppError {
    error!(operation, address, error = %err, "Stalwart JMAP call failed");
    AppError::bad_gateway("mail backend is currently unavailable")
}
