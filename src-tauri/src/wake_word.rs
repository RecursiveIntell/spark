//! Enrolled-voice trigger.
//!
//! The listener keeps a single cpal capture. It arms dictation only when the
//! live window matches the enrolled spectral template (see `voice_template`).
//! It does not claim neural "Hey Spark" spotting, and it does not open a
//! second `pw-record` while that capture is running. Manual dictation yields
//! the cpal stream so PipeWire has one client.
//!
//! A match is a candidate. Only text after a locally confirmed phrase is saved. It is not appended to whatever note
//! happens to be open.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use tauri::{AppHandle, Emitter, Manager};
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
            silence_timeout_secs: 0.85,
            min_duration_secs: 0.4,
            max_duration_secs: 20.0,
            energy_threshold: 0.02,
            min_trigger_frames: 2,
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
    stopping: bool,
    audio_thread: Option<std::thread::JoinHandle<()>>,
    audio_stop: Arc<AtomicBool>,
    yield_mic: Arc<AtomicBool>,
    mic_open: Arc<AtomicBool>,
    capturing: Arc<AtomicBool>,
    enrolling: Arc<AtomicBool>,
    live: Arc<Mutex<LiveAudio>>,
    model_path: Option<PathBuf>,
    template: Option<VoiceTemplate>,
}

struct LiveAudio {
    sample_rate: u32,
    energy: f32,
    fresh: bool,
    samples: Vec<f32>,
    capturing: bool,
    last_error: String,
}

impl Default for LiveAudio {
    fn default() -> Self {
        Self { sample_rate: 0, energy: 0.0, fresh: false, samples: Vec::new(), capturing: false, last_error: String::new() }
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
    voiced_frames: usize,
    suppress_until: Option<Instant>,
    needs_release: bool,
}

impl VadDecision {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn reset_with_cooldown(&mut self, now: Instant) {
        self.reset();
        self.suppress_until = Some(now + Duration::from_secs(3));
        self.needs_release = true;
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
        let voiced = energy.is_finite() && energy > config.energy_threshold;
        if !self.capturing {
            // Fresh silence can release a held trigger while cooling down.
            // A missing callback, a poor match, or non-finite data cannot.
            if energy.is_finite() && !voiced {
                self.needs_release = false;
            }
            if self.needs_release || self.suppress_until.is_some_and(|until| now < until) {
                return ListenerAction::None;
            }
            if voiced && similarity.is_finite() && similarity >= match_threshold {
                self.trigger_frames = self.trigger_frames.saturating_add(1);
            } else {
                self.trigger_frames = 0;
            }
            if self.trigger_frames >= config.min_trigger_frames.max(1) {
                self.capturing = true;
                self.started = Some(now);
                self.last_speech = Some(now);
                self.voiced_frames = self.trigger_frames;
                return ListenerAction::Start;
            }
            return ListenerAction::None;
        }
        if voiced {
            self.last_speech = Some(now);
            self.voiced_frames = self.voiced_frames.saturating_add(1);
        }
        let started = self.started.unwrap_or(now);
        let duration = now.duration_since(started).as_secs_f64();
        let silent_for = now.duration_since(self.last_speech.unwrap_or(now)).as_secs_f64();
        let ended_in_silence = !voiced && energy.is_finite() && silent_for >= config.silence_timeout_secs;
        if duration >= config.max_duration_secs || ended_in_silence {
            let long_enough = self.voiced_frames as f64 * 0.1 >= config.min_duration_secs;
            self.reset_with_cooldown(now);
            // A completed utterance already supplied the release. A clipped or
            // aborted one still needs a fresh quiet frame to prevent loops.
            self.needs_release = !(ended_in_silence && long_enough);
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
    fn arm(manager: WakeWordManager) -> Result<Self, String> {
        {
            let state = manager.0.lock().map_err(|_| "voice state unavailable")?;
            if state.enrolling.load(Ordering::Acquire) || state.yield_mic.load(Ordering::Acquire)
                || state.listener_handle.is_some() || state.stopping {
                return Err("Pause the listener and finish dictation before enrolling".into());
            }
            state.enrolling.store(true, Ordering::Release);
            state.yield_mic.store(true, Ordering::Release);
        }
        Ok(Self { manager, samples: Mutex::new(Vec::new()) })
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
        if let Ok(state) = self.manager.0.lock() {
            state.enrolling.store(false, Ordering::Release);
            state.yield_mic.store(false, Ordering::Release);
        }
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

    pub(crate) fn mic_is_open(&self) -> bool {
        self.0.lock().map(|state| state.mic_open.load(Ordering::Acquire)).unwrap_or(true)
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

    pub(crate) fn reserve_dictation(&self) -> Result<(), String> {
        let state = self.0.lock().map_err(|_| "voice state unavailable")?;
        if state.enrolling.load(Ordering::Acquire) || state.capturing.load(Ordering::Acquire)
            || state.yield_mic.swap(true, Ordering::AcqRel) {
            return Err("Microphone busy with another capture".into());
        }
        Ok(())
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
        let session = EnrollmentSession::arm(self.clone())?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while self.mic_is_open() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if self.mic_is_open() {
            drop(session);
            return Err("wake listener did not release the microphone for enrollment".into());
        }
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
        let mut state = manager.0.lock().map_err(|_| "wake-word manager lock poisoned")?;
        if !state.config.enabled {
            return Err("Enrolled voice is disabled in settings".into());
        }
        if state.listener_handle.is_some() || state.stopping || state.yield_mic.load(Ordering::Acquire) {
            return Err("Listener already running or microphone busy".into());
        }
        let template = state.model_path.as_deref().and_then(|path| VoiceTemplate::load(path).ok())
            .ok_or("No enrolled voice template — use Enroll and say the phrase")?;
        if template.wake_word.trim().is_empty() || !template.wake_word.eq_ignore_ascii_case(&state.config.wake_word) {
            return Err("Enrolled phrase differs from the configured phrase; enroll again".into());
        }
        state.template = Some(template);
        state.audio_stop.store(false, Ordering::Release);
        state.capturing.store(false, Ordering::Release);
        state.live = Arc::default();
        let live = state.live.clone();
        let stop = state.audio_stop.clone();
        let yielding = state.yield_mic.clone();
        let open = state.mic_open.clone();
        state.audio_thread = Some(std::thread::Builder::new().name("spark-input".into())
            .spawn(move || audio_capture_thread(live, stop, yielding, open)).map_err(|e| e.to_string())?);
        state.state = WakeWordState::Listening;
        state.listener_handle = Some(tauri::async_runtime::spawn(run_listener(app, manager.clone())));
        Ok("Listening. Say Hey Spark, then your note in the same breath.".into())
    }

    pub async fn stop(&self) -> Result<String, String> {
        // A stopped generation must finish dropping its transcriber and WAV
        // before another listener can start. Never hold the lock across join.
        let (listener, thread) = {
            let mut state = self.0.lock().map_err(|_| "voice state unavailable")?;
            if state.stopping { return Err("Listener is already stopping".into()); }
            state.stopping = true;
            state.audio_stop.store(true, Ordering::Release);
            (state.listener_handle.take(), state.audio_thread.take())
        };
        if let Some(task) = listener {
            task.abort();
            let _ = task.await;
        }
        if let Some(thread) = thread {
            let _ = tauri::async_runtime::spawn_blocking(move || thread.join()).await;
        }
        let mut state = self.0.lock().map_err(|_| "voice state unavailable")?;
        state.live = Arc::default();
        state.capturing.store(false, Ordering::Release);
        state.mic_open.store(false, Ordering::Release);
        state.state = WakeWordState::Idle;
        state.stopping = false;
        Ok("Enrolled-voice listener stopped".into())
    }
}

fn audio_capture_thread(live: Arc<Mutex<LiveAudio>>, stop_flag: Arc<AtomicBool>, yield_mic: Arc<AtomicBool>, mic_open: Arc<AtomicBool>) {
    while !stop_flag.load(Ordering::Relaxed) {
        if yield_mic.load(Ordering::Relaxed) {
            if let Ok(mut audio) = live.lock() {
                audio.energy = 0.0;
                audio.samples.clear();
                audio.capturing = false;
            }
            mic_open.store(false, Ordering::Release);
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        // Treat stream creation as mic ownership so enrollment waits through
        // an in-flight open as well as the active stream's eventual drop.
        mic_open.store(true, Ordering::Release);
        if yield_mic.load(Ordering::Acquire) {
            mic_open.store(false, Ordering::Release);
            continue;
        }
        match open_input_stream(live.clone()) {
            Ok(stream) => {
                while !stop_flag.load(Ordering::Relaxed) && !yield_mic.load(Ordering::Relaxed) {
                    if live.lock().is_ok_and(|audio| !audio.last_error.is_empty()) { break; }
                    std::thread::sleep(Duration::from_millis(50));
                }
                drop(stream);
                mic_open.store(false, Ordering::Release);
            }
            Err(err) => {
                mic_open.store(false, Ordering::Release);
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
    let err_live = live.clone();
    let err_fn = move |err| {
        if let Ok(mut audio) = err_live.lock() {
            audio.last_error = format!("input stream: {err}");
            audio.samples.clear();
            audio.fresh = false;
        }
    };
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
    audio.fresh = true;
    audio.samples.extend_from_slice(&mono);
    let rate = audio.sample_rate.max(1) as usize;
    let cap = if audio.capturing { rate.saturating_mul(90) } else { rate + rate / 2 };
    if audio.samples.len() > cap {
        let drop_n = audio.samples.len() - cap;
        audio.samples.drain(0..drop_n);
    }
}

async fn run_listener(app: AppHandle, manager: WakeWordManager) {
    let mut ticker = interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut decision = VadDecision::default();
    let mut announced_error = false;
    loop {
        ticker.tick().await;
        let config = manager.config();
        let Some(snapshot) = listener_snapshot(&manager) else { continue };
        let failed = !snapshot.error.is_empty();
        if failed && !announced_error {
            let _ = app.emit_to("main", "spark://wake-word-error", snapshot.error);
            set_phase(&manager, WakeWordState::Error);
        } else if !failed && announced_error {
            set_phase(&manager, WakeWordState::Listening);
        }
        announced_error = failed;
        let blocked = failed || snapshot.yielded || !config.enabled || manual_dictation_active(&app);
        let Some(template) = current_template(&manager) else { continue };
        let pcm = voice_template::resample_linear(&snapshot.tail, snapshot.sample_rate, TEMPLATE_RATE);
        let window = voice_template::tail(&pcm, TEMPLATE_RATE, 0.8);
        let similarity = voice_template::cosine(&voice_template::fingerprint(&window, TEMPLATE_RATE), &template.mean);
        match decision.tick(Instant::now(), snapshot.energy, similarity, template.match_threshold, &config, blocked) {
            ListenerAction::None => continue,
            ListenerAction::Start => {
                if !set_capturing(&manager, true) {
                    decision.reset();
                    continue;
                }
                set_phase(&manager, WakeWordState::Recording);
                let _ = app.emit_to("main", "spark://wake-word-recording-started", ());
                continue;
            }
            ListenerAction::Abort => clear_live_samples(&manager),
            ListenerAction::Finish => {
                let taken = take_live_samples(&manager);
                set_phase(&manager, WakeWordState::Transcribing);
                let _ = app.emit_to("main", "spark://wake-word-transcribing", ());
                // This future belongs to the listener. Never spawn an untracked
                // job that can save after Stop or overlap a second capture.
                if let Err(error) = finish_capture(&app, &manager, taken, &template.wake_word).await {
                    let _ = app.emit_to("main", "spark://wake-word-error", error);
                }
                clear_live_samples(&manager);
                // tick() started cooldown at the end of speech. Transcription
                // is serialized here and counts towards that time.
            }
        }
        set_capturing(&manager, false);
        set_phase(&manager, if failed { WakeWordState::Error } else { WakeWordState::Listening });
        let _ = app.emit_to("main", "spark://wake-word-settled", ());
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
    let mut audio = state.live.lock().ok()?;
    let tail = if audio.sample_rate == 0 {
        Vec::new()
    } else {
        voice_template::tail(&audio.samples, audio.sample_rate, 1.0)
    };
    Some(Snapshot {
        sample_rate: audio.sample_rate,
        energy: if std::mem::take(&mut audio.fresh) { audio.energy } else { f32::NAN },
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

fn set_capturing(manager: &WakeWordManager, capturing: bool) -> bool {
    if let Ok(state) = manager.0.lock() {
        if capturing && (state.stopping || state.yield_mic.load(Ordering::Acquire)) { return false; }
        state.capturing.store(capturing, Ordering::Relaxed);
        if let Ok(mut live) = state.live.lock() {
            live.capturing = capturing;
        }
        return true;
    }
    false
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

// The spectral score is not a keyword detector. Require complete leading
// phrase tokens, then preserve the remainder (including its punctuation).
fn note_after_phrase<'a>(transcript: &'a str, phrase: &str) -> Option<&'a str> {
    let mut rest = transcript.trim();
    if phrase.trim().is_empty() { return None; }
    for token in phrase.split_whitespace() {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || ",.!?:;–—".contains(c));
        let end = rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len());
        if !rest[..end].eq_ignore_ascii_case(token) { return None; }
        rest = &rest[end..];
    }
    let note = rest.trim_start_matches(|c: char| c.is_whitespace() || ",.!?:;–—".contains(c));
    if !note.chars().any(char::is_alphanumeric) { return None; }
    Some(note)
}

async fn finish_capture(app: &AppHandle, manager: &WakeWordManager, taken: (Vec<f32>, u32), phrase: &str) -> Result<(), String> {
    let (samples, rate) = taken;
    let pcm = voice_template::resample_linear(&samples, rate, TEMPLATE_RATE);
    let rms = voice_template::rms(&pcm);
    if !rms.is_finite() || rms < 0.005 || pcm.len() < (TEMPLATE_RATE / 5) as usize { return Ok(()); }
    let dir = crate::stt::recordings_dir().map_err(|e| e.to_string())?;
    let path = dir.join(format!("wake-{}.wav", uuid::Uuid::new_v4()));
    if let Err(err) = voice_template::write_wav_mono_16k(&path, &pcm) {
        let _ = std::fs::remove_file(&path);
        return Err(format!("could not write capture: {err}"));
    }
    let transcript = crate::stt::transcribe_file(&path).await.map_err(|e| e.to_string())?;
    let Some(note) = note_after_phrase(&transcript, phrase) else { return Ok(()) };
    let state = app.try_state::<crate::commands::AppState>().ok_or("Spark state unavailable")?;
    let idea = {
        // Serialize the final save decision with Stop.
        let guard = manager.0.lock().map_err(|_| "voice state unavailable")?;
        if guard.stopping || !guard.config.enabled { return Ok(()); }
        state.db.create_idea(Some("inbox"), "", note, &[], "wake").map_err(|e| format!("could not save capture: {e}"))?
    };
    let _ = app.emit("spark://captured", serde_json::json!({"idea_id": idea.id, "summarize": false, "show": false}));
    let _ = app.emit_to("main", "spark://wake-word-transcribed", note);
    Ok(())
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

    #[test]
    fn require_leading_phrase_and_nonempty_note() {
        let parse = |s| note_after_phrase(s, "Hey Spark");
        for other in ["", "VAD: 21.02s speech (100.0% of audio)", "Hey Spark!", "Hey Sparkle, stop", "Say hey spark again", "Hey, sport. Go.", "Something else"] {
            assert_eq!(parse(other), None);
        }
        assert_eq!(parse(" HEY, Spark! Buy 2 apples. "), Some("Buy 2 apples."));
        assert_eq!(parse("Hey Spark, -5 today."), Some("-5 today."));
    }

    #[test]
    fn an_audio_callback_can_only_vote_once() {
        let manager = WakeWordManager::default();
        let live = manager.0.lock().unwrap().live.clone();
        push_interleaved(&live, &[0.8_f32; 128], 1, |v| v);
        assert!(listener_snapshot(&manager).unwrap().energy > 0.02);
        assert!(!listener_snapshot(&manager).unwrap().energy.is_finite());
    }

    #[test]
    fn enrollment_and_dictation_are_mutually_exclusive() {
        let manager = WakeWordManager::default();
        let session = EnrollmentSession::arm(manager.clone()).unwrap();
        assert!(manager.reserve_dictation().is_err());
        assert!(EnrollmentSession::arm(manager.clone()).is_err());
        drop(session);
        manager.reserve_dictation().unwrap();
        assert!(EnrollmentSession::arm(manager).is_err());
    }

    #[tokio::test]
    #[ignore = "requires SPARK_TEST_FIXTURES, phrase.wav, synthetic.wav and host voxtype"]
    async fn host_phrase_filter() {
        let dir = tempfile::tempdir().unwrap();
        let source = PathBuf::from(std::env::var_os("SPARK_TEST_FIXTURES").unwrap());
        for (name, expected) in [("phrase.wav", Some("buy some apples tomorrow.")), ("synthetic.wav", None), ("silence.wav", None)] {
            let wav = dir.path().join(name);
            std::fs::copy(source.join(name), &wav).unwrap();
            let text = crate::stt::transcribe_file(&wav).await.unwrap();
            assert_eq!(note_after_phrase(&text, "Hey Spark"), expected);
            assert!(!wav.exists());
        }
    }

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
    fn sustained_match_is_suppressed_after_capture_until_cooldown_expires() {
        let mut decision = VadDecision::default();
        let mut config = cfg();
        config.silence_timeout_secs = 0.15;
        let t0 = Instant::now();
        for step in 0..3 {
            let action = decision.tick(t0 + Duration::from_millis(100 * step), 0.2, 0.95, 0.84, &config, false);
            if step == 2 { assert_eq!(action, ListenerAction::Start); }
        }
        assert_eq!(decision.tick(t0 + Duration::from_millis(450), 0.0, 0.0, 0.84, &config, false), ListenerAction::Abort);
        for step in 0..20 {
            assert_eq!(
                decision.tick(t0 + Duration::from_millis(500 + 100 * step), 0.2, 0.99, 0.84, &config, false),
                ListenerAction::None,
                "one sustained false match must not repeatedly arm captures"
            );
        }
        assert_eq!(decision.tick(t0 + Duration::from_secs(4), 0.2, 0.99, 0.84, &config, false), ListenerAction::None);
        assert_eq!(decision.tick(t0 + Duration::from_millis(4100), 0.2, 0.99, 0.84, &config, false), ListenerAction::None);
        assert_eq!(decision.tick(t0 + Duration::from_millis(4200), 0.2, 0.99, 0.84, &config, false), ListenerAction::None);
        assert_eq!(decision.tick(t0 + Duration::from_millis(4300), 0.0, 0.0, 0.84, &config, false), ListenerAction::None);
        assert_eq!(decision.tick(t0 + Duration::from_millis(4400), 0.2, 0.99, 0.84, &config, false), ListenerAction::None);
        assert_eq!(decision.tick(t0 + Duration::from_millis(4500), 0.2, 0.99, 0.84, &config, false), ListenerAction::None);
        assert_eq!(decision.tick(t0 + Duration::from_millis(4600), 0.2, 0.99, 0.84, &config, false), ListenerAction::Start);
    }

    #[test]
    fn complete_utterance_is_ready_after_overlapping_transcription() {
        let cfg = WakeWordConfig::default();
        let mut decision = VadDecision::default();
        let now = Instant::now();
        let mut tick = |ms, energy| decision.tick(now + Duration::from_millis(ms), energy, 0.96, 0.84, &cfg, false);
        assert_eq!(tick(0, 0.2), ListenerAction::None);
        assert_eq!(tick(100, 0.2), ListenerAction::Start);
        for t in [200, 300, 400] { assert_eq!(tick(t, 0.2), ListenerAction::None); }
        assert_eq!(tick(1200, 0.0), ListenerAction::None);
        assert_eq!(tick(1300, 0.0), ListenerAction::Finish);
        // Three seconds of transcription, then an immediate new command.
        assert_eq!(tick(4400, 0.2), ListenerAction::None);
        assert_eq!(tick(4500, 0.2), ListenerAction::Start);
    }

    #[test]
    fn clipped_speech_needs_quiet_not_a_dip_in_similarity() {
        let cfg = cfg();
        let mut decision = VadDecision::default();
        let now = Instant::now();
        let mut tick = |ms, energy, score| decision.tick(now + Duration::from_millis(ms), energy, score, 0.84, &cfg, false);
        for t in [0, 100, 200, 300] { tick(t, 0.2, 0.95); }
        assert_eq!(tick(5300, 0.2, 0.95), ListenerAction::Finish);
        for score in [0.2, 0.99, 0.99, 0.99, 0.99] { assert_eq!(tick(8500, 0.2, score), ListenerAction::None); }
        assert_eq!(tick(8600, 0.0, 0.0), ListenerAction::None);
        for t in [8700, 8800] { assert_eq!(tick(t, 0.2, 0.95), ListenerAction::None); }
        assert_eq!(tick(8900, 0.2, 0.95), ListenerAction::Start);
    }

    #[test]
    fn non_finite_vad_telemetry_never_triggers() {
        let mut decision = VadDecision::default();
        let config = cfg();
        let now = Instant::now();
        for step in 0..10 {
            assert_eq!(decision.tick(now + Duration::from_millis(100 * step), f32::NAN, f32::INFINITY, 0.84, &config, false), ListenerAction::None);
        }
        assert!(!decision.capturing);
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
            let session = EnrollmentSession::arm(manager.clone()).unwrap();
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
