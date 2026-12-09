//! Remembered editor layout (gallery/panel open-or-closed choice and dragged widths), next to the UI language in
//! `$XDG_CONFIG_HOME/shadowless-dev/editor-layout`. Plain `key=value` lines; unknown or invalid values fall back to the
//! automatic layout, so a corrupt file can never break the editor.
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    /// -1 automatic, 0 closed, 1 open.
    pub gallery: i32,
    pub panel: i32,
    pub gallery_width: f32,
    pub panel_width: f32,
}

impl Default for Layout {
    fn default() -> Self {
        Self { gallery: -1, panel: -1, gallery_width: 220.0, panel_width: 300.0 }
    }
}

pub const GALLERY_RANGE: (f32, f32) = (170.0, 380.0);
pub const PANEL_RANGE: (f32, f32) = (250.0, 480.0);

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("shadowless-dev").join("editor-layout"))
}

pub fn parse(text: &str) -> Layout {
    let mut layout = Layout::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim());
        match key {
            "gallery" => layout.gallery = value.parse().ok().filter(|v| (-1..=1).contains(v)).unwrap_or(-1),
            "panel" => layout.panel = value.parse().ok().filter(|v| (-1..=1).contains(v)).unwrap_or(-1),
            "gallery_width" => layout.gallery_width = value.parse::<f32>().ok().filter(|v| v.is_finite()).map_or(220.0, |v| v.clamp(GALLERY_RANGE.0, GALLERY_RANGE.1)),
            "panel_width" => layout.panel_width = value.parse::<f32>().ok().filter(|v| v.is_finite()).map_or(300.0, |v| v.clamp(PANEL_RANGE.0, PANEL_RANGE.1)),
            _ => {}
        }
    }
    layout
}

pub fn render(layout: &Layout) -> String {
    format!("gallery={}\npanel={}\ngallery_width={:.0}\npanel_width={:.0}\n", layout.gallery, layout.panel, layout.gallery_width, layout.panel_width)
}

pub fn load() -> Layout {
    path().and_then(|p| std::fs::read_to_string(p).ok()).map_or_else(Layout::default, |t| parse(&t))
}

pub fn save(layout: &Layout) {
    let Some(path) = path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Write-then-rename so a crash mid-write never leaves a truncated file.
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, render(layout)).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_clamps() {
        let layout = Layout { gallery: 1, panel: 0, gallery_width: 300.0, panel_width: 260.0 };
        assert_eq!(parse(&render(&layout)), layout);
        let wild = parse("gallery=7\npanel=x\ngallery_width=99999\npanel_width=NaN\njunk\n=\n");
        assert_eq!(wild, Layout { gallery: -1, panel: -1, gallery_width: 380.0, panel_width: 300.0 });
        assert_eq!(parse(""), Layout::default());
    }
}
