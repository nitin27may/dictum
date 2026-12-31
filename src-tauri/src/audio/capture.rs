use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc::UnboundedSender;

const SAMPLE_RATE: u32 = 16_000;
const CHANNELS: u16 = 1;
const LEVEL_EMIT_INTERVAL_MS: u64 = 50;

/// Wraps cpal::Stream to make it Send.
///
/// cpal::Stream is not Send on macOS (CoreAudio handles thread affinity).
/// Safety: we only start/stop the stream while holding the AppState Mutex,
/// so exclusive access is guaranteed — no concurrent access occurs.
struct SendStream(Stream);
unsafe impl Send for SendStream {}

pub struct AudioCapture {
    buffer: Arc<Mutex<Vec<f32>>>,
    stream: Option<SendStream>,
    device_name: Option<String>,
    actual_sample_rate: u32,
}

impl AudioCapture {
    pub fn new(device_name: Option<String>) -> Self {
        Self {
            buffer: Arc::new(Mutex::new(Vec::new())),
            stream: None,
            device_name,
            actual_sample_rate: SAMPLE_RATE,
        }
    }

    /// Starts capture. When `live_sink` is given, every audio chunk is also forwarded
    /// to it as 16 kHz mono (converted from the device format); returns whether it is attached.
    pub fn start(
        &mut self,
        app_handle: AppHandle,
        live_sink: Option<UnboundedSender<Vec<f32>>>,
    ) -> Result<bool> {
        let host = cpal::default_host();
        let device = self.find_device(&host)?;
        log::info!(
            "Recording from device: \"{}\"",
            device_label(&device)
        );
        let (config, sample_rate) = self.find_config(&device)?;
        self.actual_sample_rate = sample_rate;

        let live_attached = live_sink.is_some();
        let mut live = live_sink.map(|sink| {
            if sample_rate != SAMPLE_RATE || config.channels != CHANNELS {
                log::info!(
                    "Live audio converted from {}Hz/{}ch to {}Hz mono",
                    sample_rate, config.channels, SAMPLE_RATE
                );
            }
            (sink, Downsampler::new(sample_rate, config.channels, SAMPLE_RATE))
        });

        let buffer = Arc::clone(&self.buffer);
        let buffer_for_level = Arc::clone(&self.buffer);

        // Clone handle for level emitter; original for silence detector
        let app_for_level = app_handle.clone();

        let mut last_level_emit = std::time::Instant::now();
        let emit_interval = std::time::Duration::from_millis(LEVEL_EMIT_INTERVAL_MS);

        let stream = device.build_input_stream(
            config.clone(),
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                if let Ok(mut buf) = buffer.lock() {
                    buf.extend_from_slice(data);
                }
                if let Some((sink, resampler)) = live.as_mut() {
                    let chunk = resampler.process(data);
                    if !chunk.is_empty() {
                        let _ = sink.send(chunk);
                    }
                }
                let now = std::time::Instant::now();
                if now.duration_since(last_level_emit) >= emit_interval {
                    last_level_emit = now;
                    let level = compute_rms(data);
                    let _ = app_for_level.emit("audio-level", level);
                }
            },
            move |err| {
                log::error!("Audio capture error: {}", err);
            },
            None,
        )?;

        stream.play()?;
        self.stream = Some(SendStream(stream));

        // Silence detector — fires after first 2s if RMS is near-zero
        let buf_check = Arc::clone(&buffer_for_level);
        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            if let Ok(buf) = buf_check.lock() {
                if !buf.is_empty() {
                    let rms = compute_rms(&buf);
                    log::info!("Audio RMS at 2s: {:.6}", rms);
                    if rms < 0.001 {
                        let _ = app_handle.emit("audio-silence-detected", ());
                        log::warn!("Silence detected (RMS {:.6}) — mic may be muted or permission denied", rms);
                    }
                }
            }
        });

        Ok(live_attached)
    }

    /// Stops capture and returns (samples, sample_rate).
    pub fn stop(&mut self) -> Result<(Vec<f32>, u32)> {
        self.stream.take(); // drop stream to stop capture

        let samples = self
            .buffer
            .lock()
            .map_err(|_| anyhow!("Buffer lock poisoned"))?
            .drain(..)
            .collect();

        Ok((samples, self.actual_sample_rate))
    }

    pub fn is_recording(&self) -> bool {
        self.stream.is_some()
    }

    pub fn set_device_name(&mut self, device_name: Option<String>) {
        self.device_name = device_name;
    }

    fn find_device(&self, host: &cpal::Host) -> Result<Device> {
        if let Some(name) = &self.device_name {
            host.input_devices()?
                .find(|d| device_name(d).as_deref() == Some(name.as_str()))
                .ok_or_else(|| anyhow!("Audio device '{}' not found", name))
        } else {
            host.default_input_device()
                .ok_or_else(|| anyhow!("No default input device available"))
        }
    }

    fn find_config(&self, device: &Device) -> Result<(StreamConfig, u32)> {
        let supported = device.supported_input_configs()?;
        for range in supported {
            if range.channels() == CHANNELS
                && range.sample_format() == SampleFormat::F32
                && range.min_sample_rate() <= SAMPLE_RATE
                && range.max_sample_rate() >= SAMPLE_RATE
            {
                return Ok((
                    StreamConfig {
                        channels: CHANNELS,
                        sample_rate: SAMPLE_RATE,
                        buffer_size: cpal::BufferSize::Default,
                    },
                    SAMPLE_RATE,
                ));
            }
        }

        let default = device.default_input_config()?;
        let actual_rate = default.sample_rate();
        log::warn!(
            "Could not find exact 16kHz mono f32 config; using default: {:?} ({}Hz)",
            default,
            actual_rate
        );
        Ok((default.into(), actual_rate))
    }
}

/// Human-readable device name (the same string the settings UI stores).
fn device_name(device: &Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_string())
}

fn device_label(device: &Device) -> String {
    device_name(device).unwrap_or_else(|| "unknown".into())
}

/// Streaming interleaved → mono conversion plus box-filter downsampling
/// (averages the input samples covered by each output sample).
struct Downsampler {
    channels: usize,
    step: f64,
    pos: f64,
    acc: f32,
    count: u32,
    passthrough: bool,
}

impl Downsampler {
    fn new(in_rate: u32, channels: u16, out_rate: u32) -> Self {
        Self {
            channels: channels.max(1) as usize,
            step: in_rate as f64 / out_rate as f64,
            pos: 0.0,
            acc: 0.0,
            count: 0,
            passthrough: in_rate == out_rate && channels == 1,
        }
    }

    fn process(&mut self, interleaved: &[f32]) -> Vec<f32> {
        if self.passthrough {
            return interleaved.to_vec();
        }
        let mut out = Vec::with_capacity((interleaved.len() as f64 / self.step) as usize + 1);
        for frame in interleaved.chunks(self.channels) {
            self.acc += frame.iter().sum::<f32>() / frame.len() as f32;
            self.count += 1;
            self.pos += 1.0;
            if self.pos >= self.step {
                self.pos -= self.step;
                out.push(self.acc / self.count as f32);
                self.acc = 0.0;
                self.count = 0;
            }
        }
        out
    }
}

fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

pub fn list_input_devices() -> Result<Vec<String>> {
    let host = cpal::default_host();
    let devices = host
        .input_devices()?
        .filter_map(|d| device_name(&d))
        .collect();
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::Downsampler;

    #[test]
    fn downsamples_48k_stereo_to_16k_mono_across_chunks() {
        let mut d = Downsampler::new(48_000, 2, 16_000);
        // 4800 stereo frames (0.1 s) split into uneven chunks → 1600 mono samples.
        let frames: Vec<f32> = (0..4800).flat_map(|i| [i as f32, i as f32 + 2.0]).collect();
        let mut out = d.process(&frames[..1000]);
        out.extend(d.process(&frames[1000..]));
        assert_eq!(out.len(), 1600);
        assert_eq!(out[0], 2.0); // mean of frames 0..3 mixed to mono: (1+2+3)/3
    }

    #[test]
    fn passthrough_at_16k_mono() {
        let mut d = Downsampler::new(16_000, 1, 16_000);
        assert_eq!(d.process(&[0.1, 0.2]), vec![0.1, 0.2]);
    }
}
