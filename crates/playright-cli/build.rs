use std::env;
use std::fs;
use std::path::PathBuf;

const SPA_ASSETS: &[(&str, &str)] = &[
    ("assets/visual_review.html", "visual_review.min.html"),
    ("assets/html_reporter.html", "html_reporter.min.html"),
    ("assets/watch.html", "watch.min.html"),
    ("assets/ui_mode.html", "ui_mode.min.html"),
    ("assets/trace_viewer.html", "trace_viewer.min.html"),
];

/// Strips redundant blank lines and leading/trailing indentation outside `<script>`,
/// `<pre>`, and `<textarea>` blocks while preserving 100% of CSP headers, element IDs,
/// placeholders, and JavaScript logic verbatim.
fn minify_html_asset(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut in_script = false;
    let mut in_pre = false;
    let mut in_textarea = false;

    for line in src.lines() {
        let lower = line.to_ascii_lowercase();
        let trimmed_lower = lower.trim_start();
        let opens_script = lower.contains("<script");
        let closes_script =
            trimmed_lower.starts_with("</script>") || (opens_script && lower.contains("</script>"));
        let opens_pre = lower.contains("<pre");
        let closes_pre =
            trimmed_lower.starts_with("</pre>") || (opens_pre && lower.contains("</pre>"));
        let opens_textarea = lower.contains("<textarea");
        let closes_textarea = trimmed_lower.starts_with("</textarea>")
            || (opens_textarea && lower.contains("</textarea>"));

        if opens_script {
            in_script = true;
        }
        if opens_pre {
            in_pre = true;
        }
        if opens_textarea {
            in_textarea = true;
        }

        if in_script || in_pre || in_textarea {
            out.push_str(line);
            out.push('\n');
        } else {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                out.push_str(trimmed);
                out.push('\n');
            }
        }

        if closes_script {
            in_script = false;
        }
        if closes_pre {
            in_pre = false;
        }
        if closes_textarea {
            in_textarea = false;
        }
    }
    out
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    for &(rel_src, out_name) in SPA_ASSETS {
        println!("cargo:rerun-if-changed={rel_src}");
        let src_path = manifest_dir.join(rel_src);
        let raw = fs::read_to_string(&src_path).unwrap_or_else(|e| {
            panic!("failed to read SPA asset {}: {e}", src_path.display());
        });
        let minified = minify_html_asset(&raw);
        let dest = out_dir.join(out_name);
        fs::write(&dest, minified).unwrap_or_else(|e| {
            panic!("failed to write minified SPA asset {}: {e}", dest.display());
        });
    }
}
