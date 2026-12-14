//! Push-to-talk dictation that reuses the operator's existing STT stack.
//!
//! Design (evidence-led, no parallel STT):
//!   record  -> `pw-record --rate 16000 --channels 1 --format s16 <file.wav>`
//!              Runs until the user presses stop (NO duration cap here; voxtype's
//!              60s limit applies only to its own hotkey flow, not file transcribe).
//!   stop    -> SIGINT pw-record so it finalizes the WAV header, then
//!              `voxtype transcribe <file.wav>` which uses the configured engine
//!              selected in the local voxtype configuration.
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
    /// delete it — enrollment reads the path after this returns.
    pub fn stop_keep(mut self) -> PathBuf {
        self.kill_and_reap();
        self.finalized = true;
        self.keep_file = true;
        self.path.clone()
    }

    #[cfg(test)]
    pub fn from_child_for_test(child: Child) -> Self {
        Self {
            child,
            path: std::env::temp_dir().join("spark-dictation-test-unused.wav"),
            started: Instant::now(),
            finalized: false,
            keep_file: false,
        }
    }

    /// Explicitly discard an active recording (used by the Cancel button).
    pub fn discard(mut self) {
        self.kill_and_reap();
        let _ = std::fs::remove_file(&self.path);
        self.finalized = true;
    }

    fn kill_and_reap(&mut self) {
        let signaled = interrupt_if_running(&mut self.child);
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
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

/// SIGINT a recorder that is still running. A child that has already exited
/// must not be signaled: its PID can belong to another process by then.
fn interrupt_if_running(child: &mut Child) -> bool {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return false;
    }
    let pid = child.id();
    Command::new("kill")
        .arg("-INT")
        .arg(pid.to_string())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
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

pub(crate) fn recordings_dir() -> Result<PathBuf, SttError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let base = dirs::data_dir().ok_or_else(|| SttError::Io("no private data directory".into()))?
        .join("spark").join("dictation");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&base)
        .map_err(|e| SttError::Io(e.to_string()))?;
    let meta = base.symlink_metadata().map_err(|e| SttError::Io(e.to_string()))?;
    if !meta.is_dir() { return Err(SttError::Io("invalid recording directory".into())); }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| SttError::Io(e.to_string()))?;
    }
    Ok(base)
}

/// Delete recordings left behind by a crash or a forced quit. Each recording
/// is normally removed as soon as it is transcribed, so anything older than an
/// hour is an orphan holding private audio.
pub fn sweep_stale_recordings() -> usize {
    let Ok(dir) = recordings_dir() else { return 0 };
    sweep_dir(&dir, std::time::Duration::from_secs(3600))
}

fn sweep_dir(dir: &std::path::Path, older_than: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("spark-") && name.ends_with(".wav")) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= older_than);
        if meta.is_file() && old && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

// Linux binds PDEATHSIG to the spawning thread. Transient pool workers may
// retire mid-recording; one persistent launcher owns all recorder spawns.
fn spawn_recorder(mut cmd: Command) -> std::io::Result<Child> {
    use std::os::unix::process::CommandExt;
    use std::sync::{mpsc, OnceLock};
    type Request = (Command, mpsc::Sender<std::io::Result<Child>>);
    static LAUNCH: OnceLock<mpsc::Sender<Request>> = OnceLock::new();
    let launcher = LAUNCH.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Request>();
        std::thread::spawn(move || {
            for (mut command, reply) in rx {
                if let Err(mpsc::SendError(Ok(mut child))) = reply.send(command.spawn()) {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        });
        tx
    });
    let parent = std::process::id();
    // SAFETY: child-only Linux syscalls between fork and exec. No allocations.
    unsafe {
        cmd.pre_exec(move || {
            libc::umask(0o077);
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let (tx, rx) = mpsc::channel();
    launcher.send((cmd, tx)).map_err(|_| std::io::Error::other("recorder launcher stopped"))?;
    rx.recv().map_err(|_| std::io::Error::other("recorder launch interrupted"))?
}

/// Start recording to a fresh WAV file. Returns the file path.
pub fn start() -> Result<Recording, SttError> {
    let path = recordings_dir()?.join(format!("spark-{}.wav", uuid::Uuid::new_v4()));
    let mut cmd = Command::new("pw-record");
    cmd
        .arg("--rate")
        .arg("16000")
        .arg("--channels")
        .arg("1")
        .arg("--format")
        .arg("s16")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = spawn_recorder(cmd).map_err(|e| SttError::Recorder(format!("pw-record: {e}")))?;
    let mut rec = Recording { child, path, started: Instant::now(), finalized: false, keep_file: false };
    std::thread::sleep(std::time::Duration::from_millis(80));
    if let Some(status) = rec.child.try_wait().map_err(|e| SttError::Recorder(e.to_string()))? {
        return Err(SttError::Recorder(format!("pw-record stopped during startup ({status}); check the input device")));
    }
    Ok(rec)
}

/// Stop the recorder, finalize the WAV, and transcribe with voxtype.
/// Returns (transcript, duration_secs).
pub async fn stop_and_transcribe(mut rec: Recording) -> Result<(String, f64), SttError> {
    let duration = rec.started.elapsed().as_secs_f64();
    // SIGINT lets pw-record finalize the WAV header cleanly (SIGKILL would corrupt it).
    // Skip the signal when the child has already exited so a reused PID is not hit.
    let _ = interrupt_if_running(&mut rec.child);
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
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;

    if !rec.path.exists() {
        return Err(SttError::Io("recording file missing".into()));
    }
    let transcript = transcribe_file(&rec.path).await?;
    Ok((transcript, duration))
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
    parse_voxtype(std::str::from_utf8(&out.stdout).map_err(|_| SttError::Transcribe("invalid transcript encoding".into()))?)
}

// Even in quiet mode voxtype 1.3.2 writes diagnostics to stdout. Consume
// only the protocol preamble, never filter lines inside a real transcript.
fn parse_voxtype(stdout: &str) -> Result<String, SttError> {
    let mut lines = stdout.lines().peekable();
    let bad = || SttError::Transcribe("unexpected voxtype output; check the installed version".into());
    for prefix in ["Loading audio file:", "Audio format:", "Processing "] {
        if !lines.next().is_some_and(|s| s.starts_with(prefix)) { return Err(bad()); }
    }
    if lines.peek().is_some_and(|s| s.starts_with("VAD backend: ")) { lines.next(); }
    if lines.peek().is_some_and(|s| s.starts_with("VAD: ")) { lines.next(); }
    match lines.next() {
        None => Ok(String::new()),
        Some("No speech detected, skipping transcription.") if lines.next().is_none() => Ok(String::new()),
        Some("") => Ok(lines.collect::<Vec<_>>().join("\n").trim().to_owned()),
        _ => Err(bad()),
    }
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

/// Run voxtype and remove the plaintext audio on both success and spawn failure.
async fn transcribe_and_cleanup(bin: &std::path::Path, wav: &std::path::Path) -> Result<std::process::Output, SttError> {
    struct Cleanup<'a>(&'a std::path::Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) { let _ = std::fs::remove_file(self.0); }
    }
    let _cleanup = Cleanup(wav);
    let result = tokio::time::timeout(std::time::Duration::from_secs(300), tokio::process::Command::new(bin)
        .kill_on_drop(true)
        .arg("-q")
        .arg("transcribe")
        .arg(wav)
        .stdin(Stdio::null())
        .output()).await.map_err(|_| SttError::Transcribe("voxtype timed out after 5 minutes".into()))?;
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
    Command::new(voxtype_bin())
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
    fn voxtype_protocol_keeps_only_the_transcript() {
        let prefix = "Loading audio file: sample.wav\nAudio format: 16000 Hz\nProcessing 32000 samples (2.00s)...\n";
        let header = format!("{prefix}VAD backend: Energy\nVAD: 1.08s speech (44.3% of audio)\n");
        for end in ["", "\n", "No speech detected, skipping transcription.\n"] {
            assert_eq!(parse_voxtype(&format!("{header}{end}")).unwrap(), "");
        }
        for start in [prefix, &header] {
            assert_eq!(parse_voxtype(&format!("{start}\nFront, center.\nVAD: a real note\n")).unwrap(), "Front, center.\nVAD: a real note");
        }
        assert!(parse_voxtype("unrecognized diagnostics").is_err());
        assert!(parse_voxtype(&format!("{header}unexpected diagnostic")).is_err());
    }

    #[test]
    fn recorder_survives_transient_caller_thread_but_reaps_on_drop() {
        let child = std::thread::spawn(|| {
            let mut cmd = Command::new("sleep");
            cmd.arg("5");
            spawn_recorder(cmd).unwrap()
        }).join().unwrap();
        let mut rec = Recording::from_child_for_test(child);
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(rec.child.try_wait().unwrap().is_none());
        rec.kill_and_reap();
        assert!(rec.child.try_wait().unwrap().is_some());
    }

    #[tokio::test]
    #[ignore = "requires SPARK_TEST_FIXTURES with synthetic.wav and silence.wav, and host voxtype"]
    async fn host_fixture_transcription() {
        let dir = tempfile::tempdir().unwrap();
        let source = PathBuf::from(std::env::var_os("SPARK_TEST_FIXTURES").unwrap());
        for name in ["silence.wav", "synthetic.wav"] {
            let path = dir.path().join(name);
            std::fs::copy(source.join(name), &path).unwrap();
            let text = transcribe_file(&path).await.unwrap();
            assert!(!path.exists());
            if name == "silence.wav" { assert!(text.is_empty()); }
            else { assert_eq!(text.chars().filter(char::is_ascii_alphabetic).collect::<String>().to_lowercase(), "frontcenter"); }
        }
    }

    #[test]
    fn interrupt_skips_a_child_that_has_already_exited() {
        let mut child = std::process::Command::new("true").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let _ = child.wait();
        assert!(!interrupt_if_running(&mut child), "a reaped recorder must not be signaled");
    }

    #[test]
    fn interrupt_signals_a_live_child() {
        let mut child = std::process::Command::new("sleep").arg("30").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        assert!(interrupt_if_running(&mut child));
        let _ = child.wait();
    }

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
    #[test]
    fn stale_recordings_are_swept_and_others_kept() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("spark-abc.wav");
        let other = dir.path().join("notes.txt");
        std::fs::write(&wav, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        assert_eq!(sweep_dir(dir.path(), std::time::Duration::from_secs(3600)), 0, "fresh files stay");
        assert_eq!(sweep_dir(dir.path(), std::time::Duration::ZERO), 1);
        assert!(!wav.exists());
        assert!(other.exists());
    }

}