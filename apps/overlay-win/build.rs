include!("../../tools/build/release.rs");

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resource("Shadowless Overlay");
        slint_build::compile("../overlay-layer/ui/overlay.slint").expect("compile overlay.slint");
    }
}
