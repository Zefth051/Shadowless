include!("../../tools/build/release.rs");

fn main() {
    // Product version (the crate versions are placeholders) + the commit this binary was built from.
    let rev = std::process::Command::new("git").args(["rev-parse", "--short", "HEAD"]).output().ok()
        .filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_else(|| "unknown".into());
    // `.git` is a FILE in a worktree: ask git where HEAD and the current branch ref really live so a new commit rebuilds the label.
    for what in ["HEAD", "logs/HEAD"] {
        if let Ok(o) = std::process::Command::new("git").args(["rev-parse", "--git-path", what]).output() {
            if o.status.success() { println!("cargo:rerun-if-changed={}", String::from_utf8_lossy(&o.stdout).trim()); }
        }
    }
    let dirty = std::process::Command::new("git").args(["status", "--porcelain", "--untracked-files=no"]).output().ok().is_some_and(|o| !o.stdout.is_empty());
    println!("cargo:rerun-if-env-changed=SHADOWLESS_VERSION_LABEL");
    let label = std::env::var("SHADOWLESS_VERSION_LABEL").unwrap_or_else(|_| format!("v{}", release_value("SHADOWLESS_VERSION")));
    println!("cargo:rustc-env=SHADOWLESS_BUILD_VERSION={label} · {rev}{}", if dirty { "+" } else { "" });
    embed_windows_resource("Shadowless");
    // Windows: delay-load libmpv so a PC without it or without the driver-provided vulkan-1.dll it imports can still
    // start the app (player::available() probes before the first libmpv call).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var_os("CARGO_FEATURE_MPV").is_some()
    {
        println!("cargo:rustc-link-arg=/DELAYLOAD:libmpv-2.dll");
        println!("cargo:rustc-link-lib=delayimp");
    }
    slint_build::compile_with_config(
        "ui/main.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent-dark".into())
        .with_bundled_translations("i18n")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None),
    )
    .expect("compile Shadowless UI");
}
