//! A dedicated authenticated socket owns one incremental reply. Dropping
//! it on barge-in cancels the audio producer, independent of the agent run.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use util::voice_socket::{Socket, connect};

pub(super) struct Stream {
    socket: Socket,
    pub id: String,
}

impl Stream {
    pub async fn open(client: &gateway::Client) -> Result<Self, BoxError> {
        let url = reqwest::Url::parse(&client.ws_url("/ws/engine/default"))?;
        let mut socket = connect(&url, client.auth_token()).await?;
        let capabilities = request(&mut socket, "capabilities", json!([])).await?;
        let voice = &capabilities["voice_playback"];
        if voice["live"] != true || voice["pcm_rate"] != 24000 {
            return Err("Incremental speech unavailable".into());
        }
        let id = request(&mut socket, "voice/reply", json!([]))
            .await?
            .as_str()
            .ok_or("Invalid voice reply id")?
            .to_owned();
        Ok(Self { socket, id })
    }

    pub async fn play(
        mut self,
        cancel: &CancellationToken,
        reference: Option<echo::Reference>,
    ) -> bool {
        let mut heard = false;
        let result = async {
            let output = pcm::Output::open(24000, reference)?;
            let tx = output.sender();
            let heard = &mut heard;
            let receive = async move {
                loop {
                    let data = request(&mut self.socket, "voice/read", json!([self.id])).await?;
                    if data.is_null() {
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
