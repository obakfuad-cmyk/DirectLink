//! Builds `dist/DirectLink.app`.

use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "../../crates/directlink-app/src/icon.rs"]
mod icon;

const IDENTIFIER: &str = "com.directlink.viewer";
/// Name in the icon set and size in pixels.
const ICONS: [(&str, u32); 10] = [
    ("16x16", 16),
    ("16x16@2x", 32),
    ("32x32", 32),
    ("32x32@2x", 64),
    ("128x128", 128),
    ("128x128@2x", 256),
    ("256x256", 256),
    ("256x256@2x", 512),
    ("512x512", 512),
    ("512x512@2x", 1024),
];

pub fn build_app() -> Result<PathBuf, String> {
    run(Command::new("cargo").args(["build", "--release", "-p", "directlink-mac", "--bin", "directlink-mac"]))?;
    let app = PathBuf::from("dist/DirectLink.app");
    let contents = app.join("Contents");
    let io = |e: std::io::Error| format!("The app could not be assembled: {e}");
    for dir in ["MacOS", "Resources"] {
        fs::create_dir_all(contents.join(dir)).map_err(io)?;
    }
    // Put in place by renaming, because macOS stops a program whose file changes under it.
    let (new, program) = (contents.join("MacOS/new"), contents.join("MacOS/DirectLink"));
    fs::copy("target/release/directlink-mac", &new).map_err(io)?;
    fs::rename(&new, &program).map_err(io)?;
    fs::write(contents.join("Info.plist"), info_plist()).map_err(io)?;
    write_icon(&contents.join("Resources/DirectLink.icns"))?;
    // Without a developer certificate. That is enough on the Mac that built it.
    run(Command::new("codesign").args(["--force", "--sign", "-", "--identifier", IDENTIFIER]).arg(&app))?;
    Ok(app)
}

fn run(command: &mut Command) -> Result<(), String> {
    match command.status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("{command:?} failed: {s}")),
        Err(e) => Err(format!("{command:?} could not start: {e}")),
    }
}

fn info_plist() -> String {
    let entries: String = [
        ("CFBundleName", "DirectLink"),
        ("CFBundleDisplayName", "DirectLink"),
        ("CFBundleExecutable", "DirectLink"),
        ("CFBundleIdentifier", IDENTIFIER),
        ("CFBundleIconFile", "DirectLink"),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleInfoDictionaryVersion", "6.0"),
        ("CFBundleShortVersionString", env!("CARGO_PKG_VERSION")),
        ("CFBundleVersion", env!("CARGO_PKG_VERSION")),
        ("LSMinimumSystemVersion", "13.0"),
        ("LSApplicationCategoryType", "public.app-category.utilities"),
        ("NSLocalNetworkUsageDescription", "DirectLink finds your computers on this network and connects to them."),
        ("NSDownloadsFolderUsageDescription", "DirectLink saves the files it receives in Downloads/DirectLink."),
    ]
    .iter()
    .map(|(key, value)| format!("    <key>{key}</key>\n    <string>{value}</string>\n"))
    .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
{entries}    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
"#
    )
}

fn write_icon(path: &Path) -> Result<(), String> {
    let set = Path::new("target/DirectLink.iconset");
    fs::create_dir_all(set).map_err(|e| e.to_string())?;
    for (name, size) in ICONS {
        write_png(&set.join(format!("icon_{name}.png")), size).map_err(|e| format!("The icon failed: {e}"))?;
    }
    run(Command::new("iconutil").args(["--convert", "icns", "--output"]).arg(path).arg(set))
}

fn write_png(path: &Path, size: u32) -> Result<(), Box<dyn std::error::Error>> {
    // Mac icons leave a tenth of the image free around the tile. The drawing leaves less.
    let tile = (size as f32 * 824.0 / 1024.0 * 256.0 / 236.0).round() as u32;
    let inset = (size - tile) / 2;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let at = |v: u32| v.checked_sub(inset).filter(|v| *v < tile);
            let [b, g, r, a] = at(x).zip(at(y)).map_or([0; 4], |(x, y)| icon::icon_pixel(tile, x, y));
            pixels.extend([r, g, b, a]);
        }
    }
    let mut encoder = png::Encoder::new(BufWriter::new(fs::File::create(path)?), size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&pixels)?;
    Ok(())
}
