#[cfg(any(test, target_os = "macos"))]
mod process;
// Opt-in lifecycle host. The legacy dictation app remains the default.
#[cfg(target_os = "macos")]
mod desktop;
#[cfg(target_os = "macos")]
mod navigation;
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
