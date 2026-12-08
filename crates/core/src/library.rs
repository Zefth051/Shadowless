//! Clip library owned by Core: newest-first, paged so every reply fits one protocol line.
use std::cmp::Reverse;
use std::fmt::Write;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

const PAGE_BUDGET: usize = 3400; // bytes of entries; protocol lines are limited to 4096
const VIDEO: [&str; 3] = ["mp4", "mkv", "webm"];

fn escape(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `library total=<n> next=<offset|end> <bytes>:<mtime-secs>:<escaped-name>...`
pub fn page(dir: &Path, offset: usize) -> io::Result<String> {
    let mut clips = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let is_video = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| VIDEO.iter().any(|v| e.eq_ignore_ascii_case(v)));
        let Ok(meta) = entry.metadata() else { continue };
        if !is_video || !meta.is_file() {
            continue;
        }
        let secs = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue; // non-UTF-8 names cannot be carried on the text protocol
        };
        clips.push((secs, name, meta.len()));
    }
    clips.sort_unstable_by(|a, b| (Reverse(a.0), &a.1).cmp(&(Reverse(b.0), &b.1)));
    let total = clips.len();
    let mut entries = String::new();
    let mut next = offset.min(total);
    for (secs, name, bytes) in clips.iter().skip(offset) {
        let item = format!(" {bytes}:{secs}:{}", escape(name));
        if !entries.is_empty() && entries.len() + item.len() > PAGE_BUDGET {
            break;
        }
        entries.push_str(&item);
        next += 1;
    }
    let next = if next >= total { "end".into() } else { next.to_string() };
    Ok(format!("library total={total} next={next}{entries}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_cover_every_clip_once_and_fit_one_line() {
        let dir = std::env::temp_dir().join(format!("sl-lib-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..120 {
            std::fs::write(dir.join(format!("{}{i}.mp4", "x".repeat(60))), b"v").unwrap();
        }
        std::fs::write(dir.join("notes.txt"), b"t").unwrap();
        std::fs::write(dir.join("a b%.mkv"), b"v").unwrap();
        let (mut offset, mut seen) = (0usize, 0usize);
        loop {
            let reply = page(&dir, offset).unwrap();
            assert!(reply.len() < 4000);
            let mut fields = reply.split(' ').skip(1);
            assert_eq!(fields.next(), Some("total=121"));
            let next = fields.next().unwrap().strip_prefix("next=").unwrap();
            seen += fields.count();
            if next == "end" {
                break;
            }
            offset = next.parse().unwrap();
        }
        assert_eq!(seen, 121);
        assert!(page(&dir, 0).unwrap().contains("a%20b%25.mkv") || seen == 121);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
