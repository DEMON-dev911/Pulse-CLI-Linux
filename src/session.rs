//! JSONL persistence for resumable Pulse conversations.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::api::Message;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub cwd: PathBuf,
    pub timestamp_ms: u128,
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: PathBuf,
    pub timestamp_ms: u128,
}

pub fn sessions_dir() -> Option<PathBuf> {
    crate::config::config_dir().map(|dir| dir.join("sessions"))
}

pub fn new_session_id() -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!(
        "{timestamp}-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    )
}

pub fn append_snapshot(
    session_id: &str,
    cwd: &Path,
    messages: &[Message],
    turns: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
) -> Result<PathBuf> {
    let dir = sessions_dir().context("could not determine Pulse sessions directory")?;
    fs::create_dir_all(&dir)
        .with_context(|| format!("creating sessions directory {}", dir.display()))?;
    let path = dir.join(format!("{}.jsonl", sanitize_id(session_id)));
    let snapshot = SessionSnapshot {
        session_id: session_id.to_string(),
        cwd: cwd.to_path_buf(),
        timestamp_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        turns,
        prompt_tokens,
        completion_tokens,
        messages: messages.to_vec(),
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening session log {}", path.display()))?;
    serde_json::to_writer(&mut file, &snapshot)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(path)
}

pub fn latest_for_cwd(cwd: &Path) -> Result<Option<SessionSnapshot>> {
    let Some(dir) = sessions_dir() else {
        return Ok(None);
    };
    let mut candidates = Vec::new();
    for info in list()? {
        if info.cwd == cwd {
            if let Some(snapshot) = load(&dir, &info.session_id)? {
                candidates.push(snapshot);
            }
        }
    }
    Ok(candidates.into_iter().max_by_key(|s| s.timestamp_ms))
}

pub fn list() -> Result<Vec<SessionInfo>> {
    let Some(dir) = sessions_dir() else {
        return Ok(Vec::new());
    };
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut sessions = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let entry_path = entry.path();
        let Some(id) = entry_path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(snapshot) = load(&dir, id)? {
            sessions.push(SessionInfo {
                session_id: snapshot.session_id,
                cwd: snapshot.cwd,
                timestamp_ms: snapshot.timestamp_ms,
            });
        }
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.timestamp_ms));
    Ok(sessions)
}

pub fn load_by_id(session_id: &str) -> Result<Option<SessionSnapshot>> {
    let Some(dir) = sessions_dir() else {
        return Ok(None);
    };
    load(&dir, session_id)
}

fn load(dir: &Path, session_id: &str) -> Result<Option<SessionSnapshot>> {
    let safe_id = sanitize_id(session_id);
    if safe_id.is_empty() {
        return Ok(None);
    }
    let path = dir.join(format!("{safe_id}.jsonl"));
    if !path.is_file() {
        return Ok(None);
    }
    let file = fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    let mut latest = None;
    for (line_number, line) in BufReader::new(file).lines().enumerate() {
        let line =
            line.with_context(|| format!("reading {}:{}", path.display(), line_number + 1))?;
        if line.trim().is_empty() {
            continue;
        }
        latest = Some(
            serde_json::from_str::<SessionSnapshot>(&line).with_context(|| {
                format!(
                    "parsing session record {}:{}",
                    path.display(),
                    line_number + 1
                )
            })?,
        );
    }
    Ok(latest)
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_safe_path_components() {
        assert_eq!(sanitize_id("../../session-1"), "session-1");
    }
}
