use std::process::Command;

use playright_protocol::{parse_batch_step, BatchStep, EngineKind};

fn playright_bin() -> &'static str {
    env!("CARGO_BIN_EXE_playright")
}

#[test]
fn cli_ios_help_lists_all_subcommands() {
    let out = Command::new(playright_bin())
        .args(["ios", "--help"])
        .output()
        .expect("spawn playright ios --help");
    assert!(
        out.status.success(),
        "playright ios --help failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    for sub in ["list", "boot", "shutdown", "open", "screenshot"] {
        assert!(
            stdout.contains(sub),
            "expected '{sub}' in `playright ios --help` output:\n{stdout}"
        );
    }
}

#[test]
fn cli_accepts_ios_safari_engine_flag_and_alias() {
    for engine_flag in ["ios-safari", "ios"] {
        let out = Command::new(playright_bin())
            .args(["--engine", engine_flag, "ios", "list", "--help"])
            .output()
            .expect("spawn playright --engine ios-safari");
        assert!(
            out.status.success(),
            "`--engine {engine_flag}` rejected: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn protocol_engine_kind_ios_safari_serde_and_batch() {
    let json = serde_json::to_string(&EngineKind::IosSafari).expect("serialize");
    assert_eq!(json, "\"ios-safari\"");
    assert_eq!(EngineKind::IosSafari.to_string(), "ios-safari");

    let de_primary: EngineKind = serde_json::from_str("\"ios-safari\"").expect("deserialize");
    assert_eq!(de_primary, EngineKind::IosSafari);

    let de_alias: EngineKind = serde_json::from_str("\"ios\"").expect("deserialize alias");
    assert_eq!(de_alias, EngineKind::IosSafari);

    for eng in ["ios-safari", "ios"] {
        let step = parse_batch_step(&[
            "open".to_string(),
            "--engine".to_string(),
            eng.to_string(),
            "https://example.com".to_string(),
        ])
        .expect("parse batch open with ios-safari");
        match step {
            BatchStep::Open(opts) => assert_eq!(opts.engine, Some(EngineKind::IosSafari)),
            other => panic!("expected BatchStep::Open, got {other:?}"),
        }
    }
}

#[test]
fn ios_list_json_contract() {
    let out = Command::new(playright_bin())
        .args(["--json", "ios", "list"])
        .output()
        .expect("spawn playright --json ios list");

    #[cfg(not(target_os = "macos"))]
    {
        assert!(
            !out.status.success(),
            "expected non-zero exit on non-macOS"
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains("macOS"),
            "expected macOS requirement in error: {combined}"
        );
    }

    #[cfg(target_os = "macos")]
    {
        if out.status.success() {
            let parsed: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("valid JSON from `playright --json ios list`");
            assert!(
                parsed.get("simulators").and_then(|v| v.as_array()).is_some(),
                "expected `simulators` array in JSON output: {parsed}"
            );
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("Xcode") || stderr.contains("simctl") || stderr.contains("xcrun"),
                "unexpected macOS error without actionable Xcode/simctl hint: {stderr}"
            );
        }
    }
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn linux_ios_safari_driver_returns_unsupported_by_engine() {
    use playright_protocol::ErrorCode;
    use playright_webkit::{list_ios_simulators, IosSafariDriver};

    let list_err = list_ios_simulators().await.unwrap_err();
    assert_eq!(list_err.code(), ErrorCode::UnsupportedByEngine);

    let launch_err = IosSafariDriver::launch(std::path::Path::new("/tmp"))
        .await
        .unwrap_err();
    assert_eq!(launch_err.code(), ErrorCode::UnsupportedByEngine);
}
