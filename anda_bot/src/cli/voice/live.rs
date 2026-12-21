//! Reusable authenticated socket for incremental replies. Normal turns return
//! the idle socket to a single-slot pool so follow-up turns avoid reconnecting
//! and re-querying capabilities. Dropping the stream on barge-in closes the
//! socket and cancels the upstream audio producer immediately.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;
use tokio_tungstenite::tungstenite::Message;
use util::voice_socket::{Socket, connect};

#[derive(Default)]
pub(super) struct LiveClient {
    pool: Arc<AsyncMutex<Option<Socket>>>,
    pcm_rate: Option<u32>,
}

pub(super) struct Stream {
    socket: Socket,
    pool: Arc<AsyncMutex<Option<Socket>>>,
    rate: u32,
    pub id: String,
}

impl LiveClient {
    pub async fn open(&mut self, client: &gateway::Client) -> Result<Stream, BoxError> {
        // Fast path: reuse the healthy socket from the previous completed turn.
        if let (Some(mut socket), Some(rate)) = (self.pool.lock().await.take(), self.pcm_rate)
            && let Ok(id) = open_reply_id(&mut socket).await
        {
            return Ok(Stream {
                socket,
                pool: self.pool.clone(),
                rate,
                id,
            });
        }

        let url = reqwest::Url::parse(&client.ws_url("/ws/engine/default"))?;
        let mut socket = connect(&url, client.auth_token()).await?;
        let rate = match self.pcm_rate {
            Some(rate) => rate,
            None => {
                let capabilities = request(&mut socket, "capabilities", json!([])).await?;
                let voice = &capabilities["voice_playback"];
                let rate = voice["pcm_rate"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                if voice["live"] != true {
                    return Err("Incremental speech unavailable".into());
                }
                let rate = rate.ok_or("Incremental PCM playback unavailable")?;
                self.pcm_rate = Some(rate);
                rate
            }
        };
        let id = open_reply_id(&mut socket).await?;
        Ok(Stream {
            socket,
            pool: self.pool.clone(),
            rate,
            id,
        })
    }
}

async fn open_reply_id(socket: &mut Socket) -> Result<String, BoxError> {
    Ok(request(socket, "voice/reply", json!([]))
        .await?
        .as_str()
        .ok_or("Invalid voice reply id")?
        .to_owned())
}

impl Stream {
    pub async fn play(
        mut self,
        cancel: &CancellationToken,
        reference: Option<echo::Reference>,
    ) -> bool {
        let mut heard = false;
        let mut clean_eof = false;
        let result = async {
            let output = pcm::Output::open(self.rate, reference)?;
            let tx = output.sender();
            let heard = &mut heard;
            let clean_eof = &mut clean_eof;
            let socket = &mut self.socket;
            let id = &self.id;
            let receive = async move {
                loop {
                    let data = request(socket, "voice/read", json!([id])).await?;
                    if data.is_null() {
                        *clean_eof = true;
                        return Ok::<_, BoxError>(());
                    }
                    let pcm = STANDARD.decode(data.as_str().ok_or("Invalid voice frame")?)?;
                    if pcm.is_empty() || !pcm.len().is_multiple_of(2) {
                        return Err("Invalid PCM audio".into());
                    }
                    tx.send(pcm).await.map_err(|_| "Playback stopped")?;
                    *heard = true;
                }
            };
            output.play_stream(receive, cancel).await
        }
        .await;
        if clean_eof && result.is_ok() {
            *self.pool.lock().await = Some(self.socket);
        }
        if let Err(err) = result
            && heard
        {
            eprintln!("Live speech interrupted: {err}");
        }
        heard
    }
}

async fn request(socket: &mut Socket, method: &str, params: Value) -> Result<Value, BoxError> {
    // Requests are serialized on this socket, so only one id is in flight.
    let req = json!({"id": 1, "method":method, "params":params});
    socket.send(Message::text(req.to_string())).await?;
    loop {
        match socket.next().await.ok_or("Voice socket closed")?? {
            Message::Text(text) => {
                let reply: Value = serde_json::from_str(&text)?;
                if reply["id"] == 1 && reply.get("method").is_none() {
                    return reply
                        .get("result")
                        .cloned()
                        .ok_or_else(|| "Voice stream unavailable".into());
                }
            }
            Message::Close(_) => return Err("Voice socket closed".into()),
            _ => {}
        }
    }
}
