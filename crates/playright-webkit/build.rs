use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let swift_dir = manifest_dir.join("../../swift/playright-webkit");
    let main_swift = swift_dir.join("main.swift");
    let bridging_h = swift_dir.join("bridging.h");

    println!("cargo:rerun-if-changed={}", main_swift.display());
    println!("cargo:rerun-if-changed={}", bridging_h.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let built_bin = out_dir.join("playright-webkit");

    let status = Command::new("swiftc")
        .args([
            "-O",
            "-import-objc-header",
            bridging_h.to_str().unwrap(),
            main_swift.to_str().unwrap(),
            "-o",
            built_bin.to_str().unwrap(),
        ])
        .status()
        .expect("failed to invoke swiftc to compile playright-webkit helper");
    assert!(
        status.success(),
        "swiftc failed compiling playright-webkit helper"
    );

    if env::var("PROFILE").as_deref() == Ok("release") {
        let _ = Command::new("strip").arg(&built_bin).status();
    }

    // Copy adjacent to target/<profile>/playright for standalone binary distribution
    if let Some(profile_dir) = out_dir.ancestors().nth(3) {
        let sibling = profile_dir.join("playright-webkit");
        let _ = std::fs::copy(&built_bin, &sibling);
    }

    println!(
        "cargo:rustc-env=PLAYRIGHT_WEBKIT_BUILT_BIN={}",
        built_bin.display()
    );
}
