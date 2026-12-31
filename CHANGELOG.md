# Changelog

All notable changes to Dictum are documented here. Versions follow [Semantic Versioning](https://semver.org/).

## [0.2.0] — 2026-12-31

### Added
- **Azure Cognitive Services (Azure AI Speech)** as a third provider alongside OpenAI and Azure OpenAI, with its own endpoint, API key (falls back to the Azure OpenAI key), locale and API version.
- **Live transcription** for Azure Cognitive Services: words stream into the overlay while you hold the hotkey (finalised text solid, in-progress dimmed, last 3 lines). The final text is pasted once on release; streaming failures fall back to standard transcription. Toggle in Settings → API.
- Overlay shows "Listening…" immediately when live transcription starts.
- About tab reads the version from the app bundle.
- Startup log line reporting whether Accessibility permission is granted.
- `CHANGELOG.md` and a GitHub Actions release workflow that builds Apple silicon and Intel DMGs and attaches them to the release.

### Changed
- Settings → API provider picker is now three choices: OpenAI, Azure OpenAI, Azure Cognitive Services, each showing only its own fields.
- Smart Keywords (GPT rephrase) works with Azure Cognitive Services via an optional Azure OpenAI endpoint.
- Overlay stays above full-screen apps and on all Spaces; the overlay window is larger (520×160) to fit live text, and the recording dot/waveform/timer are centred.
- Live audio from any microphone sample rate/channel count is converted to 16 kHz mono.
- Azure Speech custom-domain redirect is cached, cutting ~0.7s off live-stream start.
- Quieter logs: network and windowing crates no longer log every frame.
- Updated dependencies: Tauri 2.13, latest npm packages (Framer Motion 15); removed the unused `openai` npm package.

### Fixed
- App bundle always reported version 0.1.0 because `Info.plist` hardcoded it.
- `.env.local` keys were inlined into production builds; `VITE_*` fallbacks now apply to dev builds only.

## [0.1.0]

- Initial release: push-to-talk dictation on macOS with OpenAI / Azure OpenAI Whisper, clipboard + Cmd+V injection, Smart Keywords, configurable hotkey and recording limit.
