mod state;
use super::delivery::send_step;
use anda_core::{BoxError, Resource};
use anda_db::unix_ms;
use async_trait::async_trait;
use state::ContextTokens;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use weixin_agent::{
    LoginStatus, MediaInfo, MediaType, MessageContext, MessageHandler, Result as WeixinResult,
    StandaloneQrLogin, WeixinClient, WeixinConfig,
};

use super::{
    Channel, ChannelInitOptions, ChannelInitResult, ChannelMessage, ChannelWorkspace,
    EVENT_DEDUP_WINDOW, RecentEventDedup, SendMessage, apply_continuation_markers,
    file_name_for_resource, is_http_url, resource_from_bytes,
};
use crate::{
    config::{self, normalize_identity, normalize_string},
    util::{
        file_uri::{file_uri_for_path, path_from_file_uri_or_path},
        fs::sanitize_path_component,
        text::read_text_file,
    },
};

const WECHAT_MAX_MESSAGE_LENGTH: usize = 4000;
const WECHAT_CONTINUATION_OVERHEAD: usize = 30;
const WECHAT_MAX_FILE_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024;
const WECHAT_QR_POLL_DELAY: Duration = Duration::from_secs(2);
const WECHAT_MAX_QR_REFRESH_COUNT: u32 = 3;
const WECHAT_CONTEXT_TOKEN_MAX_AGE_MS: u64 = 2 * 60 * 60 * 1000;

pub fn build_wechat_channels(
    cfg: &[config::WechatChannelSettings],
) -> Result<HashMap<String, Arc<dyn Channel>>, BoxError> {
    let mut channels = HashMap::new();

    for wechat_cfg in cfg {
        if wechat_cfg.is_empty() {
            continue;
        }

        if wechat_cfg.bot_token.trim().is_empty() {
            log::info!(
                "WeChat channel '{}' has no bot_token; saved token or QR login will be used",
                wechat_cfg.channel_id()
            );
        }

        let channel: Arc<dyn Channel> = Arc::new(WechatChannel::new(wechat_cfg));
        let channel_id = channel.id();
        if channels.insert(channel_id.clone(), channel).is_some() {
            return Err(format!("duplicate WeChat channel id '{channel_id}'").into());
        }
    }

    Ok(channels)
}

pub struct WechatChannel {
    id: String,
    bot_token: Option<String>,
    username: String,
    allowed_users: Vec<String>,
    allow_external_users: bool,
    base_url: String,
    cdn_base_url: String,
    route_tag: Option<u32>,
    workspace: Arc<ChannelWorkspace>,
    context_tokens: Arc<ContextTokens>,
    send_client: Mutex<Option<(String, Arc<WeixinClient>)>>,
    dedup: Arc<RecentEventDedup>,
}

impl WechatChannel {
    pub fn new(cfg: &config::WechatChannelSettings) -> Self {
        let workspace = Arc::new(ChannelWorkspace::default());
        Self {
            id: cfg.channel_id(),
            bot_token: normalize_string(&cfg.bot_token),
            username: cfg.username.clone().unwrap_or_else(|| "wechat".to_string()),
            allowed_users: cfg
                .allowed_users
                .iter()
                .map(|s| normalize_identity(s))
                .collect(),
            allow_external_users: cfg.allow_external_users,
            base_url: config::DEFAULT_WECHAT_API_BASE.to_string(),
            cdn_base_url: config::DEFAULT_WECHAT_CDN_BASE.to_string(),
            route_tag: cfg.route_tag,
            context_tokens: Arc::new(ContextTokens::new(workspace.clone())),
            workspace,
            send_client: Mutex::new(None),
            dedup: Arc::new(RecentEventDedup::new(EVENT_DEDUP_WINDOW)),
        }
    }

    fn build_weixin_config(&self, token: &str) -> Result<WeixinConfig, BoxError> {
        let mut builder = WeixinConfig::builder().token(token);
        builder = builder.base_url(&self.base_url);
        builder = builder.cdn_base_url(&self.cdn_base_url);
        if let Some(route_tag) = self.route_tag {
            builder = builder.route_tag(route_tag);
        }
        Ok(builder.build()?)
    }

    fn build_client(
        &self,
        token: &str,
        handler: impl MessageHandler + 'static,
        cancel_token: CancellationToken,
    ) -> Result<WeixinClient, BoxError> {
        let config = self.build_weixin_config(token)?;
        Ok(WeixinClient::builder(config)
            .with_cancel_token(cancel_token)
            .on_message(handler)
            .build()?)
    }

    async fn saved_token(&self) -> Option<String> {
        let workspace = self.workspace.path()?;
        load_wechat_token(&workspace).await
    }

    async fn resolve_token(&self) -> Result<String, BoxError> {
        if let Some(token) = &self.bot_token {
            return Ok(token.clone());
        }

        if let Some(token) = self.saved_token().await {
            return Ok(token);
        }

        Err("WeChat channel has no bot_token configured and no saved token found; Run `anda channel init wechat` to initialize the bot_token.".into())
    }

    async fn qr_login_and_save(&self, workspace: &Path) -> Result<String, BoxError> {
        let config = self.build_weixin_config("")?;
        let qr = StandaloneQrLogin::new(&config);
        let mut session = qr.start(None, &[]).await?;
        print_qr_hint(&session.qrcode_img_content);

        let mut refresh_count = 0_u32;
        loop {
            match qr.poll_status(&session, None).await? {
                LoginStatus::Confirmed {
                    bot_token,
                    ilink_bot_id,
                    base_url,
                    ilink_user_id,
                } => {
                    let info = format!(
                        "WeChat QR login confirmed: bot_id={ilink_bot_id}, user_id={ilink_user_id}, base_url={base_url}"
                    );
                    log::info!("{}", info);
                    println!("{}\n\nYou can now close this terminal if you like.", info);
                    tokio::fs::write(workspace.join("bot.txt"), &info).await?;
                    save_wechat_token(workspace, &bot_token).await?;
                    return Ok(bot_token);
                }
                LoginStatus::Scanned => {
                    log::info!("WeChat QR code scanned; waiting for confirmation");
                }
                LoginStatus::NeedVerifyCode => {
                    log::info!(
                        "Server requires a verification code (pair-code displayed on phone)."
                    );
                }
                LoginStatus::VerifyCodeBlocked => {
                    log::warn!("Too many wrong verification codes; QR code must be refreshed.");
                }
                LoginStatus::BindedRedirect => {
                    log::info!("Bot is already bound to this instance; no new credentials issued.");
                }
                LoginStatus::Expired => {
                    refresh_count += 1;
                    if refresh_count >= WECHAT_MAX_QR_REFRESH_COUNT {
                        return Err("WeChat QR code expired too many times".into());
                    }
                    log::warn!(
                        "WeChat QR code expired; refreshing ({refresh_count}/{WECHAT_MAX_QR_REFRESH_COUNT})"
                    );
                    session = qr.start(None, &[]).await?;
                    print_qr_hint(&session.qrcode_img_content);
                }
                _ => {}
            }

            tokio::time::sleep(WECHAT_QR_POLL_DELAY).await;
        }
    }

    async fn load_sync_buf(&self) -> Option<String> {
        load_sync_buf_from_workspace(&self.workspace).await
    }

    async fn sending_client(&self) -> Result<Arc<WeixinClient>, BoxError> {
        let token = self.resolve_token().await?;
        let mut cached = self.send_client.lock().await;
        if let Some((_, client)) = cached.as_ref().filter(|(current, _)| current == &token) {
            return Ok(client.clone());
        }
        let client =
            Arc::new(self.build_client(&token, NoopMessageHandler, CancellationToken::new())?);
        *cached = Some((token, client.clone()));
        Ok(client)
    }

    async fn with_context_token<F, Fut>(&self, recipient: &str, mut send: F) -> Result<(), BoxError>
    where
        F: FnMut(Option<String>) -> Fut,
        Fut: std::future::Future<Output = Result<(), BoxError>>,
    {
        let token = self.context_tokens.get(recipient).await;
        match send(token.clone()).await {
            Err(err) if token.is_some() && is_wechat_context_token_error(&err.to_string()) => {
                self.context_tokens
                    .remove(recipient, token.as_deref().unwrap())
                    .await;
                send(None).await
            }
            result => result,
        }
    }

    async fn send_resource(
        &self,
        client: &WeixinClient,
        recipient: &str,
        resource: &Resource,
        context_token: Option<&str>,
    ) -> Result<(), BoxError> {
        if let Some(uri) = resource.uri.as_deref() {
            if is_http_url(uri) {
                let label = if resource.name.trim().is_empty() {
                    uri.to_string()
                } else {
                    format!("{}: {uri}", resource.name)
                };
                client.send_text(recipient, &label, context_token).await?;
                return Ok(());
            }

            let path = path_from_file_uri_or_path(uri)?;
            if path.exists() {
                client.send_media(recipient, &path, context_token).await?;
                return Ok(());
            }
        }

        if let Some(blob) = &resource.blob {
            let path = self.write_outgoing_blob(resource, &blob.0).await?;
            let result = client.send_media(recipient, &path, context_token).await;
            let _ = tokio::fs::remove_file(&path).await;
            result?;
            return Ok(());
        }

        Err(format!("WeChat resource '{}' has no uri or blob", resource.name).into())
    }

    async fn send_message_parts(
        &self,
        client: &WeixinClient,
        recipient: &str,
        message: &SendMessage,
    ) -> Result<(), BoxError> {
        let mut delivered = 0;
        let text = if message.content.trim().is_empty() && message.attachments.is_empty() {
            "…"
        } else {
            &message.content
        };
        if !text.trim().is_empty() {
            for chunk in apply_continuation_markers(&split_message_for_wechat(text)) {
                send_step(&mut delivered, || {
                    self.with_context_token(recipient, |token| {
                        let chunk = &chunk;
                        async move {
                            client.send_text(recipient, chunk, token.as_deref()).await?;
                            Ok(())
                        }
                    })
                })
                .await?;
            }
        }
        for resource in &message.attachments {
            send_step(&mut delivered, || {
                self.with_context_token(recipient, |token| async move {
                    self.send_resource(client, recipient, resource, token.as_deref())
                        .await
                })
            })
            .await?;
        }
        Ok(())
    }

    async fn write_outgoing_blob(
        &self,
        resource: &Resource,
        bytes: &[u8],
    ) -> Result<PathBuf, BoxError> {
        let base = self.workspace.path().unwrap_or_else(std::env::temp_dir);
        let dir = base.join("outgoing");
        tokio::fs::create_dir_all(&dir).await?;

        let file_name = file_name_for_resource(resource).to_string();
        let path = dir.join(format!(
            "{}-{}",
            rand::random::<u64>(),
            sanitize_path_component(&file_name, "attachment.bin")
        ));
        tokio::fs::write(&path, bytes).await?;
        Ok(path)
    }
}

#[async_trait]
impl Channel for WechatChannel {
    fn username(&self) -> &str {
        &self.username
    }

    fn id(&self) -> String {
        format!("wechat:{}", self.id)
    }

    fn set_workspace(&self, workspace: PathBuf) {
        self.workspace.set_path(workspace);
    }

    async fn init(&self, options: ChannelInitOptions) -> Result<ChannelInitResult, BoxError> {
        if self.bot_token.is_some() && !options.force {
            return Ok(ChannelInitResult::unchanged(
                "WeChat bot_token is configured; QR login is not required",
            ));
        }

        let workspace = self
            .workspace
            .path()
            .ok_or("WeChat channel workspace is not initialized")?;
        let (token_path, _) = wechat_token_paths(&workspace);
        if !options.force && self.saved_token().await.is_some() {
            return Ok(ChannelInitResult::unchanged(format!(
                "WeChat token already exists at {}",
                token_path.display()
            )));
        }

        self.qr_login_and_save(&workspace).await?;
        let mut message = format!(
            "WeChat QR login completed; token saved to {}",
            token_path.display()
        );
        if self.bot_token.is_some() {
            message.push_str("; configured bot_token still takes precedence");
        }
        Ok(ChannelInitResult::changed(message))
    }

    async fn send(&self, message: &SendMessage) -> Result<(), BoxError> {
        let recipient = message.recipient.trim();
        if recipient.is_empty() {
            return Err("WeChat recipient is empty".into());
        }

        let client = self.sending_client().await?;
        self.send_message_parts(&client, recipient, message).await
    }

    async fn listen(
        &self,
        cancel_token: CancellationToken,
        tx: mpsc::Sender<ChannelMessage>,
    ) -> Result<(), BoxError> {
        let token = self.resolve_token().await?;
        let handler = WechatMessageHandler {
            channel_id: self.id(),
            dedup: self.dedup.clone(),
            allowed_users: self.allowed_users.clone(),
            allow_external_users: self.allow_external_users,
            tx,
            workspace: self.workspace.clone(),
            context_tokens: self.context_tokens.clone(),
            cancel_token: cancel_token.clone(),
        };
        let client = self.build_client(&token, handler, cancel_token)?;
        log::info!("WeChat channel {} listening for messages", self.id());
        let result = client.start(self.load_sync_buf().await).await;
        Ok(result?)
    }
}

struct NoopMessageHandler;

#[async_trait]
impl MessageHandler for NoopMessageHandler {
    async fn on_message(&self, _ctx: &MessageContext) -> WeixinResult<()> {
        Ok(())
    }
}

struct WechatMessageHandler {
    channel_id: String,
    dedup: Arc<RecentEventDedup>,
    allowed_users: Vec<String>,
    allow_external_users: bool,
    tx: mpsc::Sender<ChannelMessage>,
    workspace: Arc<ChannelWorkspace>,
    context_tokens: Arc<ContextTokens>,
    cancel_token: CancellationToken,
}

#[async_trait]
impl MessageHandler for WechatMessageHandler {
    async fn on_message(&self, ctx: &MessageContext) -> WeixinResult<()> {
        // The sync-based SDK can redeliver messages after reconnect windows.
        // `ctx.message_id` is generated fresh on every parse, so only the
        // server-assigned id identifies a redelivery; without one, deliver.
        if self
            .dedup
            .is_duplicate(&server_event_id(ctx.server_message_id))
        {
            return Ok(());
        }

        let trusted_user = super::is_allowlisted_identity(&self.allowed_users, &ctx.from, false);
        if !trusted_user && !self.allow_external_users {
            log::warn!(
                "WeChat ignoring message from unauthorized user: {}",
                ctx.from
            );
            return Ok(());
        }
        let Some(mut message) =
            channel_message_from_context(ctx, &self.channel_id, &self.workspace).await
        else {
            return Ok(());
        };
        message.external_user = (!trusted_user).then_some(true);

        if let Some(context_token) = ctx.context_token.as_deref() {
            self.context_tokens
                .put(&message.reply_target, context_token)
                .await;
        }

        if self.tx.send(message).await.is_err() {
            self.cancel_token.cancel();
        }
        Ok(())
    }

    async fn on_sync_buf_updated(&self, sync_buf: &str) -> WeixinResult<()> {
        save_sync_buf_to_workspace(&self.workspace, sync_buf).await;
        Ok(())
    }
}

async fn channel_message_from_context(
    ctx: &MessageContext,
    channel_id: &str,
    workspace: &Arc<ChannelWorkspace>,
) -> Option<ChannelMessage> {
    let mut content = ctx.body.clone().unwrap_or_default();
    if content.trim().is_empty()
        && let Some(ref_message) = &ctx.ref_message
    {
        content = format_ref_message(ref_message.title.as_deref(), ref_message.body.as_deref());
    }

    let mut attachments = Vec::new();
    if let Some(media) = &ctx.media
        && let Some(resource) = download_media_resource(ctx, media, workspace).await
    {
        attachments.push(resource);
    }

    if content.trim().is_empty() && !attachments.is_empty() {
        content = attachment_fallback_text(&attachments[0]);
    }

    if content.trim().is_empty() && attachments.is_empty() {
        return None;
    }

    let timestamp = u64::try_from(ctx.timestamp)
        .ok()
        .filter(|timestamp| *timestamp > 0)
        .unwrap_or_else(unix_ms);

    let reply_target = wechat_reply_target_from(&ctx.from);
    let thread = wechat_thread_from_session_id(ctx.session_id.as_deref());
    let mut extra = std::collections::BTreeMap::new();
    extra.insert("message_id".to_string(), ctx.message_id.clone().into());
    extra.insert("from".to_string(), ctx.from.clone().into());
    extra.insert("to".to_string(), ctx.to.clone().into());
    if let Some(server_message_id) = ctx.server_message_id {
        extra.insert("server_message_id".to_string(), server_message_id.into());
    }
    if let Some(session_id) = &thread {
        extra.insert("session_id".to_string(), session_id.clone().into());
        extra.insert("space".to_string(), session_id.clone().into());
    }

    Some(ChannelMessage {
        sender: ctx.from.clone(),
        reply_target,
        content,
        channel: channel_id.to_string(),
        timestamp,
        thread,
        attachments,
        extra,
        ..Default::default()
    })
}

/// Dedup key for an inbound WeChat message. Only the server-assigned id is
/// stable across redeliveries (`MessageContext::message_id` is a fresh
/// SDK-side random id per parse); an empty key disables suppression.
fn server_event_id(server_message_id: Option<i64>) -> String {
    server_message_id
        .map(|id| id.to_string())
        .unwrap_or_default()
}

fn wechat_reply_target_from(from: &str) -> String {
    from.trim().to_string()
}

fn wechat_thread_from_session_id(session_id: Option<&str>) -> Option<String> {
    session_id.and_then(normalize_string)
}

async fn download_media_resource(
    ctx: &MessageContext,
    media: &MediaInfo,
    workspace: &Arc<ChannelWorkspace>,
) -> Option<Resource> {
    if let Some(file_size) = media.file_size
        && file_size > WECHAT_MAX_FILE_DOWNLOAD_BYTES
    {
        log::warn!(
            "WeChat skipping attachment larger than {} bytes: {file_size}",
            WECHAT_MAX_FILE_DOWNLOAD_BYTES
        );
        return None;
    }

    let file_name = wechat_media_file_name(media, &ctx.message_id);
    // Download straight into the workspace so the file is written once; use a
    // temporary file when there is no workspace.
    let stored = workspace
        .attachment_path(Some(&ctx.message_id), &file_name)
        .await
        .unwrap_or_else(|err| {
            log::warn!("failed to prepare WeChat attachment path: {err}");
            None
        });
    let dest = stored.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!(
            "{}-{}",
            rand::random::<u64>(),
            sanitize_path_component(&file_name, "media.bin")
        ))
    });
    let path = match ctx.download_media(media, &dest).await {
        Ok(path) => path,
        Err(err) => {
            log::warn!("WeChat failed to download media: {err}");
            return None;
        }
    };

    // Check the downloaded size on disk before pulling it into memory.
    let file_size = tokio::fs::metadata(&path)
        .await
        .map(|meta| meta.len())
        .unwrap_or(u64::MAX);
    let bytes = if file_size > WECHAT_MAX_FILE_DOWNLOAD_BYTES {
        log::warn!(
            "WeChat skipping downloaded attachment larger than {} bytes: {}",
            WECHAT_MAX_FILE_DOWNLOAD_BYTES,
            file_size
        );
        None
    } else {
        tokio::fs::read(&path).await.ok()
    };
    if stored.is_none() || bytes.is_none() {
        let _ = tokio::fs::remove_file(&path).await;
    }

    let mut resource = resource_from_bytes(file_name, bytes?, "WeChat attachment");
    if stored.is_some() {
        resource.uri = file_uri_for_path(&path).ok();
    }
    Some(resource)
}

fn format_ref_message(title: Option<&str>, body: Option<&str>) -> String {
    let parts = [title, body].into_iter().flatten().collect::<Vec<_>>();
    if parts.is_empty() {
        "[Quoted message]".to_string()
    } else {
        format!("[Quoted: {}]", parts.join(" | "))
    }
}

fn attachment_fallback_text(resource: &Resource) -> String {
    // `infer_resource` records capitalized matcher tags ("Image"/"Video"/...),
    // while callers may set lowercase tags by hand; match case-insensitively.
    let has_tag = |kind: &str| {
        resource
            .tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case(kind))
    };
    let label = if has_tag("image") {
        "Image"
    } else if has_tag("video") {
        "Video"
    } else if has_tag("audio") {
        "Audio"
    } else {
        "Document"
    };
    format!("[{label}: {}]", resource.name)
}

fn wechat_media_file_name(media: &MediaInfo, message_id: &str) -> String {
    if let Some(file_name) = media
        .file_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        return file_name.to_string();
    }

    if let Some(url) = media.url.as_deref()
        && let Some(name) = url
            .split('?')
            .next()
            .and_then(|path| path.rsplit('/').next())
            .filter(|name| !name.trim().is_empty())
    {
        return name.to_string();
    }

    match media.media_type {
        MediaType::Image => format!("{message_id}.jpg"),
        MediaType::Video => format!("{message_id}.mp4"),
        MediaType::Voice => format!("{message_id}.silk"),
        // Files, and media kinds newer than this channel knows.
        _ => format!("{message_id}.bin"),
    }
}

async fn load_sync_buf_from_workspace(workspace: &Arc<ChannelWorkspace>) -> Option<String> {
    let path = workspace.path()?.join("sync_buf.json");
    let data = read_text_file(path).await.ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&data).ok()?;
    parsed
        .get("get_updates_buf")
        .and_then(serde_json::Value::as_str)
        .map(String::from)
}

async fn save_sync_buf_to_workspace(workspace: &Arc<ChannelWorkspace>, sync_buf: &str) {
    let Some(path) = workspace.path() else {
        return;
    };
    if let Err(err) = tokio::fs::create_dir_all(&path).await {
        log::warn!("failed to create WeChat workspace for sync buf: {err}");
        return;
    }
    let data = serde_json::json!({ "get_updates_buf": sync_buf });
    if let Err(err) = tokio::fs::write(path.join("sync_buf.json"), data.to_string()).await {
        log::warn!("failed to save WeChat sync buf: {err}");
    }
}

fn context_token_is_stale(updated_at: u64) -> bool {
    unix_ms().saturating_sub(updated_at) > WECHAT_CONTEXT_TOKEN_MAX_AGE_MS
}

fn is_wechat_context_token_error(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("session expired")
        || error.contains("errcode=-14")
        || error.contains("errcode=-2")
        || error.contains("\"ret\":-2")
        || error.contains("ret=-2")
        || error.contains("context_token")
        || error.contains("context token")
        || error.contains("invalid token")
        || ((error.contains("token") || error.contains("session")) && error.contains("expired"))
}

fn split_message_for_wechat(message: &str) -> Vec<String> {
    // The shared splitter keeps every chunk of a split message (including the
    // tail) within the reduced limit, so the "(continued)" / "(continues...)"
    // markers added in send_text_chunks never push a chunk past the WeChat
    // message length cap.
    super::split_message_on_word_boundaries(
        message,
        WECHAT_MAX_MESSAGE_LENGTH,
        WECHAT_MAX_MESSAGE_LENGTH - WECHAT_CONTINUATION_OVERHEAD,
    )
}

fn wechat_token_paths(workspace: &Path) -> (PathBuf, Option<PathBuf>) {
    if let Some(channel_dir) = workspace.file_name()
        && let Some(channels_parent) = workspace
            .parent()
            .filter(|parent| parent.file_name() == Some(std::ffi::OsStr::new("channels")))
        && let Some(home) = channels_parent.parent()
    {
        let primary = home
            .join("credentials")
            .join("channels")
            .join(channel_dir)
            .join("token.txt");
        return (primary, Some(workspace.join("token.txt")));
    }
    (workspace.join("token.txt"), None)
}

async fn save_wechat_token(workspace: &Path, token: &str) -> Result<(), BoxError> {
    let (primary, legacy) = wechat_token_paths(workspace);
    if let Some(parent) = primary.parent() {
        tokio::fs::create_dir_all(parent).await?;
        if legacy.is_some() {
            for dir in [
                parent,
                parent.parent().unwrap_or(parent),
                parent.parent().and_then(Path::parent).unwrap_or(parent),
            ] {
                let _ = crate::util::fs::restrict_secret_dir_permissions(dir);
            }
        }
    }
    crate::util::fs::write_file_atomically(&primary, token.as_bytes(), true).await?;
    if let Some(legacy) = legacy {
        let _ = tokio::fs::remove_file(legacy).await;
    }
    Ok(())
}

async fn load_wechat_token(workspace: &Path) -> Option<String> {
    let (primary, legacy) = wechat_token_paths(workspace);
    if let Ok(raw) = read_text_file(&primary).await {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() {
            let _ = crate::util::fs::restrict_secret_file_permissions(&primary);
            return Some(trimmed);
        }
    }
    if let Some(legacy_path) = legacy
        && let Ok(raw) = read_text_file(&legacy_path).await
    {
        let trimmed = raw.trim().to_string();
        if !trimmed.is_empty() {
            if let Err(err) = save_wechat_token(workspace, &trimmed).await {
                log::warn!("failed to migrate WeChat token out of channels workspace: {err}");
            }
            return Some(trimmed);
        }
    }
    None
}

fn print_qr_hint(content: &str) {
    println!("\nWeChat QR login required for anda_bot.");
    println!("Open or scan this QR content, then confirm login:");
    println!("{content}\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> config::WechatChannelSettings {
        config::WechatChannelSettings {
            id: Some("test".to_string()),
            user: None,
            bot_token: "token".to_string(),
            username: Some("anda-wechat".to_string()),
            allowed_users: vec!["alice".to_string(), "wxid_123".to_string()],
            allow_external_users: false,
            route_tag: None,
        }
    }

    #[tokio::test]
    async fn server_event_id_keys_dedup_on_the_stable_server_id() {
        // `MessageContext::message_id` is a fresh SDK-side random id per parse,
        // so only `server_message_id` identifies a redelivered message.
        let dedup = RecentEventDedup::new(EVENT_DEDUP_WINDOW);
        assert!(!dedup.is_duplicate(&server_event_id(Some(42))));
        assert!(dedup.is_duplicate(&server_event_id(Some(42))));
        assert!(!dedup.is_duplicate(&server_event_id(Some(43))));

        // Without a server id nothing is suppressed.
        assert_eq!(server_event_id(None), "");
        assert!(!dedup.is_duplicate(&server_event_id(None)));
        assert!(!dedup.is_duplicate(&server_event_id(None)));
    }

    #[test]
    fn wechat_channel_identity() {
        let channel = WechatChannel::new(&test_config());
        assert_eq!(channel.username(), "anda-wechat");
        assert_eq!(channel.id(), "wechat:test");
    }

    #[test]
    fn wechat_empty_bot_token_is_unconfigured() {
        let mut cfg = test_config();
        cfg.bot_token = "   ".to_string();

        let channel = WechatChannel::new(&cfg);

        assert!(channel.bot_token.is_none());
    }

    #[test]
    fn split_message_for_wechat_chunks_long_text() {
        let text = "a".repeat(WECHAT_MAX_MESSAGE_LENGTH + 10);
        let chunks = split_message_for_wechat(&text);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].chars().count() <= WECHAT_MAX_MESSAGE_LENGTH);
        assert!(chunks[1].chars().count() <= WECHAT_MAX_MESSAGE_LENGTH);
    }

    #[test]
    fn split_message_for_wechat_keeps_every_chunk_within_marker_budget() {
        // Every chunk of a split message (including the tail) must leave room
        // for the "(continued)\n\n" / "\n\n(continues...)" markers, or the send
        // fails permanently and the user never receives the reply.
        let chunk_limit = WECHAT_MAX_MESSAGE_LENGTH - WECHAT_CONTINUATION_OVERHEAD;
        for length in [
            WECHAT_MAX_MESSAGE_LENGTH + 1,
            2 * WECHAT_MAX_MESSAGE_LENGTH,
            2 * WECHAT_MAX_MESSAGE_LENGTH + 7,
        ] {
            let text = "a".repeat(length);
            let chunks = split_message_for_wechat(&text);
            assert!(chunks.len() > 1, "{length}");
            for chunk in &chunks {
                assert!(
                    chunk.chars().count() <= chunk_limit,
                    "chunk of {length}-char message exceeds marker budget: {}",
                    chunk.chars().count()
                );
            }
            assert_eq!(
                chunks
                    .iter()
                    .map(|chunk| chunk.chars().count())
                    .sum::<usize>(),
                length,
                "no characters lost"
            );
        }
    }

    #[test]
    fn wechat_thread_ignores_empty_session_id() {
        assert_eq!(wechat_thread_from_session_id(None), None);
        assert_eq!(wechat_thread_from_session_id(Some("  ")), None);
    }

    #[test]
    fn wechat_thread_preserves_discussion_space() {
        assert_eq!(
            wechat_thread_from_session_id(Some(" room-7 ")).as_deref(),
            Some("room-7")
        );
    }

    #[test]
    fn wechat_reply_target_trims_sender_target() {
        assert_eq!(wechat_reply_target_from(" wxid_123 "), "wxid_123");
    }

    #[test]
    fn wechat_context_token_error_matches_ret_minus_two() {
        assert!(is_wechat_context_token_error(
            r#"API error: errcode=-2, errmsg={"ret":-2}"#
        ));
    }

    fn workspace_at(dir: &tempfile::TempDir) -> Arc<ChannelWorkspace> {
        let workspace = Arc::new(ChannelWorkspace::default());
        workspace.set_path(dir.path().to_path_buf());
        workspace
    }

    #[tokio::test]
    async fn sync_buf_round_trips_through_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_at(&dir);

        assert!(load_sync_buf_from_workspace(&workspace).await.is_none());
        save_sync_buf_to_workspace(&workspace, "buf-state-1").await;
        assert_eq!(
            load_sync_buf_from_workspace(&workspace).await.as_deref(),
            Some("buf-state-1")
        );

        // Without a workspace path both operations are no-ops.
        let detached = Arc::new(ChannelWorkspace::default());
        save_sync_buf_to_workspace(&detached, "ignored").await;
        assert!(load_sync_buf_from_workspace(&detached).await.is_none());
    }

    #[test]
    fn context_token_staleness_uses_max_age() {
        assert!(!context_token_is_stale(unix_ms()));
        assert!(context_token_is_stale(
            unix_ms() - WECHAT_CONTEXT_TOKEN_MAX_AGE_MS - 1
        ));
    }

    #[tokio::test]
    async fn resolve_token_prefers_config_then_saved_file() {
        let dir = tempfile::tempdir().unwrap();

        let channel = WechatChannel::new(&test_config());
        assert!(channel.resolve_token().await.is_ok());

        let mut cfg = test_config();
        cfg.bot_token = String::new();
        let channel = WechatChannel::new(&cfg);
        channel.set_workspace(dir.path().to_path_buf());
        let err = channel.resolve_token().await.map(|_| ()).unwrap_err();
        assert!(err.to_string().contains("no bot_token configured"));

        tokio::fs::write(dir.path().join("token.txt"), " saved-token \n")
            .await
            .unwrap();
        assert_eq!(channel.resolve_token().await.unwrap(), "saved-token");

        // Under `<home>/channels/<id>`, tokens live in `<home>/credentials/channels/<id>/token.txt`
        // (outside agent-accessible workspaces) and legacy `channels/<id>/token.txt` is migrated.
        let home = tempfile::tempdir().unwrap();
        let chan_ws = home.path().join("channels").join("wechat_test");
        tokio::fs::create_dir_all(&chan_ws).await.unwrap();
        tokio::fs::write(chan_ws.join("token.txt"), " legacy-secret \n")
            .await
            .unwrap();
        let migrated_channel = WechatChannel::new(&cfg);
        migrated_channel.set_workspace(chan_ws.clone());
        assert_eq!(
            migrated_channel.resolve_token().await.unwrap(),
            "legacy-secret"
        );
        assert!(!chan_ws.join("token.txt").exists());
        let cred_file = home
            .path()
            .join("credentials")
            .join("channels")
            .join("wechat_test")
            .join("token.txt");
        assert!(cred_file.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&cred_file).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600);
            let dir_mode = std::fs::metadata(cred_file.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
        }
    }

    #[tokio::test]
    async fn attachment_paths_are_sanitized_under_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = workspace_at(&dir);

        let path = workspace
            .attachment_path(Some("msg/1"), "weird name!.bin")
            .await
            .unwrap()
            .unwrap();
        assert!(path.starts_with(dir.path().join("attachments")));
        let file_name = path.file_name().unwrap().to_str().unwrap();
        assert!(!file_name.contains('/'));
        assert!(!file_name.contains('!'));
        assert!(!file_name.contains(' '));

        // Without a workspace there is no stored path.
        let detached = ChannelWorkspace::default();
        assert!(
            detached
                .attachment_path(Some("msg"), "name.bin")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn media_file_names_fall_back_by_type() {
        let media = |file_name: Option<&str>, url: Option<&str>, media_type: MediaType| MediaInfo {
            media_type,
            cdn_media: None,
            url: url.map(str::to_string),
            file_name: file_name.map(str::to_string),
            file_size: None,
            aes_key_base64: None,
        };

        assert_eq!(
            wechat_media_file_name(&media(Some("notes.pdf"), None, MediaType::File), "m1"),
            "notes.pdf"
        );
        assert_eq!(
            wechat_media_file_name(
                &media(
                    None,
                    Some("https://cdn.example.com/path/pic.jpg?x=1"),
                    MediaType::Image
                ),
                "m1"
            ),
            "pic.jpg"
        );
        assert_eq!(
            wechat_media_file_name(&media(None, None, MediaType::Image), "m1"),
            "m1.jpg"
        );
        assert_eq!(
            wechat_media_file_name(&media(None, None, MediaType::Video), "m1"),
            "m1.mp4"
        );
        assert_eq!(
            wechat_media_file_name(&media(None, None, MediaType::Voice), "m1"),
            "m1.silk"
        );
        assert_eq!(
            wechat_media_file_name(&media(None, None, MediaType::File), "m1"),
            "m1.bin"
        );
    }

    #[test]
    fn quoted_messages_and_attachments_render_labels() {
        assert_eq!(
            format_ref_message(Some("Alice"), Some("original text")),
            "[Quoted: Alice | original text]"
        );
        assert_eq!(format_ref_message(None, None), "[Quoted message]");

        let image = Resource {
            name: "pic.png".to_string(),
            tags: vec!["image".to_string()],
            ..Default::default()
        };
        assert_eq!(attachment_fallback_text(&image), "[Image: pic.png]");
        // Inferred resources carry capitalized matcher tags; they must still be
        // recognized rather than falling through to the "Document" label.
        let inferred_image = Resource {
            name: "photo.jpg".to_string(),
            tags: vec!["Image".to_string()],
            ..Default::default()
        };
        assert_eq!(
            attachment_fallback_text(&inferred_image),
            "[Image: photo.jpg]"
        );
        let video = Resource {
            name: "clip.mp4".to_string(),
            tags: vec!["video".to_string()],
            ..Default::default()
        };
        assert_eq!(attachment_fallback_text(&video), "[Video: clip.mp4]");
        let audio = Resource {
            name: "voice.silk".to_string(),
            tags: vec!["audio".to_string()],
            ..Default::default()
        };
        assert_eq!(attachment_fallback_text(&audio), "[Audio: voice.silk]");
        let other = Resource {
            name: "doc.pdf".to_string(),
            ..Default::default()
        };
        assert_eq!(attachment_fallback_text(&other), "[Document: doc.pdf]");
    }

    #[test]
    fn identity_allowlist_normalizes_and_supports_wildcard() {
        let allowed = vec!["alice".to_string(), "*".to_string()];
        assert!(super::super::is_allowlisted_identity(
            &allowed, "@Alice", false
        ));
        assert!(super::super::is_allowlisted_identity(
            &allowed, "anyone", false
        ));
        assert!(!super::super::is_allowlisted_identity(
            &allowed, "  ", false
        ));

        let strict = vec!["alice".to_string()];
        assert!(!super::super::is_allowlisted_identity(
            &strict, "bob", false
        ));
    }

    #[test]
    fn context_token_errors_match_known_signatures() {
        assert!(is_wechat_context_token_error("Session Expired"));
        assert!(is_wechat_context_token_error("errcode=-14"));
        assert!(is_wechat_context_token_error("\"ret\":-2"));
        assert!(is_wechat_context_token_error("invalid token"));
        assert!(is_wechat_context_token_error("the token has expired"));
        assert!(!is_wechat_context_token_error("network unreachable"));
    }

    #[test]
    fn attachment_fallback_text_labels_by_tag() {
        let image = Resource {
            name: "pic.png".to_string(),
            tags: vec!["Image".to_string()],
            ..Default::default()
        };
        assert_eq!(attachment_fallback_text(&image), "[Image: pic.png]");

        let video = Resource {
            name: "clip.mp4".to_string(),
            tags: vec!["video".to_string()],
            ..Default::default()
        };
        assert_eq!(attachment_fallback_text(&video), "[Video: clip.mp4]");

        let audio = Resource {
            name: "a.mp3".to_string(),
            tags: vec!["audio".to_string()],
            ..Default::default()
        };
        assert_eq!(attachment_fallback_text(&audio), "[Audio: a.mp3]");

        let doc = Resource {
            name: "report.pdf".to_string(),
            ..Default::default()
        };
        assert_eq!(attachment_fallback_text(&doc), "[Document: report.pdf]");
    }

    #[test]
    fn context_token_is_stale_respects_max_age() {
        assert!(!context_token_is_stale(unix_ms()));
        assert!(context_token_is_stale(1));
    }
    #[tokio::test]
    async fn context_fallback_does_not_replay_prefix() {
        use axum::{Router, routing};
        use serde_json::Value;
        let requests = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let state = requests.clone();
        let app = Router::new().route(
            "/ilink/bot/sendmessage",
            routing::post(move |axum::Json(body): axum::Json<Value>| {
                let requests = state.clone();
                async move {
                    let mut requests = requests.lock().unwrap();
                    requests.push(body);
                    if requests.len() == 2 {
                        axum::Json(serde_json::json!({"ret":-2,"errmsg":"context token expired"}))
                    } else {
                        axum::Json(serde_json::json!({"ret":0}))
                    }
                }
            }),
        );
        let mut channel = WechatChannel::new(&test_config());
        channel.base_url = crate::test_support::spawn_http_mock(app).await;
        let dir = tempfile::tempdir().unwrap();
        channel.set_workspace(dir.path().to_owned());
        channel.context_tokens.put("alice", "cached").await;
        assert!(Arc::ptr_eq(
            &channel.sending_client().await.unwrap(),
            &channel.sending_client().await.unwrap()
        ));
        channel
            .send(&SendMessage::new("x".repeat(4200), "alice"))
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["msg"]["context_token"], "cached");
        assert_eq!(requests[1]["msg"]["context_token"], "cached");
        assert!(requests[2]["msg"]["context_token"].is_null());
        assert_ne!(
            requests[0]["msg"]["item_list"],
            requests[1]["msg"]["item_list"]
        );
        assert_eq!(
            requests[1]["msg"]["item_list"],
            requests[2]["msg"]["item_list"]
        );
    }
    #[tokio::test]
    async fn media_upload_cleans_temporary_files() {
        use axum::{Router, response::IntoResponse, routing};
        use serde_json::Value;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let cdn_url = format!("{base}/cdn");
        let sends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = sends.clone();
        let app = Router::new()
            .route(
                "/ilink/bot/getuploadurl",
                routing::post(move || {
                    let url = cdn_url.clone();
                    async move { axum::Json(serde_json::json!({"ret":0,"upload_full_url":url})) }
                }),
            )
            .route(
                "/cdn",
                routing::post(|body: axum::body::Bytes| async move {
                    assert!(!body.is_empty());
                    ([("x-encrypted-param", "download-key")], "ok")
                }),
            )
            .route(
                "/ilink/bot/sendmessage",
                routing::post(move |axum::Json(_body): axum::Json<Value>| {
                    let call = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        if call == 0 {
                            axum::Json(serde_json::json!({"ret":0})).into_response()
                        } else {
                            (
                                http::StatusCode::FORBIDDEN,
                                axum::Json(serde_json::json!({"ret":403})),
                            )
                                .into_response()
                        }
                    }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut channel = WechatChannel::new(&test_config());
        channel.base_url = base;
        let dir = tempfile::tempdir().unwrap();
        channel.set_workspace(dir.path().to_owned());
        let message = SendMessage::new("", "alice").with_attachments(vec![Resource {
            name: "report.txt".into(),
            blob: Some(anda_core::ByteBufB64(b"report".to_vec())),
            ..Default::default()
        }]);
        channel.send(&message).await.unwrap();
        assert!(channel.send(&message).await.is_err());
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            tokio::fs::read_dir(dir.path().join("outgoing"))
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap()
                .is_none()
        );
        server.abort();
    }
}
