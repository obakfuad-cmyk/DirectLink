//! DirectLink for the Mac. Takes the name or address of a computer to connect to at once.

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "macos")]
    return directlink_mac::app::run(std::env::args().nth(1));
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("This program is for the Mac. Use DirectLink.exe.");
        std::process::ExitCode::FAILURE
    }
}
