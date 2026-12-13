//! Enrolled-voice template. This is a spectral fingerprint of the operator's
//! own samples, not a neural keyword model and not proof of the phrase text.
//!
//! A trigger requires the live window's band energies to match the enrolled
//! mean. Any-speech energy detection is not accepted as a phrase match.
use serde::{Deserialize, Serialize};

pub const BANDS_HZ: &[f32] = &[300.0, 450.0, 700.0, 1000.0, 1400.0, 2000.0, 2800.0, 3600.0];
pub const TEMPLATE_RATE: u32 = 16_000;
pub const DEFAULT_MATCH_THRESHOLD: f32 = 0.84;
const WINDOW_SECS: f32 = 0.8;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoiceTemplate {
    pub wake_word: String,
    pub sample_rate: u32,
    pub bands_hz: Vec<f32>,
    pub mean: Vec<f32>,
    pub match_threshold: f32,
}

impl VoiceTemplate {
    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| format!("create model dir: {e}"))?;
            }
        }
        let body = serde_json::to_string(self).map_err(|e| format!("encode template: {e}"))?;
        let mut bytes = b"rpw2\n".to_vec();
        bytes.extend(body.into_bytes());
        bytes.push(b'\n');
        std::fs::write(path, bytes).map_err(|e| format!("write model: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read model: {e}"))?;
        let text = std::str::from_utf8(&bytes).map_err(|_| "model is not utf-8".to_string())?;
        let json = text.strip_prefix("rpw2\n").ok_or("not an rpw2 voice template")?;
        let template: Self = serde_json::from_str(json.trim()).map_err(|e| format!("template json: {e}"))?;
        if !template.is_usable() {
            return Err("template failed sanity checks".into());
        }
        Ok(template)
    }

    pub fn is_usable(&self) -> bool {
        self.sample_rate == TEMPLATE_RATE
            && self.bands_hz.len() == BANDS_HZ.len()
            && self.mean.len() == self.bands_hz.len()
            && self.mean.iter().all(|v| v.is_finite())
            && (0.5..=0.99).contains(&self.match_threshold)
            && l2(&self.mean) > 0.9
    }
}

/// True only for a parsed rpw2 template. Size-only files and the old rpw1
/// concatenation are not detectors and must not arm the listener.
#[cfg(test)]
pub fn model_file_is_real(path: &std::path::Path) -> bool {
    VoiceTemplate::load(path).is_ok()
}

pub fn enroll_from_wavs(wake_word: &str, sample_paths: &[std::path::PathBuf]) -> Result<VoiceTemplate, String> {
    if sample_paths.len() < 3 {
        return Err("need at least 3 voice samples to enroll".into());
    }
    let mut prints = Vec::with_capacity(sample_paths.len());
    for path in sample_paths {
        let (pcm, rate) = read_wav_mono(path)?;
        if pcm.len() < (TEMPLATE_RATE / 2) as usize {
            return Err(format!("sample {} is shorter than 0.5s", path.display()));
        }
        let window = loudest_window(&pcm, rate, WINDOW_SECS);
        let fp = fingerprint(&window, rate);
        if l2(&fp) < 1e-3 {
            return Err(format!("sample {} has no voiced energy", path.display()));
        }
        prints.push(fp);
    }
    let mean = normalize(&average(&prints));
    Ok(VoiceTemplate {
        wake_word: wake_word.to_string(),
        sample_rate: TEMPLATE_RATE,
        bands_hz: BANDS_HZ.to_vec(),
        mean,
        match_threshold: DEFAULT_MATCH_THRESHOLD,
    })
}

pub fn read_wav_mono(path: &std::path::Path) -> Result<(Vec<f32>, u32), String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    if channels == 0 || spec.sample_rate == 0 {
        return Err(format!("{} has an empty wav spec", path.display()));
    }
    let mut mono = Vec::new();
    match spec.sample_format {
        hound::SampleFormat::Int => {
            let scale = (1i64 << (spec.bits_per_sample.saturating_sub(1).max(1))) as f32;
            for (idx, sample) in reader.samples::<i32>().enumerate() {
                let sample = sample.map_err(|e| format!("read {}: {e}", path.display()))?;
                if idx.is_multiple_of(channels) {
                    mono.push(sample as f32 / scale);
                }
            }
        }
        hound::SampleFormat::Float => {
            for (idx, sample) in reader.samples::<f32>().enumerate() {
                let sample = sample.map_err(|e| format!("read {}: {e}", path.display()))?;
                if idx.is_multiple_of(channels) {
                    mono.push(sample);
                }
            }
        }
    }
    let pcm = resample_linear(&mono, spec.sample_rate, TEMPLATE_RATE);
    Ok((pcm, TEMPLATE_RATE))
}

pub fn write_wav_mono_16k(path: &std::path::Path, samples: &[f32]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: TEMPLATE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600)
        .open(path).map_err(|e| format!("create wav: {e}"))?;
    let mut writer = hound::WavWriter::new(std::io::BufWriter::new(file), spec).map_err(|e| format!("create wav: {e}"))?;
    for sample in samples {
        let clipped = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        writer.write_sample(clipped).map_err(|e| format!("write wav: {e}"))?;
    }
    writer.finalize().map_err(|e| format!("finalize wav: {e}"))
}

pub fn resample_linear(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if input.is_empty() || from == 0 || to == 0 || from == to {
        return input.to_vec();
    }
    let out_len = ((input.len() as f64) * f64::from(to) / f64::from(from)).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src = (i as f64) * f64::from(from) / f64::from(to);
        let index = src.floor() as usize;
        let frac = (src - index as f64) as f32;
        let a = input.get(index).copied().unwrap_or(0.0);
        let b = input.get(index.saturating_add(1)).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

pub fn fingerprint(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    if samples.is_empty() || sample_rate == 0 {
        return vec![0.0; BANDS_HZ.len()];
    }
    let powers: Vec<f32> = BANDS_HZ
        .iter()
        .map(|freq| goertzel_power(samples, sample_rate as f32, *freq).max(0.0).ln_1p())
        .collect();
    normalize(&powers)
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let denom = l2(a) * l2(b);
    if denom < 1e-8 { 0.0 } else { (dot / denom).clamp(-1.0, 1.0) }
}

pub fn tail(samples: &[f32], sample_rate: u32, secs: f32) -> Vec<f32> {
    if sample_rate == 0 || samples.is_empty() {
        return Vec::new();
    }
    let n = ((secs.max(0.05) * sample_rate as f32) as usize).clamp(1, samples.len());
    samples[samples.len() - n..].to_vec()
}

fn loudest_window(samples: &[f32], sample_rate: u32, secs: f32) -> Vec<f32> {
    let win = ((secs * sample_rate as f32) as usize).clamp(1, samples.len().max(1));
    if samples.len() <= win {
        return samples.to_vec();
    }
    let hop = (sample_rate as usize / 10).max(1);
    let mut best_at = 0usize;
    let mut best = f32::MIN;
    let mut start = 0usize;
    while start + win <= samples.len() {
        let energy = rms(&samples[start..start + win]);
        if energy > best {
            best = energy;
            best_at = start;
        }
        start += hop;
    }
    samples[best_at..best_at + win].to_vec()
}

pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples.iter().map(|s| s * s).sum();
    (sum / samples.len() as f32).sqrt()
}

fn goertzel_power(samples: &[f32], sample_rate: f32, freq: f32) -> f32 {
    let n = samples.len();
    if n == 0 || sample_rate <= 0.0 {
        return 0.0;
    }
    let k = (0.5 + (n as f32 * freq / sample_rate)).floor();
    let w = 2.0 * std::f32::consts::PI * k / n as f32;
    let coeff = 2.0 * w.cos();
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    for sample in samples {
        let s0 = sample + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2) / n as f32
}

fn average(rows: &[Vec<f32>]) -> Vec<f32> {
    let n = rows.first().map(|r| r.len()).unwrap_or(0);
    let mut acc = vec![0.0f32; n];
    for row in rows {
        for (slot, value) in acc.iter_mut().zip(row) {
            *slot += *value;
        }
    }
    let scale = rows.len().max(1) as f32;
    for value in &mut acc {
        *value /= scale;
    }
    acc
}

fn normalize(v: &[f32]) -> Vec<f32> {
    let norm = l2(v);
    if norm < 1e-8 {
        return v.to_vec();
    }
    v.iter().map(|x| x / norm).collect()
}

fn l2(v: &[f32]) -> f32 {
    v.iter().map(|x| x * x).sum::<f32>().sqrt()
}

/// Harmonic stack used by unit tests as a stand-in for a short voiced syllable.
#[cfg(test)]
pub fn synthetic_voice(sample_rate: u32, secs: f32, f0: f32) -> Vec<f32> {
    let n = (secs * sample_rate as f32) as usize;
    (0..n)
        .map(|i| {
            let t = i as f32 / sample_rate as f32;
            let env = (std::f32::consts::PI * (i as f32 / n as f32)).sin();
            env * (0.6 * (2.0 * std::f32::consts::PI * f0 * t).sin()
                + 0.3 * (2.0 * std::f32::consts::PI * f0 * 2.0 * t).sin()
                + 0.15 * (2.0 * std::f32::consts::PI * f0 * 3.0 * t).sin())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_phrase(dir: &std::path::Path, name: &str, f0: f32) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut pcm = vec![0.0f32; (TEMPLATE_RATE / 2) as usize];
        pcm.extend(synthetic_voice(TEMPLATE_RATE, 0.9, f0));
        pcm.extend(vec![0.0f32; (TEMPLATE_RATE / 2) as usize]);
        write_wav_mono_16k(&path, &pcm).unwrap();
        path
    }

    #[test]
    fn same_phrase_matches_and_a_tone_does_not() {
        let voice = synthetic_voice(TEMPLATE_RATE, 0.9, 180.0);
        let tone: Vec<f32> = (0..voice.len())
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / TEMPLATE_RATE as f32).sin())
            .collect();
        let voice_fp = fingerprint(&voice, TEMPLATE_RATE);
        let tone_fp = fingerprint(&tone, TEMPLATE_RATE);
        assert!(cosine(&voice_fp, &voice_fp) > 0.99);
        assert!(
            cosine(&voice_fp, &tone_fp) < DEFAULT_MATCH_THRESHOLD,
            "a pure tone must not pass as the enrolled voice"
        );
    }

    #[test]
    fn enroll_roundtrip_rejects_stub_and_raw_blob() {
        let dir = tempfile::tempdir().unwrap();
        let samples = vec![
            write_phrase(dir.path(), "a.wav", 170.0),
            write_phrase(dir.path(), "b.wav", 175.0),
            write_phrase(dir.path(), "c.wav", 168.0),
        ];
        let template = enroll_from_wavs("Hey Spark", &samples).unwrap();
        let model = dir.path().join("hey_spark.rpw");
        template.save(&model).unwrap();
        assert!(model_file_is_real(&model));
        let loaded = VoiceTemplate::load(&model).unwrap();
        assert!(cosine(&template.mean, &loaded.mean) > 0.99);

        let stub = dir.path().join("stub.rpw");
        std::fs::write(&stub, b"wakeword:hey_spark:samples:5").unwrap();
        assert!(!model_file_is_real(&stub));
        let blob = dir.path().join("blob.rpw");
        std::fs::write(&blob, vec![0xAB_u8; 40_000]).unwrap();
        assert!(!model_file_is_real(&blob), "a size-only blob is not an enrolled template");
        let legacy = dir.path().join("legacy.rpw");
        let mut legacy_bytes = b"rpw1:hey_spark\n".to_vec();
        legacy_bytes.extend(vec![0u8; 40_000]);
        std::fs::write(&legacy, legacy_bytes).unwrap();
        assert!(!model_file_is_real(&legacy));
    }

    #[cfg(unix)]
    #[test]
    fn save_does_not_chmod_the_parent_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let samples = vec![
            write_phrase(dir.path(), "a.wav", 170.0),
            write_phrase(dir.path(), "b.wav", 175.0),
            write_phrase(dir.path(), "c.wav", 168.0),
        ];
        let template = enroll_from_wavs("Hey Spark", &samples).unwrap();
        let model = dir.path().join("hey_spark.rpw");
        template.save(&model).unwrap();
        let parent_mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&model).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o755, "saving a template must not tighten the parent directory");
        assert_eq!(file_mode, 0o600);
    }

    #[test]
    fn enroll_rejects_silence() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for name in ["a.wav", "b.wav", "c.wav"] {
            let path = dir.path().join(name);
            write_wav_mono_16k(&path, &vec![0.0; TEMPLATE_RATE as usize]).unwrap();
            paths.push(path);
        }
        assert!(enroll_from_wavs("Hey Spark", &paths).is_err());
    }
}
