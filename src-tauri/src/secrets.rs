//! Secret Service adapter. No new API keys are persisted in SQLite.
use crate::models::Provider;
use sha2::{Digest, Sha256};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn attributes(id: &str, kind: &str, endpoint: &str, slot: &str) -> Vec<String> {
    let hash = hex::encode(Sha256::digest(format!("{kind}\n{endpoint}").as_bytes()));
    vec!["application".into(), "spark".into(), "slot".into(), slot.into(),
        "provider".into(), id.into(), "endpoint".into(), hash]
}

async fn invoke(args: Vec<String>, secret: Option<&str>) -> Result<String, String> {
    let mut child = tokio::process::Command::new("secret-tool")
        .args(args)
        .stdin(if secret.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true)
        .spawn().map_err(|_| "Secret Service unavailable: install secret-tool and unlock the keyring".to_string())?;
    let task = async {
        if let Some(value) = secret {
            let mut stdin = child.stdin.take().ok_or("Secret Service stdin unavailable")?;
            stdin.write_all(value.as_bytes()).await.map_err(|_| "Secret Service write failed")?;
        }
        let mut output = Vec::new();
        let stdout = child.stdout.take().ok_or("Secret Service stdout unavailable")?;
        stdout.take(8193).read_to_end(&mut output).await.map_err(|_| "Secret Service read failed")?;
        if output.len() > 8192 { return Err("Secret Service response exceeds limit"); }
        if !child.wait().await.map_err(|_| "Secret Service process failed")?.success() {
            return Err("Secret Service operation failed (unavailable, locked, or item missing)");
        }
        String::from_utf8(output).map_err(|_| "invalid Secret Service response")
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), task).await
        .map_err(|_| "Secret Service timed out".to_string())?.map_err(str::to_owned)
}

pub fn validate_key(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
        Err("invalid API key".into())
    } else { Ok(()) }
}

async fn lookup(p: &Provider, slot: &str) -> Result<String, String> {
    let mut args = vec!["lookup".into()];
    args.extend(attributes(&p.id, &p.kind, &p.base_url, slot));
    let value = invoke(args, None).await?.trim_end_matches(&['\n', '\r'][..]).to_owned();
    validate_key(&value)?;
    Ok(value)
}

pub async fn store(p: &Provider, slot: &str, key: &str) -> Result<(), String> {
    validate_key(key)?;
    let mut args = vec!["store".into(), "--label=Spark provider credential".into()];
    args.extend(attributes(&p.id, &p.kind, &p.base_url, slot));
    invoke(args, Some(key)).await?;
    if lookup(p, slot).await? != key {
        return Err("stored credential could not be verified".into());
    }
    Ok(())
}

pub async fn clear(id: &str, kind: &str, endpoint: &str, slot: &str) -> Result<(), String> {
    let mut args = vec!["clear".into()];
    args.extend(attributes(id, kind, endpoint, slot));
    invoke(args, None).await.map(|_| ())
}

pub async fn resolve(p: &mut Provider) -> Result<(), String> {
    if let Some(slot) = p.secret_slot.clone() {
        p.api_key = Some(lookup(p, &slot).await?);
    } else if p.api_key.is_some() {
        return Err("Legacy key is not eligible for inference. Save this provider in Settings to migrate it to Secret Service.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attributes_bind_endpoint_kind_and_slot() {
        let a=attributes("p","openai_compat","https://one.test","s");
        assert_ne!(a,attributes("p","openai_compat","https://two.test","s"));
        assert_ne!(a,attributes("p","ollama","https://one.test","s"));
        assert_ne!(a,attributes("p","openai_compat","https://one.test","other"));
        assert!(validate_key("abc").is_ok());
        assert!(validate_key("abc\nxyz").is_err());
    }
}
