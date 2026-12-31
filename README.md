# Dictum

Hold a hotkey, speak, release — your words appear wherever your cursor is. Dictum is a macOS menu-bar app that captures audio, transcribes it via OpenAI Whisper, Azure OpenAI / Foundry, or Azure AI Speech, and injects the text directly into the focused application.

Built with [Tauri 2](https://tauri.app/) (Rust + React/TypeScript).

---

## How it works

1. Hold **Alt+Space** (configurable) for at least 200ms — recording starts
2. Speak — a waveform overlay shows at the bottom of your screen
3. Release — audio is encoded and sent for transcription; text is injected at the cursor
4. Short taps (<200ms) are ignored and the keypress is passed through to the active app

The entire hot path (record → transcribe → inject) runs in Rust. The overlay window only receives lightweight state events for animation.

```
IDLE → [hold ≥ 200ms] → RECORDING → PROCESSING → SUCCESS | ERROR → IDLE
     → [tap < 200ms]  → keypress replayed → IDLE
```

---

## Features

- **Global hotkey** — works system-wide, including in terminals, browsers, Electron apps
- **Always-on-top overlay** — transparent, click-through, positioned above the Dock
- **Three providers** — **OpenAI** (Whisper API), **Azure OpenAI** (Whisper / gpt-4o-transcribe deployment on your Foundry endpoint), or **Azure Cognitive Services** (Speech fast transcription on your Cognitive Services endpoint)
- **Live transcription** — with Azure Cognitive Services, words stream into the overlay as you speak (finalised text solid, in-progress text dimmed); the final text is pasted once on release, falling back to standard transcription if streaming fails
- **Smart Keywords** — say `rephrase as email` or `rewrite as bullet points` mid-dictation; GPT reformats the text before injection
- **Autostart** — optional login item via macOS LaunchAgent
- **Tray-only** — no Dock icon; app lives in the menu bar
- **Configurable recording cap** — 1 to 5 minutes in Settings, defaulting to 3 minutes

### Smart Keywords

When enabled in Settings → Smart Keywords, trigger phrases anywhere in your dictation invoke GPT to reformat the result before it is typed:

| Say | Result |
|-----|--------|
| `rephrase as email` | Formatted email with greeting, body, sign-off |
| `rephrase as bullet points` | Bulleted list |
| `rewrite as slack message` | Concise, semi-casual workplace tone |
| `format as professional` | Polished, clear prose |
| `rephrase as summary` | 1–3 sentence condensation |
| `format as code comment` | Brief, technical, explains the "why" |

The trigger phrase is stripped from the transcription before the clean text is sent to GPT.

---

## Requirements

- macOS 13 Ventura or later
- Rust 1.93+ (`rustup update stable`)
- Node.js 26 (LTS) and pnpm 10 (`corepack enable` or `npm i -g pnpm@10.33.0`)
- **Accessibility permission** — required for text injection via AppleScript (System Settings → Privacy & Security → Accessibility)
- **Microphone permission** — prompted on first use

---

## Getting started

### Clone and install

```bash
git clone https://github.com/your-org/dictum.git
cd dictum
pnpm install
```

### Configure API keys

**Option A — environment variable (dev only)**

Create `.env.local` in the project root. These values are used only by `pnpm run tauri dev`; production builds (`tauri build`) ignore them so keys are never bundled into the app — configure release builds in Settings → API.

```env
# OpenAI
VITE_OPENAI_API_KEY=sk-...

# Azure (optional — overrides provider auto-selection)
VITE_AZURE_ENDPOINT=https://your-resource.openai.azure.com
VITE_AZURE_API_KEY=your-azure-key
VITE_AZURE_WHISPER_DEPLOYMENT=whisper
VITE_AZURE_GPT_DEPLOYMENT=gpt-4o-mini
VITE_AZURE_API_VERSION=2024-02-01
# Azure Cognitive Services speech-to-text (select it in Settings or below)
VITE_AZURE_COGNITIVE_SERVICES_ENDPOINT=https://your-resource.cognitiveservices.azure.com
# VITE_AZURE_TRANSCRIPTION_SERVICE=speech   # whisper | speech
# VITE_AZURE_SPEECH_API_KEY=...             # defaults to VITE_AZURE_API_KEY
# VITE_AZURE_SPEECH_LOCALE=en-US            # empty = auto-detect
```

**Option B — Settings UI (runtime)**

Open the tray icon → Settings → API tab. Keys are persisted via the Tauri store plugin (`dictum-settings.json`).

### Run in development

```bash
pnpm run tauri dev
```

### Build for distribution

```bash
pnpm run tauri build
```

The `.dmg` and `.app` bundle appear in `src-tauri/target/release/bundle/`.

To install or upgrade, quit Dictum, open the `.dmg`, drag Dictum onto Applications and choose **Replace**. There is no auto-update; a new version replaces the old one by drag-and-drop.

> Local builds are ad-hoc signed, so every rebuild gets a new code signature and macOS drops the Accessibility approval. After installing a new build, remove Dictum from **Privacy & Security → Accessibility**, add `/Applications/Dictum.app` again and relaunch (or run `tccutil reset Accessibility com.northbridge.dictum` first).

### Releasing a new version

1. Bump the version in `src-tauri/tauri.conf.json` (the source for the app bundle and the About tab), `src-tauri/Cargo.toml` and `package.json`, and add an entry to [`CHANGELOG.md`](CHANGELOG.md). Don't hardcode `CFBundleShortVersionString`/`CFBundleVersion` in `src-tauri/Info.plist` — Tauri fills them from `tauri.conf.json`.
2. Commit, then publish a GitHub Release with tag `vX.Y.Z` (matching the version).
3. The [Release workflow](.github/workflows/release.yml) builds Apple silicon and Intel DMGs on GitHub's macOS runners and attaches them to the release. To (re)build an existing release, run it manually from Actions → Release → Run workflow with the tag.

Upload only CI-built DMGs to releases. Builds are ad-hoc signed and not notarized, so users must right-click → Open (or remove the quarantine attribute) on first launch.

---

## Project structure

```
dictum/
├── src/                          # React/TypeScript frontend
│   ├── App.tsx                   # Window routing + settings/API sync to Rust
│   ├── components/
│   │   ├── Overlay/              # Recording overlay UI (waveform, states)
│   │   └── Settings/             # Settings window (API config, hotkey)
│   ├── hooks/
│   │   ├── useRecordingFlow.ts   # Listens to Rust state events, drives Zustand
│   │   └── useAudioLevels.ts     # Real-time audio level events → waveform
│   ├── services/
│   │   └── transcription.ts      # Pure fetch — OpenAI / Azure Whisper / Azure Speech POST
│   ├── store/
│   │   ├── recordingStore.ts     # Zustand state machine (IDLE / RECORDING / ...)
│   │   └── settingsStore.ts      # Settings with Tauri store persistence
│   └── types/
│       └── settings.ts           # Zod schemas + TypeScript types
│
└── src-tauri/src/                # Rust backend
    ├── main.rs                   # Entry point
    ├── lib.rs                    # App builder, tray, window positioning, command registration
    ├── flow.rs                   # Full recording lifecycle (press → stop → transcribe → inject)
    ├── keywords.rs               # Smart keyword detection and GPT rephrase
    ├── speech_stream.rs          # Live Azure AI Speech transcription over WebSocket
    ├── audio/
    │   ├── capture.rs            # cpal stream, RMS level events, recording buffer, live 16kHz feed
    │   └── encoder.rs            # f32 PCM → WAV bytes (hound)
    ├── hotkey/mod.rs             # Global shortcut registration (main thread)
    ├── injection/
    │   └── macos.rs              # Clipboard set + Cmd+V paste via AppleScript
    └── commands/
        ├── audio_commands.rs     # start_recording, stop_recording, get_audio_devices
        ├── injection_commands.rs # inject_text, check_accessibility_permission
        └── settings_commands.rs  # register_hotkey, get_platform, set_api_config
```

---

## Architecture

### Rust owns the hot path

The recording lifecycle runs entirely in Rust (`flow.rs`):

```
hotkey press
  └─ wait 200ms (tap-through guard)
       └─ start cpal mic stream
            └─ emit audio-level events → waveform UI
hotkey release
  └─ stop stream, collect Vec<f32> samples
       └─ encode WAV (hound, 16kHz mono)
            └─ POST to Whisper or Azure Speech (reqwest multipart)
                 └─ [optional] Smart Keywords → GPT rephrase
                      └─ inject text (clipboard + Cmd+V)
                           └─ emit success/error → overlay UI
```

Moving the hot path to Rust eliminates fragile async IPC setup in a hidden overlay window.

### Live transcription (Azure Cognitive Services)

When the provider is Azure Cognitive Services, Live Transcription is on and a locale is set, `flow.rs` also opens a WebSocket to Azure AI Speech (`speech_stream.rs`) on hotkey press:

```
hotkey press
  └─ capture.rs forwards each mic chunk, downmixed/resampled to 16kHz mono
       └─ speech_stream.rs streams PCM16 to wss://…/speech/recognition/conversation/cognitiveservices/v1
            └─ speech.hypothesis / speech.phrase → "transcript-live" event → overlay text
hotkey release
  └─ end-of-audio → wait for turn.end (≤8s) → use streamed text
       └─ on error / empty / timeout → fall back to the batch REST call above
```

- Custom-domain endpoints (`*.cognitiveservices.azure.com`) answer with a 301 to the regional `*.stt.speech.microsoft.com` host; the redirect target is cached for the session to save ~0.7s per press.
- The overlay grows into a card showing the last 3 lines: finalised phrases solid, in-progress text dimmed. Text is pasted once, on release — never typed live into the focused app.
- There is no official Rust Speech SDK; the WebSocket protocol is implemented directly (`speech.config` text message, then length-prefixed binary `audio` messages, empty audio body = end of stream).

### Text injection

Text is injected via clipboard paste — the only reliable method across all macOS apps including Electron apps (VS Code, Slack, Figma):

1. Backspace — removes the non-breaking space macOS inserts when `Option+Space` fires
2. `pbcopy` — writes transcription to clipboard
3. `osascript` — sends `Cmd+V` to the frontmost application

The clipboard is not saved/restored to avoid triggering clipboard manager apps (Alfred, Paste, etc.).

### Hotkey architecture

`tauri-plugin-global-shortcut` registers on the Tauri main thread — a macOS requirement. Raw key events (press + release) arrive via a dedicated rdev thread and are forwarded through a channel. Hold detection compares keydown timestamp to keyup; presses under 200ms are replayed as-is.

### Audio

Audio is captured at the device's native sample rate and resampled to 16kHz mono f32 PCM before WAV encoding. The recording cap is configurable from 60 to 300 seconds and defaults to 180 seconds. At 16kHz mono f32 PCM, that is about 11.5MB by default and about 19.2MB at the 5-minute maximum.

---

## Configuration

All settings are persisted to `~/Library/Application Support/com.northbridge.dictum/dictum-settings.json`.

| Setting | Default | Description |
|---------|---------|-------------|
| Hotkey | `Alt+Space` | Global push-to-talk trigger |
| Provider | `openai` | `openai` or `azure` |
| Whisper model | `whisper-1` | OpenAI model name |
| Azure speech-to-text | `whisper` | `whisper` (Azure OpenAI) or `speech` (Azure Cognitive Services) |
| Azure speech locale | `en-US` | Cognitive Services only; empty = auto-detect |
| Live transcription | on | Cognitive Services only; needs a fixed locale (auto-detect uses standard mode) |
| GPT model | `gpt-4o-mini` | Used for Smart Keywords rephrasing |
| Smart Keywords | disabled | Voice-triggered GPT reformatting |
| Launch at login | disabled | macOS LaunchAgent autostart |
| Max recording duration | `180` | Auto-stop limit in seconds; configurable from 60 to 300 |

---

## Development

```bash
# Dev server + Tauri app
pnpm run tauri dev

# TypeScript type check (no build)
pnpm run type-check

# Rust check (from src-tauri/)
cargo check

# Run Rust tests
cargo test
```

### Environment variables

Dev-only fallbacks (`pnpm run tauri dev`) for values not set in Settings. Release builds ignore them.

| Variable | Purpose |
|----------|---------|
| `VITE_OPENAI_API_KEY` | OpenAI API key (dev fallback) |
| `VITE_AZURE_ENDPOINT` | Azure OpenAI / Foundry endpoint (Whisper + GPT) |
| `VITE_AZURE_API_KEY` | Azure subscription key |
| `VITE_AZURE_WHISPER_DEPLOYMENT` | Azure Whisper deployment name |
| `VITE_AZURE_GPT_DEPLOYMENT` | Azure GPT deployment name |
| `VITE_AZURE_API_VERSION` | Azure OpenAI API version (default `2024-02-01`) |
| `VITE_AZURE_TRANSCRIPTION_SERVICE` | `whisper` or `speech` — overrides the Settings choice |
| `VITE_AZURE_COGNITIVE_SERVICES_ENDPOINT` | Cognitive Services Speech endpoint (falls back to `VITE_AZURE_ENDPOINT`) |
| `VITE_AZURE_SPEECH_API_KEY` | Speech key (falls back to `VITE_AZURE_API_KEY`) |
| `VITE_AZURE_SPEECH_LOCALE` | Azure AI Speech locale (default `en-US`, empty = auto-detect) |
| `VITE_AZURE_SPEECH_API_VERSION` | Azure AI Speech API version (default `2025-10-15`) |

---

## Known gotchas

**Accessibility permission required** — text injection uses AppleScript (`System Events keystroke`). If the permission is not granted, the overlay shows "osascript is not allowed to send keystrokes (1002)" after transcription (the text is still on the clipboard). Grant it in System Settings → Privacy & Security → Accessibility. Locally built apps are ad-hoc signed, so the approval must be re-granted after every rebuild — remove the old entry and add the app again; a switch that looks "on" may belong to a previous build. At startup the log records `Accessibility trusted: true|false`.

**Logs** — `~/Library/Logs/com.northbridge.dictum/Dictum.log` (debug level; network crates are capped at warn/info).

**Duplicate app copies** — macOS LaunchServices may launch any registered copy with the same bundle id (e.g. the `src-tauri/target/.../bundle/macos` build folder). Run only `/Applications/Dictum.app`; unregister stray copies with `lsregister -u <path>` (in `/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/`).

**Clipboard is briefly overwritten** — during injection there is a ~500ms window where the clipboard contains the transcribed text. Binary clipboard contents (images, files) are not preserved — avoided intentionally to prevent double-paste from clipboard managers.

**Whisper cold start** — the first API call after a period of inactivity can take 2–5 seconds. One automatic retry with a 3-second delay is built in.

**Alt+Space on macOS** — Option+Space types a non-breaking space in the frontmost app before the global shortcut fires. Dictum sends a Backspace via AppleScript immediately on injection to remove it.

**Windows distribution** — requires an EV code signing certificate for SmartScreen clearance (~$400/year). See [`docs/windows-code-signing.md`](docs/windows-code-signing.md).

---

## Tech stack

| Layer | Technology |
|-------|-----------|
| Desktop runtime | Tauri 2.x |
| Backend | Rust (tokio async, reqwest, tokio-tungstenite, cpal, hound) |
| Frontend | React 19, TypeScript 6 strict, Vite 8, Tailwind CSS 4, Framer Motion |
| State | Zustand 5 |
| Validation | Zod 4 |
| AI | OpenAI Whisper, GPT-4o-mini (optional) |
| AI (Azure) | Azure OpenAI Whisper + GPT deployments, Azure AI Speech fast transcription + live streaming |
| Persistence | tauri-plugin-store |
| Hotkey | tauri-plugin-global-shortcut + rdev |

---

## License

MIT
