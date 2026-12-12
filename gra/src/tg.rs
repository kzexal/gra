//! Minimal Telegram Bot API client: long polling, messages, inline keyboards
//! and media uploads, with retries for flood control and transient failures.

use anyhow::{Context, Result, bail};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::time::Duration;
use wreq::multipart::{Form, Part};

/// Attempts per API call (first try + retries).
const MAX_ATTEMPTS: u32 = 3;
/// Upper bound for a server-requested `retry_after` wait.
const MAX_RETRY_AFTER_SECS: u64 = 60;
/// Default request timeout; long polling adds its own timeout on top.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Media uploads can be large (up to 50 MB).
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

// ---------- incoming types ----------

#[derive(Deserialize, Debug, Clone)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Chat {
    pub id: i64,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Document {
    pub file_id: String,
    #[serde(default)]
    pub file_size: Option<u64>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Message {
    pub message_id: i64,
    #[serde(default)]
    pub chat: Option<Chat>,
    #[serde(default)]
    pub from: Option<User>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub document: Option<Document>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Update {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub callback_query: Option<CallbackQuery>,
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    file_path: Option<String>,
}

// ---------- outgoing types ----------

#[derive(Serialize, Clone, Debug, Default)]
pub struct Keyboard {
    pub inline_keyboard: Vec<Vec<Button>>,
}

impl Keyboard {
    pub fn new(rows: Vec<Vec<Button>>) -> Self {
        Self {
            inline_keyboard: rows,
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct Button {
    pub text: String,
    pub callback_data: String,
}

impl Button {
    pub fn callback(text: impl Into<String>, data: impl Into<String>) -> Self {
        let data = data.into();
        debug_assert!(data.len() <= 64, "callback_data over 64 bytes: {data}");
        Self {
            text: text.into(),
            callback_data: data,
        }
    }
}

#[derive(Serialize)]
pub struct BotCommand<'a> {
    pub command: &'a str,
    pub description: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Video,
}

impl MediaKind {
    fn api_name(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Video => "video",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Photo => "image/jpeg",
            Self::Video => "video/mp4",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Photo => "jpg",
            Self::Video => "mp4",
        }
    }

    /// Bot API upload limits per media type.
    pub fn max_upload_bytes(self) -> usize {
        match self {
            Self::Photo => 10 * 1024 * 1024,
            Self::Video => 50 * 1024 * 1024,
        }
    }
}

/// One downloaded media file ready for upload.
#[derive(Clone)]
pub struct Media {
    pub kind: MediaKind,
    pub bytes: Vec<u8>,
    pub filename: String,
}

impl Media {
    fn part(&self) -> Result<Part> {
        Ok(Part::bytes(self.bytes.clone())
            .file_name(self.filename.clone())
            .mime_str(self.kind.mime())?)
    }
}

// ---------- errors ----------

/// An error reported by the Bot API (`ok: false`).
#[derive(Debug)]
pub struct ApiError {
    pub method: String,
    pub status: u16,
    pub description: String,
}

impl ApiError {
    /// Editing a message with identical content — harmless.
    pub fn is_not_modified(&self) -> bool {
        self.description.contains("message is not modified")
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} failed (HTTP {}): {}",
            self.method, self.status, self.description
        )
    }
}

impl std::error::Error for ApiError {}

#[derive(Deserialize)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<ResponseParameters>,
}

#[derive(Deserialize)]
struct ResponseParameters {
    retry_after: Option<u64>,
}

enum Body {
    Json(Value),
    Form(Form),
}

// ---------- client ----------

pub struct Tg {
    http: wreq::Client,
    /// `{base}/bot{token}` — never include in logs or errors.
    api_base: String,
    file_base: String,
}

impl Tg {
    pub fn new(token: &str, base_url: &str) -> Result<Self> {
        let http = wreq::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("building Telegram HTTP client")?;
        let base = base_url.trim_end_matches('/');
        Ok(Self {
            http,
            api_base: format!("{base}/bot{token}"),
            file_base: format!("{base}/file/bot{token}"),
        })
    }

    /// Call a Bot API method with retries on network errors, 5xx and flood control.
    /// `body` is rebuilt for every attempt (multipart forms are single-use).
    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        timeout: Duration,
        body: impl Fn() -> Result<Body>,
    ) -> Result<T> {
        let url = format!("{}/{method}", self.api_base);
        let mut attempt = 1;
        loop {
            let req = match body()? {
                Body::Json(v) => self.http.post(&url).json(&v),
                Body::Form(f) => self.http.post(&url).multipart(f),
            };
            let wait = match req.timeout(timeout).send().await {
                // Strip the URL: it contains the bot token.
                Err(e) => {
                    let e = e.without_uri();
                    if attempt >= MAX_ATTEMPTS {
                        return Err(e).context(format!("{method}: network error"));
                    }
                    tracing::debug!("{method}: network error, retrying: {e}");
                    Duration::from_secs(2 * u64::from(attempt))
                }
                Ok(resp) => {
                    let status = resp.status();
                    let raw = resp
                        .text()
                        .await
                        .map_err(wreq::Error::without_uri)
                        .with_context(|| format!("{method}: reading response"))?;
                    match serde_json::from_str::<Envelope>(&raw) {
                        Ok(env) if env.ok => {
                            let result = env.result.unwrap_or(Value::Null);
                            return serde_json::from_value(result)
                                .with_context(|| format!("{method}: decoding result"));
                        }
                        Ok(env) => {
                            let retry_after = env.parameters.and_then(|p| p.retry_after);
                            let retryable = status.as_u16() == 429 || status.is_server_error();
                            if !retryable || attempt >= MAX_ATTEMPTS {
                                return Err(ApiError {
                                    method: method.to_string(),
                                    status: status.as_u16(),
                                    description: env
                                        .description
                                        .unwrap_or_else(|| "unknown error".into()),
                                }
                                .into());
                            }
                            Duration::from_secs(retry_after.unwrap_or(3).min(MAX_RETRY_AFTER_SECS))
                        }
                        // Non-JSON body (proxy error page, outage): retry 5xx only.
                        Err(_) if status.is_server_error() && attempt < MAX_ATTEMPTS => {
                            Duration::from_secs(2 * u64::from(attempt))
                        }
                        Err(_) => bail!("{method}: unexpected HTTP {status} response"),
                    }
                }
            };
            tokio::time::sleep(wait).await;
            attempt += 1;
        }
    }

    async fn call_json<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T> {
        self.call(method, REQUEST_TIMEOUT, || Ok(Body::Json(body.clone())))
            .await
    }

    pub async fn get_me(&self) -> Result<User> {
        self.call_json("getMe", json!({})).await
    }

    /// Remove any webhook so long polling works; pending updates are kept.
    pub async fn delete_webhook(&self) -> Result<()> {
        self.call_json::<bool>("deleteWebhook", json!({ "drop_pending_updates": false }))
            .await
            .map(drop)
    }

    pub async fn set_my_commands(&self, commands: &[BotCommand<'_>]) -> Result<()> {
        self.call_json::<bool>("setMyCommands", json!({ "commands": commands }))
            .await
            .map(drop)
    }

    /// Long-poll for updates, waiting up to `timeout_secs` on the server side.
    pub async fn get_updates(&self, offset: i64, timeout_secs: u64) -> Result<Vec<Update>> {
        let body = json!({
            "offset": offset,
            "timeout": timeout_secs,
            "allowed_updates": ["message", "callback_query"],
        });
        let timeout = REQUEST_TIMEOUT + Duration::from_secs(timeout_secs);
        self.call("getUpdates", timeout, || Ok(Body::Json(body.clone())))
            .await
    }

    /// Send an HTML message. `notify = false` delivers it silently.
    pub async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        keyboard: Option<&Keyboard>,
        notify: bool,
    ) -> Result<()> {
        if text.trim().is_empty() {
            bail!("refusing to send an empty message");
        }
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
            "disable_notification": !notify,
        });
        if let Some(k) = keyboard {
            body["reply_markup"] = serde_json::to_value(k)?;
        }
        self.call_json::<IgnoredAny>("sendMessage", body)
            .await
            .map(drop)
    }

    /// Replace a message's text and keyboard; identical content is not an error.
    pub async fn edit_message(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        keyboard: Option<&Keyboard>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
        });
        if let Some(k) = keyboard {
            body["reply_markup"] = serde_json::to_value(k)?;
        }
        match self.call_json::<IgnoredAny>("editMessageText", body).await {
            Err(e)
                if e.downcast_ref::<ApiError>()
                    .is_some_and(ApiError::is_not_modified) =>
            {
                Ok(())
            }
            other => other.map(drop),
        }
    }

    /// Answer a callback query, optionally showing a short toast.
    pub async fn answer_callback(&self, id: &str, toast: Option<&str>) -> Result<()> {
        let mut body = json!({ "callback_query_id": id });
        if let Some(t) = toast {
            body["text"] = json!(t);
        }
        self.call_json::<bool>("answerCallbackQuery", body)
            .await
            .map(drop)
    }

    /// Upload a single photo or video with an HTML caption.
    pub async fn send_media(
        &self,
        chat_id: i64,
        media: &Media,
        caption: &str,
        notify: bool,
    ) -> Result<()> {
        let field = media.kind.api_name();
        let method = match media.kind {
            MediaKind::Photo => "sendPhoto",
            MediaKind::Video => "sendVideo",
        };
        self.call::<IgnoredAny>(method, UPLOAD_TIMEOUT, || {
            let mut form = Form::new()
                .text("chat_id", chat_id.to_string())
                .text("disable_notification", (!notify).to_string())
                .part(field, media.part()?);
            if !caption.trim().is_empty() {
                form = form
                    .text("caption", caption.to_string())
                    .text("parse_mode", "HTML");
            }
            Ok(Body::Form(form))
        })
        .await
        .map(drop)
    }

    /// Upload an album (2-10 items); the caption goes on the first item.
    pub async fn send_album(
        &self,
        chat_id: i64,
        items: &[Media],
        caption: Option<&str>,
        notify: bool,
    ) -> Result<()> {
        if !(2..=10).contains(&items.len()) {
            bail!("albums need 2-10 items, got {}", items.len());
        }
        let manifest: Vec<Value> = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let mut m =
                    json!({ "type": item.kind.api_name(), "media": format!("attach://item{i}") });
                if i == 0
                    && let Some(c) = caption.filter(|c| !c.trim().is_empty())
                {
                    m["caption"] = json!(c);
                    m["parse_mode"] = json!("HTML");
                }
                m
            })
            .collect();
        let manifest = serde_json::to_string(&manifest)?;
        self.call::<IgnoredAny>("sendMediaGroup", UPLOAD_TIMEOUT, || {
            let mut form = Form::new()
                .text("chat_id", chat_id.to_string())
                .text("disable_notification", (!notify).to_string())
                .text("media", manifest.clone());
            for (i, item) in items.iter().enumerate() {
                form = form.part(format!("item{i}"), item.part()?);
            }
            Ok(Body::Form(form))
        })
        .await
        .map(drop)
    }

    /// Download a document sent by a user and decode it as UTF-8 text.
    pub async fn download_text(&self, doc: &Document, max_bytes: u64) -> Result<String> {
        if doc.file_size.is_some_and(|s| s > max_bytes) {
            bail!("file is too large (max {} KB)", max_bytes / 1024);
        }
        let file: File = self
            .call_json("getFile", json!({ "file_id": doc.file_id }))
            .await?;
        let path = file.file_path.context("Telegram returned no file path")?;
        let resp = self
            .http
            .get(format!("{}/{path}", self.file_base))
            .send()
            .await
            .map_err(wreq::Error::without_uri)
            .context("downloading file")?;
        let status = resp.status();
        if !status.is_success() {
            bail!("file download failed (HTTP {status})");
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(wreq::Error::without_uri)
            .context("reading file")?;
        if bytes.len() as u64 > max_bytes {
            bail!("file is too large (max {} KB)", max_bytes / 1024);
        }
        String::from_utf8(bytes.to_vec()).context("file is not UTF-8 text")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_serializes_callback_buttons() {
        let k = Keyboard::new(vec![vec![
            Button::callback("A", "a"),
            Button::callback("B", "b"),
        ]]);
        let v = serde_json::to_value(&k).unwrap();
        assert_eq!(v["inline_keyboard"][0][1]["callback_data"], "b");
        assert_eq!(v["inline_keyboard"][0][0]["text"], "A");
    }

    #[test]
    fn api_error_detects_not_modified() {
        let e = ApiError {
            method: "editMessageText".into(),
            status: 400,
            description: "Bad Request: message is not modified".into(),
        };
        assert!(e.is_not_modified());
        assert!(e.to_string().contains("HTTP 400"));
    }
}
