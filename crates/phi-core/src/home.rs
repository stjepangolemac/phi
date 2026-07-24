use std::path::PathBuf;

use anyhow::{Context, Result};

#[derive(Clone, Debug)]
pub struct PhiHome {
    pub root: PathBuf,
}

impl PhiHome {
    pub fn discover() -> Result<Self> {
        let root = match std::env::var_os("PHI_HOME") {
            Some(path) => PathBuf::from(path),
            None => {
                PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".phi")
            }
        };
        Ok(Self { root })
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("config.js")
    }

    pub fn import_map(&self) -> PathBuf {
        self.builtins().join("import_map.json")
    }

    pub fn deno_lock(&self) -> PathBuf {
        self.root.join("deno.lock")
    }

    pub fn sessions(&self) -> PathBuf {
        self.root.join("sessions")
    }

    pub fn preferences(&self) -> PathBuf {
        self.root.join("preferences.json")
    }

    pub fn builtins(&self) -> PathBuf {
        self.root.join("builtins").join(env!("CARGO_PKG_VERSION"))
    }

    pub fn plugin_host(&self) -> PathBuf {
        self.builtins().join("host.js")
    }
}
