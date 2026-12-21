use crate::blob::{self, BlobRef};
use crate::config::Config;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST};
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

const USING_MGMT: &[&str] = &["urn:ietf:params:jmap:core", "urn:stalwart:jmap"];
const USING_MAIL: &[&str] = &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"];

#[derive(Debug, thiserror::Error)]
pub enum JmapError {
    #[error("JMAP transport error: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("JMAP protocol error: {0}")]
    Protocol(String),
}

type JmapResult<T> = Result<T, JmapError>;

#[derive(Debug)]
pub struct JmapClient {
    http: Client,
    base_url: String,
    host_header: Option<String>,
    auth_header: String,
    own_account_id: RwLock<Option<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttachmentInfo {
    pub name: Option<String>,
    pub mime_type: Option<String>,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MailSummary {
    pub id: String,
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub subject: String,
    pub preview: String,
    pub received_at: Option<String>,
    pub sent_at: Option<String>,
    pub size: u64,
    pub has_attachment: bool,
    pub attachments: Vec<AttachmentInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MailDetail {
    pub id: String,
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub preview: String,
    pub received_at: Option<String>,
    pub sent_at: Option<String>,
    pub size: u64,
    pub has_attachment: bool,
    pub attachments: Vec<AttachmentInfo>,
    pub text: Option<String>,
    pub html: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MailListing {
    pub account_provisioned: bool,
    pub messages: Vec<MailSummary>,
}

impl JmapClient {
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(5))
            .user_agent(concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")))
            .danger_accept_invalid_certs(cfg.stalwart_tls_insecure)
            .build()?;
        let auth_header = format!(
            "Basic {}",
            BASE64.encode(format!("{}:{}", cfg.stalwart_user, cfg.stalwart_password))
        );
        let raw = cfg.stalwart_url.trim_end_matches('/');
        let base_url = raw.strip_suffix("/jmap").unwrap_or(raw).to_string();
        Ok(Self {
            http,
            base_url,
            host_header: cfg.stalwart_host_header.clone(),
            auth_header,
            own_account_id: RwLock::new(None),
        })
    }

    fn with_headers(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let rb = rb
            .header(AUTHORIZATION, &self.auth_header)
            .header(ACCEPT, "application/json");
        match &self.host_header {
            Some(host) => rb.header(HOST, host),
            None => rb,
        }
    }

    async fn call(&self, using: &[&str], method_calls: Value) -> JmapResult<Vec<Value>> {
        let url = format!("{}/jmap/", self.base_url);
        let body = json!({ "using": using, "methodCalls": method_calls });
        let resp = self
            .with_headers(self.http.post(&url).header(CONTENT_TYPE, "application/json"))
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(JmapError::Protocol(format!(
                "HTTP {} from Stalwart: {}",
                status,
                truncate_for_error(&text)
            )));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| JmapError::Protocol(format!("invalid JSON from Stalwart: {e}")))?;
        let responses = value
            .get("methodResponses")
            .and_then(|v| v.as_array())
            .cloned()
            .ok_or_else(|| {
                JmapError::Protocol(format!(
                    "missing methodResponses in Stalwart reply: {}",
                    truncate_for_error(&text)
                ))
            })?;
        Ok(responses)
    }

    fn method_result(&self, response: &Value, expected: &str) -> JmapResult<Value> {
        let name = response.get(0).and_then(|v| v.as_str()).unwrap_or("");
        let data = response.get(1).cloned().unwrap_or(Value::Null);
        if name == "error" {
            let kind = data.get("type").and_then(|v| v.as_str()).unwrap_or("unknown");
            let desc = data
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("no description");
            return Err(JmapError::Protocol(format!(
                "{expected} failed ({kind}): {desc}"
            )));
        }
        if name != expected {
            return Err(JmapError::Protocol(format!(
                "unexpected JMAP method response '{name}', expected '{expected}'"
            )));
        }
        Ok(data)
    }

    /// JMAP account id of the service account itself (used as request-level accountId for
    /// management calls; access to other accounts is granted by the `impersonate` permission).
    async fn own_account_id(&self) -> JmapResult<String> {
        if let Some(id) = self.own_account_id.read().await.clone() {
            return Ok(id);
        }
        let url = format!("{}/jmap/session", self.base_url);
        let resp = self.with_headers(self.http.get(&url)).send().await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(JmapError::Protocol(format!(
                "session request failed with HTTP {status}: {}",
                truncate_for_error(&text)
            )));
        }
        let session: Value = serde_json::from_str(&text)
            .map_err(|e| JmapError::Protocol(format!("invalid session JSON: {e}")))?;

        let id = session
            .get("primaryAccounts")
            .and_then(|v| v.get("urn:ietf:params:jmap:mail"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                let accounts = session.get("accounts")?.as_object()?;
                let username = session.get("username").and_then(|v| v.as_str());
                accounts
                    .iter()
                    .find(|(_, a)| a.get("isPersonal").and_then(|v| v.as_bool()) == Some(true))
                    .or_else(|| {
                        username.and_then(|u| {
                            accounts
                                .iter()
                                .find(|(_, a)| a.get("name").and_then(|v| v.as_str()) == Some(u))
                        })
                    })
                    .or_else(|| accounts.iter().next())
                    .map(|(k, _)| k.clone())
            })
            .ok_or_else(|| {
                JmapError::Protocol(format!(
                    "Stalwart session for the service account exposes no account: {}",
                    truncate_for_error(&text)
                ))
            })?;

        *self.own_account_id.write().await = Some(id.clone());
        Ok(id)
    }

    /// Find the Stalwart account(s) whose primary address matches `address` exactly.
    /// Account/query filters by local part; the exact address is verified via Account/get,
    /// so identical prefixes on different trashmail domains are handled correctly.
    pub async fn matching_account_ids(&self, address: &str) -> JmapResult<Vec<String>> {
        let Some((local_part, _)) = address.rsplit_once('@') else {
            return Ok(Vec::new());
        };
        let own = self.own_account_id().await?;
        let responses = self
            .call(
                USING_MGMT,
                json!([[
                    "x:Account/query",
                    {
                        "accountId": own,
                        "filter": { "name": local_part },
                        "limit": 50
                    },
                    "q0"
                ]]),
            )
            .await?;
        let data = self.method_result(&responses[0], "x:Account/query")?;
        let ids: Vec<String> = data
            .get("ids")
            .and_then(|v| v.as_array())
            .map(|ids| {
                ids.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let get_responses = self
            .call(
                USING_MGMT,
                json!([["x:Account/get", { "accountId": own, "ids": ids }, "g0"]]),
            )
            .await?;
        let get_data = self.method_result(&get_responses[0], "x:Account/get")?;
        let matches = get_data
            .get("list")
            .and_then(|v| v.as_array())
            .map(|accounts| {
                accounts
                    .iter()
                    .filter(|account| {
                        account
                            .get("emailAddress")
                            .and_then(|v| v.as_str())
                            .is_some_and(|email| email.eq_ignore_ascii_case(address))
                    })
                    .filter_map(|account| account.get("id").and_then(|v| v.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Ok(matches)
    }

    /// Resolve the JMAP account id for a disposable address. Returns None while no mail has
    /// ever been provisioned for it (Stalwart creates the local account on first delivery).
    pub async fn find_account_id(&self, address: &str) -> JmapResult<Option<String>> {
        Ok(self.matching_account_ids(address).await?.into_iter().next())
    }

    /// Destroy the supplied Stalwart accounts and return the destroyed ids.
    pub async fn destroy_accounts(&self, account_ids: &[String]) -> JmapResult<Vec<String>> {
        if account_ids.is_empty() {
            return Ok(Vec::new());
        }
        let own = self.own_account_id().await?;
        let responses = self
            .call(
                USING_MGMT,
                json!([[
                    "x:Account/set",
                    { "accountId": own, "destroy": account_ids },
                    "s0"
                ]]),
            )
            .await?;
        let data = self.method_result(&responses[0], "x:Account/set")?;
        if let Some(not_destroyed) = data.get("notDestroyed").and_then(|v| v.as_object()) {
            if !not_destroyed.is_empty() {
                return Err(JmapError::Protocol(format!(
                    "x:Account/set notDestroyed: {}",
                    truncate_for_error(
                        &serde_json::to_string(not_destroyed).unwrap_or_default()
                    )
                )));
            }
        }
        let destroyed: Vec<String> = data
            .get("destroyed")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if destroyed.is_empty() {
            return Err(JmapError::Protocol(
                "x:Account/set destroy returned no destroyed ids".to_string(),
            ));
        }
        Ok(destroyed)
    }

    /// Collect every message blob reference in an account before it is destroyed.
    /// Pagination is explicit so a large mailbox cannot be silently truncated.
    pub async fn collect_blob_refs(&self, account_id: &str) -> JmapResult<Vec<BlobRef>> {
        const PAGE_SIZE: usize = 100;
        let mut offset = 0usize;
        let mut email_ids = BTreeSet::new();
        let mut blob_ids = BTreeSet::new();

        loop {
            let query = self
                .call(
                    USING_MAIL,
                    json!([[
                        "Email/query",
                        {
                            "accountId": account_id,
                            "position": offset,
                            "limit": PAGE_SIZE,
                            "calculateTotal": true,
                            "sort": [{ "property": "receivedAt", "isAscending": false }]
                        },
                        "q0"
                    ]]),
                )
                .await?;
            let data = self.method_result(&query[0], "Email/query")?;
            let ids: Vec<String> = data
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                break;
            }
            let new_ids: Vec<String> = ids
                .iter()
                .filter(|id| !email_ids.contains(*id))
                .cloned()
                .collect();
            if new_ids.is_empty() {
                return Err(JmapError::Protocol(
                    "Email/query pagination did not advance".to_string(),
                ));
            }
            for id in &new_ids {
                email_ids.insert(id.clone());
            }

            let get = self
                .call(
                    USING_MAIL,
                    json!([[
                        "Email/get",
                        {
                            "accountId": account_id,
                            "ids": new_ids,
                            "properties": [
                                "id", "textBody", "htmlBody", "attachments", "bodyStructure"
                            ],
                            "bodyProperties": ["partId", "blobId", "size", "name", "type"]
                        },
                        "g0"
                    ]]),
                )
                .await?;
            let get_data = self.method_result(&get[0], "Email/get")?;
            for email in get_data
                .get("list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                blob::collect_blob_ids(&email, &mut blob_ids);
            }

            offset += ids.len();
            let total = data.get("total").and_then(|v| v.as_u64()).map(|v| v as usize);
            if ids.len() < PAGE_SIZE && total.map_or(true, |total| offset >= total) {
                break;
            }
            if total.is_some_and(|total| offset >= total) {
                break;
            }
        }

        let mut refs = BTreeMap::new();
        for blob_id in blob_ids {
            let reference = blob::blob_ref(&blob_id)
                .map_err(|err| JmapError::Protocol(format!("invalid BlobId: {err}")))?;
            refs.entry(reference.hash.clone()).or_insert(reference);
        }
        Ok(refs.into_values().collect())
    }

    /// Schedule Stalwart's supported blob maintenance for one hash shard.
    pub async fn schedule_blob_purge(&self, shard: u8) -> JmapResult<String> {
        let own = self.own_account_id().await?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let client_id = format!("purge-{shard}-{nonce}");
        let task = json!({
            "@type": "StoreMaintenance",
            "maintenanceType": "purgeBlob",
            "shardIndex": shard as u64
        });
        let responses = self
            .call(
                USING_MGMT,
                json!([[
                    "x:Task/set",
                    { "accountId": own, "create": { &client_id: task } },
                    "t0"
                ]]),
            )
            .await?;
        let data = self.method_result(&responses[0], "x:Task/set")?;
        if let Some(not_created) = data.get("notCreated").and_then(|v| v.as_object()) {
            if !not_created.is_empty() {
                return Err(JmapError::Protocol(format!(
                    "x:Task/set notCreated: {}",
                    truncate_for_error(
                        &serde_json::to_string(not_created).unwrap_or_default()
                    )
                )));
            }
        }
        data.get("created")
            .and_then(|v| v.get(&client_id))
            .and_then(|v| v.get("id"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| JmapError::Protocol("purge task was not created".to_string()))
    }

    /// Check payload existence independently of account/document links.
    pub async fn blob_exists(&self, hash_hex: &str) -> JmapResult<bool> {
        let own = self.own_account_id().await?;
        let blob_id = blob::superuser_blob_id(hash_hex)
            .map_err(|err| JmapError::Protocol(format!("invalid blob hash: {err}")))?;
        let responses = self
            .call(
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:blob"],
                json!([[
                    "Blob/get",
                    { "accountId": own, "ids": [blob_id], "properties": ["id", "size"] },
                    "b0"
                ]]),
            )
            .await?;
        let data = self.method_result(&responses[0], "Blob/get")?;
        if data
            .get("list")
            .and_then(|v| v.as_array())
            .is_some_and(|items| !items.is_empty())
        {
            return Ok(true);
        }
        Ok(false)
    }

    /// Return true while a task is pending/retrying/stalled, false when it completed and was
    /// removed, and an error when it failed.
    pub async fn task_is_pending(&self, task_id: &str) -> JmapResult<bool> {
        let own = self.own_account_id().await?;
        let responses = self
            .call(
                USING_MGMT,
                json!([["x:Task/get", { "accountId": own, "ids": [task_id] }, "g0"]]),
            )
            .await?;
        let data = self.method_result(&responses[0], "x:Task/get")?;
        if data
            .get("notFound")
            .and_then(|v| v.as_array())
            .is_some_and(|items| items.iter().any(|v| v.as_str() == Some(task_id)))
        {
            return Ok(false);
        }
        let task = data
            .get("list")
            .and_then(|v| v.as_array())
            .and_then(|items| items.first())
            .ok_or_else(|| JmapError::Protocol("task response did not contain the task".to_string()))?;
        let status = task
            .get("status")
            .and_then(|value| value.get("@type"))
            .and_then(|value| value.as_str())
            .unwrap_or("Pending");
        match status {
            "Failed" => Err(JmapError::Protocol(format!(
                "task {task_id} failed: {}",
                task.get("status")
                    .and_then(|value| value.get("failureReason"))
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown reason")
            ))),
            "Pending" | "Retry" | "Stalled" => Ok(true),
            other => Err(JmapError::Protocol(format!("unknown task status {other}"))),
        }
    }

    /// Check whether any DestroyAccount task for the supplied accounts is still pending.
    pub async fn pending_destroy_tasks(&self, account_ids: &[String]) -> JmapResult<bool> {
        let own = self.own_account_id().await?;
        let mut targets = BTreeSet::new();
        for id in account_ids {
            targets.insert(
                blob::decode_id(id)
                    .map_err(|err| JmapError::Protocol(format!("invalid account id: {err}")))?,
            );
        }
        let query = self
            .call(
                USING_MGMT,
                json!([[
                    "x:Task/query",
                    {
                        "accountId": own,
                        "filter": { "@type": "DestroyAccount" },
                        "limit": 1000
                    },
                    "q0"
                ]]),
            )
            .await?;
        let data = self.method_result(&query[0], "x:Task/query")?;
        let ids: Vec<String> = data
            .get("ids")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if ids.is_empty() {
            return Ok(false);
        }
        if ids.len() >= 1000 {
            return Err(JmapError::Protocol(
                "too many DestroyAccount tasks to verify safely".to_string(),
            ));
        }
        let get = self
            .call(
                USING_MGMT,
                json!([["x:Task/get", { "accountId": own, "ids": ids }, "g0"]]),
            )
            .await?;
        let get_data = self.method_result(&get[0], "x:Task/get")?;
        for task in get_data
            .get("list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let task_account = task
                .get("accountId")
                .and_then(task_account_id)
                .ok_or_else(|| JmapError::Protocol("task has no readable accountId".to_string()))?;
            if !targets.contains(&task_account) {
                continue;
            }
            let status = task
                .get("status")
                .and_then(|value| value.get("@type"))
                .and_then(|value| value.as_str())
                .unwrap_or("Pending");
            if status == "Failed" {
                return Err(JmapError::Protocol("DestroyAccount task failed".to_string()));
            }
            if matches!(status, "Pending" | "Retry" | "Stalled") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Find queued messages that have the supplied recipient. The recipient map is checked
    /// again by the caller before anything is changed.
    pub async fn queued_messages_for_address(&self, address: &str) -> JmapResult<Vec<Value>> {
        const PAGE_SIZE: usize = 1000;
        let own = self.own_account_id().await?;
        let mut offset = 0usize;
        let mut seen = BTreeSet::new();
        let mut messages = Vec::new();
        loop {
            let query = self
                .call(
                    USING_MGMT,
                    json!([[
                        "x:QueuedMessage/query",
                        {
                            "accountId": own,
                            "filter": { "to": address },
                            "position": offset,
                            "limit": PAGE_SIZE
                        },
                        "q0"
                    ]]),
                )
                .await?;
            let data = self.method_result(&query[0], "x:QueuedMessage/query")?;
            let ids: Vec<String> = data
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                break;
            }
            let new_ids: Vec<String> = ids
                .iter()
                .filter(|id| !seen.contains(*id))
                .cloned()
                .collect();
            if new_ids.is_empty() {
                return Err(JmapError::Protocol(
                    "QueuedMessage/query pagination did not advance".to_string(),
                ));
            }
            for id in &new_ids {
                seen.insert(id.clone());
            }
            let get = self
                .call(
                    USING_MGMT,
                    json!([[
                        "x:QueuedMessage/get",
                        { "accountId": own, "ids": new_ids },
                        "g0"
                    ]]),
                )
                .await?;
            let get_data = self.method_result(&get[0], "x:QueuedMessage/get")?;
            messages.extend(
                get_data
                    .get("list")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default(),
            );
            offset += ids.len();
            if ids.len() < PAGE_SIZE {
                break;
            }
        }
        Ok(messages)
    }

    /// Remove selected recipients from a queued message while preserving all other recipients.
    pub async fn update_queued_recipients(&self, id: &str, recipients: Value) -> JmapResult<()> {
        let own = self.own_account_id().await?;
        let mut update = serde_json::Map::new();
        update.insert(id.to_string(), json!({ "recipients": recipients }));
        let responses = self
            .call(
                USING_MGMT,
                json!([[
                    "x:QueuedMessage/set",
                    { "accountId": own, "update": Value::Object(update) },
                    "u0"
                ]]),
            )
            .await?;
        let data = self.method_result(&responses[0], "x:QueuedMessage/set")?;
        if data
            .get("notUpdated")
            .and_then(|v| v.as_object())
            .is_some_and(|items| !items.is_empty())
        {
            return Err(JmapError::Protocol(
                "could not update queued message recipients".to_string(),
            ));
        }
        Ok(())
    }

    pub async fn destroy_queued_message(&self, id: &str) -> JmapResult<()> {
        let own = self.own_account_id().await?;
        let responses = self
            .call(
                USING_MGMT,
                json!([[
                    "x:QueuedMessage/set",
                    { "accountId": own, "destroy": [id] },
                    "d0"
                ]]),
            )
            .await?;
        let data = self.method_result(&responses[0], "x:QueuedMessage/set")?;
        if data
            .get("notDestroyed")
            .and_then(|v| v.as_object())
            .is_some_and(|items| !items.is_empty())
        {
            return Err(JmapError::Protocol(
                "could not destroy queued message".to_string(),
            ));
        }
        Ok(())
    }

    /// List newest messages for the web UI.
    pub async fn list_messages(&self, address: &str) -> JmapResult<MailListing> {
        let Some(account_id) = self.find_account_id(address).await? else {
            return Ok(MailListing {
                account_provisioned: false,
                messages: Vec::new(),
            });
        };

        let query = self
            .call(
                USING_MAIL,
                json!([[
                    "Email/query",
                    {
                        "accountId": account_id,
                        "sort": [{ "property": "receivedAt", "isAscending": false }],
                        "limit": 100
                    },
                    "q0"
                ]]),
            )
            .await?;
        let query_data = match self.method_result(&query[0], "Email/query") {
            Ok(data) => data,
            Err(JmapError::Protocol(msg)) if msg.contains("accountNotFound") => {
                return Ok(MailListing {
                    account_provisioned: false,
                    messages: Vec::new(),
                });
            }
            Err(err) => return Err(err),
        };
        let ids: Vec<String> = query_data
            .get("ids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if ids.is_empty() {
            return Ok(MailListing {
                account_provisioned: true,
                messages: Vec::new(),
            });
        }

        let get = self
            .call(
                USING_MAIL,
                json!([[
                    "Email/get",
                    {
                        "accountId": account_id,
                        "ids": ids,
                        "properties": [
                            "id", "from", "to", "subject", "preview", "receivedAt", "sentAt",
                            "size", "hasAttachment", "attachments"
                        ]
                    },
                    "g0"
                ]]),
            )
            .await?;
        let get_data = self.method_result(&get[0], "Email/get")?;
        let mut messages = Vec::new();
        for email in get_data
            .get("list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            messages.push(MailSummary {
                id: string_field(&email, "id"),
                from: address_list(email.get("from")),
                to: address_list(email.get("to")),
                subject: string_field(&email, "subject"),
                preview: string_field(&email, "preview"),
                received_at: optional_string(&email, "receivedAt"),
                sent_at: optional_string(&email, "sentAt"),
                size: email.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                has_attachment: email
                    .get("hasAttachment")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                attachments: attachment_list(email.get("attachments")),
            });
        }
        Ok(MailListing {
            account_provisioned: true,
            messages,
        })
    }

    /// Fetch a single message including sanitized HTML body and plain-text body.
    pub async fn get_message(&self, address: &str, message_id: &str) -> JmapResult<Option<MailDetail>> {
        let Some(account_id) = self.find_account_id(address).await? else {
            return Ok(None);
        };
        let get = self
            .call(
                USING_MAIL,
                json!([[
                    "Email/get",
                    {
                        "accountId": account_id,
                        "ids": [message_id],
                        "properties": [
                            "id", "from", "to", "cc", "subject", "preview", "receivedAt",
                            "sentAt", "size", "hasAttachment", "attachments", "textBody",
                            "htmlBody", "bodyValues"
                        ],
                        "bodyProperties": [
                            "partId", "blobId", "size", "name", "type", "charset",
                            "disposition", "cid"
                        ],
                        "fetchTextBodyValues": true,
                        "fetchHTMLBodyValues": true,
                        "maxBodyValueBytes": 262144
                    },
                    "g0"
                ]]),
            )
            .await?;
        let get_data = match self.method_result(&get[0], "Email/get") {
            Ok(data) => data,
            Err(JmapError::Protocol(msg)) if msg.contains("accountNotFound") => return Ok(None),
            Err(err) => return Err(err),
        };
        let Some(email) = get_data
            .get("list")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .cloned()
        else {
            return Ok(None);
        };

        let text = body_value(&email, "textBody");
        let raw_html = body_value(&email, "htmlBody");
        // Some plain-text mails carry a synthetic htmlBody without any tags; keep them as
        // text so the UI preserves line breaks.
        let html = raw_html
            .as_deref()
            .filter(|s| s.contains('<'))
            .map(sanitize_html)
            .filter(|s| !s.is_empty());

        Ok(Some(MailDetail {
            id: string_field(&email, "id"),
            from: address_list(email.get("from")),
            to: address_list(email.get("to")),
            cc: address_list(email.get("cc")),
            subject: string_field(&email, "subject"),
            preview: string_field(&email, "preview"),
            received_at: optional_string(&email, "receivedAt"),
            sent_at: optional_string(&email, "sentAt"),
            size: email.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
            has_attachment: email
                .get("hasAttachment")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            attachments: attachment_list(email.get("attachments")),
            text,
            html,
        }))
    }
}

fn string_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn optional_string(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(str::to_string)
}

fn address_list(v: Option<&Value>) -> Vec<String> {
    let Some(items) = v.and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let email = item.get("email")?.as_str()?.trim();
            if email.is_empty() {
                return None;
            }
            let name = item
                .get("name")
                .and_then(|n| n.as_str())
                .map(str::trim)
                .filter(|n| !n.is_empty());
            Some(match name {
                Some(name) => format!("{name} <{email}>"),
                None => email.to_string(),
            })
        })
        .collect()
}

fn attachment_list(v: Option<&Value>) -> Vec<AttachmentInfo> {
    let Some(items) = v.and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|a| AttachmentInfo {
            name: optional_string(a, "name").filter(|s| !s.is_empty()),
            mime_type: optional_string(a, "type").filter(|s| !s.is_empty()),
            size: a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
        })
        .collect()
}

fn body_value(email: &Value, body_field: &str) -> Option<String> {
    let body_values = email.get("bodyValues")?.as_object()?;
    for part in email.get(body_field)?.as_array()? {
        let Some(part_id) = part.get("partId").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(raw) = body_values
            .get(part_id)
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        if !raw.is_empty() {
            return Some(raw.to_string());
        }
    }
    None
}

/// Defense in depth for untrusted mail HTML. Scripts/forms/remote images are removed.
/// The UI additionally renders the result in a sandboxed iframe without allow-scripts.
fn sanitize_html(raw: &str) -> String {
    let mut builder = ammonia::Builder::default();
    builder.link_rel(Some("noopener noreferrer nofollow"));
    builder.rm_tags(&[
        "img", "form", "input", "button", "textarea", "select", "iframe", "object", "embed",
        "video", "audio", "source", "svg", "math",
    ]);
    builder.clean(raw).to_string()
}

fn task_account_id(value: &Value) -> Option<u64> {
    match value {
        Value::String(id) => blob::decode_id(id).ok(),
        Value::Number(number) => number.as_u64(),
        Value::Object(object) => object
            .get("id")
            .and_then(task_account_id),
        _ => None,
    }
}

fn truncate_for_error(s: &str) -> String {
    let cleaned = s.replace(['\n', '\r'], " ");
    cleaned.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_sanitizer_removes_active_content_and_remote_images() {
        let dirty = r#"<p onclick="evil()">Hello <b>world</b></p>
            <script>alert(1)</script>
            <img src="https://tracker.example/pixel.png">
            <a href="https://example.org/">link</a>
            <form action="https://evil.example"><input name="x"></form>"#;
        let clean = sanitize_html(dirty);
        assert!(!clean.contains("<script"));
        assert!(!clean.contains("onclick"));
        assert!(!clean.contains("<img"));
        assert!(!clean.contains("<form"));
        assert!(!clean.contains("<input"));
        assert!(clean.contains("<b>world</b>"));
        assert!(clean.contains("rel=\"noopener noreferrer nofollow\""));
    }

    #[test]
    fn html_sanitizer_keeps_plain_text_unchanged() {
        assert_eq!(sanitize_html("just text"), "just text");
    }

    #[test]
    fn address_list_formats_name_and_email() {
        let value = json!([
            { "name": "Alice", "email": "alice@example.org" },
            { "name": null, "email": "bob@example.org" },
            { "name": "", "email": "carol@example.org" }
        ]);
        assert_eq!(
            address_list(Some(&value)),
            vec![
                "Alice <alice@example.org>",
                "bob@example.org",
                "carol@example.org"
            ]
        );
    }

    #[test]
    fn body_value_selects_first_non_empty_part() {
        let email = json!({
            "textBody": [{ "partId": "1" }, { "partId": "2" }],
            "bodyValues": {
                "1": { "value": "" },
                "2": { "value": "second part" }
            }
        });
        assert_eq!(body_value(&email, "textBody").as_deref(), Some("second part"));
        assert_eq!(body_value(&email, "htmlBody"), None);
    }
}
