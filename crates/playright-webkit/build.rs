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
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let swift_arch = match target_arch.as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other if !other.is_empty() => other,
        _ => "arm64",
    };
    let swift_target = format!("{swift_arch}-apple-macosx12.0");

    let status = Command::new("swiftc")
        .args([
            // Optimized for size: the helper mostly waits on WebKit, and its hot path (copying
            // a captured frame into shared memory) is a memcpy either way.
            "-Osize",
            "-Xlinker",
            "-dead_strip",
            "-target",
            &swift_target,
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
        let cs = Command::new("codesign")
            .args(["-s", "-", "--force"])
            .arg(&built_bin)
            .status()
            .expect("failed to invoke codesign for playright-webkit helper");
        assert!(
            cs.success(),
            "codesign failed for playright-webkit helper"
        );
    }

    // Copy adjacent to target/<profile>/playright for standalone binary distribution via atomic rename.
    // Older Cargo uses target/<profile>/build/<pkg>-<hash>/out while newer Cargo uses
    // target/<profile>/build/<pkg>/<hash>/out; climbing to `build`'s parent handles both.
    if let Some(profile_dir) = out_dir
        .ancestors()
        .find(|p| p.file_name().and_then(|s| s.to_str()) == Some("build"))
        .and_then(|b| b.parent())
    {
        let sibling = profile_dir.join("playright-webkit");
        let tmp_sibling = profile_dir.join(format!("playright-webkit.tmp.{}", std::process::id()));
        if std::fs::copy(&built_bin, &tmp_sibling).is_ok()
            && std::fs::rename(&tmp_sibling, &sibling).is_err()
        {
            let _ = std::fs::remove_file(&tmp_sibling);
        }
    }

    println!(
        "cargo:rustc-env=PLAYRIGHT_WEBKIT_BUILT_BIN={}",
        built_bin.display()
    );
}
