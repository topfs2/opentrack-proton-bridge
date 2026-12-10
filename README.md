# opentrack-proton-bridge

Drop-in TrackIR and FreeTrack head tracking for Windows flight sims running under Steam/Proton or Wine on Linux, powered by OpenTrack UDP.

## Why & How It Works

Normally, getting OpenTrack head tracking into a Wine/Proton game requires running a Windows helper executable inside the prefix or manually configuring registry entries. **opentrack-proton-bridge** replaces that with a single pure-Rust DLL and an automated installer:

```text
OpenTrack (Linux) ── UDP 127.0.0.1:4242 ──▶ NPClient64.dll / FreeTrackClient64.dll ──▶ Game (Wine/Proton)
```

- **No helper `.exe` or background threads:** The DLL runs directly inside the game process, polls a non-blocking UDP socket on each frame, and exposes both the **TrackIR 5** (`NPClient64.dll`) and **FreeTrack 2.2** (`FreeTrackClient64.dll`) **64-bit** C ABIs (32-bit `NPClient.dll` is not included).
- **Automatic prefix setup:** The Linux CLI discovers native and Flatpak Steam/Proton prefixes, installs the DLLs, backs up `user.reg`, and patches the required registry keys idempotently.

## Quick Start

### Option A: Prebuilt Binary (GitHub Releases)

Download the latest `opentrack-proton-bridge-v*-x86_64-linux-musl.tar.gz` from the [Releases](https://github.com/topfs2/opentrack-proton-bridge/releases) page and extract it. It is a single static Linux binary with `NPClient64.dll` already embedded (no Rust or MinGW-w64 required).

### Option B: Build from Source

#### 1. Prerequisites

Install Rust **1.88+** (`cargo`, `rustup`), the Windows GNU target, and a MinGW-w64 linker:

```bash
rustup target add x86_64-pc-windows-gnu
# Debian/Ubuntu: sudo apt install gcc-mingw-w64-x86-64
# Arch:          sudo pacman -S mingw-w64-gcc
# Fedora:        sudo dnf install mingw64-gcc
```

#### 2. Build

```bash
cargo build --release
```

This cross-compiles `NPClient64.dll` automatically and embeds it into the single `target/release/opentrack-proton-bridge` binary.

### Configure OpenTrack & Install to a Game

1. In **OpenTrack**, set **Output → UDP over network** to `127.0.0.1`, port `4242`.
2. Make sure the target game is **closed** (so `wineserver` does not overwrite `user.reg`).
3. List discovered Steam/Proton games (read-only) and install by App ID (e.g. `223750` for DCS World):

```bash
./opentrack-proton-bridge
./opentrack-proton-bridge --app-id 223750 --install
```

*(Running with `--app-id <ID>` or `--prefix <PATH>` without `--install` / `--uninstall` only inspects the prefix without modifying it.)*

Launch the game and head tracking should work immediately.

## Uninstall

```bash
./opentrack-proton-bridge --app-id 223750 --uninstall
```

## More Documentation

See [docs/GUIDE.md](docs/GUIDE.md) for:

- Custom Wine / Lutris / Bottles prefixes (`--prefix`) and custom DLL paths (`--dll`)
- TrackIR Enhanced Mode encryption keys (`--keys` / `np_keys.csv`)
- Environment variables (`OPENTRACK_UDP_BIND`, `OPENTRACK_UDP_PORT`, `NPCLIENT_KEYS_PATH`)
- Registry changes, backups, and troubleshooting

## License

Dual-licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.

*Note: TrackIR is a trademark of NaturalPoint, Inc. This project is an independent, clean-room interoperability bridge and is not affiliated with or endorsed by NaturalPoint.*
