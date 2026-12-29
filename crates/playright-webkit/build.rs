use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const SWIFT_CACHE_VERSION: &[u8] = b"playright-webkit-swift-cache-v1";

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

    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let is_release = profile == "release";
    // Release keeps size-optimized dead-stripped builds; non-release (debug/test/clippy) uses
    // -Onone for 3-4x faster Swift compilation.
    let opt_flags: &[&str] = if is_release {
        &["-Osize", "-Xlinker", "-dead_strip"]
    } else {
        &["-Onone"]
    };

    // Older Cargo uses target/<profile>/build/<pkg>-<hash>/out while newer Cargo uses
    // target/<profile>/build/<pkg>/<hash>/out; climbing to `build`'s parent handles both.
    let profile_dir = out_dir
        .ancestors()
        .find(|p| p.file_name().and_then(|s| s.to_str()) == Some("build"))
        .and_then(|b| b.parent())
        .map(Path::to_path_buf);

    let cache_path = derive_target_dir(profile_dir.as_deref()).and_then(|target_dir| {
        let key = compute_cache_key(&main_swift, &bridging_h, &swift_target, &profile, opt_flags)?;
        Some(target_dir.join("swift-cache").join(key))
    });

    let cache_hit = cache_path.as_deref().is_some_and(|cached| {
        is_valid_cached_binary(cached) && atomic_copy(cached, &built_bin).is_ok()
    });

    if !cache_hit {
        let tmp_built = out_dir.join(format!("playright-webkit.build.{}", unique_suffix()));
        let mut cmd = Command::new("swiftc");
        cmd.args(opt_flags).args([
            "-target",
            &swift_target,
            "-import-objc-header",
            bridging_h.to_str().unwrap(),
            main_swift.to_str().unwrap(),
            "-o",
            tmp_built.to_str().unwrap(),
        ]);
        let status = cmd
            .status()
            .expect("failed to invoke swiftc to compile playright-webkit helper");
        if !status.success() {
            let _ = std::fs::remove_file(&tmp_built);
            panic!("swiftc failed compiling playright-webkit helper");
        }

        if is_release {
            let _ = Command::new("strip").arg(&tmp_built).status();
            let cs = Command::new("codesign")
                .args(["-s", "-", "--force"])
                .arg(&tmp_built)
                .status()
                .expect("failed to invoke codesign for playright-webkit helper");
            if !cs.success() {
                let _ = std::fs::remove_file(&tmp_built);
                panic!("codesign failed for playright-webkit helper");
            }
        }

        if let Some(cached) = cache_path.as_deref() {
            if let Some(cache_dir) = cached.parent() {
                if std::fs::create_dir_all(cache_dir).is_ok() {
                    let _ = atomic_copy(&tmp_built, cached);
                }
            }
        }

        if std::fs::rename(&tmp_built, &built_bin).is_err() {
            let copy_res = atomic_copy(&tmp_built, &built_bin);
            let _ = std::fs::remove_file(&tmp_built);
            copy_res.expect("failed to place compiled playright-webkit helper into OUT_DIR");
        }
    }

    // Copy adjacent to target/<profile>/playright for standalone binary distribution via atomic rename.
    if let Some(profile_dir) = profile_dir.as_deref() {
        let sibling = profile_dir.join("playright-webkit");
        let _ = atomic_copy(&built_bin, &sibling);
    }

    println!(
        "cargo:rustc-env=PLAYRIGHT_WEBKIT_BUILT_BIN={}",
        built_bin.display()
    );
}

fn derive_target_dir(profile_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    let parent = profile_dir?.parent()?;
    // Handle cross-target layouts: target/<triple>/<profile>/build/... -> target/
    if let Some(grandparent) = parent.parent() {
        if grandparent.file_name().and_then(|n| n.to_str()) == Some("target") {
            return Some(grandparent.to_path_buf());
        }
    }
    Some(parent.to_path_buf())
}

fn compute_cache_key(
    main_swift: &Path,
    bridging_h: &Path,
    swift_target: &str,
    profile: &str,
    opt_flags: &[&str],
) -> Option<String> {
    let main_bytes = std::fs::read(main_swift).ok()?;
    let bridging_bytes = std::fs::read(bridging_h).ok()?;
    let swift_ver_out = Command::new("swiftc").arg("--version").output().ok()?;
    if !swift_ver_out.status.success() {
        return None;
    }

    let mut hasher = Sha256::new();
    hasher.update_framed(SWIFT_CACHE_VERSION);
    hasher.update_framed(&main_bytes);
    hasher.update_framed(&bridging_bytes);
    hasher.update_framed(swift_target.as_bytes());
    hasher.update_framed(profile.as_bytes());
    hasher.update_framed(&swift_ver_out.stdout);
    hasher.update_framed(&swift_ver_out.stderr);
    for flag in opt_flags {
        hasher.update_framed(flag.as_bytes());
    }
    Some(hasher.finish_hex())
}

fn is_valid_cached_binary(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}.{nanos}", std::process::id())
}

fn atomic_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("playright-webkit");
    let tmp = dst.with_file_name(format!(".{name}.tmp.{}", unique_suffix()));
    if let Err(err) = std::fs::copy(src, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Minimal FIPS 180-4 SHA-256 so `build.rs` needs no extra build-dependencies.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update_framed(&mut self, data: &[u8]) {
        self.update(&(data.len() as u64).to_be_bytes());
        self.update(data);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in chunks.by_ref() {
            let mut block = [0u8; 64];
            block.copy_from_slice(chunk);
            self.compress(&block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in w[..16].iter_mut().enumerate() {
            let off = i * 4;
            *word = u32::from_be_bytes([
                block[off],
                block[off + 1],
                block[off + 2],
                block[off + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let delta = [a, b, c, d, e, f, g, h];
        for (slot, add) in self.state.iter_mut().zip(delta) {
            *slot = slot.wrapping_add(add);
        }
    }

    fn finish_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        let pad_zeros = if self.buf_len <= 56 {
            56 - self.buf_len
        } else {
            64 - self.buf_len + 56
        };
        let zeros = [0u8; 64];
        let mut remaining = pad_zeros;
        while remaining > 0 {
            let n = remaining.min(64);
            self.update(&zeros[..n]);
            remaining -= n;
        }
        self.update(&bit_len.to_be_bytes());

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }
}
