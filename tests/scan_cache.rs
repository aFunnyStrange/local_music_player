use anyhow::Result;
use shiyin_rs::{
    library::{self, Progress},
    vlc::Api,
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

async fn wave(path: &Path, seconds: u32) -> Result<()> {
    let size = 16000 * seconds;
    let mut bytes = Vec::new();
    bytes.extend(b"RIFF");
    bytes.extend((36 + size).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(8000_u32.to_le_bytes());
    bytes.extend(16000_u32.to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(size.to_le_bytes());
    bytes.resize(44 + size as usize, 0);
    tokio::fs::write(path, bytes).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn incremental_scan_reuses_invalidates_prunes_and_recovers() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let music = fixture.path().join("music");
    tokio::fs::create_dir(&music).await?;
    let a = music.join("A - One.wav");
    let b = music.join("B - Two.wav");
    wave(&a, 2).await?;
    wave(&b, 2).await?;
    let cache = fixture.path().join("metadata-cache.json");
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join(".runtime/vlc-3.0.21");
    let api = tokio::task::spawn_blocking(move || Api::load(&runtime, false)).await??;
    let roots = vec![music.to_string_lossy().into_owned()];
    let scan = |roots: Vec<String>, cancelled| {
        let api = api.clone();
        let cache = cache.clone();
        async move {
            let progress = Arc::new(Progress::default());
            let result = library::scan_cached(
                roots,
                api,
                Arc::new(AtomicBool::new(cancelled)),
                progress.clone(),
                Some(cache),
            )
            .await?;
            anyhow::ensure!(result.errors.is_empty(), "{:?}", result.errors);
            Ok::<_, anyhow::Error>((result, progress))
        }
    };
    let (cold, p) = scan(roots.clone(), false).await?;
    assert_eq!(cold.tracks.len(), 2);
    assert_eq!(p.parsed.load(Ordering::Relaxed), 2);
    assert_eq!(p.take_updates().len(), 2);
    let (warm, p) = scan(roots.clone(), false).await?;
    assert_eq!(warm.tracks, cold.tracks);
    assert_eq!(p.parsed.load(Ordering::Relaxed), 0);
    assert_eq!(p.reused.load(Ordering::Relaxed), 2);
    // Same-size tag/content edits must invalidate by modification time too.
    let mut bytes = tokio::fs::read(&a).await?;
    bytes[44] = 1;
    tokio::fs::write(&a, bytes).await?;
    let (_, p) = scan(roots.clone(), false).await?;
    assert_eq!(p.parsed.load(Ordering::Relaxed), 1);
    assert_eq!(p.reused.load(Ordering::Relaxed), 1);
    wave(&a, 3).await?;
    let c = music.join("C - Three.wav");
    wave(&c, 2).await?;
    tokio::fs::remove_file(&b).await?;
    let (changed, p) = scan(roots.clone(), false).await?;
    assert_eq!(p.parsed.load(Ordering::Relaxed), 2);
    assert_eq!(changed.tracks.len(), 2);
    assert!(
        !changed
            .tracks
            .iter()
            .any(|t| t.path == library::identity(&b))
    );
    let (cancelled, _) = scan(roots.clone(), true).await?;
    assert!(cancelled.cancelled);
    assert_eq!(cancelled.tracks, changed.tracks);
    let (_, p) = scan(roots.clone(), false).await?;
    assert_eq!(p.parsed.load(Ordering::Relaxed), 0);
    tokio::fs::write(&cache, b"broken cache").await?;
    let (recovered, p) = scan(roots, false).await?;
    assert_eq!(p.parsed.load(Ordering::Relaxed), 2);
    assert_eq!(recovered.tracks, changed.tracks);
    let (removed_root, p) = scan(vec![], false).await?;
    assert!(removed_root.tracks.is_empty());
    assert!(p.take_updates().is_empty());
    Ok(())
}
