//! Pure Rust HTTP + continuous SSE client connecting `openmausbot-desktop` directly to
//! `rust/app` (the OpenRustBot Axum server) while calling ported Wave-0 crates in-process.

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::sql_sheet::DataTable;

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct HealthInfo {
    pub app: String,
    pub version: String,
    pub pid: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct EditionInfo {
    pub edition: String,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct TaskSummary {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub unread: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct BotSummary {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub section: Option<String>,
    #[serde(rename = "threadId", default)]
    pub thread_id: Option<String>,
    #[serde(rename = "approvalMode", default)]
    pub approval_mode: Option<String>,
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub unread: bool,
    #[serde(default)]
    pub soul: Option<String>,
    #[serde(default)]
    pub tasks: Vec<TaskSummary>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub input: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub ok: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct CardInfo {
    #[serde(rename = "requestId", default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub answered: Value,
    #[serde(default)]
    pub dismissed: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct ChatMessage {
    pub id: String,
    pub role: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub tool: Option<ToolInfo>,
    #[serde(default)]
    pub card: Option<CardInfo>,
    #[serde(default)]
    pub reaction: Option<String>,
    #[serde(default)]
    pub at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct NotificationItem {
    pub id: String,
    #[serde(rename = "botId", default)]
    pub bot_id: Option<String>,
    #[serde(rename = "threadId", default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub read: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct RoutineSummary {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "botId", default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub schedule: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WebhookSummary {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UsageSummary {
    #[serde(rename = "totalCostUsd", default)]
    pub total_cost_usd: f64,
    #[serde(rename = "inputTokens", default)]
    pub input_tokens: u64,
    #[serde(rename = "outputTokens", default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub turns: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct McpServerSummary {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct PublishedAppSummary {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub html: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SendPayload<'a> {
    text: &'a str,
    #[serde(rename = "sendId")]
    send_id: &'a str,
    #[serde(rename = "threadId", skip_serializing_if = "Option::is_none")]
    thread_id: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct BackendClient {
    base_url: String,
    http: reqwest::Client,
}

impl BackendClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn health(&self) -> Result<HealthInfo, String> {
        self.http
            .get(format!("{}/api/health", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json::<HealthInfo>()
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn edition(&self) -> Result<EditionInfo, String> {
        self.http
            .get(format!("{}/api/edition", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json::<EditionInfo>()
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn list_bots(&self) -> Result<Vec<BotSummary>, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/bots", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let arr = val.get("bots").cloned().unwrap_or(val);
        serde_json::from_value(arr).map_err(|e| e.to_string())
    }

    pub async fn create_bot(
        &self,
        name: &str,
        title: &str,
        approval_mode: &str,
    ) -> Result<BotSummary, String> {
        let resp = self
            .http
            .post(format!("{}/api/bots", self.base_url))
            .json(&json!({
                "name": name,
                "title": title,
                "approvalMode": approval_mode,
            }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let val: Value = resp.json().await.map_err(|e| e.to_string())?;
        let bot_val = val.get("bot").cloned().unwrap_or(val);
        serde_json::from_value(bot_val).map_err(|e| e.to_string())
    }

    pub async fn update_bot_profile(
        &self,
        bot_id: &str,
        title: &str,
        soul: &str,
        approval_mode: &str,
    ) -> Result<(), String> {
        let resp = self
            .http
            .patch(format!("{}/api/bots/{bot_id}", self.base_url))
            .json(&json!({
                "title": title,
                "soul": soul,
                "approvalMode": approval_mode,
            }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(format!("HTTP {}", resp.status()))
        }
    }

    pub async fn create_task(&self, bot_id: &str, title: &str) -> Result<String, String> {
        let resp = self
            .http
            .post(format!("{}/api/bots/{bot_id}/tasks", self.base_url))
            .json(&json!({ "title": title }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let val: Value = resp.json().await.map_err(|e| e.to_string())?;
        val.pointer("/task/threadId")
            .or_else(|| val.get("threadId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "Missing threadId in create_task response".to_owned())
    }

    pub async fn thread_messages(&self, thread_id: &str) -> Result<Vec<ChatMessage>, String> {
        let val: Value = self
            .http
            .get(format!(
                "{}/api/threads/{thread_id}/messages",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let arr = val.get("messages").cloned().unwrap_or(val);
        serde_json::from_value(arr).map_err(|e| e.to_string())
    }

    pub async fn send_message(
        &self,
        bot_id: &str,
        thread_id: Option<&str>,
        text: &str,
        send_id: &str,
    ) -> Result<(u16, String), String> {
        let resp = self
            .http
            .post(format!("{}/api/bots/{bot_id}/messages", self.base_url))
            .json(&SendPayload {
                text,
                send_id,
                thread_id,
            })
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        Ok((status, body))
    }

    pub async fn interrupt_bot(
        &self,
        bot_id: &str,
        thread_id: Option<&str>,
    ) -> Result<u16, String> {
        let mut payload = json!({});
        if let Some(tid) = thread_id {
            payload["threadId"] = json!(tid);
        }
        let resp = self
            .http
            .post(format!("{}/api/bots/{bot_id}/interrupt", self.base_url))
            .json(&payload)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        Ok(resp.status().as_u16())
    }

    pub async fn respond_to_card(
        &self,
        bot_id: &str,
        thread_id: &str,
        request_id: &str,
        behavior: &str,
        message: Option<&str>,
        always: bool,
    ) -> Result<String, String> {
        let mut body = json!({
            "threadId": thread_id,
            "requestId": request_id,
            "behavior": behavior,
            "always": always,
        });
        if let Some(msg) = message {
            body["message"] = json!(msg);
        }
        let resp = self
            .http
            .post(format!("{}/api/bots/{bot_id}/respond", self.base_url))
            .json(&body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        if status.is_success() {
            Ok(txt)
        } else {
            Err(format!("HTTP {status}: {txt}"))
        }
    }

    pub async fn stop_all_turns(&self) -> Result<u64, String> {
        let val: Value = self
            .http
            .post(format!("{}/api/turns/stop", self.base_url))
            .json(&json!({ "all": true }))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        Ok(val.get("stopped").and_then(Value::as_u64).unwrap_or(0))
    }

    pub async fn set_paused_all(&self, paused: bool) -> Result<bool, String> {
        let resp = self
            .http
            .post(format!("{}/api/paused", self.base_url))
            .json(&json!({ "kind": "all", "paused": paused }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().is_success() {
            Ok(paused)
        } else {
            Err(format!("HTTP {}", resp.status()))
        }
    }

    pub async fn list_notifications(&self) -> Result<Vec<NotificationItem>, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/notifications", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let arr = val.get("notifications").cloned().unwrap_or(val);
        Ok(serde_json::from_value(arr).unwrap_or_default())
    }

    pub async fn mark_all_notifications_read(&self) -> Result<(), String> {
        let _ = self
            .http
            .post(format!("{}/api/notifications/read-all", self.base_url))
            .json(&json!({}))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn list_routines(&self) -> Result<Vec<RoutineSummary>, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/routines", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let arr = val.get("routines").cloned().unwrap_or(val);
        Ok(serde_json::from_value(arr).unwrap_or_default())
    }

    pub async fn list_webhooks(&self) -> Result<Vec<WebhookSummary>, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/webhooks", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let arr = val.get("webhooks").cloned().unwrap_or(val);
        Ok(serde_json::from_value(arr).unwrap_or_default())
    }

    pub async fn list_mcp_servers(&self) -> Result<Vec<McpServerSummary>, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/mcp-servers", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let arr = val.get("servers").cloned().unwrap_or(val);
        Ok(serde_json::from_value(arr).unwrap_or_default())
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/auth/sessions", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let arr = val.get("sessions").cloned().unwrap_or(val);
        Ok(serde_json::from_value(arr).unwrap_or_default())
    }

    pub async fn list_published_apps(&self) -> Result<Vec<PublishedAppSummary>, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/published-apps", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let arr = val.get("apps").cloned().unwrap_or(val);
        Ok(serde_json::from_value(arr).unwrap_or_default())
    }

    pub async fn usage_summary(&self) -> Result<UsageSummary, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/usage", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        Ok(serde_json::from_value(val).unwrap_or(UsageSummary {
            total_cost_usd: 0.0,
            input_tokens: 0,
            output_tokens: 0,
            turns: 0,
        }))
    }

    pub async fn load_bot_data_sheet(&self, bot_id: &str) -> Result<Vec<DataTable>, String> {
        let val: Value = self
            .http
            .get(format!("{}/api/bots/{bot_id}/data/sheet", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        let mut tables = Vec::new();
        if let Some(arr) = val
            .pointer("/sheet/tables")
            .or_else(|| val.get("tables"))
            .and_then(Value::as_array)
        {
            for item in arr {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("table")
                    .to_owned();
                let columns: Vec<String> = item
                    .get("columns")
                    .and_then(Value::as_array)
                    .map(|cols| {
                        cols.iter()
                            .filter_map(|c| {
                                c.as_str()
                                    .or_else(|| c.get("name").and_then(Value::as_str))
                                    .map(str::to_owned)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let rows: Vec<Vec<String>> = item
                    .get("rows")
                    .and_then(Value::as_array)
                    .map(|rs| {
                        rs.iter()
                            .map(|row| match row {
                                Value::Array(cells) => cells
                                    .iter()
                                    .map(|v| match v {
                                        Value::String(s) => s.clone(),
                                        Value::Null => String::new(),
                                        other => other.to_string(),
                                    })
                                    .collect(),
                                Value::Object(map) => columns
                                    .iter()
                                    .map(|col| match map.get(col) {
                                        Some(Value::String(s)) => s.clone(),
                                        Some(Value::Null) | None => String::new(),
                                        Some(other) => other.to_string(),
                                    })
                                    .collect(),
                                _ => Vec::new(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !columns.is_empty() {
                    tables.push(DataTable {
                        name,
                        columns,
                        rows,
                    });
                }
            }
        }
        Ok(tables)
    }

    pub async fn check_stop_line(&self, text: &str) -> Result<bool, String> {
        let val: Value = self
            .http
            .post(format!("{}/api/stop-line", self.base_url))
            .json(&json!({ "text": text }))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        Ok(val.get("stop").and_then(Value::as_bool).unwrap_or(false))
    }

    pub async fn search(&self, query: &str) -> Result<Vec<super::search::Hit>, String> {
        #[derive(Deserialize)]
        struct Results {
            hits: Vec<super::search::Hit>,
        }
        let response = self
            .http
            .get(format!("{}/api/search", self.base_url))
            .query(&[("q", query), ("limit", "40")])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        response
            .error_for_status()
            .map_err(|e| format!("Search failed ({:?})", e.status()))?
            .json::<Results>()
            .await
            .map(|r| r.hits)
            .map_err(|e| e.to_string())
    }

    pub async fn context(
        &self,
        thread: &str,
        message: &str,
    ) -> Result<Vec<super::search::ContextMessage>, String> {
        #[derive(Deserialize)]
        struct Page {
            messages: Vec<super::search::ContextMessage>,
        }
        if thread.is_empty()
            || !thread
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("Invalid conversation ID.".into());
        }
        let response = self
            .http
            .get(format!("{}/api/threads/{thread}/messages", self.base_url))
            .query(&[("around", message), ("limit", "9")])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err("Message or conversation unavailable.".into());
        }
        response
            .error_for_status()
            .map_err(|e| format!("Could not load messages ({:?})", e.status()))?
            .json::<Page>()
            .await
            .map(|p| p.messages)
            .map_err(|e| e.to_string())
    }

    pub async fn create_pairing(&self, label: &str) -> Result<String, String> {
        let val: Value = self
            .http
            .post(format!("{}/api/auth/pairing", self.base_url))
            .json(&json!({ "label": label }))
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        val.get("code")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| val.to_string())
    }

    pub async fn save_skin_preference(&self, skin_slug: &str) -> Result<(), String> {
        let _ = self
            .http
            .patch(format!("{}/api/config", self.base_url))
            .json(&json!({ "skin": skin_slug }))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Reads the next SSE JSON frame from `GET /api/events` (used by continuous SSE subscription).
    pub async fn open_sse_response(&self) -> Result<reqwest::Response, String> {
        let resp = self
            .http
            .get(format!("{}/api/events", self.base_url))
            .header("accept", "text/event-stream")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("SSE HTTP {}", resp.status()));
        }
        Ok(resp)
    }

    /// Fetches a raw PNG screenshot frame from the local browser/computer preview endpoint.
    pub async fn fetch_screen_png(&self, bot_id: &str) -> Result<Vec<u8>, String> {
        let resp = self
            .http
            .get(format!(
                "{}/api/bots/{bot_id}/browser/screenshot",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("Screenshot HTTP {}", resp.status()));
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| e.to_string())
    }

    /// Reads the first SSE JSON frame (handy for tests / quick health probe).
    #[allow(dead_code)]
    pub async fn read_first_sse_event(&self) -> Result<Value, String> {
        let resp = self.open_sse_response().await?;
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| e.to_string())?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(idx) = buf.find("\n\n") {
                let block = buf[..idx].to_string();
                buf = buf[idx + 2..].to_string();
                let data: String = block
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\n");
                if !data.is_empty() {
                    return serde_json::from_str::<Value>(&data).map_err(|e| e.to_string());
                }
            }
        }
        Err("SSE stream closed before first JSON frame".to_string())
    }
}

/// Direct in-process Wave-0 call: classify pairing input without any JS bridge.
pub fn classify_pairing_input_local(raw: &str) -> Result<Value, String> {
    pairing_code_rs::port::read_pairing_input(raw.to_string())
}

/// Direct in-process Wave-0 call: resolve effective approval level (`F14`).
pub fn effective_approval_mode_local(approval_mode: Option<&str>) -> Result<String, String> {
    let bot = match approval_mode {
        Some(m) => json!({ "approvalMode": m }),
        None => json!({}),
    };
    let resolved = approval_mode_rs::port::approval_mode_for(bot)?;
    Ok(resolved.as_str().unwrap_or("ask").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct ServerGuard {
        child: Child,
        data_dir: PathBuf,
    }

    impl Drop for ServerGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }

    fn find_standalone_server_bin() -> Option<PathBuf> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        for rel in ["target/debug/openrustbot", "target/release/openrustbot"] {
            let candidate = root.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    #[tokio::test]
    async fn live_pure_rust_desktop_client_roundtrip_zero_node() {
        let Some(bin) = find_standalone_server_bin() else {
            return;
        };
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .expect("ephemeral port");
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let data_dir =
            std::env::temp_dir().join(format!("orb-desktop-e2e-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&data_dir).expect("create temp data dir");

        let child = Command::new(&bin)
            .env("PORT", port.to_string())
            .env("OMB_DATA_DIR", &data_dir)
            .env_remove("OMB_NODE_FALLBACK")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn standalone openrustbot");
        let srv_pid = child.id();
        let _guard = ServerGuard { child, data_dir };

        let client = BackendClient::new(format!("http://127.0.0.1:{port}"));
        let mut health = None;
        for _ in 0..80 {
            if let Ok(h) = client.health().await {
                health = Some(h);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let health = health.expect("standalone pure-Rust openrustbot did not become healthy");
        assert_eq!(health.app, "openmausbot");
        assert_eq!(health.version, "0.1.177");
        assert_eq!(health.pid, u64::from(srv_pid));

        // Prove zero child processes (no Node.js fallback sidecar spawned).
        #[cfg(unix)]
        {
            if let Ok(out) = Command::new("pgrep")
                .args(["-P", &srv_pid.to_string()])
                .output()
            {
                let children = String::from_utf8_lossy(&out.stdout);
                assert!(
                    children.trim().is_empty(),
                    "standalone openrustbot must not spawn Node subprocesses; found: {children}"
                );
            }
        }

        // Open continuous SSE stream BEFORE mutating so we observe live Rust SSE delivery.
        let sse_resp = client.open_sse_response().await.expect("SSE connect");
        let sse_task = tokio::spawn(async move {
            let mut stream = sse_resp.bytes_stream();
            let mut buf = String::new();
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(|e| e.to_string())?;
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(idx) = buf.find("\n\n") {
                    let block = buf[..idx].to_owned();
                    buf = buf[idx + 2..].to_owned();
                    let data: String = block
                        .lines()
                        .filter_map(|line| line.strip_prefix("data:"))
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !data.is_empty()
                        && let Ok(val) = serde_json::from_str::<Value>(&data)
                        && val.get("kind").and_then(Value::as_str) == Some("bot")
                    {
                        return Ok::<Value, String>(val);
                    }
                }
            }
            Err("SSE stream closed before bot frame".to_owned())
        });

        let edition = client.edition().await.expect("GET /api/edition");
        assert!(!edition.edition.is_empty());

        let bot = client
            .create_bot("RustBot", "Pure Rust Teammate", "full")
            .await
            .expect("POST /api/bots");
        assert_eq!(bot.name, "RustBot");

        let bots = client.list_bots().await.expect("GET /api/bots");
        assert!(bots.iter().any(|b| b.id == bot.id));

        let sse_frame = tokio::time::timeout(Duration::from_secs(5), sse_task)
            .await
            .expect("SSE timed out")
            .expect("SSE join")
            .expect("SSE bot frame");
        assert_eq!(sse_frame["kind"], "bot");

        let thread_id = client
            .create_task(&bot.id, "Live E2E Thread")
            .await
            .expect("POST /api/bots/{id}/tasks");
        let _messages = client
            .thread_messages(&thread_id)
            .await
            .expect("GET /api/threads/{id}/messages");

        let _ = client.list_notifications().await.expect("notifications");
        let _ = client.list_routines().await.expect("routines");
        let _ = client.list_webhooks().await.expect("webhooks");
        let _ = client.list_mcp_servers().await.expect("mcp-servers");
        let _ = client.list_sessions().await.expect("sessions");
        let _ = client.list_published_apps().await.expect("published-apps");
        let _ = client.usage_summary().await.expect("usage");
        let _ = client
            .load_bot_data_sheet(&bot.id)
            .await
            .expect("data-sheet");

        let pairing_code = client
            .create_pairing("Native Iced Desktop")
            .await
            .expect("POST /api/auth/pairing");
        let classified = classify_pairing_input_local(&pairing_code).expect("classify code");
        assert_eq!(classified["kind"], "code");

        assert!(client.check_stop_line("stop").await.expect("stop-line"));
        assert!(
            !client
                .check_stop_line("hello rust team")
                .await
                .expect("non-stop-line")
        );
    }
}
