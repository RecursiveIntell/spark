//! Push-to-talk dictation that reuses the operator's existing STT stack.
//!
//! Design (evidence-led, no parallel STT):
//!   record  -> `pw-record --rate 16000 --channels 1 --format s16 <file.wav>`
//!              Runs until the user presses stop, capped at 5 minutes.
//!   stop    -> SIGINT pw-record so it finalizes the WAV header, then
//!              `voxtype transcribe <file.wav>` which uses the configured engine
//!              (parakeet-ultra-Q4_K_M.gguf) on the Vulkan GPU exactly as set up.
//!
//! The transcript is returned to the UI to append into the capture buffer.
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

pub struct Recording {
    child: std::sync::Arc<std::sync::Mutex<Child>>,
    pub path: PathBuf,
    pub started: Instant,
    /// Set once the recording has been intentionally finalized (stop/cancel),
    /// so Drop does not double-kill or delete an already-handled file.
    finalized: bool,
}

impl Recording {
    /// Explicitly discard an active recording (used by the Cancel button).
    pub fn discard(mut self) {
        self.kill_and_reap();
        let _ = std::fs::remove_file(&self.path);
        self.finalized = true;
    }

    fn kill_and_reap(&mut self) {
        // Do not signal a PID that has already exited (and might theoretically
        // have been reused).
        let Ok(mut child) = self.child.lock() else { return };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let pid = child.id();
        let signaled = Command::new("kill")
            .arg("-INT")
            .arg(pid.to_string())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let mut exited = false;
        if signaled {
            for _ in 0..10 {
                match child.try_wait() {
                    Ok(Some(_)) => { exited = true; break; }
                    _ => std::thread::sleep(std::time::Duration::from_millis(30)),
                }
            }
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if !self.finalized {
            // App quit / dropped mid-recording: never leave the microphone hot.
            self.kill_and_reap();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SttError {
    #[error("recorder unavailable: {0}")]
    Recorder(String),
    #[error("transcriber unavailable: {0}")]
    Transcriber(String),
    #[error("transcription failed: {0}")]
    Transcribe(String),
    #[error("io: {0}")]
    Io(String),
}

fn recordings_dir() -> Result<PathBuf, SttError> {
    use std::os::unix::fs::PermissionsExt;
    let base = dirs::data_dir().ok_or_else(|| SttError::Io("user data directory unavailable".into()))?
        .join("spark").join("dictation");
    std::fs::create_dir_all(&base).map_err(|e| SttError::Io(e.to_string()))?;
    if std::fs::symlink_metadata(&base).map_err(|e| SttError::Io(e.to_string()))?.file_type().is_symlink() {
        return Err(SttError::Io("recording directory must not be a symlink".into()));
    }
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).map_err(|e| SttError::Io(e.to_string()))?;
    Ok(base)
}

/// Reserve a private file in the app-owned audio directory.
pub fn reserve_wav() -> Result<PathBuf,SttError> {
    use std::os::unix::fs::OpenOptionsExt;
    let path=recordings_dir()?.join(format!("spark-{}.wav",uuid::Uuid::new_v4()));
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).map_err(|e|SttError::Io(e.to_string()))?;
    Ok(path)
}

// Linux parent-death signal: prevent an orphaned microphone or transcriber
// process when the app is killed. Only async-signal-safe syscalls in pre_exec.
pub fn kill_child_on_parent_exit(command:&mut tokio::process::Command) {
    let parent=std::process::id() as libc::pid_t;
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG,libc::SIGKILL)!=0 { return Err(std::io::Error::last_os_error()); }
            if libc::getppid()!=parent { return Err(std::io::Error::from_raw_os_error(libc::ECHILD)); }
            Ok(())
        });
    }
}
/// Start recording to a fresh WAV file. Returns the file path.
pub fn start() -> Result<Recording, SttError> {
    use std::os::unix::process::CommandExt;
    let path=reserve_wav()?;
    let mut command=Command::new("pw-record");
    let parent=std::process::id() as libc::pid_t;
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG,libc::SIGKILL)!=0 { return Err(std::io::Error::last_os_error()); }
            if libc::getppid()!=parent { return Err(std::io::Error::from_raw_os_error(libc::ECHILD)); }
            Ok(())
        });
    }
    let mut child = command
        .arg("--rate")
        .arg("16000")
        .arg("--channels")
        .arg("1")
        .arg("--format")
        .arg("s16")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| { let _=std::fs::remove_file(&path); SttError::Recorder(format!("pw-record: {e}")) })?;
    std::thread::sleep(std::time::Duration::from_millis(100));
    if let Some(status) = child.try_wait().map_err(|e| SttError::Recorder(e.to_string()))? {
        let _ = std::fs::remove_file(&path);
        return Err(SttError::Recorder(format!("pw-record exited during startup: {status}")));
    }
    let child = std::sync::Arc::new(std::sync::Mutex::new(child));
    let weak = std::sync::Arc::downgrade(&child);
    let started = Instant::now();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let Some(child) = weak.upgrade() else { break };
            let Ok(mut child) = child.lock() else { break };
            if !matches!(child.try_wait(), Ok(None)) { break; }
            if started.elapsed() >= std::time::Duration::from_secs(300) {
                // Keep the child handle while signalling; do not signal an unrelated reused PID.
                let _ = Command::new("kill").arg("-INT").arg(child.id().to_string()).status();
                for _ in 0..30 {
                    if !matches!(child.try_wait(), Ok(None)) { return; }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    });
    Ok(Recording { child, path, started, finalized: false })
}

/// Stop the recorder, finalize the WAV, and transcribe with voxtype.
/// Returns (transcript, duration_secs).
pub async fn stop_and_transcribe(mut rec: Recording) -> Result<(String, f64), SttError> {
    let duration = rec.started.elapsed().as_secs_f64().min(300.0);
    // SIGINT lets pw-record finalize the WAV header cleanly (SIGKILL would corrupt it).
    {
        let mut child = rec.child.lock().map_err(|e| SttError::Recorder(e.to_string()))?;
        if child.try_wait().map_err(|e| SttError::Recorder(e.to_string()))?.is_none() {
            let _ = Command::new("kill").arg("-INT").arg(child.id().to_string()).status();
        }
    }
    // Reap without blocking the async executor indefinitely. If SIGINT does
    // not stop the recorder, force-kill after 3s; Drop still removes the WAV.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let status = rec.child.lock().map_err(|e| SttError::Recorder(e.to_string()))?.try_wait();
        match status {
            Ok(Some(_)) => {
                rec.finalized = true;
                break;
            }
            Ok(None) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Ok(None) => {
                {
                    let mut child = rec.child.lock().map_err(|e| SttError::Recorder(e.to_string()))?;
                    let _ = child.kill();
                    let _ = child.wait();
                }
                rec.finalized = true;
                return Err(SttError::Recorder("pw-record did not stop after SIGINT; force-stopped after 3s".into()));
            }
            Err(err) => return Err(SttError::Recorder(err.to_string())),
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;

    let text=transcribe_wav(&rec.path).await?;
    Ok((text,duration))
}

pub async fn transcribe_wav(path: &std::path::Path) -> Result<String,SttError> {
    if !path.exists() {
        return Err(SttError::Io("recording file missing".into()));
    }
    let meta = std::fs::metadata(path).map_err(|e| SttError::Io(e.to_string()))?;
    // A 16kHz mono s16 WAV header is 44 bytes; anything barely larger is silence/empty.
    if meta.len() < 2048 {
        let _ = std::fs::remove_file(path);
        return Ok(String::new());
    }

    {
        let wav=hound::WavReader::open(path).map_err(|e|SttError::Io(format!("invalid WAV: {e}")))?;
        let spec=wav.spec();
        if spec.channels!=1 || spec.sample_rate!=16000 || spec.bits_per_sample!=16 || spec.sample_format!=hound::SampleFormat::Int || wav.duration()>16_000*301 {
            return Err(SttError::Io("invalid or oversized recording format".into()));
        }
    }

    // The `voxtype` PATH symlink can point at an AVX2 build even while the
    // configured daemon is `voxtype-vulkan`. For this user's explicit GGUF
    // Vulkan config, call the matching Vulkan binary so it finds the Vulkan
    // GGUF worker. Allow an explicit override for non-standard installations.
    let config_path = dirs::config_dir().map(|p| p.join("voxtype/config.toml"));
    let wants_vulkan = config_path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.contains("gguf_backend = \"vulkan\""))
        .unwrap_or(false);
    let configured = std::env::var_os("SPARK_VOXTYPE_BIN").map(PathBuf::from);
    let vulkan_bin = PathBuf::from("/usr/lib/voxtype/voxtype-vulkan");
    let bin = configured
        .or_else(|| if wants_vulkan && vulkan_bin.is_file() { Some(vulkan_bin) } else { None })
        .unwrap_or_else(|| PathBuf::from("voxtype"));

    let out = transcribe_and_cleanup(&bin, path).await?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(SttError::Transcribe(if stderr.is_empty() { "voxtype exited non-zero".into() } else { stderr }));
    }
    // `voxtype transcribe` prints three file/format/progress lines before the
    // actual transcript. With `-q`, the remaining stdout is transcript text.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let transcript = if stdout.lines().any(|line| line.starts_with("Processing ")) {
        stdout.lines().skip_while(|line| !line.starts_with("Processing ")).skip(1).collect::<Vec<_>>().join("\n")
    } else {
        stdout.into_owned()
    }.trim().to_string();
    Ok(transcript)
}

/// Run voxtype and remove the plaintext audio on both success and spawn failure.
async fn transcribe_and_cleanup(bin: &std::path::Path, wav: &std::path::Path) -> Result<std::process::Output, SttError> {
    let mut command = tokio::process::Command::new(bin);
    command.kill_on_drop(true);
    kill_child_on_parent_exit(&mut command);
    let task = command
        .arg("-q")
        .arg("transcribe")
        .arg(wav)
        .stdin(Stdio::null())
        .output();
    let result = tokio::time::timeout(std::time::Duration::from_secs(180), task).await;
    let cleanup = std::fs::remove_file(wav);
    if let Err(err) = cleanup {
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(SttError::Io(format!("failed to remove temporary audio: {err}")));
        }
    }
    result.map_err(|_| SttError::Transcribe("voxtype timed out".into()))?
        .map_err(|e| SttError::Transcriber(format!("voxtype: {e}")))
}

/// Whether the voxtype transcriber is present on PATH.
pub fn voxtype_available() -> bool {
    Command::new("voxtype")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Whether pw-record is present on PATH.
pub fn recorder_available() -> bool {
    Command::new("pw-record")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawn_failure_still_removes_plaintext_wav() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("recording.wav");
        std::fs::write(&wav, b"test audio").unwrap();
        let missing = dir.path().join("no-such-transcriber");
        let result = transcribe_and_cleanup(&missing, &wav).await;
        assert!(matches!(result, Err(SttError::Transcriber(_))));
        assert!(!wav.exists());
    }

    /// Host-dependent: requires pw-record + voxtype on PATH.
    /// Run explicitly with: cargo test --lib binaries_are_available_on_this_host -- --ignored --nocapture
    #[test]
    #[ignore]
    fn binaries_are_available_on_this_host() {
        assert!(recorder_available());
        assert!(voxtype_available());
    }

    /// Drop during recording must stop the child and remove the file (F-04).
    /// Run explicitly with: cargo test --lib live_drop_recording_stops -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_drop_recording_stops() {
        let rec = start().expect("start pw-record");
        let wav = rec.path.clone();
        let pid = rec.child.lock().unwrap().id();
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(rec);
        assert!(!wav.exists(), "Drop must remove temporary WAV");
        let alive = Command::new("kill").arg("-0").arg(pid.to_string()).status()
            .map(|s| s.success()).unwrap_or(false);
        assert!(!alive, "Drop must stop pw-record");
    }

    /// Real short capture/transcription through Spark's orchestrator. It uses
    /// the operator's configured voxtype binary/model and removes the WAV.
    /// Run explicitly with: cargo test --lib live_record_stop_transcribe -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_record_stop_transcribe() {
        let rec = start().expect("start pw-record");
        let wav = rec.path.clone();
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let (text, duration) = stop_and_transcribe(rec).await.expect("stop and transcribe");
        assert!(duration >= 1.5, "expected a real recording, got {duration}s");
        assert!(!wav.exists(), "temporary WAV must be removed after transcription");
        assert!(!text.contains("Loading audio file"));
        assert!(!text.contains("Processing "));
        println!("STT pipeline OK: {duration:.2}s audio, transcript chars={}", text.len());
    }
}