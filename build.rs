use std::env;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const WINDOWS_TARGET: &str = "x86_64-pc-windows-gnu";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=dll/Cargo.toml");
    println!("cargo:rerun-if-changed=dll/src/lib.rs");

    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR not set")?);
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").ok_or("OUT_DIR not set")?);
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());

    let dll_manifest = manifest_dir.join("dll/Cargo.toml");
    let dll_target_dir = out_dir.join("dll-target");

    let status = Command::new(cargo)
        .arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(&dll_manifest)
        .arg("--target")
        .arg(WINDOWS_TARGET)
        .arg("--target-dir")
        .arg(&dll_target_dir)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .status()?;

    if !status.success() {
        return Err(format!(
            "failed to build NPClient64.dll for `{WINDOWS_TARGET}` (ensure `rustup target add {WINDOWS_TARGET}` and a MinGW-w64 linker are installed)"
        )
        .into());
    }

    let built_dll = dll_target_dir
        .join(WINDOWS_TARGET)
        .join("release")
        .join("NPClient64.dll");
    let embedded_dll = out_dir.join("NPClient64.dll");
    fs::copy(&built_dll, &embedded_dll)?;

    Ok(())
}
