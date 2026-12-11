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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;
use tokio::time::interval;

use crate::voice_template::{self, VoiceTemplate, TEMPLATE_RATE};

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

struct EnrollmentSession {
    manager: WakeWordManager,
    samples: Mutex<Vec<PathBuf>>,
}

impl EnrollmentSession {
    fn arm(manager: WakeWordManager) -> Self {
        manager.set_enrolling(true);
        manager.set_yield_mic(true);
        Self { manager, samples: Mutex::new(Vec::new()) }
    }

    fn track(&self, path: PathBuf) {
        if let Ok(mut samples) = self.samples.lock() {
            samples.push(path);
        }
    }

    fn samples(&self) -> Vec<PathBuf> {
        self.samples.lock().map(|guard| guard.clone()).unwrap_or_default()
    }
}

impl Drop for EnrollmentSession {
    fn drop(&mut self) {
        if let Ok(samples) = self.samples.lock() {
            for path in samples.iter() {
                let _ = std::fs::remove_file(path);
            }
        }
        self.manager.set_yield_mic(false);
        self.manager.set_enrolling(false);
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

    #[cfg(test)]
    pub(crate) fn is_yielding_mic(&self) -> bool {
        self.0.lock().map(|state| state.yield_mic.load(Ordering::Relaxed)).unwrap_or(false)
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

    pub fn spark_data_dir() -> PathBuf {
        dirs::data_dir().unwrap_or_else(|| PathBuf::from("/tmp")).join("spark")
    }

    /// File name only, always under `root`. A caller-supplied directory or `..`
    /// is not a place a template may be written.
    pub fn template_file_in(root: &Path, requested: &Path) -> Result<PathBuf, String> {
        if requested.components().any(|component| matches!(component, std::path::Component::ParentDir)) {
            return Err("model path cannot contain '..'".into());
        }
        let name = requested.file_name().and_then(|name| name.to_str()).unwrap_or("");
        if name.is_empty() || name == ".rpw" || !name.ends_with(".rpw") || name.contains('/') || name.contains('\\') {
            return Err("model file must be a single .rpw name".into());
        }
        Ok(root.join(name))
    }

    pub fn phrase_stem(phrase: &str) -> Result<String, String> {
        let trimmed = phrase.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 64 {
            return Err("phrase must be 1 to 64 characters".into());
        }
        if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") || trimmed.contains('\0') {
            return Err("phrase must not contain a path".into());
        }
        let stem: String = trimmed.chars().map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_lowercase() } else { '_' }).collect();
        let stem = stem.trim_matches('_').to_string();
        if stem.is_empty() {
            return Err("phrase must include a letter or digit".into());
        }
        Ok(stem)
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

    /// Record `count` samples (2.5s each), build the template, then delete the
    /// raw WAVs. The mic is yielded first so this does not share the device
    /// with the cpal listener.
    pub async fn enroll_record(&self, count: usize, wake_word: &str) -> Result<(PathBuf, String), String> {
        if !(3..=8).contains(&count) {
            return Err("enrollment needs 3 to 8 samples".into());
        }
        let stem = Self::phrase_stem(wake_word)?;
        let session = EnrollmentSession::arm(self.clone());
        tokio::time::sleep(Duration::from_millis(200)).await;
        let recorded = async {
            let dir = Self::spark_data_dir().join("wakeword-samples");
            std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create sample dir: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
            for _ in 0..count {
                let rec = crate::stt::start().map_err(|e| format!("recorder: {e}"))?;
                tokio::time::sleep(Duration::from_millis(2500)).await;
                session.track(rec.stop_keep());
            }
            let model_path = Self::spark_data_dir().join(format!("{stem}.rpw"));
            let samples = session.samples();
            let msg = Self::enroll_from_files(&model_path, wake_word, samples);
            msg.map(|msg| (model_path, msg))
        }
        .await;
        drop(session);
        recorded
    }

    pub async fn start(app: AppHandle, manager: WakeWordManager) -> Result<String, String> {
        let (live, yield_mic, audio_stop) = {
            let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;
            if !state.config.enabled {
                return Err("enrolled-voice trigger is disabled in settings".into());
            }
            if state.listener_handle.is_some() {
                return Err("listener already running".into());
            }
            let path = state.model_path.clone();
            let template = match path.as_deref().filter(|p| voice_template::model_file_is_real(p)).and_then(|p| VoiceTemplate::load(p).ok()) {
                Some(template) => template,
                None => return Err("No enrolled voice template — use Enroll and say the phrase".into()),
            };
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
        if let Some(thread) = state.audio_thread.take() {
            let _ = thread.join();
        }
        if let Ok(mut live) = state.live.lock() {
            live.samples.clear();
            live.capturing = false;
            live.energy = 0.0;
        }
        state.state = WakeWordState::Idle;
        Ok("Enrolled-voice listener stopped".into())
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
                    // Disabled from settings without stop(): close the
                    // cpal stream too, or the mic stays open and a later
                    // start() runs a second capture thread.
                    stop_audio_thread(&manager).await;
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
    if let Ok(mut state) = manager.0.lock() {
        state.listener_handle = None;
        state.shutdown_tx = None;
        state.capturing.store(false, Ordering::Relaxed);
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

async fn stop_audio_thread(manager: &WakeWordManager) {
    let thread = match manager.0.lock() {
        Ok(mut state) => {
            state.audio_stop.store(true, Ordering::Relaxed);
            state.audio_thread.take()
        }
        Err(_) => None,
    };
    if let Some(thread) = thread {
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let _ = thread.join();
        })
        .await;
    }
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
    match crate::stt::transcribe_file(&path).await {
        Ok(transcript) if !transcript.trim().is_empty() => {
            if let Some(state) = app.try_state::<crate::commands::AppState>() {
                match state.db.create_idea(Some("inbox"), "", transcript.trim(), &[], "wake") {
                    Ok(idea) => {
                        let _ = app.emit(
                            "spark://captured",
                            serde_json::json!({"idea_id": idea.id, "summarize": false}),
                        );
                        let _ = app.emit_to("main", "spark://wake-word-transcribed", transcript.trim().to_string());
                    }
                    Err(err) => {
                        let _ = app.emit_to("main", "spark://wake-word-error", format!("could not save capture: {err}"));
                    }
                }
            }
            set_phase(&manager, WakeWordState::Listening);
        }
        Ok(_) => {
            let _ = app.emit_to("main", "spark://wake-word-error", "enrolled voice matched, but transcription was empty");
            set_phase(&manager, WakeWordState::Listening);
        }
        Err(err) => {
            let _ = app.emit_to("main", "spark://wake-word-error", format!("transcription failed: {err}"));
            set_phase(&manager, WakeWordState::Error);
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
    fn phrase_stem_rejects_a_path_and_keeps_hey_spark() {
        assert_eq!(WakeWordManager::phrase_stem("Hey Spark").unwrap(), "hey_spark");
        assert!(WakeWordManager::phrase_stem("../../.bashrc").is_err());
        assert!(WakeWordManager::phrase_stem("/tmp/pwned").is_err());
        assert!(WakeWordManager::phrase_stem("..").is_err());
    }

    #[test]
    fn template_file_ignores_the_caller_directory_and_rejects_parents() {
        let root = tempfile::tempdir().unwrap();
        let path = WakeWordManager::template_file_in(root.path(), Path::new("/tmp/evil.rpw")).unwrap();
        assert_eq!(path, root.path().join("evil.rpw"));
        assert!(WakeWordManager::template_file_in(root.path(), Path::new("../notes.rpw")).is_err());
        assert!(WakeWordManager::template_file_in(root.path(), Path::new("nope.txt")).is_err());
    }

    #[test]
    fn dropped_enrollment_deletes_samples_and_releases_the_microphone_flag() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("sample.wav");
        std::fs::write(&wav, b"voice").unwrap();
        let manager = WakeWordManager::default();
        {
            let session = EnrollmentSession::arm(manager.clone());
            session.track(wav.clone());
            assert!(manager.is_enrolling());
            assert!(manager.is_yielding_mic());
        }
        assert!(!wav.exists(), "dropping enrollment must delete plaintext samples");
        assert!(!manager.is_enrolling());
        assert!(!manager.is_yielding_mic());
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
}
