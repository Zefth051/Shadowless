/// H.264 encoder for the fixtures: libx264 where FFmpeg has it, else the OpenH264 of the LGPL build Shadowless ships.
pub fn h264() -> &'static str {
    static NAME: std::sync::OnceLock<&str> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let list = std::process::Command::new("ffmpeg").args(["-hide_banner", "-encoders"]).output().unwrap();
        if String::from_utf8_lossy(&list.stdout).contains(" libx264 ") { "libx264" } else { "libopenh264" }
    })
}
