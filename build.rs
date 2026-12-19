fn main() {
    // Build scripts run on the host, so read Cargo's target metadata rather
    // than using cfg!(target_os = ...). Cross-compiling to another OS must not
    // invoke Xcode or link macOS frameworks.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    println!("cargo:rerun-if-changed=src/audio_file.h");
    println!("cargo:rerun-if-changed=src/library_ui.h");
    println!("cargo:rerun-if-changed=src/context.h");
    for name in [
        "meetings_ui.h",
        "meeting_audio.h",
        "output.h",
        "output_ui.h",
        "capture.h",
        "media.h",
        "ducking.h",
        "spacing.h",
        "pasteboard.h",
        "shortcuts.h",
        "recording.h",
    ] {
        println!("cargo:rerun-if-changed=src/{name}");
    }
    println!("cargo:rerun-if-changed=src/intelligence.h");
    println!("cargo:rerun-if-changed=src/mac.m");
    println!("cargo:rerun-if-changed=src/tagger.m");
    println!("cargo:rerun-if-changed=src/preferences.h");
    println!("cargo:rerun-if-changed=src/dashboard.h");
    cc::Build::new()
        .file("src/mac.m")
        .file("src/tagger.m")
        .define("VOXA_MODEL", None)
        .flag("-fobjc-arc")
        .flag("-fblocks")
        .compile("voxa_mac");
    for lib in [
        "Cocoa",
        "CoreML",
        "CoreMedia",
        "ScreenCaptureKit",
        "CoreAudio",
        "ServiceManagement",
        "Carbon",
        "AVFoundation",
        "AudioToolbox",
        "ApplicationServices",
    ] {
        println!("cargo:rustc-link-lib=framework={lib}");
    }
}
