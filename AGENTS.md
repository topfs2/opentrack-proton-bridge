# AGENTS.md — Engineering Standards & Operating Manual

This repository contains **`opentrack-proton-bridge`**, a clean-room, pure-Rust bridge that exposes TrackIR (`NPClient64.dll`) and FreeTrack (`FreeTrackClient64.dll`) C ABIs inside Wine/Proton for OpenTrack UDP, paired with a Linux CLI for Steam/Proton prefix auto-discovery and registry installation.

All AI coding agents and human contributors **must** adhere to the standards below.

---

## 1. Project Mission & Workspace Architecture

* **Goal:** Let Windows flight simulators running under Wine/Proton on Linux receive 6DOF head tracking from OpenTrack's 48-byte UDP output (`127.0.0.1:4242` by default) without any Windows helper `.exe` or background threads, and provide a safe, idempotent Steam/Proton prefix installer.
* **Separation of Concerns:** The Windows/Wine DLL and the Linux installer CLI are kept in separate Cargo crates so the DLL has zero external crate dependencies and its unit tests run natively on Linux, while `build.rs` cross-compiles and embeds `NPClient64.dll` into the Linux installer binary.

```text
opentrack-proton-bridge/
├── AGENTS.md           # This file
├── Cargo.toml          # Linux installer library & CLI (excludes `dll`)
├── build.rs            # Cross-compiles `dll/` and embeds `NPClient64.dll`
├── docs/
│   └── GUIDE.md        # Configuration & advanced usage guide
├── src/
│   ├── lib.rs          # Library root
│   ├── wine_install.rs # Steam/Flatpak prefix discovery & user.reg patching
│   └── main.rs         # `opentrack-proton-bridge` CLI
└── dll/                # Standalone Windows/Wine DLL crate (excluded from root workspace)
    ├── Cargo.toml      # `NPClient64` cdylib (zero external dependencies)
    └── src/
        └── lib.rs      # TrackIR 5 & FreeTrack 64-bit C ABI + OpenTrack UDP receiver
```

### Boundary Rules
1. **DLL Isolation (`dll/`):** Must remain excluded from the root `Cargo.toml` (`exclude = ["dll"]`) with its own `[workspace]` table and zero third-party dependencies, so it cross-compiles cleanly to `x86_64-pc-windows-gnu` and its unit tests also run natively on Linux.
2. **Installer Purity (`src/`):** Must remain `#![forbid(unsafe_code)]` with no Windows target dependencies.

---

## 2. Rust Code Quality, Lints & Safety Rules

### 2.1 Language & Toolchain
* **Edition:** Rust 2024.
* **Toolchain:** Stable Rust (`cargo`, `rustc`, `clippy`, `rustfmt`), plus `x86_64-pc-windows-gnu` for building the DLL.

### 2.2 Lint Policy (`Cargo.toml` & `dll/Cargo.toml`)
* **`unsafe_code = "forbid"`** on the Linux installer crate (`Cargo.toml`).
* In `dll/`, `unsafe` is permitted only for the C ABI FFI entry points (`NP_*`, `FT*`, `DllMain`) and raw pointer/slice conversions; every `unsafe` block and `unsafe extern "system" fn` **must** document its invariants with a `/// # Safety` or `// SAFETY:` comment.
* **`unwrap_used = "deny"`**, **`expect_used = "deny"`**, **`panic = "deny"`**, and **`unimplemented = "deny"`** on both crates.
* **`dbg_macro = "warn"`** on the Linux installer crate.

### 2.3 Error Handling & Runtime Resilience
* **No Panics in Runtime Paths:** Never use `.unwrap()`, `.expect()`, or `panic!()` in DLL FFI entry points, UDP packet decoders, CSV key-table parsers, or Steam VDF/ACF/`user.reg` parsers.
* **Error Types:** Use `thiserror` for typed domain errors in library code (`wine_install.rs`). Use `anyhow` (with `.context("...")`) only at the top-level binary boundary (`main.rs`).
* **DLL & FFI Resilience:**
  * `DllMain` must only release the UDP socket on `DLL_PROCESS_DETACH` when `reserved.is_null()`, and must use `try_lock()` to avoid Windows/Wine loader-lock deadlocks.
  * `FTGetData` defers UDP socket binding until the 2nd poll so a single startup probe by a game that subsequently uses `NPClient64.dll` does not steal the port.
  * Malformed, truncated, or non-finite (`NaN`/`Inf`) UDP packets must be ignored silently without crashing or corrupting state.
* **Safe Registry Patching:** `install_to_prefix` must create a one-time `user.reg.opentrack-proton-bridge.bak` backup before modifying `user.reg`, write atomically via a temporary file + rename, and preserve unrelated sections and subkeys.

### 2.4 Real-Time & Hot-Path Safety (`dll/`)
* **Zero Hitching in `NP_GetData` / `FTGetData`:** Never perform disk I/O, blocking network calls, or unbounded heap allocations during pose polling. The UDP socket must be non-blocking, and rebind attempts on failure must be rate-limited.

---

## 3. Protocol, Units & ABI Conventions

* **OpenTrack UDP Input:** 48-byte Little-Endian `6 × f64` packets (`[x_cm, y_cm, z_cm, yaw_deg, pitch_deg, roll_deg]`) on `OPENTRACK_UDP_PORT` (default `4242`).
* **TrackIR 5 ABI (`NPClient64.dll`):**
  * `TrackIrData` is `#[repr(C)]` and exactly 68 bytes (verified by compile-time `assert!`).
  * Applies `tir5_cksum` (signed 16-bit SuperFastHash variant) over `TrackIrData` with `np_io_data = 0`, followed by the TrackIR Enhanced Mode reverse byte-stream XOR cipher when a non-zero key is loaded for the game's `profile_id`.
* **FreeTrack 2.2 ABI (`FreeTrackClient64.dll`):**
  * `FreeTrackData` is `#[repr(C)]` and exactly 92 bytes (verified by compile-time `assert!`).
  * Angles are in **radians** and translations in **millimeters** (unencrypted).
* **Sign Convention:** OpenTrack's 48-byte UDP output is normalized (`-pose[0]`) on receipt so `NP_GetData` and `FTGetData` consistently apply `-X, -Yaw, -Pitch` matching OpenTrack's `freetrack::pose()`.

---

## 4. Standard Development Workflow

Before finishing any task or submitting changes, agents **MUST** execute and pass all checks on **both** crates:

### Linux Installer Crate
```bash
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
cargo fmt --check
```

### Windows/Wine DLL Crate
```bash
cargo build --release --manifest-path dll/Cargo.toml --target x86_64-pc-windows-gnu
cargo clippy --manifest-path dll/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path dll/Cargo.toml
cargo fmt --manifest-path dll/Cargo.toml --check
```
