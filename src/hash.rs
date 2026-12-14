//! Streaming MD5 hashing and file modification time helpers.
//!
//! All disk I/O runs inside `tokio::task::spawn_blocking` so Tokio worker threads are never blocked.

use std::fs::{File, FileTimes, OpenOptions};
use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use md5::{Digest, Md5};

use crate::error::SyncError;

const HASH_BUF_SIZE: usize = 64 * 1024;

/// Computes the lowercase hexadecimal MD5 digest of `path` using buffered streaming in `spawn_blocking`.
pub async fn hash_file_md5(path: PathBuf) -> Result<String, SyncError> {
    tokio::task::spawn_blocking(move || {
        let file = File::open(&path)?;
        let mut reader = BufReader::with_capacity(HASH_BUF_SIZE, file);
        let mut hasher = Md5::new();
        let mut buf = [0u8; HASH_BUF_SIZE];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .map_err(|e| SyncError::Other(format!("MD5 hashing task panicked: {e}")))?
}

/// Computes the lowercase hexadecimal MD5 digest of an in-memory byte slice.
pub fn md5_bytes(data: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Returns the file's modification time as Unix seconds in `spawn_blocking`.
pub async fn get_file_mtime(path: PathBuf) -> Result<i64, SyncError> {
    tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path)?;
        let modified = meta.modified()?;
        let secs = match modified.duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            Err(err) => {
                let d = err.duration();
                -i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
            }
        };
        Ok(secs)
    })
    .await
    .map_err(|e| SyncError::Other(format!("mtime read task panicked: {e}")))?
}

/// Sets the file's modification time as Unix seconds in `spawn_blocking`.
pub async fn set_file_mtime(path: PathBuf, unix_secs: i64) -> Result<(), SyncError> {
    tokio::task::spawn_blocking(move || {
        let modified = if unix_secs >= 0 {
            UNIX_EPOCH + Duration::from_secs(unix_secs as u64)
        } else {
            UNIX_EPOCH - Duration::from_secs(unix_secs.unsigned_abs())
        };
        let times = FileTimes::new().set_modified(modified);
        OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_times(times)?;
        Ok(())
    })
    .await
    .map_err(|e| SyncError::Other(format!("mtime write task panicked: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn streaming_md5_matches_known_digest() {
        let mut tmp = NamedTempFile::new().unwrap();
        use std::io::Write;
        tmp.write_all(b"hello world").unwrap();
        tmp.flush().unwrap();

        let digest = hash_file_md5(tmp.path().to_path_buf()).await.unwrap();
        assert_eq!(digest, "5eb63bbbe01eeed093cb22bb8f5acdc3");
        assert_eq!(digest, md5_bytes(b"hello world"));
    }

    #[tokio::test]
    async fn streaming_md5_large_multi_buffer_file() {
        let mut tmp = NamedTempFile::new().unwrap();
        use std::io::Write;
        let payload = vec![b'a'; 200 * 1024];
        tmp.write_all(&payload).unwrap();
        tmp.flush().unwrap();

        let digest = hash_file_md5(tmp.path().to_path_buf()).await.unwrap();
        assert_eq!(digest, md5_bytes(&payload));
    }

    #[tokio::test]
    async fn set_and_get_mtime_roundtrip() {
        let tmp = NamedTempFile::new().unwrap();
        let target_ts = 1_700_000_123i64;
        set_file_mtime(tmp.path().to_path_buf(), target_ts)
            .await
            .unwrap();
        let actual_ts = get_file_mtime(tmp.path().to_path_buf()).await.unwrap();
        assert_eq!(actual_ts, target_ts);
    }
}
