use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AtomicWriteMode, write_atomic};

pub struct Session {
    id: String,
    dir: PathBuf,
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
