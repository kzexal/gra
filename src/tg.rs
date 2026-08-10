use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

const MAX_RETRIES: usize = 2;

#[derive(Deserialize, Debug, Clone, Default)]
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
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<i64>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct File {
    pub file_id: String,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub file_size: Option<i64>,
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
    #[serde(default)]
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

#[derive(Serialize, Clone, Debug)]
pub struct InlineKeyboardMarkup {
    pub inline_keyboard: Vec<Vec<InlineKeyboardButton>>,
}

#[derive(Serialize, Clone, Debug)]
pub struct InlineKeyboardButton {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

pub type Keyboard = InlineKeyboardMarkup;

pub fn kb(rows: Vec<Vec<InlineKeyboardButton>>) -> Keyboard {
    Keyboard {
        inline_keyboard: rows,
    }
}

pub fn btn(text: impl Into<String>, data: impl Into<String>) -> InlineKeyboardButton {
    InlineKeyboardButton {
        text: text.into(),
        callback_data: Some(data.into()),
        url: None,
    }
}

#[derive(Serialize)]
pub struct BotCommand {
    pub command: String,
    pub description: String,
}

/// One media item for `sendMediaGroup` (already downloaded).
#[derive(Clone)]
pub struct MediaGroupItem {
    pub is_video: bool,
    pub bytes: Vec<u8>,
    pub filename: String,
}

pub struct Tg {
    http: wreq::Client,
    base: String,
    file_base: String,
}

impl Tg {
    pub fn new(token: &str, base: &str) -> Result<Self> {
        let http = wreq::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .context("building http client")?;
        let base = base.trim_end_matches('/');
        Ok(Self {
            http,
            base: format!("{base}/bot{token}"),
            file_base: format!("{base}/file/bot{token}"),
        })
    }

    /// Fetch a file's metadata; `file_path` can be downloaded via [`Tg::download_file`].
    pub async fn get_file(&self, file_id: &str) -> Result<File> {
        self.post_json("getFile", json!({ "file_id": file_id }))
            .await
    }

    /// Download a file by its `file_path` (from [`Tg::get_file`]).
    pub async fn download_file(&self, file_path: &str) -> Result<Vec<u8>> {
        let url = format!("{}/{}", self.file_base, file_path);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("downloading {file_path}"))?;
        let status = resp.status();
        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("reading {file_path}"))?;
        if !status.is_success() {
            bail!("file download failed (HTTP {status})");
        }
        Ok(bytes.to_vec())
    }

    /// Download a message's document and return its decoded text.
    pub async fn download_document_text(&self, doc: &Document) -> Result<String> {
        let file = self.get_file(&doc.file_id).await?;
        let path = file
            .file_path
            .ok_or_else(|| anyhow::anyhow!("file has no path"))?;
        let bytes = self.download_file(&path).await?;
        String::from_utf8(bytes).context("document is not UTF-8 text")
    }

    async fn post_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        body: Value,
    ) -> Result<T> {
        let url = format!("{}/{}", self.base, method);
        for attempt in 0..=MAX_RETRIES {
            let resp = self.http.post(&url).json(&body).send().await;
            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    if attempt == MAX_RETRIES {
                        bail!("network error on {method}: {e}");
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            let status = resp.status();
            let parsed: Value = resp.json().await?;
            let ok = parsed.get("ok").and_then(|o| o.as_bool()).unwrap_or(false);
            if ok {
                let result: Value = parsed.get("result").cloned().unwrap_or(Value::Null);
                return serde_json::from_value(result)
                    .with_context(|| format!("decoding {method} response"));
            }
            let desc = parsed
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("unknown error")
                .to_string();
            let retry_after = parsed
                .pointer("/parameters/retry_after")
                .and_then(|r| r.as_u64());
            if status == 429 || (status.is_client_error() && retry_after.is_some()) {
                let wait = retry_after.unwrap_or(3).min(30);
                if attempt < MAX_RETRIES {
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
            }
            let err = anyhow::anyhow!("{method} failed (HTTP {status}): {desc}");
            return Err(if desc.contains("message is not modified") {
                err.context("not_modified")
            } else {
                err
            });
        }
        bail!("{method} failed after retries")
    }

    async fn post_form<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        form: wreq::multipart::Form,
    ) -> Result<T> {
        let url = format!("{}/{}", self.base, method);
        let resp = self
            .http
            .post(&url)
            .multipart(form)
            .send()
            .await
            .with_context(|| format!("network error on {method}"))?;
        let status = resp.status();
        let parsed: Value = resp.json().await?;
        if parsed.get("ok").and_then(|o| o.as_bool()).unwrap_or(false) {
            let result: Value = parsed.get("result").cloned().unwrap_or(Value::Null);
            return serde_json::from_value(result)
                .with_context(|| format!("decoding {method} response"));
        }
        let desc = parsed
            .get("description")
            .and_then(|d| d.as_str())
            .unwrap_or("unknown error")
            .to_string();
        bail!("{method} failed (HTTP {status}): {desc}")
    }

    pub async fn get_me(&self) -> Result<User> {
        self.post_json("getMe", json!({})).await
    }

    pub async fn delete_webhook(&self) -> Result<bool> {
        self.post_json("deleteWebhook", json!({ "drop_pending_updates": true }))
            .await
    }

    pub async fn set_my_commands(&self, commands: &[BotCommand]) -> Result<bool> {
        self.post_json("setMyCommands", json!({ "commands": commands }))
            .await
    }

    pub async fn get_updates(&self, offset: i64, timeout: u64) -> Result<Vec<Update>> {
        let body = json!({
            "offset": offset,
            "timeout": timeout,
            "allowed_updates": ["message", "callback_query"],
        });
        self.post_json("getUpdates", body).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        keyboard: Option<&Keyboard>,
        reply_to: Option<i64>,
        disable_notification: bool,
    ) -> Result<Message> {
        if text.trim().is_empty() {
            bail!("refusing to send empty message");
        }
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
            "disable_notification": disable_notification,
        });
        if let Some(k) = keyboard {
            body["reply_markup"] = serde_json::to_value(k)?;
        }
        if let Some(r) = reply_to {
            body["reply_parameters"] = json!({ "message_id": r });
        }
        self.post_json("sendMessage", body).await
    }

    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        keyboard: Option<&Keyboard>,
    ) -> Result<Message> {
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
        match self.post_json::<Message>("editMessageText", body).await {
            Ok(m) => Ok(m),
            // Editing with identical content is a no-op on Telegram's side.
            Err(e) if format!("{e:#}").contains("not_modified") => Ok(Message {
                message_id,
                chat: Some(Chat { id: chat_id }),
                from: None,
                text: Some(text.to_string()),
                document: None,
            }),
            Err(e) => Err(e),
        }
    }

    pub async fn answer_callback_query(&self, id: &str, text: Option<&str>) -> Result<bool> {
        let mut body = json!({ "callback_query_id": id });
        if let Some(t) = text {
            body["text"] = json!(t);
            body["show_alert"] = json!(false);
        }
        self.post_json("answerCallbackQuery", body).await
    }

    pub async fn send_photo(
        &self,
        chat_id: i64,
        bytes: Vec<u8>,
        filename: &str,
        caption: &str,
        disable_notification: bool,
    ) -> Result<Message> {
        let part = wreq::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str("image/jpeg")?;
        let mut form = wreq::multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .text("parse_mode", "HTML")
            .text("disable_notification", disable_notification.to_string())
            .part("photo", part);
        if !caption.trim().is_empty() {
            form = form.text("caption", caption.to_string());
        }
        self.post_form("sendPhoto", form).await
    }

    pub async fn send_video(
        &self,
        chat_id: i64,
        bytes: Vec<u8>,
        filename: &str,
        caption: &str,
        disable_notification: bool,
    ) -> Result<Message> {
        let part = wreq::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str("video/mp4")?;
        let mut form = wreq::multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .text("parse_mode", "HTML")
            .text("disable_notification", disable_notification.to_string())
            .part("video", part);
        if !caption.trim().is_empty() {
            form = form.text("caption", caption.to_string());
        }
        self.post_form("sendVideo", form).await
    }

    /// Send an album; caption is attached to the first item only.
    pub async fn send_media_group(
        &self,
        chat_id: i64,
        items: Vec<MediaGroupItem>,
        caption: Option<&str>,
        disable_notification: bool,
    ) -> Result<Vec<Message>> {
        if items.is_empty() {
            bail!("empty media group");
        }
        let mut form = wreq::multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .text("disable_notification", disable_notification.to_string());
        let mut media: Vec<Value> = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let attach = format!("attach://item{i}");
            let mut m = if item.is_video {
                json!({ "type": "video", "media": attach })
            } else {
                json!({ "type": "photo", "media": attach })
            };
            if i == 0
                && let Some(c) = caption
                && !c.trim().is_empty()
            {
                m["caption"] = json!(c);
                m["parse_mode"] = json!("HTML");
            }
            media.push(m);
            let part = wreq::multipart::Part::bytes(item.bytes.clone())
                .file_name(item.filename.clone())
                .mime_str(if item.is_video {
                    "video/mp4"
                } else {
                    "image/jpeg"
                })?;
            form = form.part(format!("item{i}"), part);
        }
        form = form.text("media", serde_json::to_string(&media)?);
        self.post_form("sendMediaGroup", form).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_helpers() {
        let k = kb(vec![vec![btn("A", "a"), btn("B", "b")]]);
        let v = serde_json::to_value(&k).unwrap();
        assert_eq!(v["inline_keyboard"][0][1]["callback_data"], "b");
        assert!(v["inline_keyboard"][0][1].get("url").is_none());
    }
}
