/**
 * flow.rs — Full recording + transcription lifecycle, driven by Rust.
 *
 * This module owns the hot path:
 *   hotkey press → start cpal → emit audio-level events
 *   hotkey release → stop cpal → encode WAV → POST Whisper API → inject text
 *
 * The overlay window only receives lightweight state events for UI:
 *   recording-started | recording-tick | processing-started | recording-success | recording-error
 *
 * Moving this out of JS eliminates fragile async IPC listener setup in a hidden window.
 */
use crate::AppState;
use anyhow::{anyhow, Result};
use serde_json::Value;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

const MIN_HOLD_MS: u128 = 200;

/// Called on hotkey press.
/// Waits for MIN_HOLD_MS before starting mic capture. If the key is released
/// before the threshold, the keypress is replayed (tap-through) and no
/// recording occurs. This prevents single-key hotkeys like Space from
/// blocking normal typing.
pub async fn on_press(app: AppHandle, state: AppState) {
    // Ignore events from our own key replay
    if state.is_replaying.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }

    // Re-entrancy guard
    {
        let mut down = state.is_recording.lock().await;
        if *down {
            return;
        }
        *down = true;
    }

    let start_time = Instant::now();
    *state.pressed_at.lock().await = Some(start_time);

    // Wait for hold threshold before starting the mic
    tokio::time::sleep(Duration::from_millis(MIN_HOLD_MS as u64)).await;

    // Check if key was already released during the wait (tap)
    if !*state.is_recording.lock().await {
        return; // on_release already ran and handled the tap-through
    }

    emit_overlay(&app, "recording-started", ());

    let config = state.api_config.lock().await.clone();
    let live = live_speech_target(&config);
    let (live_tx, live_rx) = match live {
        Some(_) => {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        }
        None => (None, None),
    };

    let mut capture = state.audio_capture.lock().await;
    let live_attached = match capture.start(app.clone(), live_tx) {
        Ok(attached) => attached,
        Err(e) => {
            log::error!("Failed to start capture: {}", e);
            emit_overlay(&app, "recording-error", e.to_string());
            *state.is_recording.lock().await = false;
            return;
        }
    };
    drop(capture);

    if let (true, Some((endpoint, key, locale)), Some(rx)) = (live_attached, live, live_rx) {
        let live_app = app.clone();
        let handle = tauri::async_runtime::spawn(async move {
            crate::speech_stream::run(&endpoint, &key, &locale, rx, move |t| {
                emit_overlay(&live_app, "transcript-live", t.clone());
            })
            .await
        });
        if let Some(old) = state.live_session.lock().await.replace(handle) {
            old.abort();
        }
        // Tells the overlay to open the transcript card right away ("Listening…").
        emit_overlay(
            &app,
            "transcript-live",
            crate::speech_stream::LiveTranscript { committed: String::new(), interim: String::new() },
        );
    }

    // Duration ticker — emits elapsed seconds every second while recording.
    // Also enforces the configured max-recording cap.
    let ticker_app = app.clone();
    let ticker_state = state.clone();
    let max_record_secs = *state.max_record_secs.lock().await;
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !*ticker_state.is_recording.lock().await {
                break;
            }
            let elapsed = start_time.elapsed().as_secs();
            emit_overlay(&ticker_app, "recording-tick", elapsed);
            if elapsed >= max_record_secs {
                log::info!("Max recording duration ({} sec) reached, auto-stopping", max_record_secs);
                tauri::async_runtime::spawn(on_release(ticker_app.clone(), ticker_state.clone()));
                break;
            }
        }
    });
}

/// Called on hotkey release. Stops capture, transcribes, injects text.
pub async fn on_release(app: AppHandle, state: AppState) {
    let pressed_at = state.pressed_at.lock().await.take();
    let was_recording = {
        let mut r = state.is_recording.lock().await;
        let v = *r;
        *r = false;
        v
    };

    if !was_recording {
        return; // Already handled
    }

    let hold_ms = pressed_at
        .map(|t| t.elapsed().as_millis())
        .unwrap_or(0);

    // Tap too short — mic never started, replay the consumed keypress
    if hold_ms < MIN_HOLD_MS {
        let hotkey = state.current_hotkey.lock().await.clone();
        crate::injection::replay_shortcut_key(&hotkey);
        log::debug!("Short tap ({}ms), replayed key: {}", hold_ms, hotkey);
        return;
    }

    let (samples, sample_rate) = {
        let mut capture = state.audio_capture.lock().await;
        if !capture.is_recording() {
            return;
        }
        match capture.stop() {
            Ok(s) => s,
            Err(e) => {
                log::error!("Failed to stop capture: {}", e);
                emit_overlay(&app, "recording-error", e.to_string());
                return;
            }
        }
    };

    if samples.is_empty() {
        emit_overlay(&app, "recording-error", "No audio captured".to_string());
        return;
    }

    emit_overlay(&app, "processing-started", ());

    // Encode WAV
    let wav_bytes = match crate::audio::encoder::encode_wav(&samples, sample_rate) {
        Ok(b) => b,
        Err(e) => {
            log::error!("WAV encode failed: {}", e);
            emit_overlay(&app, "recording-error", e.to_string());
            return;
        }
    };

    log::info!(
        "Stopped recording: {:.1}s, {} samples @ {}Hz, {} WAV bytes",
        hold_ms as f64 / 1000.0,
        samples.len(),
        sample_rate,
        wav_bytes.len()
    );

    // Read API config from AppState (pushed by JS on startup / settings change)
    let config = state.api_config.lock().await.clone();

    let result = match finish_live_session(&state).await {
        Some(text) => Ok(text),
        None => transcribe(wav_bytes, &config).await,
    };

    match result {
        Ok(text) => {
            let text = text.trim().to_string();
            log::info!("Transcription: \"{}\"", text);

            if text.is_empty() {
                emit_overlay(&app, "recording-error", "No speech detected".to_string());
                return;
            }

            // Smart keywords: check for trigger phrases anywhere in the text
            let smart_enabled = config["smartKeywords"]["enabled"].as_bool().unwrap_or(false);
            log::info!("Smart keywords enabled: {} (raw: {})", smart_enabled, config["smartKeywords"]["enabled"]);
            let final_text = if smart_enabled {
                if let Some(kw) = crate::keywords::detect_keyword(&text) {
                    log::info!(
                        "Keyword detected: action='{}', format={:?}, clean_text='{}'",
                        kw.action, kw.format, kw.clean_text
                    );
                    emit_overlay(&app, "processing-gpt", ());

                    match rephrase(&kw.clean_text, &kw.action, kw.format.as_deref(), &config).await {
                        Ok(rephrased) => {
                            let rephrased = rephrased.trim().to_string();
                            if rephrased.is_empty() {
                                log::warn!("GPT returned empty, falling back to clean text");
                                kw.clean_text
                            } else {
                                log::info!("Rephrased: \"{}\"", rephrased);
                                rephrased
                            }
                        }
                        Err(e) => {
                            log::error!("GPT rephrase failed: {}, falling back to clean text", e);
                            kw.clean_text
                        }
                    }
                } else {
                    text
                }
            } else {
                text
            };

            let char_count = final_text.len();

            if let Err(e) = crate::injection::inject_text(&final_text).await {
                log::error!("Text injection failed: {}", e);
                emit_overlay(&app, "recording-error", format!("Injection failed: {e}"));
                return;
            }

            emit_overlay(&app, "recording-success", char_count);
        }
        Err(e) => {
            log::error!("Transcription failed: {}", e);
            emit_overlay(&app, "recording-error", e.to_string());
        }
    }
}

// ── Live transcription ───────────────────────────────────────────────────────

/// Returns (endpoint, key, locale) when live Azure Speech streaming applies:
/// provider azure + Cognitive Services, live text enabled, and a fixed locale
/// (auto-detect needs the batch API).
fn live_speech_target(config: &Value) -> Option<(String, String, String)> {
    if config["provider"].as_str() != Some("azure") || azure_service(config) != AzureService::Speech {
        return None;
    }
    if config["azure"]["speechLiveText"].as_bool() == Some(false) {
        return None;
    }
    let locale = non_empty(&config["azure"]["speechLocale"])?.to_string();
    let (endpoint, key) = azure_target(config, &AzureService::Speech).ok()?;
    Some((endpoint, key, locale))
}

/// Waits for the live session's final text. `None` means fall back to batch
/// transcription (no session, stream error, or nothing recognised).
async fn finish_live_session(state: &AppState) -> Option<String> {
    let handle = state.live_session.lock().await.take()?;
    match tokio::time::timeout(Duration::from_secs(10), handle).await {
        Ok(Ok(Ok(text))) if !text.trim().is_empty() => {
            log::info!("Using live transcription result");
            Some(text)
        }
        Ok(Ok(Ok(_))) => {
            log::info!("Live transcription returned no text, falling back to batch");
            None
        }
        Ok(Ok(Err(e))) => {
            log::warn!("Live transcription failed ({e}), falling back to batch");
            None
        }
        Ok(Err(e)) => {
            log::warn!("Live transcription task ended unexpectedly ({e}), falling back to batch");
            None
        }
        Err(_) => {
            log::warn!("Live transcription timed out, falling back to batch");
            None
        }
    }
}

// ── Transcription ─────────────────────────────────────────────────────────────

async fn transcribe(wav_bytes: Vec<u8>, config: &Value) -> Result<String> {
    let provider = config["provider"].as_str().unwrap_or("openai");

    if provider == "azure" {
        transcribe_azure(wav_bytes, config).await
    } else {
        transcribe_openai(wav_bytes, config).await
    }
}

async fn transcribe_openai(wav_bytes: Vec<u8>, config: &Value) -> Result<String> {
    let api_key = config["openai"]["apiKey"]
        .as_str()
        .map(|s| s.to_string())
        .or_else(|| std::env::var("OPENAI_API_KEY").ok())
        .ok_or_else(|| anyhow!("OpenAI API key not configured. Add it in Settings → API."))?;

    let model = config["openai"]["whisperModel"]
        .as_str()
        .unwrap_or("whisper-1")
        .to_string();

    let base_url = config["openai"]["baseUrl"]
        .as_str()
        .unwrap_or("https://api.openai.com");

    let url = format!("{}/v1/audio/transcriptions", base_url.trim_end_matches('/'));

    let file_part = reqwest::multipart::Part::bytes(wav_bytes)
        .file_name("audio.wav")
        .mime_str("audio/wav")?;

    let form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("model", model)
        .text("response_format", "json");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let resp = client
        .post(&url)
        .bearer_auth(api_key)
        .multipart(form)
        .send()
        .await
        .map_err(|e| anyhow!("Request failed: {}", e))?;

    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| anyhow!("Failed to parse response: {}", e))?;

    if !status.is_success() {
        let msg = body["error"]["message"]
            .as_str()
            .unwrap_or("Unknown API error");
        return Err(anyhow!("OpenAI API error {}: {}", status, msg));
    }

    body["text"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("No text field in API response"))
}

/// Azure speech-to-text engine, chosen by `azure.transcriptionService`.
#[derive(Debug, PartialEq, Eq)]
enum AzureService {
    /// Azure OpenAI / Foundry Whisper deployment on `azure.endpoint`.
    Whisper,
    /// Azure AI Speech (Cognitive Services) fast transcription on `azure.speechEndpoint`.
    Speech,
}

fn azure_service(config: &Value) -> AzureService {
    match config["azure"]["transcriptionService"].as_str() {
        Some("speech") => AzureService::Speech,
        _ => AzureService::Whisper,
    }
}

fn non_empty<'a>(v: &'a Value) -> Option<&'a str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Resolves (endpoint, key) for the selected Azure engine.
/// Speech prefers `speechEndpoint`/`speechApiKey` and falls back to `endpoint`/`apiKey`
/// (a Foundry / AI Services resource serves both under one host and key).
fn azure_target(config: &Value, service: &AzureService) -> Result<(String, String)> {
    let azure = &config["azure"];
    let (endpoint, key) = match service {
        AzureService::Whisper => (non_empty(&azure["endpoint"]), non_empty(&azure["apiKey"])),
        AzureService::Speech => (
            non_empty(&azure["speechEndpoint"]).or_else(|| non_empty(&azure["endpoint"])),
            non_empty(&azure["speechApiKey"]).or_else(|| non_empty(&azure["apiKey"])),
        ),
    };
    let label = match service {
        AzureService::Whisper => "Azure OpenAI",
        AzureService::Speech => "Azure Speech",
    };
    let endpoint = endpoint.ok_or_else(|| anyhow!("{label} endpoint not configured"))?;
    let key = key.ok_or_else(|| anyhow!("{label} API key not configured"))?;
    Ok((endpoint.trim_end_matches('/').to_string(), key.to_string()))
}

/// GPT deployments live on the Azure OpenAI endpoint; when only Cognitive Services is
/// configured, use that host (AI Services resources serve OpenAI deployments too).
fn azure_gpt_target(config: &Value) -> Result<(String, String)> {
    let azure = &config["azure"];
    let endpoint = non_empty(&azure["endpoint"])
        .or_else(|| non_empty(&azure["speechEndpoint"]))
        .ok_or_else(|| anyhow!("Azure endpoint not configured"))?;
    let key = non_empty(&azure["apiKey"])
        .or_else(|| non_empty(&azure["speechApiKey"]))
        .ok_or_else(|| anyhow!("Azure API key not configured"))?;
    Ok((endpoint.trim_end_matches('/').to_string(), key.to_string()))
}

async fn transcribe_azure(wav_bytes: Vec<u8>, config: &Value) -> Result<String> {
    let service = azure_service(config);
    let (endpoint, api_key) = azure_target(config, &service)?;
    match service {
        AzureService::Speech => transcribe_azure_speech(wav_bytes, &endpoint, &api_key, config).await,
        AzureService::Whisper => transcribe_azure_openai(wav_bytes, &endpoint, &api_key, config).await,
    }
}

/// Azure AI Speech fast transcription:
/// POST {endpoint}/speechtotext/transcriptions:transcribe?api-version=…
async fn transcribe_azure_speech(
    wav_bytes: Vec<u8>,
    endpoint: &str,
    api_key: &str,
    config: &Value,
) -> Result<String> {
    let api_version = config["azure"]["speechApiVersion"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("2025-10-15");

    let locale = config["azure"]["speechLocale"]
        .as_str()
        .map(str::trim)
        .unwrap_or("en-US");

    let url = format!(
        "{}/speechtotext/transcriptions:transcribe?api-version={}",
        endpoint, api_version
    );

    // Empty locale → omit `locales` so the service auto-detects the language.
    let definition = if locale.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::json!({ "locales": [locale] })
    };

    let audio_part = reqwest::multipart::Part::bytes(wav_bytes)
        .file_name("audio.wav")
        .mime_str("audio/wav")?;

    let form = reqwest::multipart::Form::new()
        .part("audio", audio_part)
        .text("definition", definition.to_string());

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;

    let resp = client
        .post(&url)
        .header("Ocp-Apim-Subscription-Key", api_key)
        .multipart(form)
        .send()
        .await
        .map_err(|e| anyhow!("Request failed: {}", e))?;

    let status = resp.status();
    let raw = resp
        .text()
        .await
        .map_err(|e| anyhow!("Failed to read response: {}", e))?;
    let body: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);

    if !status.is_success() {
        let msg = body["error"]["message"]
            .as_str()
            .or_else(|| body["message"].as_str())
            .unwrap_or(raw.as_str());
        return Err(anyhow!("Azure Speech error {}: {}", status, msg));
    }

    parse_speech_text(&body)
}

/// Extracts the transcript from a fast-transcription response.
/// Missing/empty `combinedPhrases` (silence) yields an empty string.
fn parse_speech_text(body: &Value) -> Result<String> {
    Ok(body["combinedPhrases"]
        .as_array()
        .map(|phrases| {
            phrases
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default())
}

async fn transcribe_azure_openai(
    wav_bytes: Vec<u8>,
    endpoint: &str,
    api_key: &str,
    config: &Value,
) -> Result<String> {
    let deployment = config["azure"]["whisperDeployment"]
        .as_str()
        .unwrap_or("whisper");

    let api_version = config["azure"]["apiVersion"]
        .as_str()
        .unwrap_or("2024-02-01");

    let url = format!(
        "{}/openai/deployments/{}/audio/transcriptions?api-version={}",
        endpoint, deployment, api_version
    );

    let file_part = reqwest::multipart::Part::bytes(wav_bytes)
        .file_name("audio.wav")
        .mime_str("audio/wav")?;

    let form = reqwest::multipart::Form::new()
        .part("file", file_part)
        .text("response_format", "json");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let resp = client
        .post(&url)
        .header("api-key", api_key)
        .multipart(form)
        .send()
        .await
        .map_err(|e| anyhow!("Request failed: {}", e))?;

    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| anyhow!("Failed to parse response: {}", e))?;

    if !status.is_success() {
        let msg = body["error"]["message"]
            .as_str()
            .unwrap_or("Unknown API error");
        return Err(anyhow!("Azure API error {}: {}", status, msg));
    }

    body["text"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("No text field in Azure response"))
}

// ── GPT Rephrase ──────────────────────────────────────────────────────────────

fn build_system_prompt(action: &str, format: Option<&str>) -> String {
    match (action, format) {
        ("rephrase", Some(fmt)) => format!(
            "You are a writing assistant that rewrites speech-to-text transcriptions.\n\n\
            TASK: Rewrite the user's transcribed text as a properly formatted {fmt}.\n\n\
            CRITICAL RULES:\n\
            - Actually REWRITE the text — don't just clean it up. Improve word choice, sentence structure, and flow.\n\
            - Use REAL LINE BREAKS (newline characters) to separate paragraphs, greeting, body, and sign-off.\n\
            - Apply the full structure and layout expected for a {fmt}.\n\
            - Fix grammar issues from speech-to-text.\n\
            - Preserve the original meaning and intent.\n\
            - Return ONLY the formatted result. No explanations, no labels, no \"Here's the email:\" prefix.\n\n\
            FORMAT RULES FOR {fmt_upper}:\n{guidelines}",
            fmt = fmt,
            fmt_upper = fmt.to_uppercase(),
            guidelines = format_guidelines(fmt),
        ),
        ("rephrase", None) => concat!(
            "You are a writing assistant that rewrites speech-to-text transcriptions.\n\n",
            "TASK: Rewrite the user's transcribed text to be clear, professional, and well-written.\n\n",
            "CRITICAL RULES:\n",
            "- Actually REWRITE the text — don't just clean it up. Improve word choice, sentence structure, and flow.\n",
            "- Infer the context (email, chat, note, etc.) and apply appropriate formatting.\n",
            "- Use REAL LINE BREAKS (newline characters) to separate paragraphs where appropriate.\n",
            "- Fix grammar issues from speech-to-text.\n",
            "- Preserve the original meaning.\n",
            "- Return ONLY the rewritten text. No explanations, no labels, no meta-commentary."
        ).to_string(),
        _ => "Rewrite the following text clearly and concisely. Use proper formatting with line breaks. Return ONLY the result.".to_string(),
    }
}

fn format_guidelines(fmt: &str) -> &'static str {
    match fmt {
        "email" | "formal email" | "professional email" => {
            "- Line 1: Greeting (e.g. \"Hi Ryan,\")\n\
             - Line 2: BLANK LINE\n\
             - Lines 3+: Body paragraphs, each separated by a blank line\n\
             - Then: BLANK LINE\n\
             - Then: Sign-off (e.g. \"Best regards,\")\n\
             - Then: Your name on its own line\n\
             - Use professional, clear language — rewrite awkward phrasing\n\
             - Do NOT include a subject line\n\
             - If no name is mentioned, use \"Hi,\" or \"Hello,\""
        }
        "casual message" | "message" | "text message" => {
            "- Keep it short — 1-3 sentences max\n\
             - Conversational and friendly tone\n\
             - No formal greeting/sign-off\n\
             - Rewrite to sound natural, not robotic"
        }
        "slack message" | "teams message" | "chat message" => {
            "- Keep it concise and direct — one short paragraph\n\
             - Semi-casual workplace tone\n\
             - Lead with the key point\n\
             - No greeting/sign-off needed\n\
             - Rewrite to be clear and scannable"
        }
        "professional" | "formal" => {
            "- Use professional, polished language\n\
             - Separate paragraphs with blank lines\n\
             - Be clear, direct, and well-organized\n\
             - Actually rewrite — don't just fix typos"
        }
        "casual" | "friendly" => {
            "- Warm, conversational tone\n\
             - Natural and approachable\n\
             - Contractions and informal phrasing OK"
        }
        "bullet points" | "bullets" => {
            "- Convert into clear bullet points, one per line\n\
             - Use '- ' prefix for each bullet\n\
             - Each bullet = one concise, complete thought\n\
             - Group related points together\n\
             - Use a blank line between groups if needed"
        }
        "summary" => {
            "- Condense into 1-3 well-written sentences\n\
             - Lead with the most important information\n\
             - Cut filler and repetition"
        }
        "code comment" | "comment" => {
            "- Concise and technical\n\
             - Explain the 'why', not the 'what'\n\
             - 1-2 lines max"
        }
        _ => {
            "- Apply proper formatting with line breaks between sections\n\
             - Use the appropriate tone and structure\n\
             - Actually rewrite — don't just clean up"
        }
    }
}

async fn rephrase(text: &str, action: &str, format: Option<&str>, config: &Value) -> Result<String> {
    let provider = config["provider"].as_str().unwrap_or("openai");

    if provider == "azure" {
        rephrase_azure(text, action, format, config).await
    } else {
        rephrase_openai(text, action, format, config).await
    }
}

async fn rephrase_openai(text: &str, action: &str, format: Option<&str>, config: &Value) -> Result<String> {
    let api_key = config["openai"]["apiKey"]
        .as_str()
        .map(|s| s.to_string())
        .or_else(|| std::env::var("OPENAI_API_KEY").ok())
        .ok_or_else(|| anyhow!("OpenAI API key not configured"))?;

    let base_url = config["openai"]["baseUrl"]
        .as_str()
        .unwrap_or("https://api.openai.com");

    let model = config["openai"]["gptModel"]
        .as_str()
        .unwrap_or("gpt-4o-mini");

    let url = format!("{}/v1/chat/completions", base_url.trim_end_matches('/'));

    let body = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": build_system_prompt(action, format) },
            { "role": "user", "content": text }
        ],
        "temperature": 0.7,
        "max_tokens": 2048
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let resp = client
        .post(&url)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("GPT request failed: {}", e))?;

    let status = resp.status();
    let resp_body: Value = resp
        .json()
        .await
        .map_err(|e| anyhow!("Failed to parse GPT response: {}", e))?;

    if !status.is_success() {
        let msg = resp_body["error"]["message"]
            .as_str()
            .unwrap_or("Unknown GPT API error");
        return Err(anyhow!("OpenAI GPT error {}: {}", status, msg));
    }

    resp_body["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("No content in GPT response"))
}

async fn rephrase_azure(text: &str, action: &str, format: Option<&str>, config: &Value) -> Result<String> {
    let (endpoint, api_key) = azure_gpt_target(config)?;
    let (endpoint, api_key) = (endpoint.as_str(), api_key.as_str());

    let deployment = config["azure"]["gptDeployment"]
        .as_str()
        .unwrap_or("gpt-4o-mini");

    let api_version = config["azure"]["apiVersion"]
        .as_str()
        .unwrap_or("2024-02-01");

    let url = format!(
        "{}/openai/deployments/{}/chat/completions?api-version={}",
        endpoint, deployment, api_version
    );

    let body = serde_json::json!({
        "messages": [
            { "role": "system", "content": build_system_prompt(action, format) },
            { "role": "user", "content": text }
        ],
        "temperature": 0.7,
        "max_tokens": 2048
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let resp = client
        .post(&url)
        .header("api-key", api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("GPT request failed: {}", e))?;

    let status = resp.status();
    let resp_body: Value = resp
        .json()
        .await
        .map_err(|e| anyhow!("Failed to parse GPT response: {}", e))?;

    if !status.is_success() {
        let msg = resp_body["error"]["message"]
            .as_str()
            .unwrap_or("Unknown GPT API error");
        return Err(anyhow!("Azure GPT error {}: {}", status, msg));
    }

    resp_body["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("No content in Azure GPT response"))
}

// ── Window helpers ─────────────────────────────────────────────────────────────

fn emit_overlay<S: serde::Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    if let Some(w) = app.get_webview_window("overlay") {
        match w.emit(event, payload) {
            Ok(_) => log::debug!("emit_overlay: '{}'", event),
            Err(e) => log::error!("emit_overlay '{}' failed: {}", event, e),
        }
    } else {
        log::error!("emit_overlay: overlay window not found for '{}'", event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_to_whisper_on_foundry_endpoint() {
        let cfg = json!({ "azure": {
            "endpoint": "https://res.openai.azure.com/", "apiKey": "k",
            "speechEndpoint": "https://res.cognitiveservices.azure.com" } });
        let service = azure_service(&cfg);
        assert_eq!(service, AzureService::Whisper);
        assert_eq!(
            azure_target(&cfg, &service).unwrap(),
            ("https://res.openai.azure.com".to_string(), "k".to_string())
        );
    }

    #[test]
    fn speech_uses_speech_endpoint_and_falls_back_to_shared_key() {
        let cfg = json!({ "azure": {
            "transcriptionService": "speech",
            "endpoint": "https://res.openai.azure.com", "apiKey": "k",
            "speechEndpoint": " https://res.cognitiveservices.azure.com/ ", "speechApiKey": "" } });
        let service = azure_service(&cfg);
        assert_eq!(service, AzureService::Speech);
        assert_eq!(
            azure_target(&cfg, &service).unwrap(),
            ("https://res.cognitiveservices.azure.com".to_string(), "k".to_string())
        );
    }

    #[test]
    fn speech_prefers_dedicated_key_and_falls_back_to_main_endpoint() {
        let cfg = json!({ "azure": {
            "transcriptionService": "speech",
            "endpoint": "https://res.cognitiveservices.azure.com", "apiKey": "k",
            "speechApiKey": "sk" } });
        assert_eq!(
            azure_target(&cfg, &AzureService::Speech).unwrap(),
            ("https://res.cognitiveservices.azure.com".to_string(), "sk".to_string())
        );
    }

    #[test]
    fn missing_speech_endpoint_is_reported() {
        let cfg = json!({ "azure": { "transcriptionService": "speech", "apiKey": "k" } });
        let err = azure_target(&cfg, &AzureService::Speech).unwrap_err().to_string();
        assert_eq!(err, "Azure Speech endpoint not configured");
    }

    #[test]
    fn gpt_target_falls_back_to_speech_endpoint_and_key() {
        let cfg = json!({ "azure": {
            "speechEndpoint": "https://res.cognitiveservices.azure.com/",
            "speechApiKey": "skey"
        }});
        let (endpoint, key) = azure_gpt_target(&cfg).unwrap();
        assert_eq!(endpoint, "https://res.cognitiveservices.azure.com");
        assert_eq!(key, "skey");

        let cfg = json!({ "azure": {
            "endpoint": "https://res.openai.azure.com",
            "apiKey": "okey",
            "speechEndpoint": "https://res.cognitiveservices.azure.com"
        }});
        assert_eq!(azure_gpt_target(&cfg).unwrap(), ("https://res.openai.azure.com".into(), "okey".into()));
    }

    #[test]
    fn parses_speech_combined_phrases() {
        let body = json!({ "combinedPhrases": [{ "text": "Hello world." }] });
        assert_eq!(parse_speech_text(&body).unwrap(), "Hello world.");
    }

    #[test]
    fn speech_silence_yields_empty_text() {
        assert_eq!(parse_speech_text(&json!({ "combinedPhrases": [] })).unwrap(), "");
        assert_eq!(parse_speech_text(&json!({ "durationMilliseconds": 0 })).unwrap(), "");
    }
}
