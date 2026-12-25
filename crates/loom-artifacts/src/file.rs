use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::BlobStore;
use async_trait::async_trait;
use loom_core::{ArtifactRef, ErrorKind, ErrorPhase, LoomError};
use loom_layout::WorkspaceLayout;
use uuid::Uuid;

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Lowercase hex SHA-256 of `bytes`. Used for content addressing and for
/// verifying attachment uploads.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    hex_encode(digest.as_ref())
}

fn is_blob_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn io_error(message: String) -> LoomError {
    LoomError::new(ErrorKind::Internal, message).with_phase(ErrorPhase::Session)
}

fn blob_not_found(id: &str) -> LoomError {
    LoomError::new(ErrorKind::NotFound, format!("blob not found: {id}"))
}

/// Write `bytes` through `temp` and rename it into `path`, removing the temp
/// file on any failure so repeated errors do not leak partial files.
fn write_file_atomically(
    path: &Path,
    temp: &Path,
    bytes: &[u8],
    write: impl FnOnce(&Path, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Err(err) = write(temp, bytes) {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    if let Err(err) = fs::rename(temp, path) {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    Ok(())
}

/// Content-addressed blob store under an explicit directory, by default
/// `<workspace>/<state>/blobs/<sha256>`. Files are written lazily so sessions
/// without attachments or truncation leave no blob directory.
pub struct FileBlobStore {
    root: PathBuf,
}

impl FileBlobStore {
    /// Root the store at an explicit blob directory.
    pub fn for_dir(dir: impl Into<PathBuf>) -> Self {
        Self { root: dir.into() }
    }

    /// Root the store at the workspace layout's blob directory.
    pub fn for_layout(layout: &WorkspaceLayout) -> Self {
        Self::for_dir(layout.blobs_dir())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn blob_path(&self, id: &str) -> Option<PathBuf> {
        let normalized = id.to_ascii_lowercase();
        is_blob_id(&normalized).then(|| self.root.join(normalized))
    }
}

#[async_trait]
impl BlobStore for FileBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        fs::create_dir_all(&self.root).map_err(|err| {
            io_error(format!(
                "failed to create blob directory `{}`: {err}",
                self.root.display()
            ))
        })?;
        let digest = sha256_hex(&bytes);
        let path = self.root.join(&digest);
        if !path.exists() {
            let temp = self
                .root
                .join(format!("{digest}.tmp-{}", Uuid::new_v4().simple()));
            write_file_atomically(&path, &temp, &bytes, |temp, bytes| fs::write(temp, bytes))
                .map_err(|err| {
                    io_error(format!("failed to store blob `{}`: {err}", path.display()))
                })?;
        }
        Ok(ArtifactRef {
            id: digest.clone(),
            location: path.display().to_string(),
            bytes: bytes.len(),
            sha256: Some(digest),
        })
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        let Some(path) = self.blob_path(&artifact.id) else {
            return Err(blob_not_found(&artifact.id));
        };
        let metadata = fs::metadata(&path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                blob_not_found(&artifact.id)
            } else {
                io_error(format!("failed to stat blob `{}`: {err}", path.display()))
            }
        })?;
        Ok(metadata.len())
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        let Some(path) = self.blob_path(&artifact.id) else {
            return Err(blob_not_found(&artifact.id));
        };
        let mut file = File::open(&path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                blob_not_found(&artifact.id)
            } else {
                io_error(format!("failed to open blob `{}`: {err}", path.display()))
            }
        })?;
        let len = file
            .metadata()
            .map_err(|err| io_error(format!("failed to stat blob `{}`: {err}", path.display())))?
            .len();
        let offset = u64::try_from(offset).unwrap_or(u64::MAX).min(len);
        let available = len - offset;
        let take = u64::try_from(limit).unwrap_or(u64::MAX).min(available);
        if take == 0 {
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| io_error(format!("failed to seek blob `{}`: {err}", path.display())))?;
        let mut out = vec![0u8; take as usize];
        file.read_exact(&mut out)
            .map_err(|err| io_error(format!("failed to read blob `{}`: {err}", path.display())))?;
        Ok(out)
    }

    async fn erase(&self, id: &str) -> Result<bool, LoomError> {
        let Some(path) = self.blob_path(id) else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("invalid blob id {id:?}: expected 64 hex characters"),
            ));
        };
        match fs::remove_file(&path) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    File::open(&self.root)
                        .and_then(|dir| dir.sync_all())
                        .map_err(|err| {
                            io_error(format!(
                                "failed to sync blob directory `{}` after erasing `{}`: {err}",
                                self.root.display(),
                                path.display()
                            ))
                        })?;
                }
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(io_error(format!(
                "failed to erase blob `{}`: {err}",
                path.display()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_path_normalizes_uppercase_ids_to_lowercase() {
        let store = FileBlobStore::for_dir("/tmp/blobs");
        let id = "AB".repeat(32);
        assert_eq!(
            store.blob_path(&id),
            Some(PathBuf::from("/tmp/blobs").join(id.to_ascii_lowercase()))
        );
    }

    #[test]
    fn failed_atomic_write_removes_temp_file() {
        let dir = std::env::temp_dir().join(format!(
            "loom-blob-atomic-write-test-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("final");
        let temp = dir.join("final.tmp");
        let error = write_file_atomically(&path, &temp, b"data", |temp, bytes| {
            fs::write(temp, &bytes[..1])?;
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err();
        assert!(error.to_string().contains("disk full"));
        assert!(!temp.exists(), "partial temp file must be removed");
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
