use shadowless_media::{CancellationToken, MediaService, ToolPaths};
use std::process::Command;
use std::time::Duration;

#[test]
fn thumbnails_are_generated_once_and_reused_from_the_cache() {
    let tools = ToolPaths::default();
    if Command::new(&tools.ffmpeg).arg("-version").output().is_err() {
        eprintln!("Skipping thumbnail fixture: ffmpeg is missing");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let clips = dir.path().join("clips");
    std::fs::create_dir(&clips).unwrap();
    let ok = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=128x72:rate=10:duration=3", "-c:v", "mpeg4"])
        .arg(clips.join("c.mp4"))
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let cache = dir.path().join("cache");
    let service = MediaService::new(&clips, tools).unwrap();
    let cancel = CancellationToken::new();
    let first = service.thumbnail("c.mp4".as_ref(), Duration::from_secs(1), 64, &cache, &cancel).unwrap();
    assert!(first.metadata().unwrap().len() > 100, "a real JPEG, not an empty file");
    let bytes = std::fs::read(&first).unwrap();
    assert_eq!(&bytes[..2], [0xFF, 0xD8], "JPEG magic");
    let stamp = first.metadata().unwrap().modified().unwrap();
    let again = service.thumbnail("c.mp4".as_ref(), Duration::from_secs(1), 64, &cache, &cancel).unwrap();
    assert_eq!(first, again);
    assert_eq!(again.metadata().unwrap().modified().unwrap(), stamp, "served from the cache, not regenerated");
    let other = service.thumbnail("c.mp4".as_ref(), Duration::from_secs(2), 64, &cache, &cancel).unwrap();
    assert_ne!(first, other, "each timestamp has its own picture");
    assert!(service.thumbnail("../x.mp4".as_ref(), Duration::ZERO, 64, &cache, &cancel).is_err());
}
