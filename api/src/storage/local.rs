use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use tokio::fs;

use super::{error::StorageError, service::StorageService};

#[derive(Clone)]
pub struct LocalStorage {
    root: PathBuf,
}

impl LocalStorage {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Resolve `key` inside `self.root`, rejecting empty keys, null bytes,
    /// absolute paths, and `..` / `.` segments so callers cannot traverse
    /// outside the storage root.
    fn resolve_path(&self, key: &str) -> Result<PathBuf, StorageError> {
        if key.is_empty() || key.contains('\0') {
            return Err(StorageError::UploadFailed(format!(
                "invalid storage key: {key:?}"
            )));
        }
        let rel = Path::new(key);
        let mut clean = PathBuf::new();
        for component in rel.components() {
            match component {
                Component::Normal(part) => clean.push(part),
                _ => {
                    return Err(StorageError::UploadFailed(format!(
                        "unsafe storage key: {key:?}"
                    )));
                }
            }
        }
        if clean.as_os_str().is_empty() {
            return Err(StorageError::UploadFailed(format!(
                "invalid storage key: {key:?}"
            )));
        }
        Ok(self.root.join(clean))
    }
}

#[async_trait]
impl StorageService for LocalStorage {
    async fn upload(
        &self,
        key: &str,
        data: Bytes,
        _content_type: Option<&str>,
    ) -> Result<(), StorageError> {
        let path = self.resolve_path(key)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::write(&path, &data).await?;
        Ok(())
    }

    async fn download(&self, key: &str) -> Result<Bytes, StorageError> {
        let path = self
            .resolve_path(key)
            .map_err(|_| StorageError::NotFound(key.to_string()))?;
        let data = fs::read(&path)
            .await
            .map_err(|_| StorageError::NotFound(key.to_string()))?;
        Ok(Bytes::from(data))
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        let path = self
            .resolve_path(key)
            .map_err(|_| StorageError::DeleteFailed(key.to_string()))?;
        match fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            // Deleting an already-absent file is idempotent so retries succeed.
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err(StorageError::DeleteFailed(key.to_string())),
        }
    }

    async fn url(&self, key: &str, _expires_in: Duration) -> Result<String, StorageError> {
        let _ = self.resolve_path(key)?;
        Ok(format!("/storage/{}", key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_path_traversal_keys() {
        let dir = std::env::temp_dir().join(format!("erno-local-storage-{}", uuid::Uuid::new_v4()));
        let storage = LocalStorage::new(&dir);
        for bad in ["../escape.txt", "/etc/passwd", "a/../../b", "", "a\0b"] {
            assert!(
                storage
                    .upload(bad, Bytes::from_static(b"x"), None)
                    .await
                    .is_err(),
                "expected upload rejection for {bad:?}"
            );
            assert!(
                storage.download(bad).await.is_err(),
                "expected download rejection for {bad:?}"
            );
            assert!(
                storage.delete(bad).await.is_err(),
                "expected delete rejection for {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn delete_is_idempotent_for_missing_files() {
        let dir = std::env::temp_dir().join(format!("erno-local-del-{}", uuid::Uuid::new_v4()));
        let storage = LocalStorage::new(&dir);
        assert!(storage.delete("missing/file.bin").await.is_ok());
    }
}
