//! Default-microphone capture with cpal.
//!
//! cpal streams are `!Send` on some platforms (CoreAudio among them), so the
//! stream is created, owned and dropped on a dedicated `glide-mic` thread. The
//! audio callback downmixes to mono, resamples to 16 kHz and sends 20 ms frames
//! through a tokio unbounded channel (non-blocking, safe from the audio thread).

use crate::audio::{downmix, rms, Framer, LinearResampler, SAMPLE_RATE};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use glide_core::{Error, Result};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

fn mic_error(msg: impl std::fmt::Display) -> Error {
    Error::Platform(format!("microphone: {msg}"))
}

/// A running microphone capture. Dropping it (or calling [`MicCapture::stop`])
/// releases the device.
pub struct MicCapture {
    stop_tx: Option<std_mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    level: Arc<AtomicU32>,
    device_name: String,
    input_rate: u32,
}

impl std::fmt::Debug for MicCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicCapture")
            .field("device", &self.device_name)
            .field("input_rate", &self.input_rate)
            .finish()
    }
}

impl MicCapture {
    /// Open the default input device and start streaming 16 kHz mono 20 ms
    /// frames into `frames`. Fails if no device is available or permission is
    /// denied (on macOS the first call triggers the microphone prompt).
    pub fn start(frames: UnboundedSender<Vec<f32>>) -> Result<Self> {
        let level = Arc::new(AtomicU32::new(0));
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<(String, u32)>>(1);
        let (stop_tx, stop_rx) = std_mpsc::channel::<()>();
        let thread_level = level.clone();
        let thread = std::thread::Builder::new()
            .name("glide-mic".into())
            .spawn(move || match open_stream(frames, thread_level) {
                Ok((stream, name, rate)) => {
                    let _ = ready_tx.send(Ok((name, rate)));
                    // Park until stop() / drop; the sender disconnecting also wakes us.
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(mic_error)?;
        let (device_name, input_rate) = ready_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| mic_error("timed out opening the input device"))??;
        tracing::info!(device = %device_name, input_rate, "microphone started");
        Ok(Self {
            stop_tx: Some(stop_tx),
            thread: Some(thread),
            level,
            device_name,
            input_rate,
        })
    }

    /// RMS level of the latest frame (0..1), for the overlay meter.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Native sample rate of the device before resampling.
    pub fn input_rate(&self) -> u32 {
        self.input_rate
    }

    /// Stop capturing and release the device. Idempotent.
    pub fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn open_stream(
    frames: UnboundedSender<Vec<f32>>,
    level: Arc<AtomicU32>,
) -> Result<(cpal::Stream, String, u32)> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| mic_error("no input device"))?;
    let name = device
        .description()
        .map(|d| d.to_string())
        .unwrap_or_else(|_| "default input".to_string());
    let supported = device.default_input_config().map_err(mic_error)?;
    let mut config = supported.config();
    // Ask for ~10 ms callbacks when the device tells us what it accepts.
    if let cpal::SupportedBufferSize::Range { min, max } = *supported.buffer_size() {
        let want = (config.sample_rate / 100).clamp(min, max);
        config.buffer_size = cpal::BufferSize::Fixed(want);
    }
    let rate = config.sample_rate;
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, frames, level),
        SampleFormat::I16 => build::<i16>(&device, config, frames, level),
        SampleFormat::U16 => build::<u16>(&device, config, frames, level),
        SampleFormat::I32 => build::<i32>(&device, config, frames, level),
        SampleFormat::U8 => build::<u8>(&device, config, frames, level),
        SampleFormat::I8 => build::<i8>(&device, config, frames, level),
        SampleFormat::F64 => build::<f64>(&device, config, frames, level),
        other => Err(mic_error(format!("unsupported sample format {other}"))),
    }?;
    stream.play().map_err(mic_error)?;
    Ok((stream, name, rate))
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    frames: UnboundedSender<Vec<f32>>,
    level: Arc<AtomicU32>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let mut resampler = LinearResampler::new(config.sample_rate, SAMPLE_RATE);
    let mut framer = Framer::new();
    let (mut converted, mut mono, mut resampled) = (Vec::new(), Vec::new(), Vec::new());
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _info: &cpal::InputCallbackInfo| {
                converted.clear();
                converted.extend(data.iter().map(|s| f32::from_sample(*s)));
                mono.clear();
                downmix(&converted, channels, &mut mono);
                resampled.clear();
                resampler.process(&mono, &mut resampled);
                framer.push(&resampled, |frame| {
                    level.store(rms(&frame).to_bits(), Ordering::Relaxed);
                    // Receiver gone = session stopped; the thread is about to drop us.
                    let _ = frames.send(frame);
                });
            },
            |e| tracing::warn!("microphone stream error: {e}"),
            None,
        )
        .map_err(mic_error)
}
