use crate::config::Config;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST};
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;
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
    async fn matching_accounts(&self, address: &str) -> JmapResult<Vec<String>> {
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
        Ok(self.matching_accounts(address).await?.into_iter().next())
    }

    /// Delete the Stalwart account belonging to a disposable address, if it exists.
    /// Returns the destroyed account id(s). Verified absent before returning success.
    pub async fn delete_account_if_exists(&self, address: &str) -> JmapResult<Option<String>> {
        let own = self.own_account_id().await?;
        let to_destroy = self.matching_accounts(address).await?;
        if to_destroy.is_empty() {
            return Ok(None);
        }

        let set_responses = self
            .call(
                USING_MGMT,
                json!([[
                    "x:Account/set",
                    { "accountId": own, "destroy": to_destroy.clone() },
                    "s0"
                ]]),
            )
            .await?;
        let set_data = self.method_result(&set_responses[0], "x:Account/set")?;
        if let Some(not_destroyed) = set_data.get("notDestroyed").and_then(|v| v.as_object()) {
            if !not_destroyed.is_empty() {
                return Err(JmapError::Protocol(format!(
                    "x:Account/set notDestroyed: {}",
                    truncate_for_error(
                        &serde_json::to_string(not_destroyed).unwrap_or_default()
                    )
                )));
            }
        }
        let destroyed: Vec<String> = set_data
            .get("destroyed")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if destroyed.is_empty() {
            return Err(JmapError::Protocol(
                "x:Account/set destroy returned no destroyed ids".to_string(),
            ));
        }

        // Guarantee: the account (and with it mailboxes, messages and attachments) must be
        // gone before the database row is marked as cleaned up.
        let remaining = self.matching_accounts(address).await?;
        if !remaining.is_empty() {
            return Err(JmapError::Protocol(format!(
                "account(s) still present after destroy: {}",
                remaining.join(",")
            )));
        }

        Ok(Some(destroyed.join(",")))
    }

    /// List the newest messages of the account that belongs to a disposable address.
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
