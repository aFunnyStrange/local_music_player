//! Async traversal, incremental metadata reuse and progressive library delivery.
pub mod cache;
use crate::{
    metadata,
    model::Track,
    vlc::{Api, Backend},
};
use anyhow::Result;
use cache::{Cache, Entry, Stamp};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

pub const EXTENSIONS: &[&str] = &[
    "mp3", "flac", "m4a", "mka", "ogg", "opus", "wav", "aac", "wma",
];
pub fn identity(path: &Path) -> String {
    path.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_lowercase()
}
#[derive(Default)]
pub struct Scan {
    pub tracks: Vec<Track>,
    pub errors: Vec<String>,
    pub cancelled: bool,
}
#[derive(Default)]
pub struct Progress {
    pub parsed: AtomicUsize,
    pub reused: AtomicUsize,
    pub cancelled: AtomicBool,
    pub finished: AtomicBool,
    updates: Mutex<Vec<Track>>,
}
impl Progress {
    pub fn take_updates(&self) -> Vec<Track> {
        std::mem::take(&mut *self.updates.lock().unwrap())
    }
    fn publish(&self, tracks: impl IntoIterator<Item = Track>) {
        self.updates.lock().unwrap().extend(tracks);
    }
}
pub async fn scan(roots: Vec<String>, api: Arc<Api>, cancel: Arc<AtomicBool>) -> Result<Scan> {
    scan_with_progress(roots, api, cancel, Arc::new(Progress::default())).await
}
pub async fn scan_with_progress(
    roots: Vec<String>,
    api: Arc<Api>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
) -> Result<Scan> {
    scan_cached(roots, api, cancel, progress, None).await
}
pub async fn scan_cached(
    roots: Vec<String>,
    api: Arc<Api>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    cache_path: Option<PathBuf>,
) -> Result<Scan> {
    let result = scan_inner(roots, api, cancel, progress.clone(), cache_path).await;
    if let Ok(scan) = &result {
        progress.cancelled.store(scan.cancelled, Ordering::Relaxed);
    }
    progress.finished.store(true, Ordering::Release);
    result
}
async fn scan_inner(
    roots: Vec<String>,
    api: Arc<Api>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    cache_path: Option<PathBuf>,
) -> Result<Scan> {
    let mut cache = match &cache_path {
        Some(path) => Cache::load(path).await.unwrap_or_else(|e| {
            tracing::warn!("Metadata cache will be rebuilt: {e:#}");
            Cache::default()
        }),
        None => Cache::default(),
    };
    cache.entries.retain(|path, _| cache::belongs(path, &roots));
    // Display the last library immediately; filesystem verification runs afterwards.
    progress.publish(cache.entries.values().map(|e| e.track.clone()));
    let mut pending: Vec<_> = roots.into_iter().map(PathBuf::from).collect();
    let (mut visited, mut files) = (BTreeSet::new(), BTreeSet::new());
    let mut found = BTreeMap::new();
    let mut result = Scan::default();
    // Warm scans never create a VLC parser instance.
    let mut backend = None;
    while let Some(directory) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        let canonical = match tokio::fs::canonicalize(&directory).await {
            Ok(path) => path,
            Err(error) => {
                result
                    .errors
                    .push(format!("{}: {error}", directory.display()));
                continue;
            }
        };
        if !visited.insert(identity(&canonical)) {
            continue;
        }
        let mut entries = match tokio::fs::read_dir(&directory).await {
            Ok(entries) => entries,
            Err(error) => {
                result
                    .errors
                    .push(format!("{}: {error}", directory.display()));
                continue;
            }
        };
        let mut batch = vec![];
        loop {
            if cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
                break;
            }
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(error) => {
                    result
                        .errors
                        .push(format!("{}: {error}", directory.display()));
                    break;
                }
            };
            let path = entry.path();
            let meta = match tokio::fs::symlink_metadata(&path).await {
                Ok(meta) => meta,
                Err(error) => {
                    result.errors.push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                continue;
            }
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file()
                && EXTENSIONS.contains(
                    &path
                        .extension()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase()
                        .as_str(),
                )
            {
                let key = identity(&path);
                if files.insert(key.clone()) {
                    let stamp = Stamp::new(&meta);
                    if let Some(entry) = cache.entries.get(&key).filter(|e| e.stamp == stamp) {
                        found.insert(key, entry.track.clone());
                        progress.reused.fetch_add(1, Ordering::Relaxed);
                    } else {
                        batch.push((key, stamp));
                    }
                }
            }
            if batch.len() == 16 {
                backend = probe_batch(
                    backend,
                    api.clone(),
                    std::mem::take(&mut batch),
                    &mut cache,
                    &mut found,
                    &mut result.errors,
                    cancel.clone(),
                    progress.clone(),
                )
                .await?;
            }
        }
        if !batch.is_empty() && !cancel.load(Ordering::Relaxed) {
            backend = probe_batch(
                backend,
                api.clone(),
                batch,
                &mut cache,
                &mut found,
                &mut result.errors,
                cancel.clone(),
                progress.clone(),
            )
            .await?;
        }
    }
    tokio::task::spawn_blocking(move || drop(backend)).await?;
    result.cancelled |= cancel.load(Ordering::Relaxed);
    if !result.cancelled && result.errors.is_empty() {
        cache.entries.retain(|key, _| found.contains_key(key));
    } else {
        // Interrupted/offline scans cannot erase previously known songs. Successfully
        // parsed batches are still checkpointed, so restarting does not redo them.
        for (key, entry) in &cache.entries {
            found
                .entry(key.clone())
                .or_insert_with(|| entry.track.clone());
        }
    }
    result.tracks = found.into_values().collect();
    if let Some(path) = cache_path
        && let Err(error) = cache.save(path).await
    {
        result
            .errors
            .push(format!("Metadata cache / 元数据缓存: {error:#}"));
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn probe_batch(
    backend: Option<Backend>,
    api: Arc<Api>,
    paths: Vec<(String, Stamp)>,
    cache: &mut Cache,
    found: &mut BTreeMap<String, Track>,
    errors: &mut Vec<String>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
) -> Result<Option<Backend>> {
    let parsing_progress = progress.clone();
    let (backend, entries, failures) = tokio::task::spawn_blocking(move || {
        let backend = match backend {
            Some(backend) => backend,
            None => Backend::new(api)?,
        };
        let mut entries = vec![];
        let mut failures = vec![];
        for (path, stamp) in paths {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let (raw, duration, successful) = match backend.probe(&path) {
                Ok((raw, duration)) => (raw, duration, true),
                Err(error) => {
                    failures.push(format!("{path}: {error}"));
                    (Default::default(), 0.0, false)
                }
            };
            let ([title, artist, album], notes) = metadata::resolve_file(&raw, Path::new(&path));
            let track = Track {
                path,
                title,
                artist,
                album,
                duration,
                raw,
                notes,
            };
            // A file edited during parsing must be parsed again on the next scan.
            let stable =
                std::fs::metadata(&track.path).is_ok_and(|meta| Stamp::new(&meta) == stamp);
            entries.push((Entry { stamp, track }, successful && stable));
            parsing_progress.parsed.fetch_add(1, Ordering::Relaxed);
        }
        Ok::<_, anyhow::Error>((backend, entries, failures))
    })
    .await??;
    let updates: Vec<_> = entries
        .iter()
        .map(|(entry, _)| entry.track.clone())
        .collect();
    for (entry, reusable) in entries {
        let key = entry.track.path.clone();
        found.insert(key.clone(), entry.track.clone());
        cache.entries.remove(&key);
        if reusable {
            cache.entries.insert(key, entry);
        }
    }
    progress.publish(updates);
    errors.extend(failures);
    Ok(Some(backend))
}
