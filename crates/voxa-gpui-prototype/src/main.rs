#[cfg(any(test, target_os = "macos"))]
mod host;
#[cfg(any(test, target_os = "macos"))]
mod process;
mod startup;
// Opt-in lifecycle host. The legacy dictation app remains the default.
#[cfg(target_os = "macos")]
mod a11y;
#[cfg(target_os = "macos")]
mod bridge;
#[cfg(target_os = "macos")]
mod controls;
#[cfg(target_os = "macos")]
mod demo;
#[cfg(target_os = "macos")]
mod desktop;
#[cfg(target_os = "macos")]
mod feedback;
#[cfg(target_os = "macos")]
mod history;
#[cfg(target_os = "macos")]
mod home;
#[cfg(target_os = "macos")]
mod insights;
#[cfg(target_os = "macos")]
mod models;
#[cfg(target_os = "macos")]
mod navigation;
#[cfg(target_os = "macos")]
mod output;
#[cfg(target_os = "macos")]
mod overlay;
#[cfg(target_os = "macos")]
mod preferences;
#[cfg(target_os = "macos")]
mod preview;
#[cfg(target_os = "macos")]
mod recording;
#[cfg(target_os = "macos")]
mod shortcuts;
#[cfg(target_os = "macos")]
mod system;
#[cfg(target_os = "macos")]
mod theme;
#[cfg(target_os = "macos")]
mod windows;
#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--prototype-child")) {
        // Exit on EOF if the host disappears without a normal quit.
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        return std::process::ExitCode::SUCCESS;
    }
    desktop::run()
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("The GPUI lifecycle prototype currently requires macOS.");
    std::process::ExitCode::FAILURE
}
