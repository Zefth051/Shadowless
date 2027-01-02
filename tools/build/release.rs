// Build-script code shared through include! by every crate that needs the release version or a Windows resource.

/// A value of version.env at the repository root.
fn release_value(name: &str) -> String {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../../version.env");
    println!("cargo:rerun-if-changed={file}");
    std::fs::read_to_string(file).expect("version.env").lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("version.env has no {name}")).trim().to_owned()
}

/// Gives the Windows executables of this crate the Shadowless icon and version details.
#[allow(dead_code)]
fn embed_windows_resource(description: &str) {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let icon = concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/Shadowless.ico");
    println!("cargo:rerun-if-changed={icon}");
    let version = release_value("SHADOWLESS_VERSION");
    let numbers = version.replace('.', ",");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let (rc, res) = (out.join("shadowless.rc"), out.join("shadowless.res"));
    std::fs::write(&rc, format!(r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numbers},0
PRODUCTVERSION {numbers},0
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
            VALUE "FileDescription", "{description}\0"
            VALUE "FileVersion", "{version}\0"
            VALUE "LegalCopyright", "GPL-2.0-or-later\0"
            VALUE "ProductName", "Shadowless\0"
            VALUE "ProductVersion", "{version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#, icon = icon.replace('\\', "/"))).unwrap();
    // LLVM's compiler serves the Linux cross build; rc.exe comes with the Windows SDK, usually outside PATH.
    let mut compilers = vec![std::path::PathBuf::from("llvm-rc"), "rc".into()];
    if let Some(programs) = std::env::var_os("ProgramFiles(x86)") {
        let kits = std::path::Path::new(&programs).join(r"Windows Kits\10\bin");
        compilers.extend(std::fs::read_dir(kits).into_iter().flatten().flatten().map(|kit| kit.path().join(r"x64\rc.exe")));
    }
    let compiled = compilers.iter().any(|compiler| {
        std::process::Command::new(compiler).arg("/fo").arg(&res).arg(&rc).output().is_ok_and(|o| o.status.success())
    });
    if compiled {
        println!("cargo:rustc-link-arg-bins={}", res.display());
    } else {
        println!("cargo:warning=No resource compiler (llvm-rc or rc.exe): the executables get no icon or version details");
    }
}
