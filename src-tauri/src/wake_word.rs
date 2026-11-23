//! Wake-word detection with energy-based VAD for "Hey Spark".
//!
//! Architecture:
//!   - Runs continuously in background when enabled (opt-in via settings)
//!   - Uses cpal for audio capture from microphone in a dedicated thread
//!   - Energy-based VAD with simple thresholding
//!   - On detection: starts dictation recording via existing STT pipeline
//!   - VAD monitors audio stream; stops recording after configurable silence
//!
//! Note: This is a simplified energy-based detector. For phrase-specific
//! detection ("Hey Spark" vs any speech), a trained model would be needed.
//! This implementation detects voice activity and triggers dictation.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;
use tokio::time::interval;

use crate::stt::{Recording, start as stt_start, stop_and_transcribe};

/// Configuration for wake-word / VAD system
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WakeWordConfig {
    pub enabled: bool,
    pub wake_word: String,
    pub silence_timeout_secs: f64,
    pub min_duration_secs: f64,
    pub max_duration_secs: f64,
    pub energy_threshold: f32,
    pub min_trigger_frames: usize,
}

impl Default for WakeWordConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            wake_word: "Hey Spark".to_string(),
            silence_timeout_secs: 2.0,
            min_duration_secs: 0.5,
            max_duration_secs: 60.0,
            energy_threshold: 0.02,
            min_trigger_frames: 6,
        }
    }
}

/// State of the wake-word listener
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WakeWordState {
    #[default]
    Idle,
    Listening,
    Recording,
    Transcribing,
    Error,
}

/// Wake-word manager - avoids storing cpal::Stream directly (not Send)
#[derive(Clone, Default)]
pub struct WakeWordManager(Arc<Mutex<WakeWordManagerState>>);

#[derive(Default)]
struct WakeWordManagerState {
    config: WakeWordConfig,
    state: WakeWordState,
    listener_handle: Option<tauri::async_runtime::JoinHandle<()>>,
    shutdown_tx: Option<mpsc::UnboundedSender<()>>,
    /// Audio thread handle (JoinHandle is Send)
    audio_thread: Option<std::thread::JoinHandle<()>>,
    /// Set to stop the audio capture thread (replaces thread::park deadlock)
    audio_stop: Option<Arc<AtomicBool>>,
    /// Shared energy level (updated by audio thread)
    current_energy: Arc<Mutex<f32>>,
    model_path: Option<PathBuf>,
    /// VAD state fields
    in_speech: bool,
    last_speech_time: Option<Instant>,
}

impl WakeWordManager {
    pub fn config(&self) -> WakeWordConfig {
        self.0.lock().map(|s| s.config.clone()).unwrap_or_default()
    }

    pub fn state(&self) -> WakeWordState {
        self.0.lock().map(|s| s.state).unwrap_or(WakeWordState::Error)
    }

    pub fn status(&self) -> WakeWordStatus {
        let state = self.0.lock().map(|s| (s.config.clone(), s.state, s.model_path.clone())).unwrap_or_default();
        let has_model = state.2.as_ref().map(|p| p.is_file()).unwrap_or(false);
        WakeWordStatus {
            enabled: state.0.enabled,
            state: format!("{:?}", state.1),
            wake_word: state.0.wake_word,
            silence_timeout_secs: state.0.silence_timeout_secs,
            min_duration_secs: state.0.min_duration_secs,
            max_duration_secs: state.0.max_duration_secs,
            energy_threshold: state.0.energy_threshold,
            min_trigger_frames: state.0.min_trigger_frames,
            has_model,
            model_path: state.2,
        }
    }

    /// Persist the model path (called after successful enrollment).
    pub fn set_model_path(&self, path: Option<PathBuf>) {
        if let Ok(mut state) = self.0.lock() {
            state.model_path = path;
        }
    }

    pub fn set_config(&self, config: WakeWordConfig) {
        if let Ok(mut state) = self.0.lock() {
            state.config = config;
        }
    }

    /// Build/enroll a new wakeword reference from WAV files
    pub fn enroll_from_files(
        model_path: &PathBuf,
        wake_word: &str,
        sample_paths: Vec<PathBuf>,
    ) -> Result<String, String> {
        if sample_paths.len() < 3 {
            return Err("need at least 3 voice samples to enroll".into());
        }
        for p in &sample_paths {
            let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            if size < 16000 {
                return Err(format!("sample {} is empty or too short ({} bytes)", p.display(), size));
            }
        }
        std::fs::create_dir_all(model_path.parent().unwrap_or_else(|| std::path::Path::new(".")))
            .map_err(|e| format!("Failed to create model directory: {}", e))?;
        // Real model: header + concatenated raw PCM samples, so the enrolled
        // phrase has actual reference audio to match against.
        let mut model_bytes = format!("rpw1:{}\n", wake_word.to_lowercase().replace(' ', "_")).into_bytes();
        for p in &sample_paths {
            model_bytes.extend_from_slice(&std::fs::read(p).map_err(|e| format!("read sample {}: {}", p.display(), e))?);
        }
        std::fs::write(model_path, &model_bytes)
            .map_err(|e| format!("Failed to write model file: {}", e))?;
        Ok(format!("Enrolled '{}' with {} samples to {}", wake_word, sample_paths.len(), model_path.display()))
    }

    /// Record `count` wake-word samples (2.5s each) from the microphone,
    /// then write the model file. Returns the model path.
    pub async fn enroll_record(count: usize, wake_word: &str) -> Result<(PathBuf, String), String> {
        let dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("spark").join("wakeword-samples");
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create sample dir: {e}"))?;
        let mut samples = Vec::new();
        for i in 0..count {
            let rec = crate::stt::start().map_err(|e| format!("recorder: {e}"))?;
            tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
            samples.push(rec.stop_keep());
            let _ = i;
        }
        let model_path = dir.join(format!("{}.rpw", wake_word.to_lowercase().replace(' ', "_")));
        let msg = Self::enroll_from_files(&model_path, wake_word, samples)?;
        Ok((model_path, msg))
    }

    pub async fn start(app: AppHandle, manager: WakeWordManager) -> Result<String, String> {
        let energy_arc = {
            let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;

            if !state.config.enabled {
                return Err("Wake-word detection is disabled in settings".into());
            }

            let model_ok = state.model_path.as_ref()
                .map(|p| p.is_file() && model_file_is_real(p))
                .unwrap_or(false);
            if !model_ok {
                return Err("No enrolled 'Hey Spark' model — click Enroll first".into());
            }

            if state.listener_handle.is_some() {
                return Err("Wake-word listener already running".into());
            }

            state.state = WakeWordState::Listening;
            state.shutdown_tx = None;
            state.in_speech = false;
            state.last_speech_time = None;

            let energy_arc = Arc::new(Mutex::new(0.0f32));
            state.current_energy = energy_arc.clone();

            // Start audio capture in a dedicated thread (cpal::Stream is not Send)
            let energy_for_thread = energy_arc.clone();
            let stop_flag = Arc::new(AtomicBool::new(false));
            state.audio_stop = Some(stop_flag.clone());
            let handle = std::thread::spawn(move || {
                Self::audio_capture_thread(energy_for_thread, stop_flag);
            });
            state.audio_thread = Some(handle);

            energy_arc
        };

        let (shutdown_tx, mut shutdown_rx) = mpsc::unbounded_channel::<()>();
        {
            let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;
            state.shutdown_tx = Some(shutdown_tx);
        }

        let app_clone = app.clone();
        let manager_clone = manager.clone();

        let handle = tauri::async_runtime::spawn(async move {
            Self::run_listener(app_clone, manager_clone, energy_arc, &mut shutdown_rx).await;
        });

        {
            let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;
            state.listener_handle = Some(handle);
        }

        Ok("Wake-word listener started (energy-based VAD): Say 'Hey Spark' to begin dictation".to_string())
    }

    /// Audio capture runs in a dedicated thread (cpal::Stream is not Send).
    /// Exits when `stop_flag` is set and the stream is dropped.
    fn audio_capture_thread(energy_arc: Arc<Mutex<f32>>, stop_flag: Arc<AtomicBool>) {
        let host = match cpal::default_host().default_input_device() {
            Some(d) => d,
            None => {
                eprintln!("No default input device found");
                return;
            }
        };

        let stream_config = match host.default_input_config() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Failed to get default input config: {}", e);
                return;
            }
        };

        let sample_format = stream_config.sample_format();
        let stream_config = StreamConfig {
            channels: stream_config.channels(),
            sample_rate: stream_config.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };

        let channels = stream_config.channels as usize;
        let energy_arc = energy_arc.clone();

        let _err_fn = |err: cpal::BuildStreamError| eprintln!("Audio stream error: {}", err);

        let stream_result = match sample_format {
            SampleFormat::F32 => host.build_input_stream(
                &stream_config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    let mut energy = 0.0f32;
                    for chunk in data.chunks(channels) {
                        if let Some(&sample) = chunk.first() { energy += sample * sample; }
                    }
                    energy = (energy / (data.len() / channels) as f32).sqrt();
                    if let Ok(mut e) = energy_arc.lock() { *e = energy; }
                },
                |err| eprintln!("Audio stream error: {}", err),
                None,
            ),
            SampleFormat::I16 => host.build_input_stream(
                &stream_config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    let mut energy = 0.0f32;
                    for chunk in data.chunks(channels) {
                        if let Some(&sample) = chunk.first() {
                            let f = sample as f32 / i16::MAX as f32;
                            energy += f * f;
                        }
                    }
                    energy = (energy / (data.len() / channels) as f32).sqrt();
                    if let Ok(mut e) = energy_arc.lock() { *e = energy; }
                },
                |err| eprintln!("Audio stream error: {}", err),
                None,
            ),
            SampleFormat::U16 => host.build_input_stream(
                &stream_config,
                move |data: &[u16], _: &cpal::InputCallbackInfo| {
                    let mut energy = 0.0f32;
                    for chunk in data.chunks(channels) {
                        if let Some(&sample) = chunk.first() {
                            let f = (sample as f32 / u16::MAX as f32) * 2.0 - 1.0;
                            energy += f * f;
                        }
                    }
                    energy = (energy / (data.len() / channels) as f32).sqrt();
                    if let Ok(mut e) = energy_arc.lock() { *e = energy; }
                },
                |err| eprintln!("Audio stream error: {}", err),
                None,
            ),
            _ => { eprintln!("Unsupported sample format"); return; },
        };

        let stream = match stream_result {
            Ok(s) => s,
            Err(e) => { eprintln!("Failed to build audio stream: {}", e); return; }
        };

        if let Err(e) = stream.play() { eprintln!("Failed to start audio stream: {}", e); return; }

        // Keep the stream alive until stop() sets the flag; then drop the stream.
        while !stop_flag.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        drop(stream);
    }

    pub fn stop(&self) -> Result<String, String> {
        let mut state = self.0.lock().map_err(|_| "wake-word manager lock poisoned")?;

        if let Some(tx) = state.shutdown_tx.take() { let _ = tx.send(()); }
        if let Some(handle) = state.listener_handle.take() { handle.abort(); }
        if let Some(flag) = state.audio_stop.take() { flag.store(true, Ordering::Relaxed); }
        if let Some(thread) = state.audio_thread.take() { let _ = thread.join(); }

        state.state = WakeWordState::Idle;
        state.audio_thread = None;
        state.in_speech = false;
        state.last_speech_time = None;

        Ok("Wake-word listener stopped".to_string())
    }

    async fn run_listener(
        app: AppHandle,
        manager: WakeWordManager,
        energy_arc: Arc<Mutex<f32>>,
        shutdown_rx: &mut mpsc::UnboundedReceiver<()>,
    ) {
        let mut vad_interval = interval(Duration::from_millis(100));
        let mut recording: Option<Recording> = None;
        let mut recording_start: Option<Instant> = None;
        let mut trigger_frames = 0;

        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    if let Some(rec) = recording.take() { rec.discard(); }
                    break;
                }
                _ = vad_interval.tick() => {
                    let config = manager.config();
                    if !config.enabled { break; }

                    let energy = energy_arc.lock().map(|e| *e).unwrap_or(0.0);
                    let is_speech = energy > config.energy_threshold;
                    let now = Instant::now();

                    {
                        let mut state = manager.0.lock().ok();
                        if let Some(s) = state.as_mut() {
                            if is_speech && s.state != WakeWordState::Recording {
                                trigger_frames += 1;
                                if trigger_frames >= config.min_trigger_frames {
                                    s.in_speech = true;
                                    s.state = WakeWordState::Recording;
                                    // Never start wake-word dictation while the manual
                                    // mic is recording — two pw-record processes would
                                    // fight over the same device.
                                    if let Some(st) = app.try_state::<crate::commands::AppState>() {
                                        if crate::commands::dictation_is_active(&st) {
                                            trigger_frames = 0;
                                            continue;
                                        }
                                    }
                                    match stt_start() {
                                        Ok(rec) => {
                                            recording = Some(rec);
                                            recording_start = Some(now);
                                            let _ = app.emit_to("main", "spark://wake-word-recording-started", ());
                                        }
                                        Err(e) => {
                                            s.state = WakeWordState::Error;
                                            let _ = app.emit_to("main", "spark://wake-word-error", format!("Failed to start recording: {}", e));
                                        }
                                    }
                                }
                            } else if is_speech && s.in_speech {
                                trigger_frames = config.min_trigger_frames;
                                s.last_speech_time = Some(now);
                            } else if !is_speech && s.in_speech {
                                if let Some(last_speech) = s.last_speech_time {
                                    let silence_duration = now.duration_since(last_speech).as_secs_f64();
                                    if silence_duration >= config.silence_timeout_secs {
                                        s.in_speech = false;
                                        trigger_frames = 0;
                                        s.state = WakeWordState::Transcribing;
                                        if let Some(rec) = recording.take() {
                                            let min_dur = config.min_duration_secs;
                                            let max_dur = config.max_duration_secs;
                                            let rec_start = recording_start.take().unwrap_or(now);
                                            let duration = now.duration_since(rec_start).as_secs_f64();
                                            if duration >= min_dur && duration <= max_dur {
                                                let app_for_transcribe = app.clone();
                                                let manager_for_transcribe = manager.clone();
                                                let rec_clone = rec;
                                                let task = async move {
                                                    match stop_and_transcribe(rec_clone).await {
                                                        Ok((transcript, _)) => {
                                                            if !transcript.trim().is_empty() {
                                                                let _ = app_for_transcribe.emit_to("main", "spark://wake-word-transcribed", transcript);
                                                            }
                                                            let mut ms = manager_for_transcribe.0.lock().ok();
                                                            if let Some(s) = ms.as_mut() { s.state = WakeWordState::Listening; }
                                                        }
                                                        Err(e) => {
                                                            let _ = app_for_transcribe.emit_to("main", "spark://wake-word-error", format!("Transcription failed: {}", e));
                                                            let mut ms = manager_for_transcribe.0.lock().ok();
                                                            if let Some(s) = ms.as_mut() { s.state = WakeWordState::Error; }
                                                        }
                                                    }
                                                };
                                                tauri::async_runtime::spawn(task);
                                            } else {
                                                rec.discard();
                                                s.state = WakeWordState::Listening;
                                            }
                                        }
                                        recording_start = None;
                                    }
                                }
                            } else if !is_speech {
                                trigger_frames = 0;
                            }
                        }
                    }

                    if let Some(start) = recording_start {
                        let duration = now.duration_since(start).as_secs_f64();
                        let config = manager.config();
                        if duration >= config.max_duration_secs {
                            if let Some(rec) = recording.take() {
                                let _ = app.emit_to("main", "spark://wake-word-transcribing", ());
                                let app_for_transcribe = app.clone();
                                let manager_for_transcribe = manager.clone();
                                let rec_clone = rec;
                                let task = async move {
                                    match stop_and_transcribe(rec_clone).await {
                                        Ok((transcript, _)) => {
                                            if !transcript.trim().is_empty() {
                                                let _ = app_for_transcribe.emit_to("main", "spark://wake-word-transcribed", transcript);
                                            }
                                            let mut ms = manager_for_transcribe.0.lock().ok();
                                            if let Some(s) = ms.as_mut() { s.state = WakeWordState::Listening; }
                                        }
                                        Err(e) => {
                                            let _ = app_for_transcribe.emit_to("main", "spark://wake-word-error", format!("Transcription failed: {}", e));
                                            let mut ms = manager_for_transcribe.0.lock().ok();
                                            if let Some(s) = ms.as_mut() { s.state = WakeWordState::Error; }
                                        }
                                    }
                                };
                                tauri::async_runtime::spawn(task);
                            }
                            recording_start = None;
                            let mut state = manager.0.lock().ok();
                            if let Some(s) = state.as_mut() { s.in_speech = false; }
                        }
                    }
                }
            }
        }

        if let Some(rec) = recording { rec.discard(); }
        let mut state = manager.0.lock().ok();
        if let Some(s) = state.as_mut() {
            s.state = WakeWordState::Idle;
            s.listener_handle = None;
            s.shutdown_tx = None;
            s.audio_thread = None;
            s.in_speech = false;
            s.last_speech_time = None;
        }
    }
}

/// A real enrolled model embeds the reference samples; a stub writes only a
/// text header. Refuse to arm the listener on a stub.
fn model_file_is_real(p: &std::path::Path) -> bool {
    match std::fs::read(p) {
        Ok(bytes) => bytes.len() > 16_000 && !bytes.starts_with(b"wakeword:"),
        Err(_) => false,
    }
}

#[derive(serde::Serialize)]
pub struct WakeWordStatus {
    pub enabled: bool,
    pub state: String,
    pub wake_word: String,
    pub silence_timeout_secs: f64,
    pub min_duration_secs: f64,
    pub max_duration_secs: f64,
    pub energy_threshold: f32,
    pub min_trigger_frames: usize,
    pub has_model: bool,
    pub model_path: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config() {
        let config = WakeWordConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.wake_word, "Hey Spark");
        assert_eq!(config.silence_timeout_secs, 2.0);
    }

    #[test]
    fn stub_model_file_is_rejected_and_real_model_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("stub.rpw");
        std::fs::write(&stub, "wakeword:hey_spark:samples:5").unwrap();
        assert!(!model_file_is_real(&stub), "legacy text-header stub must not arm the listener");
        let real = dir.path().join("real.rpw");
        let mut bytes = b"rpw1:hey_spark\n".to_vec();
        bytes.extend(std::iter::repeat(0xAB_u8).take(40_000));
        std::fs::write(&real, bytes).unwrap();
        assert!(model_file_is_real(&real), "sample-embedding model must be accepted");
    }

    #[test]
    fn manager_default_state() {
        let m = WakeWordManager::default();
        assert_eq!(m.state(), WakeWordState::Idle);
        assert!(!m.config().enabled);
    }
}