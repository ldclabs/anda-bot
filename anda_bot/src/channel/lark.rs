use anda_core::{BoxError, Resource};
use anda_db::unix_ms;
use async_trait::async_trait;
use futures::{Sink, SinkExt, StreamExt};
use prost::Message as ProstMessage;
use reqwest::{
    Client,
    multipart::{Form, Part},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{Arc, RwLock as StdRwLock},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_util::sync::CancellationToken;

use super::delivery::{http_send_error, send_step};
use super::{
    Channel, ChannelMessage, ChannelWorkspace, EVENT_DEDUP_WINDOW, RecentEventDedup, SendMessage,
    file_name_for_resource, is_http_url, local_resource_bytes, random_from_pool,
    resource_from_bytes,
};
use crate::config::{self, normalize_identity};

const LARK_CARD_MARKDOWN_MAX_BYTES: usize = 28_000;
const LARK_MAX_FILE_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024;
const LARK_MAX_AUDIO_BYTES: u64 = 25 * 1024 * 1024;
const LARK_MAX_IMAGE_UPLOAD_BYTES: u64 = 10 * 1024 * 1024;
const LARK_MAX_FILE_UPLOAD_BYTES: u64 = 30 * 1024 * 1024;
const LARK_TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(120);
const LARK_DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(7200);
const LARK_INVALID_ACCESS_TOKEN_CODE: i64 = 99_991_663;
const LARK_WS_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(300);

const LARK_ACK_REACTIONS: &[&str] = &["OK", "THUMBSUP", "APPLAUSE", "SMILE", "DONE"];

#[derive(Clone, PartialEq, prost::Message)]
struct PbHeader {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbFrame {
    #[prost(uint64, tag = "1")]
    pub seq_id: u64,
    #[prost(uint64, tag = "2")]
    pub log_id: u64,
    #[prost(int32, tag = "3")]
    pub service: i32,
    #[prost(int32, tag = "4")]
    pub method: i32,
    #[prost(message, repeated, tag = "5")]
    pub headers: Vec<PbHeader>,
    #[prost(bytes = "vec", optional, tag = "8")]
    pub payload: Option<Vec<u8>>,
}

impl PbFrame {
    fn header_value<'a>(&'a self, key: &str) -> &'a str {
        self.headers
            .iter()
            .find(|header| header.key == key)
            .map(|header| header.value.as_str())
            .unwrap_or("")
    }
}

#[derive(Debug, serde::Deserialize, Default, Clone)]
struct WsClientConfig {
    #[serde(rename = "PingInterval")]
    ping_interval: Option<u64>,
}

#[derive(Debug, serde::Deserialize)]
struct WsEndpointResp {
    code: i32,
    #[serde(default)]
    msg: Option<String>,
    #[serde(default)]
    data: Option<WsEndpoint>,
}

#[derive(Debug, serde::Deserialize)]
struct WsEndpoint {
    #[serde(rename = "URL")]
    url: String,
    #[serde(rename = "ClientConfig")]
    client_config: Option<WsClientConfig>,
}

#[derive(Debug, serde::Deserialize)]
struct LarkEventEnvelope {
    header: LarkEventHeader,
    event: Value,
}

#[derive(Debug, serde::Deserialize)]
struct LarkEventHeader {
    event_type: String,
}

#[derive(Debug, serde::Deserialize)]
struct LarkReceiveEvent {
    sender: LarkSender,
    message: LarkMessage,
}

#[derive(Debug, serde::Deserialize)]
struct LarkSender {
    sender_id: LarkSenderId,
    #[serde(default)]
    sender_type: String,
}

#[derive(Debug, serde::Deserialize, Default)]
struct LarkSenderId {
    open_id: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct LarkMessage {
    message_id: String,
    #[serde(default)]
    root_id: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
    chat_id: String,
    chat_type: String,
    message_type: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    mentions: Vec<Value>,
    #[serde(default)]
    create_time: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedTenantToken {
    value: String,
    refresh_after: Instant,
}

pub fn build_lark_channels(
    cfg: &[config::LarkChannelSettings],
    client: Client,
) -> Result<HashMap<String, Arc<dyn Channel>>, BoxError> {
    let mut channels = HashMap::new();

    for lark_cfg in cfg {
        if lark_cfg.is_empty() {
            continue;
        }

        if lark_cfg.app_id.trim().is_empty() || lark_cfg.app_secret.trim().is_empty() {
            return Err(format!(
                "Lark channel '{}' requires app_id and app_secret",
                lark_cfg.channel_id()
            )
            .into());
        }

        if lark_cfg.receive_mode == config::LarkReceiveMode::Webhook && lark_cfg.port.is_none() {
            return Err(format!(
                "Lark channel '{}' webhook mode requires port",
                lark_cfg.channel_id()
            )
            .into());
        }

        // Symmetric with the port check: without a verification token anyone
        // who can reach the webhook port can forge im.message.receive_v1
        // events (and impersonate allowed_users open_ids).
        if lark_cfg.receive_mode == config::LarkReceiveMode::Webhook
            && lark_cfg
                .verification_token
                .as_deref()
                .is_none_or(|token| token.trim().is_empty())
        {
            return Err(format!(
                "Lark channel '{}' webhook mode requires verification_token",
                lark_cfg.channel_id()
            )
            .into());
        }

        let channel: Arc<dyn Channel> = Arc::new(LarkChannel::new(lark_cfg, client.clone()));
        let channel_id = channel.id();
        if channels.insert(channel_id.clone(), channel).is_some() {
            return Err(format!("duplicate Lark channel id '{channel_id}'").into());
        }
    }

    Ok(channels)
}

#[derive(Clone)]
pub struct LarkChannel {
    id: String,
    app_id: String,
    app_secret: String,
    username: String,
    verification_token: String,
    port: Option<u16>,
    allowed_users: Vec<String>,
    allow_external_users: bool,
    mention_only: bool,
    platform: config::LarkPlatform,
    receive_mode: config::LarkReceiveMode,
    api_base: String,
    ws_base: String,
    ack_reactions: bool,
    client: Client,
    workspace: Arc<ChannelWorkspace>,
    bot_open_id: Arc<StdRwLock<Option<String>>>,
    bot_identity_retry: Arc<Mutex<Option<Instant>>>,
    tenant_token: Arc<RwLock<Option<CachedTenantToken>>>,
    dedup: Arc<RecentEventDedup>,
}

impl LarkChannel {
    pub fn new(cfg: &config::LarkChannelSettings, client: Client) -> Self {
        let channel_name = cfg.platform.channel_name();
        Self {
            id: cfg.channel_id(),
            app_id: cfg.app_id.clone(),
            app_secret: cfg.app_secret.clone(),
            username: cfg
                .username
                .clone()
                .unwrap_or_else(|| channel_name.to_string()),
            verification_token: cfg.verification_token.clone().unwrap_or_default(),
            port: cfg.port,
            allowed_users: cfg
                .allowed_users
                .iter()
                .map(|s| normalize_identity(s))
                .collect(),
            allow_external_users: cfg.allow_external_users,
            mention_only: cfg.mention_only,
            platform: cfg.platform,
            receive_mode: cfg.receive_mode,
            api_base: cfg.platform.api_base().to_string(),
            ws_base: cfg.platform.ws_base().to_string(),
            ack_reactions: cfg.ack_reactions,
            client,
            workspace: Arc::new(ChannelWorkspace::default()),
            bot_open_id: Arc::new(StdRwLock::new(None)),
            bot_identity_retry: Arc::new(Mutex::new(None)),
            tenant_token: Arc::new(RwLock::new(None)),
            dedup: Arc::new(RecentEventDedup::new(EVENT_DEDUP_WINDOW)),
        }
    }

    fn channel_name(&self) -> &'static str {
        self.platform.channel_name()
    }

    fn tenant_access_token_url(&self) -> String {
        format!("{}/auth/v3/tenant_access_token/internal", self.api_base)
    }

    fn bot_info_url(&self) -> String {
        format!("{}/bot/v3/info", self.api_base)
    }

    fn send_message_url(&self) -> String {
        format!("{}/im/v1/messages?receive_id_type=chat_id", self.api_base)
    }

    fn message_reaction_url(&self, message_id: &str) -> String {
        format!("{}/im/v1/messages/{message_id}/reactions", self.api_base)
    }

    fn image_download_url(&self, message_id: &str, image_key: &str) -> String {
        format!(
            "{}/im/v1/messages/{message_id}/resources/{image_key}?type=image",
            self.api_base
        )
    }

    fn file_download_url(&self, message_id: &str, file_key: &str) -> String {
        format!(
            "{}/im/v1/messages/{message_id}/resources/{file_key}?type=file",
            self.api_base
        )
    }

    fn is_user_allowed(&self, open_id: &str) -> bool {
        super::is_allowlisted_identity(&self.allowed_users, open_id, false)
    }

    fn resolved_bot_open_id(&self) -> Option<String> {
        self.bot_open_id.read().ok().and_then(|guard| guard.clone())
    }

    fn set_resolved_bot_open_id(&self, open_id: Option<String>) {
        if let Ok(mut guard) = self.bot_open_id.write() {
            *guard = open_id;
        }
    }

    async fn get_tenant_access_token(&self) -> Result<String, BoxError> {
        {
            let cached = self.tenant_token.read().await;
            if let Some(token) = cached.as_ref()
                && Instant::now() < token.refresh_after
            {
                return Ok(token.value.clone());
            }
        }

        let mut cached = self.tenant_token.write().await;
        if let Some(token) = cached.as_ref().filter(|t| Instant::now() < t.refresh_after) {
            return Ok(token.value.clone());
        }
        let response = self
            .client
            .post(self.tenant_access_token_url())
            .json(&serde_json::json!({
                "app_id": self.app_id,
                "app_secret": self.app_secret,
            }))
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("Lark tenant_access_token failed ({status}): {body}").into());
        }

        let data: Value = serde_json::from_str(&body)?;
        let code = extract_lark_response_code(&data).unwrap_or(-1);
        if code != 0 {
            let msg = data
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(format!("Lark tenant_access_token failed: {msg}").into());
        }

        let token = data
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .ok_or("Lark tenant_access_token response missing tenant_access_token")?
            .to_string();
        let ttl_seconds = extract_lark_token_ttl_seconds(&data);
        let refresh_after = next_token_refresh_deadline(Instant::now(), ttl_seconds);

        *cached = Some(CachedTenantToken {
            value: token.clone(),
            refresh_after,
        });

        Ok(token)
    }

    async fn invalidate_token(&self) {
        let mut cached = self.tenant_token.write().await;
        *cached = None;
    }

    async fn fetch_bot_open_id_with_token(
        &self,
        token: &str,
    ) -> Result<(reqwest::StatusCode, Value), BoxError> {
        let response = self
            .client
            .get(self.bot_info_url())
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let data = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
        Ok((status, data))
    }

    async fn refresh_bot_open_id(&self) -> Result<Option<String>, BoxError> {
        let (status, body) = self
            .with_tenant_token(
                |token| async move { self.fetch_bot_open_id_with_token(&token).await },
            )
            .await?;
        if !status.is_success() {
            return Err(format!("Lark bot info failed ({status}): {body}").into());
        }

        let code = extract_lark_response_code(&body).unwrap_or(-1);
        if code != 0 {
            return Err(format!("Lark bot info failed: code={code}, body={body}").into());
        }

        let open_id = body
            .pointer("/bot/open_id")
            .or_else(|| body.pointer("/data/bot/open_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        self.set_resolved_bot_open_id(open_id.clone());
        Ok(open_id)
    }

    async fn ensure_bot_open_id(&self) {
        if !self.mention_only || self.resolved_bot_open_id().is_some() {
            return;
        }

        let mut retry = self.bot_identity_retry.lock().await;
        if self.resolved_bot_open_id().is_some() || retry.is_some_and(|at| Instant::now() < at) {
            return;
        }
        *retry = Some(Instant::now() + Duration::from_secs(30));
        match self.refresh_bot_open_id().await {
            Ok(Some(open_id)) => log::info!("Lark resolved bot open_id: {open_id}"),
            Ok(None) => {
                log::warn!("Lark bot open_id missing; mention_only group messages will be ignored")
            }
            Err(err) => log::warn!(
                "Lark failed to resolve bot open_id: {err}; mention_only group messages will be ignored"
            ),
        }
    }

    /// Runs `request` with the cached tenant token, refreshing the token and
    /// retrying once when Lark reports it expired.
    async fn with_tenant_token<F, Fut>(
        &self,
        mut request: F,
    ) -> Result<(reqwest::StatusCode, Value), BoxError>
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<(reqwest::StatusCode, Value), BoxError>>,
    {
        let (status, body) = request(self.get_tenant_access_token().await?).await?;
        if !should_refresh_lark_tenant_token(status, &body) {
            return Ok((status, body));
        }
        self.invalidate_token().await;
        request(self.get_tenant_access_token().await?).await
    }

    async fn post_json_with_token(
        &self,
        url: &str,
        token: &str,
        body: &Value,
    ) -> Result<(reqwest::StatusCode, Value), BoxError> {
        let response = self
            .client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json; charset=utf-8")
            .json(body)
            .send()
            .await?;
        lark_response(response).await
    }

    /// Posts one message to a chat, or into the thread under `thread`.
    async fn post_message(
        &self,
        recipient: &str,
        thread: Option<&str>,
        msg_type: &str,
        content: &str,
    ) -> Result<(), BoxError> {
        let (url, body) = match thread {
            Some(root) => (
                format!("{}/im/v1/messages/{root}/reply", self.api_base),
                serde_json::json!({
                    "msg_type": msg_type,
                    "content": content,
                    "reply_in_thread": true,
                }),
            ),
            None => (
                self.send_message_url(),
                serde_json::json!({
                    "receive_id": recipient,
                    "msg_type": msg_type,
                    "content": content,
                }),
            ),
        };
        let (url, body) = (&url, &body);
        let (status, response) = self
            .with_tenant_token(
                |token| async move { self.post_json_with_token(url, &token, body).await },
            )
            .await?;
        ensure_lark_send_success(status, &response)
    }

    /// Uploads a local file or blob and returns the message type and content
    /// that refer to it. Images go up as images; everything else as a file.
    async fn upload_resource(
        &self,
        resource: &Resource,
    ) -> Result<(&'static str, Value), BoxError> {
        let bytes = local_resource_bytes(resource).await?;
        let size = bytes.len() as u64;
        let is_image = is_lark_image(resource) && size <= LARK_MAX_IMAGE_UPLOAD_BYTES;
        if !is_image && size > LARK_MAX_FILE_UPLOAD_BYTES {
            return Err(format!(
                "Lark attachment '{}' exceeds {} bytes",
                resource.name, LARK_MAX_FILE_UPLOAD_BYTES
            )
            .into());
        }

        let (kind, key_field, msg_type) = if is_image {
            ("images", "image_key", "image")
        } else {
            ("files", "file_key", "file")
        };
        let url = format!("{}/im/v1/{kind}", self.api_base);
        let file_name = file_name_for_resource(resource).to_string();
        let (url, bytes, file_name) = (&url, &bytes, &file_name);
        let (status, response) = self
            .with_tenant_token(|token| async move {
                let part = Part::bytes(bytes.clone()).file_name(file_name.clone());
                let form = if is_image {
                    Form::new()
                        .text("image_type", "message")
                        .part("image", part)
                } else {
                    Form::new()
                        .text("file_type", "stream")
                        .text("file_name", file_name.clone())
                        .part("file", part)
                };
                let response = self
                    .client
                    .post(url)
                    .header("Authorization", format!("Bearer {token}"))
                    .multipart(form)
                    .send()
                    .await?;
                lark_response(response).await
            })
            .await?;
        ensure_lark_send_success(status, &response)?;

        let key = response
            .pointer(&format!("/data/{key_field}"))
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Lark upload response missing {key_field}: {response}"))?;
        Ok((msg_type, serde_json::json!({ key_field: key })))
    }

    async fn try_add_ack_reaction(&self, message_id: &str, emoji_type: &str) {
        if message_id.trim().is_empty() {
            return;
        }

        let url = &self.message_reaction_url(message_id);
        let body = &serde_json::json!({
            "reaction_type": {
                "emoji_type": emoji_type,
            }
        });
        match self
            .with_tenant_token(
                |token| async move { self.post_json_with_token(url, &token, body).await },
            )
            .await
        {
            Ok((status, body))
                if status.is_success() && extract_lark_response_code(&body).unwrap_or(0) == 0 => {}
            Ok((status, body)) => log::debug!("Lark add ACK reaction failed ({status}): {body}"),
            Err(err) => log::debug!("Lark failed to add ACK reaction: {err}"),
        }
    }

    async fn get_ws_endpoint(&self) -> Result<(String, WsClientConfig), BoxError> {
        let response = self
            .client
            .post(format!("{}/callback/ws/endpoint", self.ws_base))
            .header("locale", self.platform.locale_header())
            .json(&serde_json::json!({
                "AppID": self.app_id,
                "AppSecret": self.app_secret,
            }))
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("Lark WS endpoint failed ({status}): {body}").into());
        }

        let data: WsEndpointResp = serde_json::from_str(&body)?;
        if data.code != 0 {
            return Err(format!(
                "Lark WS endpoint failed: code={} msg={}",
                data.code,
                data.msg.as_deref().unwrap_or("unknown")
            )
            .into());
        }

        let endpoint = data.data.ok_or("Lark WS endpoint response missing data")?;
        Ok((endpoint.url, endpoint.client_config.unwrap_or_default()))
    }

    async fn listen_ws(
        &self,
        cancel_token: CancellationToken,
        tx: mpsc::Sender<ChannelMessage>,
    ) -> Result<(), BoxError> {
        let (events, mut incoming) = mpsc::channel::<Value>(64);
        let receive = self.receive_ws(cancel_token.clone(), events);
        let process = async {
            while let Some(event) = incoming.recv().await {
                if let Some(message) = self.parse_event_object(&event).await {
                    if self.ack_reactions
                        && let Some(id) =
                            event.pointer("/message/message_id").and_then(Value::as_str)
                    {
                        self.spawn_ack_reaction(id.to_string());
                    }
                    if tx.send(message).await.is_err() {
                        break;
                    }
                }
            }
        };
        let process = async {
            tokio::select! { _ = cancel_token.cancelled() => {}, _ = process => {} }
        };
        let (result, ()) = tokio::join!(receive, process);
        result
    }

    async fn receive_ws(
        &self,
        cancel_token: CancellationToken,
        events: mpsc::Sender<Value>,
    ) -> Result<(), BoxError> {
        self.ensure_bot_open_id().await;
        let (wss_url, client_config) = self.get_ws_endpoint().await?;
        let service_id = service_id_from_ws_url(&wss_url);

        log::info!("Lark channel {} connecting to websocket", self.id());
        let ws_stream = tokio::select! {
            _ = cancel_token.cancelled() => return Ok(()),
            result = super::websocket::connect(&self.client, &wss_url) => result?,
        };
        let (mut write, mut read) = ws_stream.split();

        let mut ping_secs = client_config.ping_interval.unwrap_or(120).max(10);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(ping_secs));
        let mut timeout_check = tokio::time::interval(Duration::from_secs(10));
        heartbeat.tick().await;

        let mut seq = 0_u64;
        send_lark_ws_ping(&mut write, &mut seq, service_id).await?;
        let mut last_recv = Instant::now();
        type FragEntry = (Vec<Option<Vec<u8>>>, Instant);
        let mut frag_cache: HashMap<String, FragEntry> = HashMap::new();

        log::info!("Lark channel {} listening for messages", self.id());

        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => return Ok(()),
                _ = events.closed() => return Ok(()),
                _ = heartbeat.tick() => {
                    if send_lark_ws_ping(&mut write, &mut seq, service_id).await.is_err() {
                        return Ok(());
                    }
                    let cutoff = Instant::now()
                        .checked_sub(Duration::from_secs(300))
                        .unwrap_or_else(Instant::now);
                    frag_cache.retain(|_, (_, created_at)| *created_at > cutoff);
                }
                _ = timeout_check.tick() => {
                    if last_recv.elapsed() > LARK_WS_HEARTBEAT_TIMEOUT {
                        log::warn!("Lark websocket heartbeat timeout");
                        return Ok(());
                    }
                }
                message = read.next() => {
                    let raw = match message {
                        Some(Ok(ws_msg)) => {
                            if should_refresh_last_recv(&ws_msg) {
                                last_recv = Instant::now();
                            }
                            match ws_msg {
                                WsMsg::Binary(bytes) => bytes,
                                WsMsg::Ping(payload) => {
                                    let _ = write.send(WsMsg::Pong(payload)).await;
                                    continue;
                                }
                                WsMsg::Close(_) => return Ok(()),
                                _ => continue,
                            }
                        }
                        Some(Err(err)) => {
                            log::warn!("Lark websocket read error: {err}");
                            return Ok(());
                        }
                        None => return Ok(()),
                    };

                    let frame = match PbFrame::decode(raw.as_ref()) {
                        Ok(frame) => frame,
                        Err(err) => {
                            log::debug!("Lark websocket frame decode error: {err}");
                            continue;
                        }
                    };

                    if frame.method == 0 {
                        if frame.header_value("type") == "pong"
                            && let Some(payload) = &frame.payload
                            && let Ok(cfg) = serde_json::from_slice::<WsClientConfig>(payload)
                            && let Some(next_ping_secs) = cfg.ping_interval.map(|secs| secs.max(10))
                            && next_ping_secs != ping_secs
                        {
                            ping_secs = next_ping_secs;
                            heartbeat = tokio::time::interval(Duration::from_secs(ping_secs));
                        }
                        continue;
                    }

                    let mut ack = frame.clone();
                    ack.payload = Some(br#"{"code":200,"headers":{},"data":[]}"#.to_vec());
                    ack.headers.push(PbHeader {
                        key: "biz_rt".to_string(),
                        value: "0".to_string(),
                    });
                    let payload = match reassemble_lark_ws_payload(frame, &mut frag_cache) {
                        Some(payload) => payload,
                        None => {
                            write.send(WsMsg::Binary(ack.encode_to_vec().into())).await?;
                            continue;
                        }
                    };

                    let event: LarkEventEnvelope = match serde_json::from_slice(&payload) {
                        Ok(event) => event,
                        Err(err) => {
                            // Ack anyway: a payload that cannot be parsed now
                            // would only be redelivered and fail again.
                            log::debug!("Lark websocket event JSON parse error: {err}");
                            write.send(WsMsg::Binary(ack.encode_to_vec().into())).await?;
                            continue;
                        }
                    };
                    if event.header.event_type == "im.message.receive_v1" {
                        events.try_send(event.event).map_err(|_| "Lark inbound event queue unavailable")?;
                    }
                    write.send(WsMsg::Binary(ack.encode_to_vec().into())).await?;
                }
            }
        }
    }

    async fn listen_http(
        &self,
        cancel_token: CancellationToken,
        tx: mpsc::Sender<ChannelMessage>,
    ) -> Result<(), BoxError> {
        self.ensure_bot_open_id().await;
        let port = self.port.ok_or("Lark webhook mode requires port")?;
        let listener =
            tokio::net::TcpListener::bind(std::net::SocketAddr::from(([0, 0, 0, 0], port))).await?;
        self.serve_http_webhook(listener, cancel_token, tx).await
    }

    async fn serve_http_webhook(
        &self,
        listener: tokio::net::TcpListener,
        cancel_token: CancellationToken,
        tx: mpsc::Sender<ChannelMessage>,
    ) -> Result<(), BoxError> {
        use axum::{Json, Router, extract::State, routing::post};

        #[derive(Clone)]
        struct AppState {
            verification_token: String,
            events: mpsc::Sender<Value>,
        }

        async fn handle_event(
            State(state): State<AppState>,
            Json(payload): Json<Value>,
        ) -> axum::response::Response {
            use axum::http::StatusCode;
            use axum::response::IntoResponse;

            if let Some(challenge) = payload.get("challenge").and_then(Value::as_str) {
                if !webhook_token_matches(&state.verification_token, &payload) {
                    return (StatusCode::FORBIDDEN, "invalid token").into_response();
                }
                return (
                    StatusCode::OK,
                    Json(serde_json::json!({ "challenge": challenge })),
                )
                    .into_response();
            }

            if !webhook_token_matches(&state.verification_token, &payload) {
                return (StatusCode::FORBIDDEN, "invalid token").into_response();
            }

            if payload
                .pointer("/header/event_type")
                .and_then(Value::as_str)
                == Some("im.message.receive_v1")
                && state.events.try_send(payload).is_err()
            {
                return (StatusCode::SERVICE_UNAVAILABLE, "event queue busy").into_response();
            }

            (StatusCode::OK, "ok").into_response()
        }

        let (events, mut incoming) = mpsc::channel::<Value>(256);
        let worker_channel = Arc::new(self.clone());
        let worker_cancel = cancel_token.clone();
        let worker = tokio::spawn(async move {
            loop {
                let payload = tokio::select! {
                    _ = worker_cancel.cancelled() => break,
                    item = incoming.recv() => match item {
                        Some(payload) => payload,
                        None => break,
                    },
                };
                let messages = worker_channel.parse_event_payload(&payload).await;
                if !messages.is_empty()
                    && worker_channel.ack_reactions
                    && let Some(message_id) = payload
                        .pointer("/event/message/message_id")
                        .and_then(Value::as_str)
                {
                    worker_channel.spawn_ack_reaction(message_id.to_string());
                }
                for message in messages {
                    if tx.send(message).await.is_err() {
                        return;
                    }
                }
            }
        });

        let addr = listener.local_addr()?;
        let state = AppState {
            verification_token: self.verification_token.clone(),
            events,
        };
        let app = Router::new()
            .route("/lark", post(handle_event))
            .with_state(state);
        log::info!("Lark webhook listener started on {addr}");

        let serve_res = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                cancel_token.cancelled().await;
            })
            .await;
        let _ = worker.await;
        serve_res?;

        Ok(())
    }

    async fn parse_event_payload(&self, payload: &Value) -> Vec<ChannelMessage> {
        let event_type = payload
            .pointer("/header/event_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if event_type != "im.message.receive_v1" {
            return Vec::new();
        }

        let Some(event) = payload.get("event") else {
            return Vec::new();
        };

        self.parse_event_object(event).await.into_iter().collect()
    }

    async fn parse_event_object(&self, event: &Value) -> Option<ChannelMessage> {
        let recv = match LarkReceiveEvent::deserialize(event) {
            Ok(recv) => recv,
            Err(err) => {
                log::debug!("Lark event parse error: {err}");
                return None;
            }
        };

        if matches!(recv.sender.sender_type.as_str(), "app" | "bot") {
            return None;
        }

        let sender_open_id = recv.sender.sender_id.open_id.as_deref().unwrap_or("");
        let trusted_user = self.is_user_allowed(sender_open_id);
        if !trusted_user && !self.allow_external_users {
            log::warn!("Lark ignoring message from unauthorized user: open_id={sender_open_id}");
            return None;
        }

        let lark_message = recv.message;
        if self.dedup.is_duplicate(&lark_message.message_id) {
            return None;
        }

        if lark_message.chat_type == "group" && self.mention_only {
            self.ensure_bot_open_id().await;
            let post_mentions = if lark_message.message_type == "post" {
                parse_post_content_details(&lark_message.content)
                    .map(|p| p.mentioned_open_ids)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            if !should_respond_in_group(
                true,
                self.resolved_bot_open_id().as_deref(),
                &lark_message.mentions,
                &post_mentions,
            ) {
                return None;
            }
        }
        let parsed = self
            .parse_message_content(
                &lark_message.message_type,
                &lark_message.content,
                &lark_message.message_id,
            )
            .await?;

        let content = strip_at_placeholders(&parsed.content).trim().to_string();
        if content.is_empty() && parsed.attachments.is_empty() {
            return None;
        }

        let timestamp = lark_message
            .create_time
            .as_deref()
            .and_then(|time| time.parse::<u64>().ok())
            .unwrap_or_else(unix_ms);

        let mut extra = std::collections::BTreeMap::new();
        let thread = lark_message
            .root_id
            .filter(|id| !id.is_empty())
            .or_else(|| {
                lark_message
                    .thread_id
                    .as_ref()
                    .filter(|id| !id.is_empty())
                    .map(|_| lark_message.message_id.clone())
            });
        if let Some(id) = lark_message.thread_id {
            extra.insert("thread_id".to_string(), id.into());
        }
        if let Some(id) = &thread {
            extra.insert("root_id".to_string(), id.clone().into());
        }
        extra.insert("message_id".to_string(), lark_message.message_id.into());
        extra.insert("chat_id".to_string(), lark_message.chat_id.clone().into());
        extra.insert("open_id".to_string(), sender_open_id.to_string().into());
        extra.insert("message_type".to_string(), lark_message.message_type.into());

        Some(ChannelMessage {
            sender: sender_open_id.to_string(),
            external_user: (!trusted_user).then_some(true),
            reply_target: lark_message.chat_id,
            content,
            channel: self.id(),
            timestamp,
            thread,
            attachments: parsed.attachments,
            extra,
            ..Default::default()
        })
    }

    async fn parse_message_content(
        &self,
        message_type: &str,
        content: &str,
        message_id: &str,
    ) -> Option<ParsedMessageContent> {
        match message_type {
            "text" => serde_json::from_str::<Value>(content)
                .ok()
                .and_then(|value| {
                    value
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(|text| ParsedMessageContent::text(text.to_string()))
                }),
            "post" => parse_post_content_details(content).map(|details| ParsedMessageContent {
                content: details.text,
                attachments: Vec::new(),
            }),
            "list" => parse_list_content(content).map(ParsedMessageContent::text),
            "image" => self.parse_image_message(message_id, content).await,
            "file" => self.parse_file_message(message_id, content).await,
            "audio" => self.parse_audio_message(message_id, content).await,
            _ => {
                log::debug!("Lark skipping unsupported message type: {message_type}");
                None
            }
        }
    }

    async fn parse_image_message(
        &self,
        message_id: &str,
        content: &str,
    ) -> Option<ParsedMessageContent> {
        let image_key = serde_json::from_str::<Value>(content)
            .ok()
            .and_then(|value| {
                value
                    .get("image_key")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })?;

        match self.download_image_resource(message_id, &image_key).await {
            Some(resource) => Some(ParsedMessageContent::with_attachment(
                format!("[Image: {}]", resource.name),
                resource,
            )),
            None => Some(ParsedMessageContent::text(format!(
                "[Image: {image_key} | download failed]"
            ))),
        }
    }

    async fn parse_file_message(
        &self,
        message_id: &str,
        content: &str,
    ) -> Option<ParsedMessageContent> {
        let value = serde_json::from_str::<Value>(content).ok()?;
        let file_key = value.get("file_key").and_then(Value::as_str)?.to_string();
        let file_name = value
            .get("file_name")
            .and_then(Value::as_str)
            .unwrap_or(&file_key);

        match self
            .download_file_resource(message_id, &file_key, file_name)
            .await
        {
            Some(resource) => Some(ParsedMessageContent::with_attachment(
                format!("[File: {}]", resource.name),
                resource,
            )),
            None => Some(ParsedMessageContent::text(format!(
                "[File: {file_name} | download failed]"
            ))),
        }
    }

    async fn parse_audio_message(
        &self,
        message_id: &str,
        content: &str,
    ) -> Option<ParsedMessageContent> {
        let value = serde_json::from_str::<Value>(content).ok()?;
        let file_key = value.get("file_key").and_then(Value::as_str)?.to_string();
        match self.download_audio_resource(message_id, &file_key).await {
            Some(resource) => Some(ParsedMessageContent::with_attachment(
                String::new(),
                resource,
            )),
            None => Some(ParsedMessageContent::text(
                "[Audio message | download failed]".to_string(),
            )),
        }
    }

    async fn download_image_resource(&self, message_id: &str, image_key: &str) -> Option<Resource> {
        let bytes = match self
            .get_authorized_bytes(
                &self.image_download_url(message_id, image_key),
                LARK_MAX_FILE_DOWNLOAD_BYTES,
                "Lark image download",
            )
            .await
        {
            Ok(result) => result,
            Err(err) => {
                log::warn!("Lark failed to download image {image_key}: {err}");
                return None;
            }
        };

        let mut resource = resource_from_bytes(image_key.to_string(), bytes, "Lark image");
        self.workspace
            .store_resource_lossy(&mut resource, Some(message_id), "Lark image")
            .await;
        Some(resource)
    }

    async fn download_file_resource(
        &self,
        message_id: &str,
        file_key: &str,
        file_name: &str,
    ) -> Option<Resource> {
        let bytes = match self
            .get_authorized_bytes(
                &self.file_download_url(message_id, file_key),
                LARK_MAX_FILE_DOWNLOAD_BYTES,
                "Lark file download",
            )
            .await
        {
            Ok(result) => result,
            Err(err) => {
                log::warn!("Lark failed to download file {file_key}: {err}");
                return None;
            }
        };

        let mut resource = resource_from_bytes(file_name.to_string(), bytes, "Lark file");
        self.workspace
            .store_resource_lossy(&mut resource, Some(message_id), "Lark file")
            .await;
        Some(resource)
    }

    async fn download_audio_resource(&self, message_id: &str, file_key: &str) -> Option<Resource> {
        let bytes = match self
            .get_authorized_bytes(
                &self.file_download_url(message_id, file_key),
                LARK_MAX_AUDIO_BYTES,
                "Lark audio download",
            )
            .await
        {
            Ok(result) => result,
            Err(err) => {
                log::warn!("Lark failed to download audio {file_key}: {err}");
                return None;
            }
        };

        let mut resource = resource_from_bytes(file_key.to_string(), bytes, "Lark audio");
        self.workspace
            .store_resource_lossy(&mut resource, Some(message_id), "Lark audio")
            .await;
        Some(resource)
    }

    async fn get_authorized_bytes(
        &self,
        url: &str,
        max_bytes: u64,
        context: &str,
    ) -> Result<Vec<u8>, BoxError> {
        let mut token = self.get_tenant_access_token().await?;
        let mut retried = false;

        loop {
            let response = self
                .client
                .get(url)
                .header("Authorization", format!("Bearer {token}"))
                .send()
                .await?;
            let status = response.status();

            if status.is_success() {
                return crate::util::http_client::read_limited_body(response, max_bytes, context)
                    .await;
            }

            let body = response.text().await.unwrap_or_default();
            let parsed = serde_json::from_str::<Value>(&body).unwrap_or(Value::Null);
            if should_refresh_lark_tenant_token(status, &parsed) && !retried {
                self.invalidate_token().await;
                token = self.get_tenant_access_token().await?;
                retried = true;
                continue;
            }

            return Err(format!("{context} failed ({status}): {body}").into());
        }
    }

    fn spawn_ack_reaction(&self, message_id: String) {
        let channel = self.clone();
        tokio::spawn(async move {
            channel
                .try_add_ack_reaction(&message_id, random_from_pool(LARK_ACK_REACTIONS))
                .await;
        });
    }
}

#[async_trait]
impl Channel for LarkChannel {
    fn username(&self) -> &str {
        &self.username
    }

    fn id(&self) -> String {
        format!("{}:{}", self.channel_name(), self.id)
    }

    fn set_workspace(&self, workspace: PathBuf) {
        self.workspace.set_path(workspace);
    }

    async fn send(&self, message: &SendMessage) -> Result<(), BoxError> {
        // HTTP attachments are linked from the card; local files and blobs are
        // uploaded and sent as their own messages.
        let (links, uploads): (Vec<&Resource>, Vec<&Resource>) = message
            .attachments
            .iter()
            .partition(|resource| resource.uri.as_deref().is_some_and(is_http_url));
        let content = markdown_with_links(&message.content, &links);
        let thread = message.thread.as_deref().filter(|t| !t.is_empty());
        let mut delivered = 0;

        if !content.trim().is_empty() || uploads.is_empty() {
            let content = if content.trim().is_empty() {
                "…"
            } else {
                content.as_str()
            };
            for chunk in split_markdown_chunks(content, LARK_CARD_MARKDOWN_MAX_BYTES) {
                let card = build_card_content(chunk);
                send_step(&mut delivered, || {
                    self.post_message(&message.recipient, thread, "interactive", &card)
                })
                .await?;
            }
        }

        for resource in uploads {
            send_step(&mut delivered, || async {
                let (msg_type, content) = self.upload_resource(resource).await?;
                self.post_message(&message.recipient, thread, msg_type, &content.to_string())
                    .await
            })
            .await?;
        }
        Ok(())
    }

    async fn listen(
        &self,
        cancel_token: CancellationToken,
        tx: mpsc::Sender<ChannelMessage>,
    ) -> Result<(), BoxError> {
        match self.receive_mode {
            config::LarkReceiveMode::Websocket => self.listen_ws(cancel_token, tx).await,
            config::LarkReceiveMode::Webhook => self.listen_http(cancel_token, tx).await,
        }
    }
}

struct ParsedMessageContent {
    content: String,
    attachments: Vec<Resource>,
}

impl ParsedMessageContent {
    fn text(content: String) -> Self {
        Self {
            content,
            attachments: Vec::new(),
        }
    }

    fn with_attachment(content: String, resource: Resource) -> Self {
        Self {
            content,
            attachments: vec![resource],
        }
    }
}

struct ParsedPostContent {
    text: String,
    mentioned_open_ids: Vec<String>,
}

async fn send_lark_ws_ping<S, E>(
    write: &mut S,
    seq: &mut u64,
    service_id: i32,
) -> Result<(), BoxError>
where
    S: Sink<WsMsg, Error = E> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    *seq = seq.wrapping_add(1);
    let ping = PbFrame {
        seq_id: *seq,
        log_id: 0,
        service: service_id,
        method: 0,
        headers: vec![PbHeader {
            key: "type".to_string(),
            value: "ping".to_string(),
        }],
        payload: None,
    };
    write
        .send(WsMsg::Binary(ping.encode_to_vec().into()))
        .await?;
    Ok(())
}

fn service_id_from_ws_url(url: &str) -> i32 {
    url.split('?')
        .nth(1)
        .and_then(|query| {
            query
                .split('&')
                .find(|part| part.starts_with("service_id="))
                .and_then(|part| part.split('=').nth(1))
                .and_then(|value| value.parse::<i32>().ok())
        })
        .unwrap_or(0)
}

fn should_refresh_last_recv(message: &WsMsg) -> bool {
    matches!(message, WsMsg::Binary(_) | WsMsg::Ping(_) | WsMsg::Pong(_))
}

type FragCache = HashMap<String, (Vec<Option<Vec<u8>>>, Instant)>;

fn reassemble_lark_ws_payload(frame: PbFrame, frag_cache: &mut FragCache) -> Option<Vec<u8>> {
    if frame.header_value("type") != "event" {
        return None;
    }

    let msg_id = frame.header_value("message_id").to_string();
    let sum = frame
        .header_value("sum")
        .parse::<usize>()
        .unwrap_or(1)
        .max(1);
    let seq_num = frame.header_value("seq").parse::<usize>().unwrap_or(0);

    if sum == 1 || msg_id.is_empty() || seq_num >= sum {
        return Some(frame.payload.unwrap_or_default());
    }

    let entry = frag_cache
        .entry(msg_id.clone())
        .or_insert_with(|| (vec![None; sum], Instant::now()));
    if entry.0.len() != sum {
        *entry = (vec![None; sum], Instant::now());
    }
    entry.0[seq_num] = frame.payload;

    if !entry.0.iter().all(Option::is_some) {
        return None;
    }

    let payload = entry
        .0
        .iter()
        .flat_map(|slot| slot.as_deref().unwrap_or(&[]))
        .copied()
        .collect::<Vec<_>>();
    frag_cache.remove(&msg_id);
    Some(payload)
}

fn build_card_content(markdown: &str) -> String {
    serde_json::json!({
        "schema": "2.0",
        "body": {
            "elements": [{
                "tag": "markdown",
                "content": markdown,
            }]
        }
    })
    .to_string()
}

fn split_markdown_chunks(text: &str, max_bytes: usize) -> Vec<&str> {
    if text.len() <= max_bytes {
        return vec![text];
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        if start + max_bytes >= text.len() {
            chunks.push(&text[start..]);
            break;
        }

        let mut end = start + max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let search_region = &text[start..end];
        let split_at = search_region
            .rfind('\n')
            .map(|position| start + position + 1)
            .unwrap_or(end);
        let split_at = if text.is_char_boundary(split_at) {
            split_at
        } else {
            (start..split_at)
                .rev()
                .find(|index| text.is_char_boundary(*index))
                .unwrap_or(start)
        };

        if split_at <= start {
            let forced = (end..=text.len())
                .find(|index| text.is_char_boundary(*index))
                .unwrap_or(text.len());
            chunks.push(&text[start..forced]);
            start = forced;
        } else {
            chunks.push(&text[start..split_at]);
            start = split_at;
        }
    }

    chunks
}

fn extract_lark_response_code(body: &Value) -> Option<i64> {
    body.get("code").and_then(Value::as_i64)
}

fn should_refresh_lark_tenant_token(status: reqwest::StatusCode, body: &Value) -> bool {
    status == reqwest::StatusCode::UNAUTHORIZED
        || extract_lark_response_code(body) == Some(LARK_INVALID_ACCESS_TOKEN_CODE)
}

fn extract_lark_token_ttl_seconds(body: &Value) -> u64 {
    body.get("expire")
        .or_else(|| body.get("expires_in"))
        .and_then(Value::as_u64)
        .unwrap_or(LARK_DEFAULT_TOKEN_TTL.as_secs())
        .max(1)
}

fn next_token_refresh_deadline(now: Instant, ttl_seconds: u64) -> Instant {
    let ttl = Duration::from_secs(ttl_seconds.max(1));
    now + ttl
        .checked_sub(LARK_TOKEN_REFRESH_SKEW)
        .unwrap_or(Duration::from_secs(1))
}

/// Reads a Lark API response. Non-2xx statuses other than 401 become send
/// errors (retryable for 429/5xx); a 401 is returned so the caller can
/// refresh the tenant token.
async fn lark_response(
    response: reqwest::Response,
) -> Result<(reqwest::StatusCode, Value), BoxError> {
    let status = response.status();
    let headers = response.headers().clone();
    let raw = response.text().await?;
    if !status.is_success() && status != reqwest::StatusCode::UNAUTHORIZED {
        return Err(http_send_error(status, &headers, &raw));
    }
    let data =
        serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| serde_json::json!({ "raw": raw }));
    Ok((status, data))
}

fn ensure_lark_send_success(status: reqwest::StatusCode, body: &Value) -> Result<(), BoxError> {
    if !status.is_success() {
        return Err(format!("Lark send failed: status={status}, body={body}").into());
    }

    let code = extract_lark_response_code(body).unwrap_or(-1);
    if code != 0 {
        return Err(format!("Lark send failed: code={code}, body={body}").into());
    }

    Ok(())
}

fn is_lark_image(resource: &Resource) -> bool {
    let mime_type = resource.mime_type.as_deref().unwrap_or_default();
    // Lark does not accept SVG as an image message.
    mime_type != "image/svg+xml"
        && (mime_type.starts_with("image/")
            || resource
                .tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case("image")))
}

fn markdown_with_links(content: &str, links: &[&Resource]) -> String {
    if links.is_empty() {
        return content.to_string();
    }

    let mut lines = Vec::new();
    if !content.trim().is_empty() {
        lines.push(content.trim().to_string());
    }
    lines.push("Attachments:".to_string());
    for resource in links {
        let name = file_name_for_resource(resource);
        let uri = resource.uri.as_deref().unwrap_or_default();
        lines.push(format!("- [{name}]({uri})"));
    }
    lines.join("\n")
}

fn parse_post_content_details(content: &str) -> Option<ParsedPostContent> {
    let parsed = serde_json::from_str::<Value>(content).ok()?;
    let locale = parsed.get("content").map(|_| &parsed).or_else(|| {
        parsed
            .get("zh_cn")
            .or_else(|| parsed.get("en_us"))
            .or_else(|| {
                parsed
                    .as_object()
                    .and_then(|object| object.values().find(|value| value.is_object()))
            })
    })?;

    let mut text = String::new();
    let mut mentioned_open_ids = Vec::new();

    if let Some(title) = locale
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
    {
        text.push_str(title);
        text.push_str("\n\n");
    }

    if let Some(paragraphs) = locale.get("content").and_then(Value::as_array) {
        for paragraph in paragraphs {
            if let Some(elements) = paragraph.as_array() {
                for element in elements {
                    match element.get("tag").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(value) = element.get("text").and_then(Value::as_str) {
                                text.push_str(value);
                            }
                        }
                        "a" => text.push_str(
                            element
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|value| !value.is_empty())
                                .or_else(|| element.get("href").and_then(Value::as_str))
                                .unwrap_or(""),
                        ),
                        "at" => {
                            let name = element
                                .get("user_name")
                                .and_then(Value::as_str)
                                .or_else(|| element.get("user_id").and_then(Value::as_str))
                                .unwrap_or("user");
                            text.push('@');
                            text.push_str(name);
                            if let Some(open_id) = element
                                .get("user_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                            {
                                mentioned_open_ids.push(open_id.to_string());
                            }
                        }
                        _ => {
                            if let Some(value) = element.get("text").and_then(Value::as_str) {
                                text.push_str(value);
                            }
                        }
                    }
                }
                text.push('\n');
            }
        }
    }

    let text = text.trim().to_string();
    (!text.is_empty()).then_some(ParsedPostContent {
        text,
        mentioned_open_ids,
    })
}

fn parse_list_content(content: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(content).ok()?;
    let items = parsed
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| parsed.get("content").and_then(Value::as_array))?;
    let mut lines = Vec::new();
    collect_list_items(items, &mut lines, 0);
    let text = lines.join("\n").trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn collect_list_items(items: &[Value], lines: &mut Vec<String>, depth: usize) {
    let indent = "  ".repeat(depth);
    for item in items {
        let (inline_elements, children) = if let Some(array) = item.as_array() {
            (array.as_slice(), None)
        } else if let Some(object) = item.as_object() {
            let inline_elements = object
                .get("content")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let children = object.get("children").and_then(Value::as_array);
            (inline_elements, children)
        } else {
            continue;
        };

        let mut text = String::new();
        for element in inline_elements {
            if let Some(inner) = element.as_array() {
                for inner_element in inner {
                    extract_inline_text(inner_element, &mut text);
                }
            } else {
                extract_inline_text(element, &mut text);
            }
        }

        let text = text.trim();
        if !text.is_empty() {
            lines.push(format!("{indent}- {text}"));
        }

        if let Some(children) = children {
            collect_list_items(children, lines, depth + 1);
        }
    }
}

fn extract_inline_text(element: &Value, out: &mut String) {
    match element.get("tag").and_then(Value::as_str).unwrap_or("") {
        "text" => {
            if let Some(value) = element.get("text").and_then(Value::as_str) {
                out.push_str(value);
            }
        }
        "a" => out.push_str(
            element
                .get("text")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .or_else(|| element.get("href").and_then(Value::as_str))
                .unwrap_or(""),
        ),
        "at" => {
            let name = element
                .get("user_name")
                .and_then(Value::as_str)
                .or_else(|| element.get("user_id").and_then(Value::as_str))
                .unwrap_or("user");
            out.push('@');
            out.push_str(name);
        }
        _ => {}
    }
}

fn strip_at_placeholders(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '@' {
            let rest = &text[index + ch.len_utf8()..];
            if let Some(after) = rest.strip_prefix("_user_") {
                let skip = "_user_".len()
                    + after
                        .chars()
                        .take_while(|candidate| candidate.is_ascii_digit())
                        .count();
                for _ in 0..skip {
                    chars.next();
                }
                if chars.peek().is_some_and(|(_, candidate)| *candidate == ' ') {
                    chars.next();
                }
                continue;
            }
        }
        result.push(ch);
    }
    result
}

fn mention_matches_bot_open_id(mention: &Value, bot_open_id: &str) -> bool {
    mention
        .pointer("/id/open_id")
        .or_else(|| mention.pointer("/open_id"))
        .and_then(Value::as_str)
        .is_some_and(|value| value == bot_open_id)
}

fn should_respond_in_group(
    mention_only: bool,
    bot_open_id: Option<&str>,
    mentions: &[Value],
    post_mentioned_open_ids: &[String],
) -> bool {
    if !mention_only {
        return true;
    }
    let Some(bot_open_id) = bot_open_id.filter(|value| !value.is_empty()) else {
        return false;
    };
    mentions
        .iter()
        .any(|mention| mention_matches_bot_open_id(mention, bot_open_id))
        || post_mentioned_open_ids
            .iter()
            .any(|open_id| open_id == bot_open_id)
}

fn webhook_token_matches(verification_token: &str, payload: &Value) -> bool {
    // Fail closed: webhook mode requires a configured token (enforced at
    // startup), so an empty token must never accept events.
    let verification_token = verification_token.trim();
    !verification_token.is_empty()
        && payload
            .get("token")
            .or_else(|| payload.pointer("/header/token"))
            .and_then(Value::as_str)
            .is_some_and(|token| token == verification_token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::http_client::new_reqwest_client;

    fn test_config() -> config::LarkChannelSettings {
        config::LarkChannelSettings {
            id: Some("test".to_string()),
            user: None,
            app_id: "cli_test_app_id".to_string(),
            app_secret: "test_app_secret".to_string(),
            username: Some("anda-lark".to_string()),
            verification_token: Some("test_verification_token".to_string()),
            port: None,
            allowed_users: vec!["ou_testuser123".to_string()],
            allow_external_users: false,
            mention_only: true,
            platform: config::LarkPlatform::Lark,
            receive_mode: config::LarkReceiveMode::Websocket,
            ack_reactions: true,
        }
    }

    fn test_channel() -> LarkChannel {
        let channel = LarkChannel::new(&test_config(), new_reqwest_client());
        channel.set_resolved_bot_open_id(Some("ou_bot".to_string()));
        channel
    }

    #[test]
    fn lark_channel_identity() {
        let channel = test_channel();
        assert_eq!(channel.username(), "anda-lark");
        assert_eq!(channel.id(), "lark:test");
    }

    #[test]
    fn lark_user_allowed_exact() {
        let channel = test_channel();
        assert!(channel.is_user_allowed("ou_testuser123"));
        assert!(!channel.is_user_allowed("ou_other"));
    }

    #[test]
    fn lark_group_response_requires_matching_bot_mention() {
        let mentions = vec![serde_json::json!({ "id": { "open_id": "ou_other" } })];
        assert!(!should_respond_in_group(
            true,
            Some("ou_bot"),
            &mentions,
            &[]
        ));

        let mentions = vec![serde_json::json!({ "id": { "open_id": "ou_bot" } })];
        assert!(should_respond_in_group(
            true,
            Some("ou_bot"),
            &mentions,
            &[]
        ));
    }

    #[test]
    fn lark_should_refresh_token_on_http_401_or_body_code() {
        assert!(should_refresh_lark_tenant_token(
            reqwest::StatusCode::UNAUTHORIZED,
            &serde_json::json!({ "code": 0 })
        ));
        assert!(should_refresh_lark_tenant_token(
            reqwest::StatusCode::OK,
            &serde_json::json!({ "code": LARK_INVALID_ACCESS_TOKEN_CODE })
        ));
    }

    #[test]
    fn lark_extract_token_ttl_seconds_supports_expire_and_expires_in() {
        assert_eq!(
            extract_lark_token_ttl_seconds(&serde_json::json!({ "expire": 7200 })),
            7200
        );
        assert_eq!(
            extract_lark_token_ttl_seconds(&serde_json::json!({ "expires_in": 3600 })),
            3600
        );
    }

    #[test]
    fn lark_next_token_refresh_deadline_reserves_refresh_skew() {
        let now = Instant::now();
        assert_eq!(
            next_token_refresh_deadline(now, 7200).duration_since(now),
            Duration::from_secs(7080)
        );
        assert_eq!(
            next_token_refresh_deadline(now, 60).duration_since(now),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn webhook_token_is_always_required() {
        let valid = serde_json::json!({ "token": "test_verification_token" });
        let valid_v2 = serde_json::json!({
            "schema": "2.0",
            "header": {"token": "test_verification_token"},
        });
        let wrong = serde_json::json!({ "token": "wrong" });
        let wrong_v2 = serde_json::json!({
            "schema": "2.0",
            "header": {"token": "wrong"},
        });
        let missing = serde_json::json!({});

        assert!(webhook_token_matches("test_verification_token", &valid));
        assert!(webhook_token_matches("test_verification_token", &valid_v2));
        assert!(!webhook_token_matches("test_verification_token", &wrong));
        assert!(!webhook_token_matches("test_verification_token", &wrong_v2));
        assert!(!webhook_token_matches("test_verification_token", &missing));
        // Fail closed: an empty configured token must never accept events.
        assert!(!webhook_token_matches("", &missing));
        assert!(!webhook_token_matches("   ", &missing));
        assert!(!webhook_token_matches(
            "",
            &serde_json::json!({ "token": "" })
        ));
    }

    #[test]
    fn build_lark_channels_rejects_webhook_without_verification_token() {
        let cfg = vec![config::LarkChannelSettings {
            app_id: "cli_a".to_string(),
            app_secret: "secret".to_string(),
            receive_mode: config::LarkReceiveMode::Webhook,
            port: Some(8090),
            verification_token: None,
            ..Default::default()
        }];
        let err = match build_lark_channels(&cfg, new_reqwest_client()) {
            Ok(_) => panic!("webhook mode without verification_token must be rejected"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("verification_token"), "{err}");
    }

    #[test]
    fn split_markdown_chunks_keeps_chunks_under_limit() {
        let text = "a".repeat(LARK_CARD_MARKDOWN_MAX_BYTES + 10);
        let chunks = split_markdown_chunks(&text, LARK_CARD_MARKDOWN_MAX_BYTES);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].len() <= LARK_CARD_MARKDOWN_MAX_BYTES);
        assert!(chunks[1].len() <= LARK_CARD_MARKDOWN_MAX_BYTES);
    }

    #[test]
    fn parse_list_content_flat_items() {
        let content =
            r#"{"items":[[{"tag":"text","text":"first"}],[{"tag":"text","text":"second"}]]}"#;
        assert_eq!(parse_list_content(content).unwrap(), "- first\n- second");
    }

    #[test]
    fn strip_at_placeholders_removes_lark_user_tokens() {
        assert_eq!(strip_at_placeholders("@_user_1 hello"), "hello");
        assert_eq!(strip_at_placeholders("hi @_user_12 there"), "hi there");
    }

    #[tokio::test]
    async fn lark_parse_valid_text_event() {
        let channel = test_channel();
        let payload = serde_json::json!({
            "sender": {
                "sender_id": { "open_id": "ou_testuser123" }
            },
            "message": {
                "message_id": "om_1",
                "message_type": "text",
                "content": "{\"text\":\"Hello Anda!\"}",
                "chat_id": "oc_chat123",
                "chat_type": "p2p",
                "create_time": "1699999999000"
            }
        });

        let message = channel.parse_event_object(&payload).await.unwrap();
        assert_eq!(message.sender, "ou_testuser123");
        assert_eq!(message.reply_target, "oc_chat123");
        assert_eq!(message.channel, "lark:test");
        assert_eq!(message.content, "Hello Anda!");
        assert_eq!(message.timestamp, 1_699_999_999_000);
    }

    #[tokio::test]
    async fn lark_parse_unauthorized_user() {
        let channel = test_channel();
        let payload = serde_json::json!({
            "sender": {
                "sender_id": { "open_id": "ou_unauthorized" }
            },
            "message": {
                "message_id": "om_2",
                "message_type": "text",
                "content": "{\"text\":\"spam\"}",
                "chat_id": "oc_chat123",
                "chat_type": "p2p"
            }
        });

        assert!(channel.parse_event_object(&payload).await.is_none());
    }

    #[tokio::test]
    async fn lark_parse_external_user_when_enabled() {
        let mut cfg = test_config();
        cfg.allow_external_users = true;
        let channel = LarkChannel::new(&cfg, new_reqwest_client());
        channel.set_resolved_bot_open_id(Some("ou_bot".to_string()));
        let payload = serde_json::json!({
            "sender": {
                "sender_id": { "open_id": "ou_external" }
            },
            "message": {
                "message_id": "om_external",
                "message_type": "text",
                "content": "{\"text\":\"hello\"}",
                "chat_id": "oc_chat123",
                "chat_type": "p2p"
            }
        });

        let message = channel.parse_event_object(&payload).await.unwrap();

        assert_eq!(message.sender, "ou_external");
        assert_eq!(message.content, "hello");
        assert!(message.external_user.unwrap_or_default());
    }

    use axum::{
        Router,
        extract::{Path as AxumPath, State},
        routing,
    };
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct MockApi {
        requests: StdMutex<Vec<(String, String, Value)>>,
        // Routes listed here answer with an invalid-token code once, then
        // succeed, to exercise the refresh-and-retry paths.
        expire_once: StdMutex<Vec<String>>,
    }

    impl MockApi {
        fn recorded(&self, path_part: &str) -> Vec<Value> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p, _)| p.contains(path_part))
                .map(|(_, _, body)| body.clone())
                .collect()
        }

        fn should_expire(&self, path: &str) -> bool {
            let mut expire = self.expire_once.lock().unwrap();
            if let Some(position) = expire
                .iter()
                .position(|entry| path.contains(entry.as_str()))
            {
                expire.remove(position);
                true
            } else {
                false
            }
        }
    }

    async fn lark_handler(
        method: http::Method,
        State(state): State<Arc<MockApi>>,
        AxumPath(path): AxumPath<String>,
        uri: axum::extract::OriginalUri,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        if path.starts_with("im/v1/images/")
            || (path.contains("/resources/img_") && uri.0.query() != Some("type=image"))
        {
            return (
                http::StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({"code":234008})),
            )
                .into_response();
        }
        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        state
            .requests
            .lock()
            .unwrap()
            .push((method.to_string(), path.clone(), parsed));

        let response = if path == "auth/v3/tenant_access_token/internal" {
            serde_json::json!({
                "code": 0,
                "tenant_access_token": "tat-1",
                "expire": 7200,
            })
        } else if state.should_expire(&path) {
            serde_json::json!({"code": LARK_INVALID_ACCESS_TOKEN_CODE, "msg": "token expired"})
        } else if path == "bot/v3/info" {
            serde_json::json!({"code": 0, "bot": {"open_id": "ou_bot"}})
        } else if path == "im/v1/images" {
            serde_json::json!({"code": 0, "data": {"image_key": "img_up"}})
        } else if path == "im/v1/files" {
            serde_json::json!({"code": 0, "data": {"file_key": "file_up"}})
        } else if path.starts_with("im/v1/images/") || path.contains("/resources/") {
            serde_json::json!({"bytes": "BINDATA"})
        } else {
            serde_json::json!({"code": 0, "data": {}})
        };
        axum::Json(response).into_response()
    }

    async fn spawn_lark_mock(state: Arc<MockApi>) -> String {
        let app = Router::new()
            .route("/{*path}", routing::any(lark_handler))
            .with_state(state);
        crate::test_support::spawn_http_mock(app).await
    }

    async fn mock_channel(
        mutate: impl FnOnce(&mut config::LarkChannelSettings),
        state: Arc<MockApi>,
    ) -> LarkChannel {
        let mut cfg = test_config();
        mutate(&mut cfg);
        let mut channel = LarkChannel::new(&cfg, new_reqwest_client());
        channel.api_base = spawn_lark_mock(state).await;
        channel
    }

    #[tokio::test]
    async fn tenant_access_token_is_cached_until_expiry() {
        let state = Arc::new(MockApi::default());
        let channel = mock_channel(|_| {}, state.clone()).await;

        assert_eq!(channel.get_tenant_access_token().await.unwrap(), "tat-1");
        assert_eq!(channel.get_tenant_access_token().await.unwrap(), "tat-1");
        assert_eq!(state.recorded("tenant_access_token").len(), 1);

        channel.invalidate_token().await;
        assert_eq!(channel.get_tenant_access_token().await.unwrap(), "tat-1");
        assert_eq!(state.recorded("tenant_access_token").len(), 2);
    }

    #[tokio::test]
    async fn refresh_bot_open_id_retries_after_expired_token() {
        let state = Arc::new(MockApi {
            expire_once: StdMutex::new(vec!["bot/v3/info".to_string()]),
            ..Default::default()
        });
        let channel = mock_channel(|_| {}, state.clone()).await;

        let open_id = channel.refresh_bot_open_id().await.unwrap();
        assert_eq!(open_id.as_deref(), Some("ou_bot"));
        assert_eq!(channel.resolved_bot_open_id().as_deref(), Some("ou_bot"));
        // First call hit the expired token, the retry succeeded.
        assert_eq!(state.recorded("bot/v3/info").len(), 2);
        assert_eq!(state.recorded("tenant_access_token").len(), 2);
    }

    #[tokio::test]
    async fn send_posts_interactive_cards_with_token_refresh() {
        // The axum wildcard captures the path without the query string.
        let state = Arc::new(MockApi {
            expire_once: StdMutex::new(vec!["im/v1/messages".to_string()]),
            ..Default::default()
        });
        let channel = mock_channel(|_| {}, state.clone()).await;

        channel
            .send(&SendMessage {
                content: "**hello lark**".to_string(),
                recipient: "oc_chat123".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();

        let sends = state.recorded("im/v1/messages");
        assert_eq!(sends.len(), 2, "expired send is retried after refresh");
        assert_eq!(sends[0]["receive_id"], "oc_chat123");
        assert_eq!(sends[0]["msg_type"], "interactive");
        assert!(
            sends[0]["content"]
                .as_str()
                .unwrap()
                .contains("**hello lark**")
        );
    }

    #[tokio::test]
    async fn add_reaction_posts_emoji_type() {
        let state = Arc::new(MockApi::default());
        let channel = mock_channel(|_| {}, state.clone()).await;

        channel.try_add_ack_reaction("om_2", "OK").await;
        assert_eq!(state.recorded("im/v1/messages/om_2/reactions").len(), 1);
        // Blank message ids are ignored.
        channel.try_add_ack_reaction("  ", "OK").await;
    }

    #[tokio::test]
    async fn media_messages_download_resources_through_api() {
        let state = Arc::new(MockApi::default());
        let channel = mock_channel(|cfg| cfg.mention_only = false, state.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        channel.set_workspace(dir.path().to_path_buf());

        let image = channel
            .parse_message_content("image", r#"{"image_key":"img_k1"}"#, "om_10")
            .await
            .expect("image content");
        assert_eq!(image.attachments.len(), 1);
        assert!(image.content.starts_with("[Image:"));
        assert_eq!(
            state
                .recorded("im/v1/messages/om_10/resources/img_k1")
                .len(),
            1
        );

        let file = channel
            .parse_message_content(
                "file",
                r#"{"file_key":"file_k1","file_name":"notes.pdf"}"#,
                "om_11",
            )
            .await
            .expect("file content");
        assert_eq!(file.attachments.len(), 1);
        assert!(file.content.starts_with("[File:"));

        let audio = channel
            .parse_message_content("audio", r#"{"file_key":"audio_k1"}"#, "om_12")
            .await
            .expect("audio content");
        assert_eq!(audio.attachments.len(), 1);
        assert!(audio.content.is_empty());

        // Unsupported types are skipped.
        assert!(
            channel
                .parse_message_content("sticker", "{}", "om_13")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn failed_media_downloads_fall_back_to_placeholders() {
        let channel = {
            let mut cfg = test_config();
            cfg.mention_only = false;
            let mut channel = LarkChannel::new(&cfg, new_reqwest_client());
            channel.api_base = "http://127.0.0.1:1".to_string();
            channel
        };

        // Token fetch fails, so the image download fails and the parser
        // degrades to a placeholder text message.
        let image = channel
            .parse_message_content("image", r#"{"image_key":"img_k1"}"#, "om_10")
            .await
            .expect("placeholder content");
        assert!(image.attachments.is_empty());
        assert!(image.content.contains("download failed"));
    }

    #[test]
    fn duplicate_message_ids_are_suppressed() {
        let channel = test_channel();
        assert!(!channel.dedup.is_duplicate("om_dup"));
        assert!(channel.dedup.is_duplicate("om_dup"));
        assert!(!channel.dedup.is_duplicate(""));
    }

    #[tokio::test]
    async fn parse_event_payload_filters_event_types() {
        let state = Arc::new(MockApi::default());
        let channel = mock_channel(|cfg| cfg.mention_only = false, state).await;

        let wrong_type = serde_json::json!({
            "header": {"event_type": "im.chat.updated_v1"},
            "event": {},
        });
        assert!(channel.parse_event_payload(&wrong_type).await.is_empty());

        let payload = serde_json::json!({
            "header": {"event_type": "im.message.receive_v1"},
            "event": {
                "sender": {"sender_id": {"open_id": "ou_testuser123"}},
                "message": {
                    "message_id": "om_evt1",
                    "message_type": "text",
                    "content": "{\"text\":\"from webhook\"}",
                    "chat_id": "oc_chat123",
                    "chat_type": "p2p",
                },
            },
        });
        let messages = channel.parse_event_payload(&payload).await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "from webhook");

        // Bot senders are dropped.
        let from_bot = serde_json::json!({
            "header": {"event_type": "im.message.receive_v1"},
            "event": {
                "sender": {"sender_type": "app", "sender_id": {"open_id": "ou_x"}},
                "message": {
                    "message_id": "om_evt2",
                    "message_type": "text",
                    "content": "{\"text\":\"hi\"}",
                    "chat_id": "oc_chat123",
                    "chat_type": "p2p",
                },
            },
        });
        assert!(channel.parse_event_payload(&from_bot).await.is_empty());
    }

    #[tokio::test]
    async fn webhook_listener_answers_challenges_and_delivers_events() {
        let state = Arc::new(MockApi::default());
        // Reserve a free port for the webhook server.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let channel = Arc::new(
            mock_channel(
                |cfg| {
                    cfg.mention_only = false;
                    cfg.receive_mode = config::LarkReceiveMode::Webhook;
                    cfg.port = Some(port);
                },
                state,
            )
            .await,
        );

        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(4);
        let listen_channel = channel.clone();
        let listen_cancel = cancel.clone();
        let handle = tokio::spawn(async move { listen_channel.listen(listen_cancel, tx).await });

        // Wait for the webhook server to come up.
        let client = new_reqwest_client();
        let url = format!("http://127.0.0.1:{port}/lark");
        let mut ready = false;
        for _ in 0..50 {
            if client
                .post(&url)
                .json(&serde_json::json!({
                    "challenge": "c-1",
                    "token": "test_verification_token",
                }))
                .send()
                .await
                .is_ok()
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ready, "webhook server did not start");

        // Challenge with a wrong token is rejected.
        let response = client
            .post(&url)
            .json(&serde_json::json!({"challenge": "c-2", "token": "wrong"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);

        // Event with a wrong token is rejected.
        let response = client
            .post(&url)
            .json(&serde_json::json!({"token": "wrong", "event": {}}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);

        // Event with a missing token is also rejected before sender fields are trusted.
        let response = client
            .post(&url)
            .json(&serde_json::json!({
                "header": {"event_type": "im.message.receive_v1"},
                "event": {
                    "sender": {"sender_id": {"open_id": "ou_testuser123"}},
                    "message": {
                        "message_id": "om_missing_token",
                        "message_type": "text",
                        "content": "{\"text\":\"spoofed\"}",
                        "chat_id": "oc_chat123",
                        "chat_type": "p2p",
                    },
                },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::FORBIDDEN);
        assert!(rx.try_recv().is_err());

        // A valid event is parsed and delivered.
        let response = client
            .post(&url)
            .json(&serde_json::json!({
                "schema": "2.0",
                "header": {
                    "event_type": "im.message.receive_v1",
                    "token": "test_verification_token",
                },
                "event": {
                    "sender": {"sender_id": {"open_id": "ou_testuser123"}},
                    "message": {
                        "message_id": "om_webhook1",
                        "message_type": "text",
                        "content": "{\"text\":\"via webhook\"}",
                        "chat_id": "oc_chat123",
                        "chat_type": "p2p",
                    },
                },
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);

        let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("webhook should deliver a message")
            .expect("channel open");
        assert_eq!(message.content, "via webhook");

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("listener should stop")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn ws_frame_reassembly_handles_fragments() {
        let mut cache = FragCache::new();

        let single = PbFrame {
            seq_id: 1,
            log_id: 0,
            service: 1,
            method: 0,
            headers: vec![PbHeader {
                key: "type".to_string(),
                value: "event".to_string(),
            }],
            payload: Some(b"whole".to_vec()),
        };
        assert_eq!(
            reassemble_lark_ws_payload(single, &mut cache),
            Some(b"whole".to_vec())
        );

        let frame = |seq: &str, payload: &[u8]| PbFrame {
            seq_id: 1,
            log_id: 0,
            service: 1,
            method: 0,
            headers: vec![
                PbHeader {
                    key: "type".to_string(),
                    value: "event".to_string(),
                },
                PbHeader {
                    key: "message_id".to_string(),
                    value: "m1".to_string(),
                },
                PbHeader {
                    key: "sum".to_string(),
                    value: "2".to_string(),
                },
                PbHeader {
                    key: "seq".to_string(),
                    value: seq.to_string(),
                },
            ],
            payload: Some(payload.to_vec()),
        };

        assert_eq!(
            reassemble_lark_ws_payload(frame("0", b"he"), &mut cache),
            None
        );
        assert_eq!(
            reassemble_lark_ws_payload(frame("1", b"llo"), &mut cache),
            Some(b"hello".to_vec())
        );
        assert!(cache.is_empty());

        // Non-event frames are ignored.
        let ping = PbFrame {
            seq_id: 1,
            log_id: 0,
            service: 1,
            method: 0,
            headers: vec![PbHeader {
                key: "type".to_string(),
                value: "pong".to_string(),
            }],
            payload: None,
        };
        assert_eq!(reassemble_lark_ws_payload(ping, &mut cache), None);
    }

    #[test]
    fn ws_helpers_parse_service_ids_and_activity() {
        assert_eq!(
            service_id_from_ws_url("wss://host/ws?foo=1&service_id=17"),
            17
        );
        assert_eq!(service_id_from_ws_url("wss://host/ws"), 0);

        assert!(should_refresh_last_recv(&WsMsg::Ping(Vec::new().into())));
        assert!(!should_refresh_last_recv(&WsMsg::Text(
            "x".to_string().into()
        )));
    }

    #[test]
    fn send_success_check_rejects_status_and_code_errors() {
        let ok = serde_json::json!({"code": 0});
        assert!(ensure_lark_send_success(reqwest::StatusCode::OK, &ok).is_ok());

        let err =
            ensure_lark_send_success(reqwest::StatusCode::BAD_GATEWAY, &serde_json::json!({}))
                .unwrap_err();
        assert!(err.to_string().contains("status=502"));

        let err = ensure_lark_send_success(
            reqwest::StatusCode::OK,
            &serde_json::json!({"code": 230002, "msg": "bot not in chat"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("code=230002"));
    }

    #[test]
    fn outgoing_markdown_appends_resource_links() {
        assert_eq!(markdown_with_links("text", &[]), "text");

        let link = Resource {
            name: "pic.png".to_string(),
            uri: Some("https://cdn.example.com/pic.png".to_string()),
            ..Default::default()
        };
        let with_url = markdown_with_links("text", &[&link]);
        assert_eq!(
            with_url,
            "text\nAttachments:\n- [pic.png](https://cdn.example.com/pic.png)"
        );
    }

    #[test]
    fn post_and_list_content_extract_text_and_mentions() {
        let post = r#"{
            "zh_cn": {
                "title": "Update",
                "content": [
                    [
                        {"tag": "text", "text": "hello "},
                        {"tag": "at", "user_id": "ou_bot"},
                        {"tag": "a", "text": "link", "href": "https://example.com"}
                    ]
                ]
            }
        }"#;
        let details = parse_post_content_details(post).expect("post content");
        assert!(details.text.contains("Update"));
        assert!(details.text.contains("hello"));
        assert!(details.mentioned_open_ids.contains(&"ou_bot".to_string()));

        let list = r#"{
            "elements": [
                {"tag": "list", "items": [
                    {"elements": [{"tag": "text", "text": "first"}]},
                    {"elements": [{"tag": "text", "text": "second"}]}
                ]}
            ]
        }"#;
        assert!(
            parse_list_content(list).is_none(),
            "unsupported list layout must be explicit"
        );

        assert!(mention_matches_bot_open_id(
            &serde_json::json!({"id": {"open_id": "ou_bot"}}),
            "ou_bot"
        ));
        assert!(!mention_matches_bot_open_id(
            &serde_json::json!({"id": {"open_id": "ou_x"}}),
            "ou_bot"
        ));
    }

    #[tokio::test]
    async fn direct_post_and_topic_routes_survive_parsing_and_sending() {
        let state = Arc::new(MockApi::default());
        let channel = mock_channel(|c| c.mention_only = false, state.clone()).await;
        let content =
            serde_json::json!({"title":"Title","content":[[{"tag":"text","text":"hello"}]]});
        for root in ["om_root1", "om_root2"] {
            let message = channel.parse_event_object(&serde_json::json!({
                "sender":{"sender_id":{"open_id":"ou_testuser123"}},
                "message":{"message_id":format!("reply_{root}"),"root_id":root,"thread_id":format!("omt_{root}"),"chat_id":"oc_same","chat_type":"group","message_type":"post","content":content.to_string()}
            })).await.unwrap();
            assert_eq!(message.thread.as_deref(), Some(root));
            assert_eq!(message.extra["thread_id"], format!("omt_{root}"));
            assert_eq!(message.content, "Title\n\nhello");
            channel
                .send(&SendMessage::new("reply", message.reply_target).in_thread(message.thread))
                .await
                .unwrap();
            let sent = state.recorded(&format!("messages/{root}/reply"));
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["reply_in_thread"], true);
            assert!(sent[0].get("receive_id").is_none());
        }
    }

    #[tokio::test]
    async fn unmentioned_media_is_not_downloaded() {
        let state = Arc::new(MockApi::default());
        let channel = mock_channel(|_| {}, state.clone()).await;
        channel.set_resolved_bot_open_id(Some("ou_bot".into()));
        let event = serde_json::json!({"sender":{"sender_id":{"open_id":"ou_testuser123"}},"message":{"message_id":"om_no_mention","chat_id":"oc_same","chat_type":"group","message_type":"image","content":"{\"image_key\":\"img_x\"}"}});
        assert!(channel.parse_event_object(&event).await.is_none());
        assert!(state.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn local_attachments_are_uploaded_after_the_text() {
        let state = Arc::new(MockApi::default());
        let channel = mock_channel(|_| {}, state.clone()).await;
        let png = vec![
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0, 0, 0, 0, b'I', b'H', b'D', b'R',
        ];

        channel
            .send(
                &SendMessage::new("report", "oc_same")
                    .in_thread(Some("om_root".into()))
                    .with_attachments(vec![
                        resource_from_bytes("chart".into(), png, "test"),
                        Resource {
                            name: "report.txt".into(),
                            blob: Some(anda_core::ByteBufB64(b"report".to_vec())),
                            ..Default::default()
                        },
                    ]),
            )
            .await
            .unwrap();

        assert_eq!(state.recorded("im/v1/images").len(), 1);
        assert_eq!(state.recorded("im/v1/files").len(), 1);
        let sent = state.recorded("messages/om_root/reply");
        let kinds: Vec<_> = sent.iter().map(|body| body["msg_type"].clone()).collect();
        assert_eq!(kinds, ["interactive", "image", "file"]);
        assert_eq!(sent[1]["content"], r#"{"image_key":"img_up"}"#);
        assert_eq!(sent[2]["content"], r#"{"file_key":"file_up"}"#);
        assert!(sent.iter().all(|body| body["reply_in_thread"] == true));
    }

    #[tokio::test]
    async fn missing_bot_identity_retries_after_backoff() {
        let mut channel = test_channel();
        channel.set_resolved_bot_open_id(None);
        channel.api_base = "http://127.0.0.1:1".into();
        channel.ensure_bot_open_id().await;
        assert!(channel.resolved_bot_open_id().is_none());
        let state = Arc::new(MockApi::default());
        channel.api_base = spawn_lark_mock(state.clone()).await;
        // Expire the retry deadline without making the test wait 30 seconds.
        *channel.bot_identity_retry.lock().await = Some(Instant::now());
        channel.ensure_bot_open_id().await;
        assert_eq!(channel.resolved_bot_open_id().as_deref(), Some("ou_bot"));
    }
    #[tokio::test]
    async fn websocket_remains_responsive_while_image_download_is_pending() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = format!("ws://{}?service_id=1", listener.local_addr().unwrap());
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let app = Router::new()
            .route("/callback/ws/endpoint", routing::post(move || { let gateway = gateway.clone(); async move {
                axum::Json(serde_json::json!({"code":0,"data":{"URL":gateway}}))
            }}))
            .route("/auth/v3/tenant_access_token/internal", routing::post(|| async {
                axum::Json(serde_json::json!({"code":0,"tenant_access_token":"test-token","expire":7200}))
            }))
            .route("/im/v1/messages/om_slow/resources/img_slow", routing::get({
                let started = started.clone(); let release = release.clone();
                move || { let started = started.clone(); let release = release.clone(); async move {
                    started.notify_one(); release.notified().await; "PNGDATA"
                }}
            }));
        let base = crate::test_support::spawn_http_mock(app).await;
        let mut cfg = test_config();
        cfg.mention_only = false;
        cfg.ack_reactions = false;
        let mut channel = LarkChannel::new(&cfg, new_reqwest_client());
        channel.api_base = base.clone();
        channel.ws_base = base;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let event = serde_json::json!({"header":{"event_type":"im.message.receive_v1"},"event":{"sender":{"sender_id":{"open_id":"ou_testuser123"}},"message":{"message_id":"om_slow","chat_id":"oc_1","chat_type":"p2p","message_type":"image","content":"{\"image_key\":\"img_slow\"}"}}});
            let frame = PbFrame {
                method: 1,
                service: 1,
                headers: vec![PbHeader {
                    key: "type".into(),
                    value: "event".into(),
                }],
                payload: Some(event.to_string().into_bytes()),
                ..Default::default()
            };
            ws.send(WsMsg::Binary(frame.encode_to_vec().into()))
                .await
                .unwrap();
            started.notified().await;
            ws.send(WsMsg::Ping(b"during-download".to_vec().into()))
                .await
                .unwrap();
            loop {
                let message = tokio::time::timeout(Duration::from_secs(2), ws.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                if let WsMsg::Pong(bytes) = message {
                    assert_eq!(bytes.as_ref(), b"during-download");
                    break;
                }
            }
            release.notify_one();
            ws.send(WsMsg::Close(None)).await.unwrap();
        });
        let (tx, mut rx) = mpsc::channel(2);
        let run = tokio::spawn(async move {
            channel.listen(CancellationToken::new(), tx).await.unwrap();
        });
        let message = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.attachments.len(), 1);
        run.await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn webhook_returns_200_immediately_while_attachment_download_runs_in_background() {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let app = Router::new()
            .route(
                "/auth/v3/tenant_access_token/internal",
                routing::post(|| async {
                    axum::Json(serde_json::json!({
                        "code": 0,
                        "tenant_access_token": "test-token",
                        "expire": 7200
                    }))
                }),
            )
            .route(
                "/im/v1/messages/om_webhook_slow/resources/img_slow",
                routing::get({
                    let started = started.clone();
                    let release = release.clone();
                    move || {
                        let started = started.clone();
                        let release = release.clone();
                        async move {
                            started.notify_one();
                            release.notified().await;
                            "PNGDATA"
                        }
                    }
                }),
            );
        let base = crate::test_support::spawn_http_mock(app).await;
        let mut cfg = test_config();
        cfg.mention_only = false;
        cfg.ack_reactions = false;
        cfg.verification_token = Some("verify-secret".into());
        let mut channel = LarkChannel::new(&cfg, new_reqwest_client());
        channel.api_base = base;

        let webhook_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let webhook_url = format!("http://{}/lark", webhook_listener.local_addr().unwrap());
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(2);
        let server_cancel = cancel.clone();
        let server = tokio::spawn(async move {
            channel
                .serve_http_webhook(webhook_listener, server_cancel, tx)
                .await
                .unwrap();
        });

        let client = new_reqwest_client();
        let bad = client
            .post(&webhook_url)
            .json(&serde_json::json!({"header":{"token":"wrong","event_type":"im.message.receive_v1"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), reqwest::StatusCode::FORBIDDEN);

        let event = serde_json::json!({
            "header": {
                "token": "verify-secret",
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_testuser123" } },
                "message": {
                    "message_id": "om_webhook_slow",
                    "chat_id": "oc_1",
                    "chat_type": "p2p",
                    "message_type": "image",
                    "content": "{\"image_key\":\"img_slow\"}"
                }
            }
        });
        let resp = tokio::time::timeout(
            Duration::from_secs(1),
            client.post(&webhook_url).json(&event).send(),
        )
        .await
        .expect("webhook response must not block on slow attachment download")
        .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);

        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        release.notify_one();
        let delivered = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.attachments.len(), 1);
        cancel.cancel();
        server.await.unwrap();
    }
}
