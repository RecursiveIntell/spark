//! Enrolled-voice trigger.
//!
//! The listener keeps a single cpal capture. It arms dictation only when the
//! live window matches the enrolled spectral template (see `voice_template`).
//! It does not claim neural "Hey Spark" spotting, and it does not open a
//! second `pw-record` while that capture is running. Manual dictation yields
//! the cpal stream so PipeWire has one client.
//!
//! A match is saved as a new Inbox idea. It is not appended to whatever note
//! happens to be open.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;
use tokio::time::interval;

use crate::voice_template::{self, VoiceTemplate, TEMPLATE_RATE};

/// pw-record owners. The cpal listener is not one of these; it yields instead.
pub const MIC_DICTATION: u8 = 1;
pub const MIC_ENROLL: u8 = 2;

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
            silence_timeout_secs: 1.2,
            min_duration_secs: 0.4,
            max_duration_secs: 20.0,
            energy_threshold: 0.02,
            min_trigger_frames: 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WakeWordState {
    #[default]
    Idle,
    Listening,
    Recording,
    Transcribing,
    Error,
}

#[derive(Clone, Default)]
pub struct WakeWordManager(Arc<Mutex<WakeWordManagerState>>);

#[derive(Default)]
struct WakeWordManagerState {
    config: WakeWordConfig,
    state: WakeWordState,
    listener_handle: Option<tauri::async_runtime::JoinHandle<()>>,
    shutdown_tx: Option<mpsc::UnboundedSender<()>>,
    audio_thread: Option<std::thread::JoinHandle<()>>,
    audio_stop: Arc<AtomicBool>,
    yield_mic: Arc<AtomicBool>,
    capturing: Arc<AtomicBool>,
    enrolling: Arc<AtomicBool>,
    /// 0 free, otherwise [`MIC_DICTATION`] or [`MIC_ENROLL`].
    mic_user: Arc<AtomicU8>,
    /// pid of the enrollment `pw-record`, if one is running. Quit signals it
    /// directly because process exit does not reap that child.
    enroll_pid: Arc<std::sync::atomic::AtomicU32>,
    /// Quit sets this so microphone enrollment stops even without a child process.
    enroll_cancel: Arc<AtomicBool>,
    live: Arc<Mutex<LiveAudio>>,
    model_path: Option<PathBuf>,
    template: Option<VoiceTemplate>,
}

struct LiveAudio {
    sample_rate: u32,
    energy: f32,
    samples: Vec<f32>,
    capturing: bool,
    last_error: String,
}

impl Default for LiveAudio {
    fn default() -> Self {
        Self { sample_rate: 0, energy: 0.0, samples: Vec::new(), capturing: false, last_error: String::new() }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ListenerAction {
    None,
    Start,
    Finish,
    Abort,
}

#[derive(Default)]
struct VadDecision {
    capturing: bool,
    trigger_frames: usize,
    started: Option<Instant>,
    last_speech: Option<Instant>,
}

impl VadDecision {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn tick(
        &mut self,
        now: Instant,
        energy: f32,
        similarity: f32,
        match_threshold: f32,
        config: &WakeWordConfig,
        blocked: bool,
    ) -> ListenerAction {
        if blocked {
            let was = self.capturing;
            self.reset();
            return if was { ListenerAction::Abort } else { ListenerAction::None };
        }
        let voiced = energy > config.energy_threshold;
        if !self.capturing {
            if voiced && similarity >= match_threshold {
                self.trigger_frames = self.trigger_frames.saturating_add(1);
            } else {
                self.trigger_frames = 0;
            }
            if self.trigger_frames >= config.min_trigger_frames.max(1) {
                self.capturing = true;
                self.started = Some(now);
                self.last_speech = Some(now);
                return ListenerAction::Start;
            }
            return ListenerAction::None;
        }
        if voiced {
            self.last_speech = Some(now);
        }
        let started = self.started.unwrap_or(now);
        let duration = now.duration_since(started).as_secs_f64();
        if duration >= config.max_duration_secs {
            self.reset();
            return ListenerAction::Finish;
        }
        let silent_for = now.duration_since(self.last_speech.unwrap_or(now)).as_secs_f64();
        if silent_for >= config.silence_timeout_secs {
            let long_enough = duration >= config.min_duration_secs;
            self.reset();
            return if long_enough { ListenerAction::Finish } else { ListenerAction::Abort };
        }
        ListenerAction::None
    }
}

impl WakeWordManager {
    pub fn config(&self) -> WakeWordConfig {
        self.0.lock().map(|s| s.config.clone()).unwrap_or_default()
    }

    pub fn state(&self) -> WakeWordState {
        self.0.lock().map(|s| s.state).unwrap_or(WakeWordState::Error)
    }

    pub fn set_model_path(&self, path: Option<PathBuf>) {
        if let Ok(mut state) = self.0.lock() {
            state.template = path.as_ref().and_then(|p| VoiceTemplate::load(p).ok());
            state.model_path = path;
        }
    }

    pub fn set_config(&self, config: WakeWordConfig) {
        if let Ok(mut state) = self.0.lock() {
            state.config = config;
        }
    }

    pub fn set_yield_mic(&self, yield_mic: bool) {
        if let Ok(state) = self.0.lock() {
            state.yield_mic.store(yield_mic, Ordering::Relaxed);
        }
    }

    pub fn is_capturing(&self) -> bool {
        self.0.lock().map(|s| s.capturing.load(Ordering::Relaxed)).unwrap_or(false)
    }

    pub fn is_enrolling(&self) -> bool {
        self.0.lock().map(|s| s.enrolling.load(Ordering::Relaxed)).unwrap_or(false)
    }

    fn set_enrolling(&self, enrolling: bool) {
        if let Ok(state) = self.0.lock() {
            state.enrolling.store(enrolling, Ordering::Relaxed);
        }
    }

    /// One pw-record owner at a time. Returns false if dictation or enrollment
    /// already holds the microphone.
    pub fn try_acquire_mic(&self, user: u8) -> bool {
        if user == 0 {
            return false;
        }
        let Ok(state) = self.0.lock() else { return false };
        state.mic_user.compare_exchange(0, user, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    pub fn release_mic(&self, user: u8) {
        if user == 0 {
            return;
        }
        if let Ok(state) = self.0.lock() {
            let _ = state.mic_user.compare_exchange(user, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }

    /// Stop enrollment. Safe to call when nothing is enrolling.
    pub fn interrupt_enroll_recorder(&self) {
        let pid = if let Ok(state) = self.0.lock() {
            state.enroll_cancel.store(true, Ordering::Release);
            state.enroll_pid.load(Ordering::Acquire)
        } else {
            0
        };
        if pid != 0 {
            let _ = crate::stt::interrupt_pid(pid);
        }
    }

    pub fn status(&self) -> WakeWordStatus {
        let guard = self.0.lock().ok();
        let (config, phase, path, has_model) = match guard {
            Some(state) => (
                state.config.clone(),
                state.state,
                state.model_path.clone(),
                state.template.is_some(),
            ),
            None => (WakeWordConfig::default(), WakeWordState::Error, None, false),
        };
        WakeWordStatus {
            enabled: config.enabled,
            state: format!("{phase:?}"),
            wake_word: config.wake_word,
            silence_timeout_secs: config.silence_timeout_secs,
            min_duration_secs: config.min_duration_secs,
            max_duration_secs: config.max_duration_secs,
            energy_threshold: config.energy_threshold,
            min_trigger_frames: config.min_trigger_frames,
            has_model,
            model_path: path,
        }
    }

    pub fn enroll_from_files(model_path: &Path, wake_word: &str, sample_paths: Vec<PathBuf>) -> Result<String, String> {
        let template = voice_template::enroll_from_wavs(wake_word, &sample_paths)?;
        template.save(model_path)?;
        Ok(format!(
            "Enrolled a voice template for '{}' from {} samples at {}",
            wake_word,
            sample_paths.len(),
            model_path.display()
        ))
    }

    /// Record `count` samples from the default microphone (cpal). Does not use
    /// pw-record or voxtype. Raw WAVs are removed after the template is written,
    /// and also if a later sample fails or this task is cancelled.
    pub async fn enroll_record(&self, app: &AppHandle, count: usize, wake_word: &str) -> Result<(PathBuf, String), String> {
        if !(3..=8).contains(&count) {
            return Err("enrollment needs 3 to 8 samples".into());
        }
        let wake_word = normalize_phrase(wake_word)?;
        if !self.try_acquire_mic(MIC_ENROLL) {
            return Err("microphone is in use".into());
        }
        let _hold = MicHold { manager: self.clone(), user: MIC_ENROLL };
        self.set_enrolling(true);
        // Drop the listener's cpal stream so this recording is the only client.
        self.set_yield_mic(true);
        if let Ok(state) = self.0.lock() {
            state.enroll_cancel.store(false, Ordering::Release);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let cancel = self.0.lock().map(|state| state.enroll_cancel.clone()).unwrap_or_else(|_| Arc::new(AtomicBool::new(false)));
        let mut samples = DeletePaths(Vec::with_capacity(count));
        let recorded = async {
            let dir = spark_data_dir().join("wakeword-samples");
            std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create sample dir: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
            for index in 0..count {
                if cancel.load(Ordering::Relaxed) {
                    return Err("enrollment cancelled".into());
                }
                let _ = app.emit(
                    "spark://wake-word-enroll-progress",
                    serde_json::json!({"sample": index + 1, "total": count, "wake_word": wake_word}),
                );
                tokio::time::sleep(Duration::from_millis(600)).await;
                let cancel_for_record = cancel.clone();
                let (pcm, rate) = tokio::task::spawn_blocking(move || {
                    record_input_pcm(Duration::from_millis(2500), &cancel_for_record)
                })
                .await
                .map_err(|e| format!("recorder stopped: {e}"))??;
                let pcm = voice_template::resample_linear(&pcm, rate, TEMPLATE_RATE);
                if voice_template::rms(&pcm) < 0.005 {
                    return Err(format!("sample {} was silent — check the microphone and say the phrase", index + 1));
                }
                let path = dir.join(format!("sample-{}.wav", index + 1));
                voice_template::write_wav_mono_16k(&path, &pcm)?;
                samples.0.push(path);
            }
            let model_path = spark_data_dir().join(template_file_name(&wake_word));
            require_inside_dir(&spark_data_dir(), &model_path)?;
            Self::enroll_from_files(&model_path, &wake_word, samples.0.clone()).map(|msg| (model_path, msg))
        }
        .await;
        recorded
    }

    pub async fn start(app: AppHandle, manager: WakeWordManager) -> Result<String, String> {
        let (live, yield_mic, audio_stop) = {
            let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;
            if state.listener_handle.is_some() {
                return Err("listener already running".into());
            }
            let path = state.model_path.clone();
            let template = match path.as_deref().filter(|p| voice_template::model_file_is_real(p)).and_then(|p| VoiceTemplate::load(p).ok()) {
                Some(template) => template,
                None => return Err("No enrolled voice template — record the phrase first".into()),
            };
            state.config.enabled = true;
            state.template = Some(template);
            state.state = WakeWordState::Listening;
            state.audio_stop.store(false, Ordering::Relaxed);
            state.capturing.store(false, Ordering::Relaxed);
            if let Ok(mut live) = state.live.lock() {
                live.samples.clear();
                live.energy = 0.0;
                live.capturing = false;
                live.last_error.clear();
            }
            (state.live.clone(), state.yield_mic.clone(), state.audio_stop.clone())
        };

        let handle = std::thread::spawn(move || audio_capture_thread(live, audio_stop, yield_mic));
        let (shutdown_tx, mut shutdown_rx) = mpsc::unbounded_channel::<()>();
        {
            let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;
            state.audio_thread = Some(handle);
            state.shutdown_tx = Some(shutdown_tx);
        }

        let app_clone = app.clone();
        let manager_clone = manager.clone();
        let task = tauri::async_runtime::spawn(async move {
            run_listener(app_clone, manager_clone, &mut shutdown_rx).await;
        });
        {
            let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;
            state.listener_handle = Some(task);
        }
        Ok("Listening for a match to your enrolled samples. This is not a neural keyword model; similar sounds can still match. A hit is saved as a new Inbox idea.".into())
    }

    pub fn stop(&self) -> Result<String, String> {
        let thread = {
            let mut state = self.0.lock().map_err(|_| "wake-word manager lock poisoned")?;
            if let Some(tx) = state.shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = state.listener_handle.take() {
                handle.abort();
            }
            state.audio_stop.store(true, Ordering::Relaxed);
            state.yield_mic.store(false, Ordering::Relaxed);
            state.capturing.store(false, Ordering::Relaxed);
            state.state = WakeWordState::Idle;
            state.audio_thread.take()
        };
        // Join outside the manager lock. The audio callback only locks `live`.
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        if let Ok(state) = self.0.lock() {
            if let Ok(mut live) = state.live.lock() {
                live.samples.clear();
                live.capturing = false;
                live.energy = 0.0;
            }
        }
        Ok("Enrolled-voice listener stopped".into())
    }
}

struct MicHold {
    manager: WakeWordManager,
    user: u8,
}

impl Drop for MicHold {
    fn drop(&mut self) {
        self.manager.set_yield_mic(false);
        self.manager.set_enrolling(false);
        self.manager.release_mic(self.user);
    }
}

struct DeletePaths(Vec<PathBuf>);

impl Drop for DeletePaths {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn spark_data_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from("/tmp")).join("spark")
}

/// Filename only. Slashes and `..` cannot escape [`spark_data_dir`].
pub(crate) fn template_file_name(wake_word: &str) -> String {
    let mut raw = String::new();
    for c in wake_word.chars() {
        if c.is_ascii_alphanumeric() {
            raw.push(c.to_ascii_lowercase());
        } else if !raw.ends_with('_') && !raw.is_empty() {
            raw.push('_');
        }
    }
    let trimmed = raw.trim_matches('_');
    if trimmed.is_empty() { "phrase.rpw".into() } else { format!("{trimmed}.rpw") }
}

/// `path` must stay inside `root` after symlink and `..` resolution.
/// Missing parents are allowed only when every remaining component is a
/// normal filename and an existing ancestor is still inside `root`.
pub(crate) fn require_inside_dir(root: &Path, path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty path".into());
    }
    std::fs::create_dir_all(root).map_err(|e| format!("spark data dir: {e}"))?;
    let root = root.canonicalize().map_err(|e| format!("spark data dir: {e}"))?;
    let candidate = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };
    let mut cursor = candidate;
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else {
            return Err("path escapes the Spark data directory".into());
        };
        if name == ".." || name == "." || name.to_string_lossy().contains('/') {
            return Err("path escapes the Spark data directory".into());
        }
        cursor = cursor.parent().ok_or("path escapes the Spark data directory")?.to_path_buf();
    }
    let cursor = cursor.canonicalize().map_err(|e| e.to_string())?;
    if !cursor.starts_with(&root) {
        return Err("path escapes the Spark data directory".into());
    }
    Ok(())
}

/// Phrase label stored with the template. Matching uses the recording, not this text.
pub(crate) fn normalize_phrase(raw: &str) -> Result<String, String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let phrase = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = phrase.chars().count();
    if !(2..=40).contains(&len) {
        return Err("phrase must be 2 to 40 characters".into());
    }
    Ok(phrase)
}

/// Inbox text for a template hit. A transcript is the body when voxtype produced
/// one. Otherwise the idea still exists and names the audio file that was kept.
pub(crate) fn wake_idea_text(phrase: &str, transcript: Option<&str>, audio: &Path, why: Option<&str>) -> (String, String) {
    let title = format!("Wake: {phrase}");
    let body = match transcript.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => text.to_string(),
        None => {
            let why = why.unwrap_or("transcription was not available");
            format!(
                "Heard the enrolled phrase \"{phrase}\".\n\n{why}. The recording was kept:\n{}",
                audio.display()
            )
        }
    };
    (title, body)
}

fn record_input_pcm(duration: Duration, cancel: &AtomicBool) -> Result<(Vec<f32>, u32), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("enrollment cancelled".into());
    }
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or("no microphone found")?;
    let supported = device.default_input_config().map_err(|e| format!("microphone: {e}"))?;
    let rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    if channels == 0 || rate == 0 {
        return Err("microphone reported an empty format".into());
    }
    let samples = Arc::new(Mutex::new(Vec::<f32>::new()));
    let samples_cb = samples.clone();
    let stream_config = StreamConfig {
        channels: supported.channels(),
        sample_rate: supported.sample_rate(),
        buffer_size: cpal::BufferSize::Default,
    };
    let err_fn = |err| eprintln!("spark enrollment audio error: {err}");
    let stream = match supported.sample_format() {
        SampleFormat::F32 => device
            .build_input_stream(
                &stream_config,
                move |data: &[f32], _| push_mono(&samples_cb, data, channels, |s| s),
                err_fn,
                None,
            )
            .map_err(|e| format!("microphone: {e}"))?,
        SampleFormat::I16 => device
            .build_input_stream(
                &stream_config,
                move |data: &[i16], _| push_mono(&samples_cb, data, channels, |s| s as f32 / i16::MAX as f32),
                err_fn,
                None,
            )
            .map_err(|e| format!("microphone: {e}"))?,
        SampleFormat::U16 => device
            .build_input_stream(
                &stream_config,
                move |data: &[u16], _| {
                    push_mono(&samples_cb, data, channels, |s| (s as f32 / u16::MAX as f32) * 2.0 - 1.0);
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("microphone: {e}"))?,
        other => return Err(format!("microphone format {other:?} is not supported")),
    };
    stream.play().map_err(|e| format!("microphone: {e}"))?;
    let started = Instant::now();
    while started.elapsed() < duration {
        if cancel.load(Ordering::Relaxed) {
            drop(stream);
            return Err("enrollment cancelled".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(stream);
    let pcm = samples.lock().map_err(|_| "audio lock poisoned".to_string())?.clone();
    if pcm.is_empty() {
        return Err("microphone produced no samples — check the input device".into());
    }
    Ok((pcm, rate))
}

fn push_mono<T: Copy>(buf: &Arc<Mutex<Vec<f32>>>, data: &[T], channels: usize, to_f32: impl Fn(T) -> f32) {
    if channels == 0 || data.is_empty() {
        return;
    }
    let Ok(mut out) = buf.lock() else { return };
    for frame in data.chunks(channels) {
        if let Some(sample) = frame.first() {
            out.push(to_f32(*sample));
        }
    }
}

fn audio_capture_thread(live: Arc<Mutex<LiveAudio>>, stop_flag: Arc<AtomicBool>, yield_mic: Arc<AtomicBool>) {
    while !stop_flag.load(Ordering::Relaxed) {
        if yield_mic.load(Ordering::Relaxed) {
            if let Ok(mut audio) = live.lock() {
                audio.energy = 0.0;
                audio.samples.clear();
                audio.capturing = false;
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        match open_input_stream(live.clone()) {
            Ok(stream) => {
                while !stop_flag.load(Ordering::Relaxed) && !yield_mic.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                drop(stream);
            }
            Err(err) => {
                if let Ok(mut audio) = live.lock() {
                    audio.last_error = err;
                    audio.energy = 0.0;
                }
                std::thread::sleep(Duration::from_millis(400));
            }
        }
    }
}

fn open_input_stream(live: Arc<Mutex<LiveAudio>>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or("no default input device")?;
    let supported = device.default_input_config().map_err(|e| format!("input config: {e}"))?;
    let sample_format = supported.sample_format();
    let sample_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    if channels == 0 || sample_rate == 0 {
        return Err("input device reported an empty format".into());
    }
    {
        let mut audio = live.lock().map_err(|_| "audio lock poisoned")?;
        audio.sample_rate = sample_rate;
        audio.last_error.clear();
    }
    let stream_config = StreamConfig {
        channels: supported.channels(),
        sample_rate: supported.sample_rate(),
        buffer_size: cpal::BufferSize::Default,
    };
    let err_fn = |err| eprintln!("spark audio stream error: {err}");
    let stream = match sample_format {
        SampleFormat::F32 => device
            .build_input_stream(
                &stream_config,
                move |data: &[f32], _| push_interleaved(&live, data, channels, |s| s),
                err_fn,
                None,
            )
            .map_err(|e| format!("build f32 stream: {e}"))?,
        SampleFormat::I16 => device
            .build_input_stream(
                &stream_config,
                move |data: &[i16], _| {
                    push_interleaved(&live, data, channels, |s| s as f32 / i16::MAX as f32);
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("build i16 stream: {e}"))?,
        SampleFormat::U16 => device
            .build_input_stream(
                &stream_config,
                move |data: &[u16], _| {
                    push_interleaved(&live, data, channels, |s| (s as f32 / u16::MAX as f32) * 2.0 - 1.0);
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("build u16 stream: {e}"))?,
        _ => return Err(format!("unsupported sample format {sample_format:?}")),
    };
    stream.play().map_err(|e| format!("play input stream: {e}"))?;
    Ok(stream)
}

fn push_interleaved<T: Copy>(live: &Arc<Mutex<LiveAudio>>, data: &[T], channels: usize, to_f32: impl Fn(T) -> f32) {
    if channels == 0 || data.is_empty() {
        return;
    }
    let mut mono = Vec::with_capacity(data.len() / channels);
    for frame in data.chunks(channels) {
        if let Some(sample) = frame.first() {
            mono.push(to_f32(*sample));
        }
    }
    let energy = voice_template::rms(&mono);
    let Ok(mut audio) = live.lock() else { return };
    audio.energy = energy;
    audio.samples.extend_from_slice(&mono);
    let rate = audio.sample_rate.max(1) as usize;
    let cap = if audio.capturing { rate.saturating_mul(90) } else { rate };
    if audio.samples.len() > cap {
        let drop_n = audio.samples.len() - cap;
        audio.samples.drain(0..drop_n);
    }
}

async fn run_listener(
    app: AppHandle,
    manager: WakeWordManager,
    shutdown_rx: &mut mpsc::UnboundedReceiver<()>,
) {
    let mut ticker = interval(Duration::from_millis(100));
    let mut decision = VadDecision::default();
    let mut announced_error = false;
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => {
                let _ = decision_abort(&manager);
                break;
            }
            _ = ticker.tick() => {
                let config = manager.config();
                if !config.enabled {
                    break;
                }
                let Some(snapshot) = listener_snapshot(&manager) else { continue };
                if !snapshot.error.is_empty() && !announced_error {
                    announced_error = true;
                    let _ = app.emit_to("main", "spark://wake-word-error", snapshot.error.clone());
                }
                let blocked = snapshot.yielded || manual_dictation_active(&app);
                let Some(template) = current_template(&manager) else { continue };
                let pcm = voice_template::resample_linear(&snapshot.tail, snapshot.sample_rate, TEMPLATE_RATE);
                let window = voice_template::tail(&pcm, TEMPLATE_RATE, 0.8);
                let similarity = voice_template::cosine(
                    &voice_template::fingerprint(&window, TEMPLATE_RATE),
                    &template.mean,
                );
                let action = decision.tick(
                    Instant::now(),
                    snapshot.energy,
                    similarity,
                    template.match_threshold,
                    &config,
                    blocked,
                );
                match action {
                    ListenerAction::None => {}
                    ListenerAction::Start => {
                        set_capturing(&manager, true);
                        set_phase(&manager, WakeWordState::Recording);
                        let _ = app.emit_to("main", "spark://wake-word-recording-started", ());
                    }
                    ListenerAction::Abort => {
                        set_capturing(&manager, false);
                        clear_live_samples(&manager);
                        set_phase(&manager, WakeWordState::Listening);
                    }
                    ListenerAction::Finish => {
                        let taken = take_live_samples(&manager);
                        set_capturing(&manager, false);
                        set_phase(&manager, WakeWordState::Transcribing);
                        let _ = app.emit_to("main", "spark://wake-word-transcribing", ());
                        let app_for = app.clone();
                        let manager_for = manager.clone();
                        tauri::async_runtime::spawn(async move {
                            finish_capture(app_for, manager_for, taken).await;
                        });
                    }
                }
            }
        }
    }
    set_phase(&manager, WakeWordState::Idle);
    // A settings write can clear `enabled` and make this loop exit without
    // `stop()`. Drop the cpal stream here or the microphone stays open.
    // A poisoned lock must not skip that; the audio thread is still ours.
    let thread = {
        let mut state = match manager.0.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.listener_handle = None;
        state.shutdown_tx = None;
        state.capturing.store(false, Ordering::Relaxed);
        state.audio_stop.store(true, Ordering::Relaxed);
        state.audio_thread.take()
    };
    if let Some(thread) = thread {
        let _ = tokio::task::spawn_blocking(move || thread.join()).await;
    }
}

struct Snapshot {
    sample_rate: u32,
    energy: f32,
    tail: Vec<f32>,
    yielded: bool,
    error: String,
}

fn current_template(manager: &WakeWordManager) -> Option<VoiceTemplate> {
    manager.0.lock().ok().and_then(|state| state.template.clone())
}

fn listener_snapshot(manager: &WakeWordManager) -> Option<Snapshot> {
    let state = manager.0.lock().ok()?;
    let yielded = state.yield_mic.load(Ordering::Relaxed);
    let audio = state.live.lock().ok()?;
    let tail = if audio.sample_rate == 0 {
        Vec::new()
    } else {
        voice_template::tail(&audio.samples, audio.sample_rate, 1.0)
    };
    Some(Snapshot {
        sample_rate: audio.sample_rate,
        energy: audio.energy,
        tail,
        yielded,
        error: audio.last_error.clone(),
    })
}

fn manual_dictation_active(app: &AppHandle) -> bool {
    app.try_state::<crate::commands::AppState>()
        .map(|state| crate::commands::dictation_is_active(&state))
        .unwrap_or(false)
}

fn set_capturing(manager: &WakeWordManager, capturing: bool) {
    if let Ok(state) = manager.0.lock() {
        state.capturing.store(capturing, Ordering::Relaxed);
        if let Ok(mut live) = state.live.lock() {
            live.capturing = capturing;
        }
    }
}

fn set_phase(manager: &WakeWordManager, phase: WakeWordState) {
    if let Ok(mut state) = manager.0.lock() {
        state.state = phase;
    }
}

fn clear_live_samples(manager: &WakeWordManager) {
    if let Ok(state) = manager.0.lock() {
        if let Ok(mut live) = state.live.lock() {
            live.samples.clear();
            live.capturing = false;
        }
    }
}

fn take_live_samples(manager: &WakeWordManager) -> (Vec<f32>, u32) {
    let Ok(state) = manager.0.lock() else { return (Vec::new(), 0) };
    let Ok(mut live) = state.live.lock() else { return (Vec::new(), 0) };
    live.capturing = false;
    (std::mem::take(&mut live.samples), live.sample_rate)
}

fn decision_abort(manager: &WakeWordManager) -> ListenerAction {
    set_capturing(manager, false);
    clear_live_samples(manager);
    ListenerAction::Abort
}

async fn finish_capture(app: AppHandle, manager: WakeWordManager, taken: (Vec<f32>, u32)) {
    let (samples, rate) = taken;
    let pcm = voice_template::resample_linear(&samples, rate, TEMPLATE_RATE);
    if voice_template::rms(&pcm) < 0.005 || pcm.len() < (TEMPLATE_RATE / 5) as usize {
        let _ = app.emit_to("main", "spark://wake-word-error", "enrolled voice matched, but the capture was empty");
        set_phase(&manager, WakeWordState::Listening);
        return;
    }
    let path = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("spark")
        .join("dictation")
        .join(format!("wake-{}.wav", uuid::Uuid::new_v4()));
    if let Err(err) = voice_template::write_wav_mono_16k(&path, &pcm) {
        let _ = app.emit_to("main", "spark://wake-word-error", format!("could not write capture: {err}"));
        set_phase(&manager, WakeWordState::Listening);
        return;
    }
    let phrase = manager.config().wake_word;
    let attempt = crate::stt::transcribe_if_available(&path).await;
    let (transcript, why) = match &attempt {
        Ok(text) if !text.trim().is_empty() => (Some(text.as_str()), None),
        Ok(_) => (None, Some("voxtype returned an empty transcript".to_string())),
        Err(err) => (None, Some(err.to_string())),
    };
    let (title, body) = wake_idea_text(&phrase, transcript, &path, why.as_deref());
    let saved = if let Some(state) = app.try_state::<crate::commands::AppState>() {
        state.db.create_idea(Some("inbox"), &title, &body, &[], "wake").map_err(|err| err.to_string())
    } else {
        Err("Spark is shutting down".into())
    };
    match saved {
        Ok(idea) => {
            if transcript.is_some() {
                let _ = std::fs::remove_file(&path);
            }
            let _ = app.emit(
                "spark://captured",
                serde_json::json!({"idea_id": idea.id, "summarize": false}),
            );
            let _ = app.emit_to(
                "main",
                "spark://wake-word-transcribed",
                transcript.unwrap_or("saved without a transcript").to_string(),
            );
            set_phase(&manager, WakeWordState::Listening);
        }
        Err(err) => {
            let _ = app.emit_to("main", "spark://wake-word-error", format!("could not save capture: {err}"));
            set_phase(&manager, WakeWordState::Listening);
        }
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
    use crate::voice_template::{synthetic_voice, write_wav_mono_16k, TEMPLATE_RATE};

    fn cfg() -> WakeWordConfig {
        WakeWordConfig { min_trigger_frames: 3, silence_timeout_secs: 1.0, min_duration_secs: 0.4, max_duration_secs: 5.0, energy_threshold: 0.02, ..WakeWordConfig::default() }
    }

    #[test]
    fn noise_does_not_arm_and_a_template_match_does() {
        let mut decision = VadDecision::default();
        let config = cfg();
        let t0 = Instant::now();
        for step in 0..10 {
            let action = decision.tick(t0 + Duration::from_millis(100 * step), 0.2, 0.1, 0.84, &config, false);
            assert_eq!(action, ListenerAction::None);
        }
        assert!(!decision.capturing);
        let mut started = ListenerAction::None;
        for step in 0..3 {
            started = decision.tick(t0 + Duration::from_millis(2000 + 100 * step), 0.2, 0.95, 0.84, &config, false);
        }
        assert_eq!(started, ListenerAction::Start);
    }

    #[test]
    fn manual_dictation_blocks_before_state_flips() {
        let mut decision = VadDecision::default();
        let config = cfg();
        let now = Instant::now();
        let action = decision.tick(now, 0.9, 0.99, 0.84, &config, true);
        assert_eq!(action, ListenerAction::None);
        assert!(!decision.capturing);
    }

    #[test]
    fn short_blip_aborts_instead_of_saving() {
        let mut decision = VadDecision::default();
        let mut config = cfg();
        // Silence must expire before the minimum keep duration, or the blip
        // would be saved instead of discarded.
        config.silence_timeout_secs = 0.15;
        config.min_duration_secs = 0.5;
        let t0 = Instant::now();
        let mut last = ListenerAction::None;
        for step in 0..3 {
            last = decision.tick(t0 + Duration::from_millis(100 * step), 0.2, 0.95, 0.84, &config, false);
        }
        assert_eq!(last, ListenerAction::Start);
        let action = decision.tick(t0 + Duration::from_millis(450), 0.0, 0.0, 0.84, &config, false);
        assert_eq!(action, ListenerAction::Abort);
    }

    #[test]
    fn stop_keep_samples_can_be_enrolled() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for (name, f0) in [("a.wav", 160.0), ("b.wav", 165.0), ("c.wav", 170.0)] {
            let path = dir.path().join(name);
            let mut pcm = vec![0.0; (TEMPLATE_RATE / 4) as usize];
            pcm.extend(synthetic_voice(TEMPLATE_RATE, 1.0, f0));
            write_wav_mono_16k(&path, &pcm).unwrap();
            let rec = crate::stt::recording_holding(path);
            paths.push(rec.stop_keep());
        }
        for path in &paths {
            assert!(path.exists(), "enrollment samples must survive stop_keep");
        }
        let model = dir.path().join("hey.rpw");
        WakeWordManager::enroll_from_files(&model, "Hey Spark", paths).unwrap();
        assert!(voice_template::model_file_is_real(&model));
    }

    #[test]
    fn phrase_filename_cannot_escape_the_data_dir() {
        assert_eq!(template_file_name("Hey Spark"), "hey_spark.rpw");
        assert_eq!(template_file_name("../etc/passwd"), "etc_passwd.rpw");
        assert_eq!(template_file_name(".."), "phrase.rpw");
        assert!(!template_file_name("a/b").contains('/'));
    }

    #[test]
    fn model_path_must_stay_inside_its_root() {
        let root = tempfile::tempdir().unwrap();
        let inside = root.path().join("nested").join("hey_spark.rpw");
        require_inside_dir(root.path(), &inside).unwrap();
        let outside = root.path().join("..").join("outside.rpw");
        assert!(require_inside_dir(root.path(), &outside).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", root.path().join("link")).unwrap();
            assert!(require_inside_dir(root.path(), &root.path().join("link").join("passwd")).is_err());
        }
    }

    #[test]
    fn dictation_and_enrollment_cannot_both_own_the_mic() {
        let manager = WakeWordManager::default();
        assert!(manager.try_acquire_mic(MIC_DICTATION));
        assert!(!manager.try_acquire_mic(MIC_ENROLL));
        manager.release_mic(MIC_ENROLL);
        assert!(!manager.try_acquire_mic(MIC_ENROLL), "releasing the wrong owner must not free the mic");
        manager.release_mic(MIC_DICTATION);
        assert!(manager.try_acquire_mic(MIC_ENROLL));
    }

    #[test]
    fn kept_enrollment_samples_are_deleted_with_the_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.wav");
        std::fs::write(&path, b"wav").unwrap();
        {
            let mut samples = DeletePaths(Vec::new());
            samples.0.push(path.clone());
            assert!(path.exists());
        }
        assert!(!path.exists(), "cancelling enrollment must not leave the WAV behind");
    }

    #[test]
    fn interrupt_enroll_recorder_signals_the_child() {
        let manager = WakeWordManager::default();
        manager.interrupt_enroll_recorder();
        let mut child = std::process::Command::new("sleep").arg("30").spawn().expect("spawn sleep");
        if let Ok(state) = manager.0.lock() {
            state.enroll_pid.store(child.id(), Ordering::Release);
        }
        manager.interrupt_enroll_recorder();
        let started = Instant::now();
        loop {
            if child.try_wait().expect("wait").is_some() {
                break;
            }
            if started.elapsed() > Duration::from_secs(2) {
                let _ = child.kill();
                panic!("enrollment recorder was not interrupted");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn phrase_must_be_a_short_label() {
        assert_eq!(normalize_phrase("  Hey   Spark ").unwrap(), "Hey Spark");
        assert!(normalize_phrase(" ").is_err());
        assert!(normalize_phrase(&"x".repeat(41)).is_err());
    }

    #[test]
    fn cancelled_enrollment_does_not_touch_the_microphone() {
        let cancel = AtomicBool::new(true);
        let err = record_input_pcm(Duration::from_secs(5), &cancel).unwrap_err();
        assert!(err.contains("cancelled"));
    }

    #[test]
    fn a_hit_is_saved_when_voxtype_does_not_transcribe() {
        let audio = PathBuf::from("/tmp/spark/dictation/wake-test.wav");
        let (title, body) = wake_idea_text("Hey Spark", None, &audio, Some("voxtype is not available"));
        assert_eq!(title, "Wake: Hey Spark");
        assert!(body.contains("Hey Spark"));
        assert!(body.contains("voxtype is not available"));
        assert!(body.contains("wake-test.wav"));
        let (title, body) = wake_idea_text("Hey Spark", Some("ship the template"), &audio, None);
        assert_eq!(title, "Wake: Hey Spark");
        assert_eq!(body, "ship the template");
        assert!(!body.contains("wake-test.wav"));
    }
}
