fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            let ico = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../assets/Shadowless.ico");
            if ico.is_file() {
                println!("cargo:rerun-if-changed={}", ico.display());
                if let Ok(out_dir) = std::env::var("OUT_DIR") {
                    let rc_path = std::path::PathBuf::from(&out_dir).join("shadowless-overlay.rc");
                    let res_path = std::path::PathBuf::from(&out_dir).join("shadowless-overlay.res");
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
            VALUE "FileDescription", "Shadowless Overlay\0"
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
        slint_build::compile("../overlay-layer/ui/overlay.slint").expect("compile overlay.slint");
    }
}
