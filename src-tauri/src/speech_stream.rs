//! Live Azure AI Speech (Cognitive Services) transcription over WebSocket.
//!
//! Audio chunks are streamed while the hotkey is held; the service sends back
//! `speech.hypothesis` (in-progress text) and `speech.phrase` (finalised phrase)
//! messages. Partial text is surfaced to the overlay via a callback and the
//! joined final phrases are returned when the stream ends.

use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

pub const SAMPLE_RATE: u32 = 16_000;

/// How long to wait for the service to finish after the last audio chunk.
const FINISH_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct LiveTranscript {
    /// Finalised phrases so far (won't change).
    pub committed: String,
    /// Current in-progress hypothesis (may still change).
    pub interim: String,
}

/// Builds the WebSocket URL for an Azure Speech endpoint.
/// - Regional `https://<region>.api.cognitive.microsoft.com` → `wss://<region>.stt.speech.microsoft.com/...`
/// - Custom domain `https://<name>.cognitiveservices.azure.com` (and other hosts) → `wss://<host>/stt/...`
pub fn websocket_url(endpoint: &str, locale: &str) -> Result<String> {
    let host = endpoint
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow!("Invalid Azure Speech endpoint: {endpoint}"))?;

    const PATH: &str = "speech/recognition/conversation/cognitiveservices/v1";
    let base = match host.strip_suffix(".api.cognitive.microsoft.com") {
        Some(region) => format!("wss://{region}.stt.speech.microsoft.com/{PATH}"),
        None => format!("wss://{host}/stt/{PATH}"),
    };
    Ok(format!("{base}?language={locale}&format=simple"))
}

/// Streams 16 kHz mono f32 audio from `audio_rx` to Azure Speech until the
/// channel closes, calling `on_update` as text arrives. Returns the final text.
pub async fn run(
    endpoint: &str,
    api_key: &str,
    locale: &str,
    mut audio_rx: mpsc::UnboundedReceiver<Vec<f32>>,
    on_update: impl Fn(&LiveTranscript) + Send + 'static,
) -> Result<String> {
    let url = websocket_url(endpoint, locale)?;
    let connection_id = uuid::Uuid::new_v4().simple().to_string();
    let request_id = uuid::Uuid::new_v4().simple().to_string();

    let started = std::time::Instant::now();
    let ws = tokio::time::timeout(Duration::from_secs(5), connect_cached(&url, api_key, &connection_id))
        .await
        .map_err(|_| anyhow!("Azure Speech live connection timed out"))??;
    log::info!("Azure Speech live stream connected in {:?}", started.elapsed());

    let (mut tx, mut rx) = ws.split();

    tx.send(Message::Text(speech_config_message(&request_id).into())).await?;
    tx.send(Message::Binary(audio_message(&request_id, &wav_header()).into())).await?;

    let mut transcript = LiveTranscript { committed: String::new(), interim: String::new() };
    let mut audio_done = false;
    let mut finish_deadline = None;

    loop {
        let deadline = finish_deadline.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            chunk = audio_rx.recv(), if !audio_done => match chunk {
                Some(samples) => {
                    tx.send(Message::Binary(audio_message(&request_id, &to_pcm16(&samples)).into())).await?;
                }
                None => {
                    // Empty audio body signals end of stream
                    tx.send(Message::Binary(audio_message(&request_id, &[]).into())).await?;
                    audio_done = true;
                    finish_deadline = Some(tokio::time::Instant::now() + FINISH_TIMEOUT);
                }
            },
            msg = rx.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    match handle_server_message(&text, &mut transcript) {
                        ServerEvent::Updated => on_update(&transcript),
                        ServerEvent::TurnEnd => break,
                        ServerEvent::Ignored => {}
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    if audio_done {
                        break;
                    }
                    return Err(anyhow!("Azure Speech closed the live stream: {:?}", frame));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(anyhow!("Azure Speech live stream error: {e}")),
                None => break,
            },
            _ = tokio::time::sleep_until(deadline), if finish_deadline.is_some() => {
                log::warn!("Azure Speech live stream did not finish in time");
                break;
            }
        }
    }

    let _ = tx.close().await;
    Ok(transcript.committed)
}

/// Custom-domain URL → regional URL it redirected to, so later presses skip
/// the redirect round trip (~0.7s).
fn redirect_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

async fn connect_cached(url: &str, api_key: &str, connection_id: &str) -> Result<WsStream> {
    let cached = redirect_cache().lock().unwrap().get(url).cloned();
    if let Some(target) = cached {
        match connect(&target, api_key, connection_id).await {
            Ok(ws) => return Ok(ws),
            Err(e) => {
                log::warn!("Cached Azure Speech URL failed ({e}); retrying original endpoint");
                redirect_cache().lock().unwrap().remove(url);
            }
        }
    }
    let (ws, final_url) = connect_following(url, api_key, connection_id).await?;
    if final_url != url {
        redirect_cache().lock().unwrap().insert(url.to_string(), final_url);
    }
    Ok(ws)
}

async fn connect(url: &str, api_key: &str, connection_id: &str) -> Result<WsStream> {
    connect_following(url, api_key, connection_id).await.map(|(ws, _)| ws)
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Connects, following one redirect: custom-domain endpoints answer with a 301
/// to the regional `*.stt.speech.microsoft.com` host. Returns the URL that connected.
async fn connect_following(url: &str, api_key: &str, connection_id: &str) -> Result<(WsStream, String)> {
    let mut target = url.to_string();
    for _ in 0..2 {
        let mut request = target.as_str().into_client_request()?;
        let headers = request.headers_mut();
        headers.insert("Ocp-Apim-Subscription-Key", api_key.parse()?);
        headers.insert("X-ConnectionId", connection_id.parse()?);

        match tokio_tungstenite::connect_async(request).await {
            Ok((ws, _)) => return Ok((ws, target)),
            Err(tokio_tungstenite::tungstenite::Error::Http(resp))
                if resp.status().is_redirection() =>
            {
                target = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("Azure Speech redirect without location"))?
                    .to_string();
                log::debug!("Azure Speech live stream redirected to {target}");
            }
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
                let body = resp
                    .body()
                    .as_deref()
                    .map(String::from_utf8_lossy)
                    .unwrap_or_default()
                    .into_owned();
                return Err(anyhow!(
                    "Azure Speech live connection rejected ({}): {}",
                    resp.status(),
                    body.trim()
                ));
            }
            Err(e) => return Err(anyhow!("Azure Speech live connection failed: {e}")),
        }
    }
    Err(anyhow!("Azure Speech live connection: too many redirects"))
}

enum ServerEvent {
    Updated,
    TurnEnd,
    Ignored,
}

/// Parses a text frame ("Path: ...\r\n...\r\n\r\n{json}") and updates the transcript.
fn handle_server_message(frame: &str, transcript: &mut LiveTranscript) -> ServerEvent {
    let (head, body) = frame.split_once("\r\n\r\n").unwrap_or((frame, ""));
    let path = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("path").then(|| v.trim().to_ascii_lowercase())
        })
        .unwrap_or_default();

    match path.as_str() {
        "speech.hypothesis" | "speech.fragment" => {
            let json: Value = serde_json::from_str(body).unwrap_or_default();
            transcript.interim = json["Text"].as_str().unwrap_or_default().to_string();
            ServerEvent::Updated
        }
        "speech.phrase" => {
            let json: Value = serde_json::from_str(body).unwrap_or_default();
            if json["RecognitionStatus"].as_str() == Some("Success") {
                let text = json["DisplayText"].as_str().unwrap_or_default().trim();
                if !text.is_empty() {
                    if !transcript.committed.is_empty() {
                        transcript.committed.push(' ');
                    }
                    transcript.committed.push_str(text);
                }
            }
            transcript.interim.clear();
            ServerEvent::Updated
        }
        "turn.end" => ServerEvent::TurnEnd,
        _ => ServerEvent::Ignored,
    }
}

fn speech_config_message(request_id: &str) -> String {
    let body = serde_json::json!({
        "context": {
            "system": { "name": "Dictum", "version": env!("CARGO_PKG_VERSION"), "build": "Rust" },
            "os": { "platform": std::env::consts::OS, "name": std::env::consts::OS, "version": "" },
        }
    });
    format!(
        "Path: speech.config\r\nX-RequestId: {request_id}\r\nX-Timestamp: {}\r\nContent-Type: application/json\r\n\r\n{body}",
        timestamp()
    )
}

/// Binary frame: 2-byte big-endian header length, header text, then audio bytes.
fn audio_message(request_id: &str, data: &[u8]) -> Vec<u8> {
    let header = format!(
        "Path: audio\r\nX-RequestId: {request_id}\r\nX-Timestamp: {}\r\nContent-Type: audio/x-wav\r\n",
        timestamp()
    );
    let mut msg = Vec::with_capacity(2 + header.len() + data.len());
    msg.extend_from_slice(&(header.len() as u16).to_be_bytes());
    msg.extend_from_slice(header.as_bytes());
    msg.extend_from_slice(data);
    msg
}

/// Streaming WAV header (16 kHz, 16-bit, mono) with zero-length data chunk.
fn wav_header() -> Vec<u8> {
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&1u16.to_le_bytes()); // mono
    h.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    h.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&0u32.to_le_bytes());
    h
}

fn to_pcm16(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|s| ((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).to_le_bytes())
        .collect()
}

/// ISO-8601 UTC timestamp (e.g. 2026-12-31T19:04:05.123Z) without a date crate.
fn timestamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        now.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_custom_domain_and_regional_urls() {
        assert_eq!(
            websocket_url("https://res.cognitiveservices.azure.com/", "en-US").unwrap(),
            "wss://res.cognitiveservices.azure.com/stt/speech/recognition/conversation/cognitiveservices/v1?language=en-US&format=simple"
        );
        assert_eq!(
            websocket_url("https://eastus.api.cognitive.microsoft.com", "de-DE").unwrap(),
            "wss://eastus.stt.speech.microsoft.com/speech/recognition/conversation/cognitiveservices/v1?language=de-DE&format=simple"
        );
    }

    #[test]
    fn accumulates_phrases_and_tracks_hypothesis() {
        let mut t = LiveTranscript { committed: String::new(), interim: String::new() };
        handle_server_message("Path: speech.hypothesis\r\nX-RequestId: x\r\n\r\n{\"Text\":\"hello wor\"}", &mut t);
        assert_eq!(t.interim, "hello wor");
        handle_server_message(
            "Path: speech.phrase\r\n\r\n{\"RecognitionStatus\":\"Success\",\"DisplayText\":\"Hello world.\"}",
            &mut t,
        );
        handle_server_message(
            "Path: speech.phrase\r\n\r\n{\"RecognitionStatus\":\"Success\",\"DisplayText\":\"How are you?\"}",
            &mut t,
        );
        handle_server_message("Path: speech.phrase\r\n\r\n{\"RecognitionStatus\":\"InitialSilenceTimeout\"}", &mut t);
        assert_eq!(t.committed, "Hello world. How are you?");
        assert!(t.interim.is_empty());
        assert!(matches!(handle_server_message("Path: turn.end\r\n\r\n{}", &mut t), ServerEvent::TurnEnd));
    }

    #[test]
    fn audio_frame_has_length_prefixed_header() {
        let msg = audio_message("rid", &[1, 2]);
        let len = u16::from_be_bytes([msg[0], msg[1]]) as usize;
        let header = std::str::from_utf8(&msg[2..2 + len]).unwrap();
        assert!(header.starts_with("Path: audio\r\n"));
        assert_eq!(&msg[2 + len..], &[1, 2]);
    }

    #[test]
    fn timestamp_is_iso8601() {
        let ts = timestamp();
        assert_eq!(ts.len(), 24);
        assert!(ts.ends_with('Z') && ts.as_bytes()[10] == b'T');
    }
}
