use anda_core::BoxError;
use reqwest::Url;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        client::IntoClientRequest, http::header::AUTHORIZATION, protocol::WebSocketConfig,
    },
};

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub fn validate(url: &Url) -> Result<(), BoxError> {
    if !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "wss"
            || (url.scheme() == "ws"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
    {
        return Err("Speech WebSocket requires wss or a loopback ws endpoint".into());
    }
    Ok(())
}

pub async fn connect(url: &Url, key: &str) -> Result<Socket, BoxError> {
    connect_with_headers(url, key, &[]).await
}

pub async fn connect_with_headers(
    url: &Url,
    key: &str,
    extra_headers: &[(&str, &str)],
) -> Result<Socket, BoxError> {
    validate(url)?;
    let mut req = url.as_str().into_client_request()?;
    let mut auth = http::HeaderValue::from_str(&format!("Bearer {key}"))?;
    auth.set_sensitive(true);
    req.headers_mut().insert(AUTHORIZATION, auth);
    for &(name, value) in extra_headers {
        let header_name = http::header::HeaderName::from_bytes(name.as_bytes())?;
        let header_value = http::HeaderValue::from_str(value)?;
        req.headers_mut().insert(header_name, header_value);
    }
    let config = WebSocketConfig::default()
        .max_message_size(Some(1024 * 1024))
        .max_frame_size(Some(1024 * 1024));
    let (socket, _) = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        connect_async_with_config(req, Some(config), true),
    )
    .await
    .map_err(|_| "Speech WebSocket connection timed out")?
    .map_err(|_| "Speech WebSocket connection failed")?;
    Ok(socket)
}
