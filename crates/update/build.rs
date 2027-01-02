use std::process::Command;

include!("../../tools/build/release.rs");

fn main() {
    for name in ["SHADOWLESS_VERSION", "SHADOWLESS_BUILD_NUMBER", "SHADOWLESS_RUNTIME_EPOCH"] {
        println!("cargo:rustc-env={name}={}", release_value(name));
    }
    println!("cargo:rerun-if-env-changed=SHADOWLESS_GIT_HASH");
    println!("cargo:rerun-if-env-changed=SHADOWLESS_UPDATES_URL");

    let git_hash = std::env::var("SHADOWLESS_GIT_HASH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "--short=7", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "dev".to_owned());

    println!("cargo:rustc-env=SHADOWLESS_RESOLVED_GIT_HASH={git_hash}");
}
