use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AtomicWriteMode, write_atomic};

const MAX_TITLE_EVENT_BYTES: u64 = 64 * 1024;
const MAX_TITLE_EVENT_LINES: usize = 128;

pub struct Session {
    id: String,
    dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: String,
    pub updated_at: u64,
    pub title: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SessionMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

impl Session {
    pub fn create(root: &Path, metadata: &SessionMetadata) -> Result<Self> {
        let id = Uuid::new_v4().to_string();
        let session = Self::at(root, &id)?;
        fs::create_dir_all(root)?;
        fs::create_dir(&session.dir)
            .with_context(|| format!("create session directory: {}", session.dir.display()))?;
        crate::write_json_atomic(
            &session.dir.join("meta.json"),
            &serde_json::json!({
                "id": id,
                "created_at": SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
                "workspace": metadata.workspace,
                "model": metadata.model,
                "reasoning": metadata.reasoning,
                "service_tier": metadata.service_tier,
            }),
            AtomicWriteMode::Overwrite,
        )?;
        Ok(session)
    }

    pub fn open(root: &Path, id: &str) -> Result<Self> {
        let session = Self::at(root, id)?;
        if !session.dir.join("meta.json").is_file() {
            anyhow::bail!("session not found: {id}");
        }
        Ok(session)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn append(&self, value: &impl Serialize) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("events.jsonl"))?;
        serde_json::to_writer(&mut file, value)?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(())
    }

    pub fn save_state(&self, state: &str) -> Result<()> {
        write_atomic(
            &self.dir.join("state.json"),
            state.as_bytes(),
            AtomicWriteMode::Overwrite,
        )
    }

    pub fn load_state(&self) -> Result<String> {
        fs::read_to_string(self.dir.join("state.json")).context("session has no saved state")
    }

    fn at(root: &Path, id: &str) -> Result<Self> {
        let id = Uuid::parse_str(id)?.to_string();
        Ok(Self {
            dir: root.join(&id),
            id,
        })
    }
}

pub fn list(root: &Path) -> Result<Vec<SessionInfo>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut sessions = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|id| Uuid::parse_str(id).ok().map(|id| id.to_string()))
        else {
            continue;
        };
        if !path.join("meta.json").is_file() || !path.join("state.json").is_file() {
            continue;
        }
        let modified = ["meta.json", "state.json", "events.jsonl"]
            .iter()
            .filter_map(|name| fs::metadata(path.join(name)).ok()?.modified().ok())
            .max()
            .unwrap_or(UNIX_EPOCH);
        let updated_at = modified
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let title = session_title(&path).unwrap_or_else(|| id.clone());
        sessions.push((
            modified,
            SessionInfo {
                id,
                updated_at,
                title,
            },
        ));
    }
    sessions.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.id.cmp(&right.1.id))
    });
    Ok(sessions.into_iter().map(|(_, session)| session).collect())
}

fn session_title(path: &Path) -> Option<String> {
    let events = fs::File::open(path.join("events.jsonl")).ok()?;
    for line in BufReader::new(events)
        .take(MAX_TITLE_EVENT_BYTES)
        .lines()
        .take(MAX_TITLE_EVENT_LINES)
    {
        let Ok(line) = line else {
            continue;
        };
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if event["type"] != "user_message" {
            continue;
        }
        let content = event["content"].as_str()?;
        let title = content.split_whitespace().collect::<Vec<_>>().join(" ");
        return (!title.is_empty()).then_some(title);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_session(root: &Path, id: &str, content: Option<&str>) -> PathBuf {
        let path = root.join(id);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("meta.json"), "{}").unwrap();
        let messages = content.map_or_else(Vec::new, |content| {
            vec![serde_json::json!({
                "kind": "message",
                "role": "user",
                "content": content,
            })]
        });
        fs::write(
            path.join("state.json"),
            serde_json::to_vec(&serde_json::json!({ "messages": messages })).unwrap(),
        )
        .unwrap();
        if let Some(content) = content {
            fs::write(
                path.join("events.jsonl"),
                format!(
                    "{}\n",
                    serde_json::json!({ "type": "user_message", "content": content })
                ),
            )
            .unwrap();
        }
        path
    }

    #[test]
    fn list_returns_recent_sessions_first_with_chat_titles() {
        let temp = tempfile::tempdir().unwrap();
        let older = write_session(
            temp.path(),
            "00000000-0000-4000-8000-000000000001",
            Some("  Fix   the resume picker\nplease  "),
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newer = write_session(temp.path(), "00000000-0000-4000-8000-000000000002", None);
        fs::write(newer.join("events.jsonl"), "{}\n").unwrap();
        fs::create_dir(temp.path().join("not-a-session")).unwrap();

        let sessions = list(temp.path()).unwrap();

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, "00000000-0000-4000-8000-000000000002");
        assert_eq!(sessions[0].title, sessions[0].id);
        assert_eq!(sessions[1].title, "Fix the resume picker please");
        assert!(sessions[0].updated_at >= sessions[1].updated_at);
        assert!(older.is_dir());
    }

    #[test]
    fn list_of_missing_root_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        assert!(list(&temp.path().join("missing")).unwrap().is_empty());
    }

    #[test]
    fn title_scan_is_bounded_and_falls_back_to_id() {
        let temp = tempfile::tempdir().unwrap();
        let id = "00000000-0000-4000-8000-000000000003";
        let path = write_session(temp.path(), id, None);
        let mut events = "{}\n".repeat(MAX_TITLE_EVENT_LINES);
        events.push_str("{\"type\":\"user_message\",\"content\":\"Too late\"}\n");
        fs::write(path.join("events.jsonl"), events).unwrap();

        let sessions = list(temp.path()).unwrap();

        assert_eq!(sessions[0].title, id);
    }
}
