use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use bytes::Bytes;
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncWriteExt},
};

use crate::{
    cache::{CacheType, Error, Result},
    torrent::InfoHash,
};

/// Persistent XDG cache entry backed by `tokio::fs`.
#[derive(Debug, Clone)]
pub struct Cache {
    r#type: CacheType,
    info_hash: InfoHash,
    path: PathBuf,
}

impl Cache {
    /// Opens or creates the cache file for `(r#type, info_hash)` under `<cache_dir>/qbit/`.
    ///
    /// # Errors
    /// Returns [`Error::CacheDirMissing`] if the platform cache directory cannot be resolved,
    /// or [`Error::Io`] if creating parent directories or opening the file fails.
    pub async fn new(r#type: CacheType, info_hash: InfoHash) -> Result<Self> {
        let cache_dir = Self::directory()?.join("qbit");
        let path = match r#type {
            CacheType::TrackerResponse => cache_dir
                .join("tracker-response")
                .join(info_hash.to_hex_lower()),
        };
        let cache = Self {
            r#type,
            info_hash,
            path,
        };
        let _ = cache.load_or_create().await?;
        Ok(cache)
    }

    /// Returns the torrent [`InfoHash`] associated with this cache entry.
    #[must_use]
    pub const fn info_hash(&self) -> InfoHash {
        self.info_hash
    }

    /// Returns the on-disk path of this cache entry.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the cached file length in bytes.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if file metadata cannot be read.
    pub async fn len(&self) -> Result<u64> {
        Ok(fs::metadata(&self.path).await?.len())
    }

    /// Reads the entire cache entry into [`Bytes`].
    ///
    /// # Errors
    /// Returns [`Error::Io`] if opening or reading the file fails.
    pub async fn read(&self) -> Result<Bytes> {
        let mut file =
            fs::OpenOptions::new().read(true).open(&self.path).await?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).await?;
        Ok(Bytes::from(bytes))
    }

    fn directory() -> Result<PathBuf> {
        std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::cache_dir)
            .ok_or(Error::CacheDirMissing)
    }

    async fn load_or_create(&self) -> Result<File> {
        match self.r#type {
            CacheType::TrackerResponse => self.tracker_response().await,
        }
    }

    async fn tracker_response(&self) -> Result<File> {
        if let Some(path) = self.path.parent()
            && !path.as_os_str().is_empty()
        {
            fs::create_dir_all(path).await?;
        }

        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.path)
            .await?;
        Ok(file)
    }

    /// Returns `true` if the cache file's mtime is within `seconds` of the current system time.
    /// Returns `false` if metadata cannot be read.
    pub async fn is_fresher_than<T>(&self, seconds: T) -> bool
    where
        T: Into<u64>,
    {
        let Ok(cache_meta) = fs::metadata(&self.path).await else {
            return false;
        };
        let Ok(last_modified) = cache_meta.modified() else {
            return false;
        };
        let time_since_modified = SystemTime::now()
            .duration_since(last_modified)
            .unwrap_or_default()
            .as_secs();

        time_since_modified <= seconds.into()
    }

    /// Returns `true` if the cache file is empty or unreadable.
    pub async fn is_empty(&self) -> bool {
        !matches!(self.len().await, Ok(l) if l > 0)
    }

    /// Overwrites the cache file contents with `data`.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if writing or flushing fails.
    pub async fn update<T>(&self, data: T) -> Result<()>
    where
        T: AsRef<[u8]>,
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)
            .await?;
        file.write_all(data.as_ref()).await?;
        file.flush().await?;
        Ok(())
    }

    /// Clears the cache entry (e.g. after detecting corrupted cached bytes).
    ///
    /// # Errors
    /// Returns [`Error::Io`] if truncating the file fails.
    pub async fn clear(&self) -> Result<()> {
        self.update([]).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::env;

    use serial_test::serial;

    use super::*;

    #[tokio::test]
    #[serial]
    async fn cache_round_trip_and_zero_padded_path() {
        let temp = tempfile::TempDir::new().unwrap();
        let old = env::var_os("XDG_CACHE_HOME");
        unsafe {
            env::set_var("XDG_CACHE_HOME", temp.path());
        }

        let hash = InfoHash::from([0x01; 20]);
        let cache = Cache::new(CacheType::TrackerResponse, hash).await.unwrap();
        assert!(cache.is_empty().await);
        assert_eq!(
            cache.path(),
            temp.path()
                .join("qbit")
                .join("tracker-response")
                .join("01".repeat(20))
        );

        cache.update(b"hello cache").await.unwrap();
        assert!(!cache.is_empty().await);
        assert_eq!(cache.read().await.unwrap().as_ref(), b"hello cache");
        assert!(cache.is_fresher_than(60u64).await);

        cache.clear().await.unwrap();
        assert!(cache.is_empty().await);

        unsafe {
            match old {
                Some(v) => env::set_var("XDG_CACHE_HOME", v),
                None => env::remove_var("XDG_CACHE_HOME"),
            }
        }
    }
}
