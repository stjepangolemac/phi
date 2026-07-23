use std::{fs, io::Write, path::Path};

use anyhow::{Context, Result};
use serde::Serialize;

pub mod home;
pub mod session;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicWriteMode {
    Overwrite,
    NoClobber,
}

pub fn write_atomic(path: &Path, content: &[u8], mode: AtomicWriteMode) -> Result<()> {
    write_atomic_with_permissions(path, content, mode, None)
}

pub fn write_atomic_with_permissions(
    path: &Path,
    content: &[u8],
    mode: AtomicWriteMode,
    permissions: Option<fs::Permissions>,
) -> Result<()> {
    let parent = path.parent().context("path has no parent")?;
    fs::create_dir_all(parent)?;
    let permissions = match (permissions, mode) {
        (Some(permissions), _) => Some(permissions),
        (None, AtomicWriteMode::Overwrite) => match fs::metadata(path) {
            Ok(metadata) => Some(metadata.permissions()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        },
        (None, AtomicWriteMode::NoClobber) => None,
    };
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(content)?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    match mode {
        AtomicWriteMode::Overwrite => temporary.persist(path),
        AtomicWriteMode::NoClobber => temporary.persist_noclobber(path),
    }
    .map_err(|error| error.error)?;
    Ok(())
}

pub fn write_json_atomic(path: &Path, value: &impl Serialize, mode: AtomicWriteMode) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?, mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn atomic_write_replaces_complete_content() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.json");
        fs::write(&path, "old").unwrap();

        write_json_atomic(
            &path,
            &serde_json::json!({ "value": "new" }),
            AtomicWriteMode::Overwrite,
        )
        .unwrap();

        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(path).unwrap()).unwrap(),
            serde_json::json!({ "value": "new" })
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_replaced_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("secret.json");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        write_atomic(&path, b"new", AtomicWriteMode::Overwrite).unwrap();

        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn atomic_write_noclobber_preserves_existing_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("existing.txt");
        write_atomic(&path, b"original", AtomicWriteMode::NoClobber).unwrap();

        assert!(write_atomic(&path, b"replacement", AtomicWriteMode::NoClobber).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "original");
    }

    #[test]
    fn concurrent_atomic_writers_publish_one_complete_value() {
        let temp = tempfile::tempdir().unwrap();
        let path = Arc::new(temp.path().join("state.json"));
        let barrier = Arc::new(Barrier::new(8));
        let contents = (0..8)
            .map(|index| format!("writer-{index}:{}", "x".repeat(64 * 1024)))
            .collect::<Vec<_>>();
        let writers = contents
            .iter()
            .cloned()
            .map(|content| {
                let path = Arc::clone(&path);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    write_atomic(&path, content.as_bytes(), AtomicWriteMode::Overwrite).unwrap();
                })
            })
            .collect::<Vec<_>>();
        for writer in writers {
            writer.join().unwrap();
        }

        let result = fs::read_to_string(path.as_ref()).unwrap();
        assert!(contents.contains(&result));
    }
}
