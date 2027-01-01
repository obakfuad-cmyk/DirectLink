# DirectLink

Remote desktop between your own computers, for Windows and macOS. See and control one computer from another, with sound, a shared clipboard and files both ways. There is no account and no central server: the computers connect directly to each other.

![The Computers page, with saved and nearby computers](docs/computers.png)

## Features

- **View and control** a Windows PC or a Mac, from either one
- **Low latency:** hardware video encoding and decoding, up to 60 frames a second
- **Several monitors:** switch between them in the toolbar
- **Sound** from the other computer
- **Shared clipboard** for text
- **Files both ways:** drop them on the window, or use the toolbar
- **Pairing with a 6-digit code**, needed only once for each computer
- **Permissions:** choose whether connected computers may see the screen, use the keyboard and mouse, hear sound, share the clipboard and exchange files
- Light and dark appearance

## Install

Download the latest version from the [Releases](../../releases) page. Both computers must run the same version.

### Windows

Requires 64-bit Windows 10 or 11.

1. Download the `windows-x64` zip and extract it.
2. Open `DirectLink.exe`. Nothing needs installing.
3. If Windows shows "Windows protected your PC", choose **More info**, then **Run anyway**. The app is not signed with a paid certificate.
4. If the firewall asks, allow DirectLink on the networks you use.

### Mac

Requires an Apple silicon Mac with macOS 13 or later.

1. Download the `mac-arm64` zip, extract it and move `DirectLink.app` to **Applications**.
2. Open it. macOS will refuse the first time, because the app is not signed with an Apple developer certificate. Go to **System Settings → Privacy & Security** and choose **Open Anyway**.
3. To share the Mac's screen, open **This Mac** in DirectLink and allow the two permissions it lists: **Screen & System Audio Recording** and **Accessibility**. Then quit DirectLink and open it again. Only viewing other computers needs neither.

After an update, macOS may ask for these permissions again.

## Connect two computers

1. Open DirectLink on both.
2. On the computer you want to **reach**, open **This PC** or **This Mac**, turn on **Allow connections** and choose **Show code**.
3. On the computer you are **using**, open **Computers**, choose **Add a computer** and type the code.

From then on, click the computer under **Computers**. No code is needed.

Pairing works one way: the computer that typed the code can reach the one that showed it. To go both ways, pair once in each direction.

On different networks, also enter the address of the other computer. UDP port 44330 must be reachable there, for example through a VPN or port forwarding.

![The This PC page, with a pairing code and a connected computer](docs/this_pc.png)

## While connected

Move the pointer to the top edge of the window to open the toolbar. It has the monitors, picture quality, sound, sending and getting files, and full screen.

Received files are saved in `Downloads/DirectLink`.

| Action | Windows | Mac |
|---|---|---|
| Show or hide the toolbar | `Ctrl+Shift+M` | `⌃⌘M` |
| Full screen | `Ctrl+Alt+Shift+F` | `⌃⌘F` |
| Cut off everyone connected to this computer | `Ctrl+Alt+Shift+Backspace` | `⌃⌥⇧⌫` |

Modifier keys between the two systems:

- **Mac controlling a PC:** `⌘` acts as `Ctrl`, so `⌘C` copies. A setting turns it into the Windows key.
- **PC controlling a Mac:** `Ctrl` acts as `⌘`, and the Windows key acts as `⌃`.

## Security

- All traffic is encrypted, and both computers prove who they are with their own keys.
- Unknown computers are refused, unless you turn on **Ask me about unknown computers**.
- A pairing code works once and expires after five minutes. Repeated wrong codes close pairing.
- Anyone you pair with can control the computer as far as its permissions allow. Only pair with computers you trust.
- Each computer's identity and pairings are stored in `%LOCALAPPDATA%\DirectLink` on Windows and `~/Library/Application Support/DirectLink` on a Mac. Never share these files.

## Known limits

- Tested mainly on one local network, between one PC and one Mac. Connections over the internet and HDR screens have not been tested.
- **Avro Keyboard** on a remote PC ignores keys typed from another computer. To type Bangla there, set **Settings → Typing** to this computer's layout and use a Bangla keyboard on the computer in front of you.
- Names in Bangla show some vowel signs in the wrong place in DirectLink's own windows.
- On a Mac, `⌘Tab`, `⌘Space` and other macOS shortcuts stay on the Mac while you control another computer.
- Folders cannot be sent. Zip them first.

## Build from source

You need [Rust](https://rustup.rs). Development uses version 1.101.

**Windows**, with the Visual Studio C++ build tools:

```sh
cargo test --workspace
cargo build --release --workspace
cargo xtask package
```

The result is in `dist/DirectLink-win64`.

**Mac**, with the Xcode command-line tools:

```sh
cargo xtask mac-app
```

The result is `dist/DirectLink.app`. Do not use `--workspace` on a Mac, because the Windows crates cannot be built there.

| Folder | Contents |
|---|---|
| `crates/directlink-app` | Sessions, settings and interface, shared by both systems |
| `crates/directlink-core`, `-proto`, `-net`, `-crypto`, `-fec`, `-files`, `-media` | Shared building blocks: protocol, network, pairing, error correction, files and software codecs |
| `crates/directlink-win-*` | Windows app, capture, codecs, input and sound |
| `crates/directlink-mac*` | Mac app, capture, codecs, input and sound |
| `drivers` | Experimental Windows drivers, not needed and not built by default |
| `xtask` | Packaging |

Notes on the Mac version are in [MAC_PORT.md](MAC_PORT.md).
