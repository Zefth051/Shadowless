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
    let label = std::env::var("SHADOWLESS_VERSION_LABEL").unwrap_or_else(|_| "v0.1.0".into());
    println!("cargo:rustc-env=SHADOWLESS_BUILD_VERSION={label} · {rev}{}", if dirty { "+" } else { "" });
    // Windows: embed the unified multi-resolution Shadowless.ico via llvm-rc when available.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        let ico = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/Shadowless.ico");
        if ico.is_file() {
            println!("cargo:rerun-if-changed={}", ico.display());
            if let Ok(out_dir) = std::env::var("OUT_DIR") {
                let rc_path = std::path::PathBuf::from(&out_dir).join("shadowless-app-icon.rc");
                let res_path = std::path::PathBuf::from(&out_dir).join("shadowless-app-icon.res");
                let escaped = ico.to_string_lossy().replace('\\', "/");
                let rc = format!(
                    r#"1 ICON "{escaped}"
1 VERSIONINFO
FILEVERSION 0,1,0,0
PRODUCTVERSION 0,1,0,0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "Shadowless contributors\0"
            VALUE "FileDescription", "Shadowless\0"
            VALUE "FileVersion", "0.1.0\0"
            VALUE "LegalCopyright", "GPL-2.0-or-later\0"
            VALUE "ProductName", "Shadowless\0"
            VALUE "ProductVersion", "0.1.0\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
                );
                if std::fs::write(&rc_path, rc).is_ok() {
                    let ok = std::process::Command::new("llvm-rc")
                        .arg("/fo")
                        .arg(&res_path)
                        .arg(&rc_path)
                        .status()
                        .is_ok_and(|s| s.success());
                    if ok && res_path.is_file() {
                        println!("cargo:rustc-link-arg={}", res_path.display());
                    }
                }
            }
        }
    }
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
