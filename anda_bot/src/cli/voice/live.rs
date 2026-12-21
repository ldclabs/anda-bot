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

// A daemon restart can change the rate or switch from PCM to encoded audio.
// The negotiated rate belongs only to the socket on which it was advertised.
type SocketPool = Arc<AsyncMutex<Option<(Socket, u32)>>>;

#[derive(Default)]
pub(super) struct LiveClient {
    pool: SocketPool,
}

pub(super) struct Stream {
    socket: Socket,
    pool: SocketPool,
    rate: u32,
    pub id: String,
}

impl LiveClient {
    pub async fn open(&mut self, client: &gateway::Client) -> Result<Stream, BoxError> {
        // Fast path: reuse the healthy socket from the previous completed turn.
        if let Some((mut socket, rate)) = self.pool.lock().await.take()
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
        let capabilities = request(&mut socket, "capabilities", json!([])).await?;
        let voice = &capabilities["voice_playback"];
        if voice["live"] != true {
            return Err("Incremental speech unavailable".into());
        }
        let rate = voice["pcm_rate"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or("Incremental PCM playback unavailable")?;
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
        gain: Option<pcm::PlaybackGain>,
    ) -> bool {
        let mut heard = false;
        let mut clean_eof = false;
        let result = async {
            let output = pcm::Output::open(self.rate, reference, gain)?;
            let tx = output.sender();
            let heard = &mut heard;
            let clean_eof = &mut clean_eof;
            let socket = &mut self.socket;
            let id = &self.id;
            let receive = async move {
                // Pipeline up to 3 `voice/read` calls in flight so frames stream
                // back-to-back without paying an RPC RTT between consecutive chunks.
                const READ_WINDOW: usize = 3;
                let mut next_id: u64 = 1;
                let mut in_flight: std::collections::VecDeque<u64> =
                    std::collections::VecDeque::with_capacity(READ_WINDOW);
                let mut results: std::collections::HashMap<u64, Result<Value, String>> =
                    std::collections::HashMap::new();
                while in_flight.len() < READ_WINDOW {
                    let req_id = next_id;
                    next_id += 1;
                    send_request(socket, req_id, "voice/read", json!([id])).await?;
                    in_flight.push_back(req_id);
                }
                while let Some(expected_id) = in_flight.pop_front() {
                    let data = loop {
                        if let Some(value) = results.remove(&expected_id) {
                            break value?;
                        }
                        let (reply_id, value) = recv_response(socket).await?;
                        if reply_id == expected_id {
                            break value?;
                        }
                        results.insert(reply_id, value);
                    };
                    if data.is_null() {
                        // Drain responses for any already-issued speculative reads
                        // so the reusable socket stays clean for the next turn.
                        for remaining_id in in_flight.drain(..) {
                            if results.remove(&remaining_id).is_some() {
                                continue;
                            }
                            loop {
                                let (rid, val) = recv_response(socket).await?;
                                if rid == remaining_id {
                                    break;
                                }
                                results.insert(rid, val);
                            }
                        }
                        *clean_eof = true;
                        return Ok::<_, BoxError>(());
                    }
                    let pcm = STANDARD.decode(data.as_str().ok_or("Invalid voice frame")?)?;
                    if pcm.is_empty() || !pcm.len().is_multiple_of(2) {
                        return Err("Invalid PCM audio".into());
                    }
                    tx.send(pcm).await.map_err(|_| "Playback stopped")?;
                    *heard = true;
                    let req_id = next_id;
                    next_id += 1;
                    send_request(socket, req_id, "voice/read", json!([id])).await?;
                    in_flight.push_back(req_id);
                }
                Ok::<_, BoxError>(())
            };
            output.play_stream(receive, cancel).await
        }
        .await;
        if clean_eof && result.is_ok() {
            *self.pool.lock().await = Some((self.socket, self.rate));
        }
        if let Err(err) = result
            && heard
        {
            eprintln!("Live speech interrupted: {err}");
        }
        heard
    }
}

async fn send_request(
    socket: &mut Socket,
    id: u64,
    method: &str,
    params: Value,
) -> Result<(), BoxError> {
    let req = json!({"id": id, "method": method, "params": params});
    socket.send(Message::text(req.to_string())).await?;
    Ok(())
}

async fn recv_response(socket: &mut Socket) -> Result<(u64, Result<Value, String>), BoxError> {
    loop {
        match socket.next().await.ok_or("Voice socket closed")?? {
            Message::Text(text) => {
                let reply: Value = serde_json::from_str(&text)?;
                if reply.get("method").is_none()
                    && let Some(id) = reply["id"].as_u64()
                {
                    if let Some(result) = reply.get("result") {
                        return Ok((id, Ok(result.clone())));
                    }
                    let err = reply["error"]["message"]
                        .as_str()
                        .unwrap_or("Voice stream unavailable")
                        .to_owned();
                    return Ok((id, Err(err)));
                }
            }
            Message::Close(_) => return Err("Voice socket closed".into()),
            _ => {}
        }
    }
}

async fn request(socket: &mut Socket, method: &str, params: Value) -> Result<Value, BoxError> {
    send_request(socket, 1, method, params).await?;
    loop {
        let (id, result) = recv_response(socket).await?;
        if id == 1 {
            return result.map_err(Into::into);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reconnect_uses_the_new_daemons_playback_format() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = gateway::Client::new(
            format!("http://{}", listener.local_addr().unwrap()),
            "mock".into(),
        );
        let server = tokio::spawn(async move {
            for rate in [24000, 16000] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                loop {
                    let msg = socket.next().await.unwrap().unwrap();
                    let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                    let result = match req["method"].as_str().unwrap() {
                        "capabilities" => json!({"voice_playback": {"live":true, "pcm_rate":rate}}),
                        "voice/reply" => json!("reply"),
                        method => panic!("unexpected method {method}"),
                    };
                    let response = json!({"id":req["id"], "result":result});
                    socket
                        .send(Message::text(response.to_string()))
                        .await
                        .unwrap();
                    if req["method"] == "voice/reply" {
                        break;
                    }
                }
            }
        });
        let mut live = LiveClient::default();
        // Interrupting playback drops its socket instead of pooling it.
        assert_eq!(live.open(&client).await.unwrap().rate, 24000);
        assert_eq!(live.open(&client).await.unwrap().rate, 16000);
        server.await.unwrap();
    }
}
