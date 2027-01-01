//! Command-line viewer for the Mac.

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "macos")]
    return directlink_mac::cli::run();
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("This program is for the Mac. Use directlink-cli.");
        std::process::ExitCode::FAILURE
    }
}
