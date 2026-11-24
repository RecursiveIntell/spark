//! One-shot local keyword capture. The microphone is shared with the manual
//! dictation lease. No energy-only trigger, no arbitrary enrollment writes,
//! no retained ambient audio, no runtime model download.
use crate::commands::AppState;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{oneshot, watch};

const WORKER: &str = include_str!("wake_worker.py");

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub enum WakeWordState {
    #[default]
    Idle,
    Starting,
    Listening,
    Recording,
    Transcribing,
    Stopping,
    Error,
}

#[derive(Clone, Default)]
pub struct WakeWordManager(Arc<Mutex<Inner>>);
#[derive(Default)]
struct Inner {
    state: WakeWordState,
    active: Option<(String, watch::Sender<bool>)>,
    last_error: Option<String>,
    model_sha256: Option<String>,
}

#[derive(serde::Serialize)]
pub struct WakeWordStatus {
    pub state: String,
    pub active: bool,
    pub model_path: Option<PathBuf>,
    pub model_present: bool,
    pub model_sha256: Option<String>,
    pub last_error: Option<String>,
}

fn model_path() -> Option<PathBuf> {
    dirs::data_dir().map(|p| p.join("spark/wakeword/hey_spark.onnx"))
}

fn verified_model() -> Result<(PathBuf, String), String> {
    let path = model_path().ok_or("user data directory unavailable")?;
    let meta = std::fs::symlink_metadata(&path).map_err(|_| format!("Install a verified Hey Spark ONNX keyword model at {}",path.display()))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 64*1024*1024 {
        return Err("keyword model must be a regular ONNX file no larger than 64 MiB".into());
    }
    let bytes=std::fs::read(&path).map_err(|e| e.to_string())?;
    Ok((path,hex::encode(Sha256::digest(&bytes))))
}

struct TempWav(PathBuf);
impl Drop for TempWav {
    fn drop(&mut self) { let _=std::fs::remove_file(&self.0); }
}

impl WakeWordManager {
    pub fn busy(&self) -> bool {
        self.0.lock().map(|s| s.active.is_some()).unwrap_or(true)
    }

    pub fn status(&self) -> WakeWordStatus {
        let path=model_path();
        let model_present=path.as_ref().and_then(|p| std::fs::symlink_metadata(p).ok()).is_some_and(|m| m.is_file() && m.len()>0);
        match self.0.lock() {
            Ok(s) => WakeWordStatus { state:format!("{:?}",s.state),active:s.active.is_some(),model_path:path,model_present,model_sha256:s.model_sha256.clone(),last_error:s.last_error.clone() },
            Err(_) => WakeWordStatus { state:"Error".into(),active:true,model_path:path,model_present,model_sha256:None,last_error:Some("wake manager lock poisoned".into()) },
        }
    }

    fn update(&self, app: &AppHandle, id: &str, state: WakeWordState) {
        if let Ok(mut inner)=self.0.lock() {
            if inner.active.as_ref().is_some_and(|(active,_)| active==id) && inner.state!=WakeWordState::Stopping {
                inner.state=state;
            }
        }
        let _=app.emit("spark://wake-word-state",self.status());
    }

    pub fn stop(&self) -> Result<String,String> {
        let mut s=self.0.lock().map_err(|_| "wake manager lock poisoned")?;
        if let Some((_,tx))=&s.active {
            let _=tx.send(true);
            s.state=WakeWordState::Stopping;
            Ok("Stopping wake listener; microphone lease remains held until cleanup".into())
        } else { Ok("Wake listener is idle".into()) }
    }

    pub async fn start(app: AppHandle, manager: WakeWordManager) -> Result<String,String> {
        let (model,hash)=verified_model()?;
        let wav=TempWav(crate::stt::reserve_wav().map_err(|e| e.to_string())?);
        let id=uuid::Uuid::new_v4().to_string();
        let (cancel_tx,cancel_rx)=watch::channel(false);
        {
            let state=app.state::<AppState>();
            let quit=state.quit_request.lock().map_err(|_| "quit lock poisoned")?;
            if quit.is_some() { return Err("quit in progress".into()); }
            let recording=state.recording.lock().map_err(|_| "recording lock poisoned")?;
            if recording.is_some() || state.dictation_transcribing.load(std::sync::atomic::Ordering::Acquire) {
                return Err("dictation already active".into());
            }
            let mut inner=manager.0.lock().map_err(|_| "wake manager lock poisoned")?;
            if inner.active.is_some() { return Err("wake listener already active".into()); }
            inner.active=Some((id.clone(),cancel_tx));
            inner.state=WakeWordState::Starting;
            inner.last_error=None;
            inner.model_sha256=Some(hash);
        }
        let (ready_tx,ready_rx)=oneshot::channel();
        let mgr=manager.clone();
        let expected_id=id.clone();
        tauri::async_runtime::spawn(async move {
            let result=run_session(&app,&mgr,&id,model,wav,cancel_rx,ready_tx).await;
            if let Ok(mut inner)=mgr.0.lock() {
                if inner.active.as_ref().is_some_and(|(active,_)| active==&id) {
                    inner.active=None;
                    inner.state=if result.is_ok() { WakeWordState::Idle } else { WakeWordState::Error };
                    inner.last_error=result.err();
                }
            }
            let _=app.emit("spark://wake-word-state",mgr.status());
        });
        match tokio::time::timeout(Duration::from_secs(35),ready_rx).await {
            Ok(Ok(())) => Ok("Listening for Hey Spark (one capture, up to 10 minutes)".into()),
            _ => {
                let error=manager.status().last_error.unwrap_or_else(|| "Keyword worker failed to become ready; check installed model and dependencies".into());
                if let Ok(inner)=manager.0.lock() {
                    if let Some((active, sender))=&inner.active {
                        if active==&expected_id { let _=sender.send(true); }
                    }
                }
                Err(error)
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct WorkerEvent {
    event: String,
    message: Option<String>,
    duration_secs: Option<f64>,
}

async fn run_session(app:&AppHandle,mgr:&WakeWordManager,id:&str,model:PathBuf,wav:TempWav,
    mut cancel:watch::Receiver<bool>,ready:oneshot::Sender<()>) -> Result<(),String> {
    use std::process::Stdio;
    let python=std::env::var_os("SPARK_WAKE_PYTHON").unwrap_or_else(|| "python3".into());
    let mut command=tokio::process::Command::new(python);
    command.arg("-u").arg("-c").arg(WORKER).arg(model).arg(&wav.0)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    crate::stt::kill_child_on_parent_exit(&mut command);
    let mut child=command.spawn().map_err(|e| format!("cannot launch local keyword worker: {e}"))?;
    let stdout=child.stdout.take().ok_or("keyword worker stdout unavailable")?;
    let mut lines=BufReader::new(stdout).lines();
    let mut ready=Some(ready);
    let mut recording=false;
    let capture:Result<Option<f64>,String>=tokio::time::timeout(Duration::from_secs(700),async {
        loop {
            let line=tokio::select! {
                _=cancel.changed()=>return Ok(None),
                line=lines.next_line()=>line.map_err(|e| e.to_string())?,
            };
            let Some(line)=line else { return Err("keyword worker exited without a terminal event".into()); };
            if line.len()>2048 { return Err("keyword worker response too large".into()); }
            let event:WorkerEvent=serde_json::from_str(&line).map_err(|_| "invalid keyword worker protocol")?;
            match event.event.as_str() {
                "ready" if ready.is_some() && !recording => {
                    mgr.update(app,id,WakeWordState::Listening);
                    if let Some(tx)=ready.take() { let _=tx.send(()); }
                }
                "recording" if ready.is_none() && !recording => {
                    recording=true;
                    mgr.update(app,id,WakeWordState::Recording);
                }
                "captured" if recording => {
                    let duration=event.duration_secs.filter(|d| d.is_finite() && *d>0.0 && *d<=60.1).ok_or("invalid capture duration")?;
                    return Ok(Some(duration));
                }
                "timeout" if ready.is_none() && !recording => return Ok(None),
                "no_speech" if recording => return Ok(None),
                "error"=>return Err(event.message.unwrap_or_else(|| "keyword worker failed".into())),
                _=>return Err("invalid keyword worker event sequence".into()),
            }
        }
    }).await.unwrap_or_else(|_| Err("keyword worker deadline exceeded".into()));
    // Do not start transcription or release the lease until the microphone
    // process exits. A terminal event precedes final Python stream cleanup.
    if matches!(capture,Ok(Some(_))) {
        match tokio::time::timeout(Duration::from_secs(5),child.wait()).await {
            Ok(Ok(status)) if status.success()=>{},
            _=>{ let _=child.kill().await; return Err("keyword worker did not exit cleanly".into()); }
        }
    } else { let _=child.kill().await; }
    let Some(duration)=capture? else { return Ok(()); };
    if *cancel.borrow() { return Ok(()); }
    mgr.update(app,id,WakeWordState::Transcribing);
    let transcript=tokio::select! {
        _=cancel.changed()=>return Ok(()),
        text=crate::stt::transcribe_wav(&wav.0)=>text.map_err(|e| e.to_string())?,
    };
    if *cancel.borrow() || transcript.trim().is_empty() { return Ok(()); }
    let state=app.state::<AppState>();
    state.db.record_dictation(id,"wake-word",&transcript,duration).map_err(|e| e.to_string())?;
    let idea=state.db.create_idea_with_dictation(Some("inbox"),"",&transcript,&[],"wake-word","wake-word",&[id.to_owned()]).map_err(|e|e.to_string())?;
    let _=app.emit("spark://captured",serde_json::json!({"idea_id":idea.id,"summarize":false,"show":false}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_is_not_listening() {
        let mgr=WakeWordManager::default();
        assert!(!mgr.busy());
        assert_eq!(mgr.status().state,"Idle");
        assert!(mgr.stop().is_ok());
    }
}
