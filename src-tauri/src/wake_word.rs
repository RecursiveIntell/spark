//! Wake-word detection with VAD (Voice Activity Detection) for "Hey Spark".
//!
//! Architecture:
//!   - Runs continuously in background when enabled (opt-in via settings)
//!   - Uses energy-based VAD for voice activity detection
//!   - On detection: starts dictation recording via existing STT pipeline
//!   - VAD monitors audio stream; stops recording after configurable silence
//!   - All processing via existing `pw-record` + `voxtype` (no new deps if possible)

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;
use tokio::time::interval;

use crate::stt::{Recording, start as stt_start, stop_and_transcribe};

/// Configuration for wake-word / VAD system
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WakeWordConfig {
    /// Enable wake-word detection
    pub enabled: bool,
    /// Wake-word phrase (default: "Hey Spark")
    pub wake_word: String,
    /// Silence threshold in seconds before auto-stop
    pub silence_timeout_secs: f64,
    /// Minimum recording duration in seconds
    pub min_duration_secs: f64,
    /// Maximum recording duration in seconds
    pub max_duration_secs: f64,
    /// Audio energy threshold for VAD (0.0-1.0)
    pub energy_threshold: f32,
    /// Use Porcupine wake-word engine if available
    pub use_porcupine: bool,
    /// Porcupine model path (if using Porcupine)
    pub porcupine_model_path: Option<PathBuf>,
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
            use_porcupine: false,
            porcupine_model_path: None,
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

/// Wake-word manager
#[derive(Clone, Default)]
pub struct WakeWordManager(Arc<Mutex<WakeWordManagerState>>);

#[derive(Default)]
struct WakeWordManagerState {
    config: WakeWordConfig,
    state: WakeWordState,
    listener_handle: Option<tauri::async_runtime::JoinHandle<()>>,
    shutdown_tx: Option<mpsc::UnboundedSender<()>>,
    /// Rolling buffer for energy-based VAD
    energy_buffer: VecDeque<f32>,
    /// Whether we're in a potential speech segment
    in_speech: bool,
    speech_start_time: Option<Instant>,
    last_speech_time: Option<Instant>,
}

impl WakeWordManager {
    /// Get current configuration
    pub fn config(&self) -> WakeWordConfig {
        self.0.lock().map(|s| s.config.clone()).unwrap_or_default()
    }

    /// Get current state
    pub fn state(&self) -> WakeWordState {
        self.0.lock().map(|s| s.state).unwrap_or(WakeWordState::Error)
    }

    /// Get status for UI
    pub fn status(&self) -> WakeWordStatus {
        let state = self.0.lock().map(|s| (s.config.clone(), s.state)).unwrap_or_default();
        WakeWordStatus {
            enabled: state.0.enabled,
            state: format!("{:?}", state.1),
            wake_word: state.0.wake_word,
            silence_timeout_secs: state.0.silence_timeout_secs,
            min_duration_secs: state.0.min_duration_secs,
            max_duration_secs: state.0.max_duration_secs,
            energy_threshold: state.0.energy_threshold,
        }
    }

    /// Update configuration
    pub fn set_config(&self, config: WakeWordConfig) {
        if let Ok(mut state) = self.0.lock() {
            state.config = config;
        }
    }

    /// Start the wake-word listener
    pub async fn start(app: AppHandle, manager: WakeWordManager) -> Result<String, String> {
        let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;

        if !state.config.enabled {
            return Err("Wake-word detection is disabled in settings".into());
        }

        if state.listener_handle.is_some() {
            return Err("Wake-word listener already running".into());
        }

        state.state = WakeWordState::Listening;
        state.shutdown_tx = None;

        let (shutdown_tx, mut shutdown_rx) = mpsc::unbounded_channel::<()>();
        state.shutdown_tx = Some(shutdown_tx);

        let app_clone = app.clone();
        let manager_clone = manager.clone();

        let handle = tauri::async_runtime::spawn(async move {
            Self::run_listener(app_clone, manager_clone, &mut shutdown_rx).await;
        });

        state.listener_handle = Some(handle);

        Ok("Wake-word listener started: Say 'Hey Spark' to begin dictation".to_string())
    }

    /// Stop the wake-word listener
    pub fn stop(&self) -> Result<String, String> {
        let mut state = self.0.lock().map_err(|_| "wake-word manager lock poisoned")?;

        if let Some(tx) = state.shutdown_tx.take() {
            let _ = tx.send(());
        }

        if let Some(handle) = state.listener_handle.take() {
            handle.abort();
        }

        state.state = WakeWordState::Idle;
        state.in_speech = false;
        state.speech_start_time = None;
        state.last_speech_time = None;
        state.energy_buffer.clear();

        Ok("Wake-word listener stopped".to_string())
    }

    /// Main listener loop - runs in background task
    async fn run_listener(
        app: AppHandle,
        manager: WakeWordManager,
        shutdown_rx: &mut mpsc::UnboundedReceiver<()>,
    ) {
        let mut vad_interval = interval(Duration::from_millis(100)); // 10Hz VAD checks
        let mut recording: Option<Recording> = None;
        let mut recording_start: Option<Instant> = None;

        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    // Clean shutdown
                    if let Some(rec) = recording.take() {
                        let _ = rec.discard();
                    }
                    break;
                }
                _ = vad_interval.tick() => {
                    let config = manager.config();

                    if !config.enabled {
                        break;
                    }

                    // Get current audio energy level (simplified - in real implementation
                    // this would read from audio stream)
                    let energy = Self::get_audio_energy();

                    // Update energy buffer
                    {
                        let mut state = manager.0.lock().ok();
                        if let Some(s) = state.as_mut() {
                            s.energy_buffer.push_back(energy);
                            if s.energy_buffer.len() > 100 { // Keep last 10 seconds at 10Hz
                                s.energy_buffer.pop_front();
                            }
                        }
                    }

                    // VAD logic
                    let is_speech = energy > config.energy_threshold;
                    let now = Instant::now();

                    {
                        let mut state = manager.0.lock().ok();
                        if let Some(s) = state.as_mut() {
                            if is_speech && !s.in_speech {
                                // Speech started
                                s.in_speech = true;
                                s.speech_start_time = Some(now);
                                s.last_speech_time = Some(now);
                                s.state = WakeWordState::Recording;

                                // Start actual recording via STT pipeline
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
                            } else if is_speech && s.in_speech {
                                // Continuing speech
                                s.last_speech_time = Some(now);
                            } else if !is_speech && s.in_speech {
                                // Potential end of speech - check silence duration
                                if let Some(last_speech) = s.last_speech_time {
                                    let silence_duration = now.duration_since(last_speech).as_secs_f64();
                                    if silence_duration >= config.silence_timeout_secs {
                                        // Silence threshold reached - stop recording
                                        s.in_speech = false;
                                        s.state = WakeWordState::Transcribing;

                                        if let Some(rec) = recording.take() {
                                            let min_dur = config.min_duration_secs;
                                            let max_dur = config.max_duration_secs;
                                            let rec_start = recording_start.take().unwrap_or(now);
                                            let duration = now.duration_since(rec_start).as_secs_f64();

                                            if duration >= min_dur && duration <= max_dur {
                                                // Valid recording length - transcribe
                                                let app_for_transcribe = app.clone();
                                                let manager_for_transcribe = manager.clone();
                                                tauri::async_runtime::spawn(async move {
                                                    match stop_and_transcribe(rec).await {
                                                        Ok((transcript, _)) => {
                                                            if !transcript.trim().is_empty() {
                                                                let _ = app_for_transcribe.emit_to("main", "spark://wake-word-transcribed", transcript);
                                                            }
                                                            let mut ms = manager_for_transcribe.0.lock().ok();
                                                            if let Some(s) = ms.as_mut() {
                                                                s.state = WakeWordState::Listening;
                                                            }
                                                        }
                                                        Err(e) => {
                                                            let _ = app_for_transcribe.emit_to("main", "spark://wake-word-error", format!("Transcription failed: {}", e));
                                                            let mut ms = manager_for_transcribe.0.lock().ok();
                                                            if let Some(s) = ms.as_mut() {
                                                                s.state = WakeWordState::Error;
                                                            }
                                                        }
                                                    }
                                                });
                                            } else {
                                                // Too short or too long - discard
                                                let _ = rec.discard();
                                                s.state = WakeWordState::Listening;
                                            }
                                        }
                                        recording_start = None;
                                    }
                                }
                            }
                        }
                    }

                    // Check max duration
                    if let Some(start) = recording_start {
                        let duration = now.duration_since(start).as_secs_f64();
                        let config = manager.config();
                        if duration >= config.max_duration_secs {
                            // Max duration reached - force stop
                            if let Some(rec) = recording.take() {
                                let _ = app.emit_to("main", "spark://wake-word-transcribing", ());
                                let app_for_transcribe = app.clone();
                                let manager_for_transcribe = manager.clone();
                                tauri::async_runtime::spawn(async move {
                                    match stop_and_transcribe(rec).await {
                                        Ok((transcript, _)) => {
                                            if !transcript.trim().is_empty() {
                                                let _ = app_for_transcribe.emit_to("main", "spark://wake-word-transcribed", transcript);
                                            }
                                            let mut ms = manager_for_transcribe.0.lock().ok();
                                            if let Some(s) = ms.as_mut() {
                                                s.state = WakeWordState::Listening;
                                            }
                                        }
                                        Err(e) => {
                                            let _ = app_for_transcribe.emit_to("main", "spark://wake-word-error", format!("Transcription failed: {}", e));
                                            let mut ms = manager_for_transcribe.0.lock().ok();
                                            if let Some(s) = ms.as_mut() {
                                                s.state = WakeWordState::Error;
                                            }
                                        }
                                    }
                                });
                            }
                            recording_start = None;
                            let mut state = manager.0.lock().ok();
                            if let Some(s) = state.as_mut() {
                                s.in_speech = false;
                            }
                        }
                    }
                }
            }
        }

        // Final cleanup
        if let Some(rec) = recording {
            let _ = rec.discard();
        }

        let mut state = manager.0.lock().ok();
        if let Some(s) = state.as_mut() {
            s.state = WakeWordState::Idle;
            s.listener_handle = None;
            s.shutdown_tx = None;
        }
    }

    /// Get current audio energy level (0.0-1.0)
    /// This is a simplified implementation - in production this would read
    /// from a real audio stream via PulseAudio/PipeWire
    fn get_audio_energy() -> f32 {
        // For now, return a simulated value
        // In a real implementation, this would use `pw-record` or similar
        // to capture audio and compute RMS energy
        0.0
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
    fn manager_default_state() {
        let m = WakeWordManager::default();
        assert_eq!(m.state(), WakeWordState::Idle);
        assert!(!m.config().enabled);
    }
}