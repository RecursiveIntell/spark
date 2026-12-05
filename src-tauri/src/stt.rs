//! Push-to-talk dictation that reuses the operator's existing STT stack.
//!
//! Design (evidence-led, no parallel STT):
//!   record  -> `pw-record --rate 16000 --channels 1 --format s16 <file.wav>`
//!              Runs until the user presses stop (NO duration cap here; voxtype's
//!              60s limit applies only to its own hotkey flow, not file transcribe).
//!   stop    -> SIGINT pw-record so it finalizes the WAV header, then
//!              `voxtype transcribe <file.wav>` which uses the configured engine
//!              (parakeet-ultra-Q4_K_M.gguf) on the Vulkan GPU exactly as set up.
//!
//! The transcript is returned to the UI to append into the capture buffer.
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

pub struct Recording {
    pub child: Child,
    pub path: PathBuf,
    pub started: Instant,
    /// Set once the recording has been intentionally finalized (stop/cancel),
    /// so Drop does not signal the process a second time.
    finalized: bool,
    /// Enrollment keeps the WAV. Every other path deletes plaintext audio.
    keep_file: bool,
}

impl Recording {
    /// Finalize the WAV header (SIGINT) and keep the file. Drop must not
    /// delete it. Enrollment used to need this; the retention test still does.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn stop_keep(mut self) -> PathBuf {
        self.kill_and_reap();
        self.finalized = true;
        self.keep_file = true;
        owner_only(&self.path);
        self.path.clone()
    }

    /// Explicitly discard an active recording (used by the Cancel button).
    pub fn discard(mut self) {
        self.kill_and_reap();
        let _ = std::fs::remove_file(&self.path);
        self.finalized = true;
    }

    fn kill_and_reap(&mut self) {
        // Do not signal a PID that has already exited (and might theoretically
        // have been reused).
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let pid = self.child.id();
        let signaled = interrupt_pid(pid);
        let mut exited = false;
        if signaled {
            for _ in 0..10 {
                match self.child.try_wait() {
                    Ok(Some(_)) => { exited = true; break; }
                    _ => std::thread::sleep(std::time::Duration::from_millis(30)),
                }
            }
        }
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if !self.finalized {
            // App quit / dropped mid-recording: never leave the microphone hot.
            self.kill_and_reap();
        }
        if !self.keep_file {
            let _ = std::fs::remove_file(&self.path);
        }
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

fn recordings_dir() -> PathBuf {
    let base = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("spark")
        .join("dictation");
    let _ = std::fs::create_dir_all(&base);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = base.parent() {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
    }
    base
}

/// Start recording to a fresh WAV file. Returns the file path.
pub fn start() -> Result<Recording, SttError> {
    let path = recordings_dir().join(format!("spark-{}.wav", uuid::Uuid::new_v4()));
    let child = Command::new("pw-record")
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
        .map_err(|e| SttError::Recorder(format!("pw-record: {e}")))?;
    for _ in 0..20 {
        if path.exists() {
            owner_only(&path);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(Recording { child, path, started: Instant::now(), finalized: false, keep_file: false })
}

/// SIGINT a process this app spawned. Does not depend on a `kill` binary.
pub(crate) fn interrupt_pid(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe { libc::kill(pid as i32, libc::SIGINT) == 0 }
}

fn owner_only(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

/// Stop the recorder, finalize the WAV, and transcribe with voxtype.
/// Returns (transcript, duration_secs).
pub async fn stop_and_transcribe(mut rec: Recording) -> Result<(String, f64), SttError> {
    let duration = rec.started.elapsed().as_secs_f64();
    // SIGINT lets pw-record finalize the WAV header cleanly (SIGKILL would corrupt it).
    // Skip the signal when the child has already exited so a recycled PID is not hit.
    if matches!(rec.child.try_wait(), Ok(Some(_))) {
        rec.finalized = true;
    } else {
        let pid = rec.child.id();
        let _ = interrupt_pid(pid);
        // Reap without blocking the async executor indefinitely. If SIGINT does
        // not stop the recorder, force-kill after 3s; Drop still removes the WAV.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match rec.child.try_wait() {
                Ok(Some(_)) => {
                    rec.finalized = true;
                    break;
                }
                Ok(None) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Ok(None) => {
                    let _ = rec.child.kill();
                    let _ = rec.child.wait();
                    rec.finalized = true;
                    return Err(SttError::Recorder("pw-record did not stop after SIGINT; force-stopped after 3s".into()));
                }
                Err(err) => return Err(SttError::Recorder(err.to_string())),
            }
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;

    if !rec.path.exists() {
        return Err(SttError::Io("recording file missing".into()));
    }
    let transcript = transcribe_file(&rec.path).await?;
    Ok((transcript, duration))
}

/// Transcribe with voxtype when it is installed. Does not delete `path`.
/// Missing, hung, or failing voxtype is an error so the caller can still keep
/// the recording.
pub async fn transcribe_if_available(path: &std::path::Path) -> Result<String, SttError> {
    let Some(bin) = existing_binary(&voxtype_bin()) else {
        return Err(SttError::Transcriber("voxtype is not available".into()));
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::process::Command::new(&bin)
            .arg("-q")
            .arg("transcribe")
            .arg(path)
            .stdin(Stdio::null())
            .output(),
    )
    .await;
    let out = match result {
        Err(_) => return Err(SttError::Transcriber("voxtype timed out after 30s".into())),
        Ok(Err(err)) => return Err(SttError::Transcriber(format!("voxtype: {err}"))),
        Ok(Ok(out)) => out,
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(SttError::Transcribe(if stderr.is_empty() { "voxtype exited non-zero".into() } else { stderr }));
    }
    let transcript = transcript_from_stdout(&String::from_utf8_lossy(&out.stdout));
    if transcript.is_empty() {
        return Err(SttError::Transcribe("voxtype returned an empty transcript".into()));
    }
    Ok(transcript)
}

fn transcript_from_stdout(stdout: &str) -> String {
    stdout
        .lines()
        .skip_while(|line| !line.starts_with("Processing "))
        .skip(1)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn existing_binary(bin: &std::path::Path) -> Option<PathBuf> {
    if bin.is_file() {
        return Some(bin.to_path_buf());
    }
    if bin.components().count() != 1 {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Transcribe an existing WAV with the host voxtype binary and delete it
/// whether transcription succeeds or the binary is missing.
pub async fn transcribe_file(path: &std::path::Path) -> Result<String, SttError> {
    if !path.exists() {
        return Err(SttError::Io("recording file missing".into()));
    }
    let meta = std::fs::metadata(path).map_err(|e| SttError::Io(e.to_string()))?;
    if meta.len() < 2048 {
        let _ = std::fs::remove_file(path);
        return Ok(String::new());
    }
    let out = transcribe_and_cleanup(&voxtype_bin(), path).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(SttError::Transcribe(if stderr.is_empty() { "voxtype exited non-zero".into() } else { stderr }));
    }
    // `voxtype transcribe` prints three file/format/progress lines before the
    // actual transcript. With `-q`, the remaining stdout is transcript text.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let transcript = transcript_from_stdout(&stdout);
    Ok(transcript)
}

fn voxtype_bin() -> PathBuf {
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
    configured
        .or_else(|| if wants_vulkan && vulkan_bin.is_file() { Some(vulkan_bin) } else { None })
        .unwrap_or_else(|| PathBuf::from("voxtype"))
}

/// Run voxtype and remove the plaintext audio on success, spawn failure, and
/// cancellation. The guard covers an aborted task; the explicit remove still
/// reports a leftover file.
struct RemoveFile<'a>(&'a std::path::Path);
impl Drop for RemoveFile<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

async fn transcribe_and_cleanup(bin: &std::path::Path, wav: &std::path::Path) -> Result<std::process::Output, SttError> {
    let _remove_on_drop = RemoveFile(wav);
    let result = tokio::process::Command::new(bin)
        .arg("-q")
        .arg("transcribe")
        .arg(wav)
        .stdin(Stdio::null())
        .output()
        .await;
    let cleanup = std::fs::remove_file(wav);
    if let Err(err) = cleanup {
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(SttError::Io(format!("failed to remove temporary audio: {err}")));
        }
    }
    result.map_err(|e| SttError::Transcriber(format!("voxtype: {e}")))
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
pub fn recording_holding(path: PathBuf) -> Recording {
    let child = Command::new("true").spawn().expect("spawn true");
    Recording { child, path, started: Instant::now(), finalized: false, keep_file: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_keep_retains_wav_and_drop_deletes_it() {
        let dir = tempfile::tempdir().unwrap();
        let keep_path = dir.path().join("keep.wav");
        std::fs::write(&keep_path, b"keep-me").unwrap();
        let kept = recording_holding(keep_path.clone()).stop_keep();
        assert_eq!(kept, keep_path);
        assert!(keep_path.exists(), "stop_keep must not let Drop delete the sample");

        let drop_path = dir.path().join("drop.wav");
        std::fs::write(&drop_path, b"drop-me").unwrap();
        drop(recording_holding(drop_path.clone()));
        assert!(!drop_path.exists(), "Drop must delete audio that was not kept");
    }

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

    #[test]
    fn remove_file_guard_deletes_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("recording.wav");
        std::fs::write(&wav, b"audio").unwrap();
        drop(RemoveFile(&wav));
        assert!(!wav.exists());
    }

    #[test]
    fn missing_binary_is_not_a_transcriber() {
        assert!(existing_binary(std::path::Path::new("/no/such/spark-voxtype")).is_none());
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("voxtype");
        std::fs::write(&bin, b"not a real transcriber").unwrap();
        assert_eq!(existing_binary(&bin).as_deref(), Some(bin.as_path()));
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
        let pid = rec.child.id();
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(rec);
        assert!(!wav.exists(), "Drop must remove temporary WAV");
        let alive = unsafe { libc::kill(pid as i32, 0) == 0 };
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