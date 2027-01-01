#[cfg(target_os = "macos")]
mod mac;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check-env") | None => {
            check_env();
            ExitCode::SUCCESS
        }
        Some("build-driver") => {
            if build_driver() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Some("package") => {
            if package_release() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        #[cfg(target_os = "macos")]
        Some("mac-app") => match mac::build_app() {
            Ok(path) => {
                println!("Built {}", path.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        Some("help") | Some("-h") | Some("--help") => {
            print_help();
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("Unknown xtask subcommand: {other}");
            print_help();
            ExitCode::FAILURE
        }
    }
}

fn print_help() {
    println!("DirectLink xtask build automation");
    println!("Usage:");
    println!("  cargo xtask check-env     Inspect MSVC, Windows SDK, and WDK availability");
    println!("  cargo xtask build-driver  Build companion KMDF VHF / UMDF IddCx drivers (requires WDK)");
    println!("  cargo xtask package       Assemble distributable dist/DirectLink-win64/ package");
    println!("  cargo xtask mac-app       Build dist/DirectLink.app (on a Mac)");
}

fn find_windows_kits_root() -> Option<PathBuf> {
    let candidates = [
        env::var_os("ProgramFiles(x86)").map(|p| PathBuf::from(p).join("Windows Kits").join("10")),
        env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join("Windows Kits").join("10")),
    ];
    candidates.into_iter().flatten().find(|p| p.is_dir())
}

fn find_vhf_header(kits_root: &Path) -> Option<PathBuf> {
    let include_dir = kits_root.join("Include");
    let entries = fs::read_dir(include_dir).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path().join("km").join("vhf.h"))
        .filter(|p| p.is_file())
        .collect();
    versions.sort();
    versions.pop()
}

fn find_vs_build_tools() -> bool {
    let candidates = [
        env::var_os("ProgramFiles(x86)")
            .map(|p| PathBuf::from(p).join("Microsoft Visual Studio").join("2022")),
        env::var_os("ProgramFiles")
            .map(|p| PathBuf::from(p).join("Microsoft Visual Studio").join("2022")),
    ];
    candidates.into_iter().flatten().any(|p| p.is_dir())
}

fn check_env() {
    println!("DirectLink environment check:");
    let has_vs = find_vs_build_tools();
    println!("  Visual Studio 2022 / Build Tools: {}", if has_vs { "found" } else { "not found" });

    match find_windows_kits_root() {
        Some(kits) => {
            println!("  Windows Kits 10: {}", kits.display());
            match find_vhf_header(&kits) {
                Some(vhf) => println!("  WDK VHF header: found ({})", vhf.display()),
                None => {
                    println!("  WDK VHF header: not found (optional — required only for driver builds)");
                    println!("    Core Rust workspace builds and tests do NOT require the WDK.");
                }
            }
        }
        None => {
            println!("  Windows Kits 10: not found");
        }
    }
}

fn build_driver() -> bool {
    let Some(kits) = find_windows_kits_root() else {
        eprintln!("Windows Kits 10 not found. Install the Windows SDK and WDK to build drivers.");
        return false;
    };
    let Some(vhf) = find_vhf_header(&kits) else {
        eprintln!("WDK km\\vhf.h not found under {}.", kits.display());
        eprintln!("Install the Windows Driver Kit (WDK) matching your Windows SDK version,");
        eprintln!("then re-run `cargo xtask build-driver`.");
        eprintln!("Note: Without the driver, DirectLink runs cleanly in Portable Input Mode (SendInput fallback).");
        return false;
    };
    println!("Found WDK VHF header: {}", vhf.display());
    println!("Driver projects ready under:");
    println!("  drivers/directlink-vhf/   (KMDF VHF Composite Keyboard/Mouse/Gamepad + 500ms watchdog)");
    println!("  drivers/directlink-iddcx/ (UMDF 2 IddCx 1.4+ Virtual Display Driver)");
    println!("To compile and test-sign in an elevated WDK Developer Command Prompt:");
    println!("  1. bcdedit /set testsigning on   (and reboot once)");
    println!("  2. makecert -r -pe -ss PrivateCertStore -n \"CN=DirectLink Test\" DirectLinkTest.cer");
    println!("  3. signtool sign /a /s PrivateCertStore /n \"DirectLink Test\" /t http://timestamp.digicert.com directlink-vhf.sys");
    println!("  4. pnputil /add-driver drivers\\directlink-vhf\\directlink-vhf.inf /install");
    true
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else {
            fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

fn package_release() -> bool {
    let gui_src = Path::new("target/release/DirectLink.exe");
    let cli_src = Path::new("target/release/directlink-cli.exe");
    if !gui_src.is_file() || !cli_src.is_file() {
        eprintln!("Release binaries missing. Run `cargo build --release --workspace --offline` first.");
        return false;
    }

    let out_dir = Path::new("dist/DirectLink-win64");
    // Files are overwritten in place: the folder may hold files of the user's own, and a running copy
    // would leave a half-deleted folder behind.
    if let Err(e) = fs::create_dir_all(out_dir) {
        eprintln!("Failed to create {}: {e}", out_dir.display());
        return false;
    }

    let gui_dst = out_dir.join("DirectLink.exe");
    let cli_dst = out_dir.join("directlink-cli.exe");
    if let Err(e) = fs::copy(gui_src, &gui_dst).and_then(|_| fs::copy(cli_src, &cli_dst)) {
        eprintln!("Failed to copy executables: {e}");
        eprintln!("If DirectLink is running, quit it from its notification area icon and try again.");
        return false;
    }

    if Path::new("drivers").is_dir() {
        if let Err(e) = copy_dir_recursive(Path::new("drivers"), &out_dir.join("drivers")) {
            eprintln!("Failed to copy drivers/: {e}");
            return false;
        }
    }

    let readme = "\
DirectLink 0.1.0 for Windows x64
================================

Remote desktop between your own PCs. No account and no central server.

Both computers must run this version. It also works with DirectLink for Mac.

Connect two PCs
---------------
1. Open `DirectLink.exe` on both PCs. Nothing needs installing.
2. On the PC you want to reach, open `This PC`, turn on `Allow connections to this PC` and
   choose `Show code`.
3. On the PC you are using, open `Computers`, choose `Add a computer` and type the code.
   On another network, add the address of the other PC as well.
4. From then on, click the PC under `Computers`. No code is needed.

Pairing works one way: the PC that typed the code can reach the one that showed it. To go both
ways, pair once in each direction.

To reach the PC after a restart, also turn on `Start when I sign in to Windows` there.

While connected
---------------
- Move the pointer to the top edge for the toolbar: monitors, quality, sound, files, full screen.
- Drop files on the window to send them, or get files with the download button in the toolbar.
  They arrive in `Downloads\\DirectLink`.
- Ctrl+Shift+M                  Show or hide the toolbar
- Ctrl+Alt+Shift+F              Full screen
- Ctrl+Alt+Shift+Backspace      On the PC being controlled: cut everyone off at once

Typing Bangla
-------------
By default the other PC receives plain key presses and uses its own layout. To type with Avro on
the PC in front of you, set `Settings > Keyboard > Typing` to `This PC's layout`.
For Avro on the other PC with its own preview and F12 switching, build and test-sign
`drivers/directlink-vhf/` with the Windows Driver Kit, then run `install-vhf-driver.ps1` as
administrator.

Command line (`directlink-cli.exe`)
-----------------------------------
  pair <CODE> [HOST_IP]             Pair with a code
  connect TARGET                    Connect to an address or dl1:// link and print statistics
  host [--port P] [--unattended]    Share this PC without a window
  peers                             List saved computers
  ticket                            Print a dl1:// connection link, valid for a day
  unattended enable|disable|status  Start with Windows
  service uninstall                 Remove the service an earlier version registered
  relay [--bind ADDR]               Run a relay of your own
  status                            Show graphics, monitors and video codecs
  bench-net [--quick]               Measure network latency under load
  stream-test                       Measure capture, video and audio on this PC
";
    if let Err(e) = fs::write(out_dir.join("README.txt"), readme) {
        eprintln!("Failed to write README.txt: {e}");
        return false;
    }

    let install_ps1 = "\
# Elevated helper for installing a compiled, test-signed DirectLink VHF Virtual Keyboard Driver
# Requires WDK build output directlink-vhf.sys alongside drivers\\directlink-vhf\\directlink-vhf.inf
param([string]$InfPath = \".\\drivers\\directlink-vhf\\directlink-vhf.inf\")
if (-not ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error \"Run this script from an elevated (Administrator) PowerShell prompt.\"
    exit 1
}
Write-Host \"To enable test-signed drivers once: bcdedit /set testsigning on  (then reboot)\"
Write-Host \"Installing $InfPath...\"
pnputil /add-driver $InfPath /install
";
    if let Err(e) = fs::write(out_dir.join("install-vhf-driver.ps1"), install_ps1) {
        eprintln!("Failed to write install-vhf-driver.ps1: {e}");
        return false;
    }

    let gui_size = fs::metadata(&gui_dst).map(|m| m.len()).unwrap_or(0);
    let cli_size = fs::metadata(&cli_dst).map(|m| m.len()).unwrap_or(0);
    let info = format!(
        "DirectLink-win64 v0.1.0 Package\nDirectLink.exe      {gui_size} bytes\ndirectlink-cli.exe  {cli_size} bytes\n"
    );
    let _ = fs::write(out_dir.join("PACKAGE-INFO.txt"), info);

    println!("Packaged DirectLink cleanly at {}", out_dir.display());
    println!("  DirectLink.exe      ({:.2} MiB)", gui_size as f64 / (1024.0 * 1024.0));
    println!("  directlink-cli.exe  ({:.2} MiB)", cli_size as f64 / (1024.0 * 1024.0));
    true
}
