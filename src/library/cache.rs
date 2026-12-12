//! Disposable metadata, independent of user playlists and display-name settings.
use super::identity;
use crate::model::Track;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Write, path::Path};

// Bump when metadata repair rules change, as well as when the schema changes.
const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Stamp {
    size: u64,
    modified: u64,
}
impl Stamp {
    pub(super) fn new(meta: &std::fs::Metadata) -> Self {
        use std::os::windows::fs::MetadataExt;
        Self {
            size: meta.len(),
            modified: meta.last_write_time(),
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    pub stamp: Stamp,
    pub track: Track,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Cache {
    version: u32,
    pub entries: BTreeMap<String, Entry>,
}
impl Default for Cache {
    fn default() -> Self {
        Self {
            version: VERSION,
            entries: BTreeMap::new(),
        }
    }
}
pub fn belongs(path: &str, roots: &[String]) -> bool {
    roots.iter().any(|root| {
        let prefix = format!("{}\\", identity(Path::new(root)).trim_end_matches('\\'));
        path.starts_with(&prefix)
    })
}
impl Cache {
    pub async fn load(path: &Path) -> Result<Self> {
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let cache: Self = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(cache.version == VERSION, "Metadata cache version changed");
        anyhow::ensure!(
            cache.entries.iter().all(|(key, e)| key == &e.track.path
                && e.track.duration.is_finite()
                && e.track.duration >= 0.0),
            "Invalid metadata cache"
        );
        Ok(cache)
    }
    pub async fn save(self, path: std::path::PathBuf) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            let parent = path.parent().context("Missing cache parent")?;
            std::fs::create_dir_all(parent)?;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            serde_json::to_writer(&mut file, &self)?;
            file.flush()?;
            file.as_file().sync_all()?;
            file.persist(path).map_err(|e| e.error)?;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roots_match_directory_boundaries() {
        let roots = vec!["D:/Music".into()];
        assert!(belongs("d:\\music\\song.mp3", &roots));
        assert!(!belongs("d:\\music-old\\song.mp3", &roots));
    }
    #[tokio::test]
    async fn cache_roundtrip_and_invalid_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cache.json");
        let mut cache = Cache::default();
        let track = Track {
            path: "d:\\music\\a.wav".into(),
            title: "测试".into(),
            ..Default::default()
        };
        cache.entries.insert(
            track.path.clone(),
            Entry {
                stamp: Stamp {
                    size: 7,
                    modified: 9,
                },
                track: track.clone(),
            },
        );
        cache.save(path.clone()).await?;
        assert_eq!(Cache::load(&path).await?.entries[&track.path].track, track);
        tokio::fs::write(&path, br#"{"version":999,"entries":{}}"#).await?;
        assert!(Cache::load(&path).await.is_err());
        Ok(())
    }
}
