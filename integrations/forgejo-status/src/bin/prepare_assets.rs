//! Build-time bridge for wasm-bindgen. Application behavior remains in Rust.
use std::{env, fs, io::Write, path::Path, process::Command};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let bindgen = args.next().ok_or("expected wasm-bindgen path")?;
    let wasm = args.next().ok_or("expected compiled wasm path")?;
    let output = args.next().ok_or("expected output directory")?;
    if args.next().is_some() {
        return Err("unexpected argument".into());
    }
    let status = Command::new(bindgen)
        .args(["--target", "web", "--out-dir"])
        .arg(&output)
        .arg(wasm)
        .status()?;
    if !status.success() {
        return Err("wasm-bindgen failed".into());
    }
    // This module is generated build glue: wasm-bindgen exports the initializer.
    let mut file = fs::File::create(Path::new(&output).join("start.js"))?;
    file.write_all(b"import init from './uiququ_browser.js';\ninit();\n")?;
    Ok(())
}
