//! Dictation over the Tailscale web bridge.
//!
//! The phone records audio in the browser and uploads a WAV. The PC validates
//! it, writes it into the same owner-only recordings directory the desktop
//! uses, and transcribes it with the same local transcriber (`transcribe_file`).
//! That function deletes the audio on every path, including timeouts and spawn
//! failures, so the plaintext is never left behind.
//!
//! Audio is much larger than notes, so this route has its own cap, set by
//! `MAX_AUDIO_BYTES`. The global 256 KiB body cap still applies to every other
//! route; this route opts in only to its own limit.

use crate::stt::{self, SttError};
use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::json;

/// 16 kHz mono 16-bit PCM is 32 000 bytes per second. This cap allows about
/// ten minutes of speech, which bounds disk use and transcription time.
pub const MAX_AUDIO_BYTES: usize = 20 * 1024 * 1024;

/// Minimum plausible WAV: a 44-byte RIFF header. Anything smaller is refused
/// before it touches disk.
const MIN_WAV_BYTES: usize = 44;

/// Check the RIFF/WAVE header. The transcriber should never see arbitrary
/// bytes uploaded from a client.
pub fn is_wav(bytes: &[u8]) -> bool {
    bytes.len() >= MIN_WAV_BYTES && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

async fn transcribe(req: Request) -> Response {
    let bytes: Bytes = match axum::body::to_bytes(req.into_body(), MAX_AUDIO_BYTES).await {
        Ok(b) => b,
        Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE, "audio is too large"),
    };
    if !is_wav(&bytes) {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "upload must be a WAV file");
    }
    let dir = match stt::recordings_dir() {
        Ok(d) => d,
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "recording directory unavailable"),
    };
    let path = dir.join(format!("bridge-{}.wav", uuid::Uuid::new_v4()));
    if std::fs::write(&path, &bytes).is_err() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "could not store audio");
    }
    // transcribe_file removes `path` on every outcome.
    match stt::transcribe_file(&path).await {
        Ok(text) => Json(json!({ "text": text })).into_response(),
        Err(SttError::Transcriber(_)) | Err(SttError::Transcribe(_)) => {
            error(StatusCode::BAD_GATEWAY, "transcription failed")
        }
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "transcription unavailable"),
    }
}

/// Mounted behind device auth. The body is read as raw bytes, not JSON.
pub fn dictation_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new().route(
        "/api/dictation",
        post(|req: Request<Body>| transcribe(req)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_header(len: usize) -> Vec<u8> {
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&((len - 8) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.resize(len, 0);
        v
    }

    #[test]
    fn accepts_a_riff_wave_file() {
        assert!(is_wav(&wav_header(1000)));
    }

    #[test]
    fn refuses_non_wav_and_truncated_input() {
        assert!(!is_wav(b"not audio at all, just text padded out to be long enough......"));
        assert!(!is_wav(&wav_header(20)), "shorter than a WAV header");
        let mut bad = wav_header(100);
        bad[8..12].copy_from_slice(b"AVI ");
        assert!(!is_wav(&bad), "RIFF but not WAVE");
    }

    #[test]
    fn cap_fits_about_ten_minutes_of_16khz_speech() {
        let seconds = MAX_AUDIO_BYTES / 32_000;
        assert!((590..=660).contains(&seconds), "cap allows {seconds}s");
    }
}
