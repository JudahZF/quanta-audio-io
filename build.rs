//! Builds the AUHAL shim only with a native Apple SDK.

fn main() {
    println!("cargo:rerun-if-changed=csrc/qa_audio_io.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    if !std::env::var("HOST").is_ok_and(|host| host.contains("apple-darwin")) {
        println!(
            "cargo:warning=AUHAL C shim skipped: an Apple SDK is required; this build can only type-check Rust"
        );
        return;
    }
    let sdk = std::process::Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output();
    let Ok(sdk) = sdk else {
        println!("cargo:warning=AUHAL C shim skipped: xcrun is unavailable");
        return;
    };
    if !sdk.status.success() {
        println!("cargo:warning=AUHAL C shim skipped: no macOS SDK is available");
        return;
    }
    let sdk_path = String::from_utf8_lossy(&sdk.stdout);
    cc::Build::new()
        .file("csrc/qa_audio_io.c")
        .flag("-std=c11")
        .flag("-isysroot")
        .flag(sdk_path.trim())
        .flag("-mmacosx-version-min=14.4")
        .flag("-Werror=unguarded-availability")
        .compile("quanta_audio_io");
    for framework in ["CoreAudio", "AudioToolbox", "CoreFoundation"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
