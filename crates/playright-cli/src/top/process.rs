//! One process-table snapshot per refresh. Keep only the executable's role,
//! never its path or arguments. CPU is the platform's ps estimate.
use std::process::Command;

use anyhow::Context;

#[derive(Clone, Debug, Default)]
pub struct Sample {
    pub pid: u32,
    pub ppid: u32,
    pub rss_bytes: u64,
    pub cpu_percent: f64,
    pub age_secs: u64,
    pub state: String,
    pub renderer: bool,
}

pub fn sample() -> anyhow::Result<Vec<Sample>> {
    let output = Command::new("ps")
        .env("LC_ALL", "C")
        .args([
            "-A", "-ww", "-o", "pid=", "-o", "ppid=", "-o", "rss=", "-o", "pcpu=", "-o", "etime=",
            "-o", "stat=", "-o", "comm=",
        ])
        .output()
        .context("could not run ps")?;
    anyhow::ensure!(output.status.success(), "ps failed ({})", output.status);
    let rows: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(parse)
        .collect();
    anyhow::ensure!(!rows.is_empty(), "no readable process samples from ps");
    Ok(rows)
}

/// BSD and procps both use `[[days-]hours:]minutes:seconds` for etime.
fn elapsed(value: &str) -> Option<u64> {
    let (days, clock) = match value.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, value),
    };
    let mut parts = clock.rsplit(':');
    let seconds = parts.next()?.parse::<u64>().ok()?;
    let minutes = parts.next()?.parse::<u64>().ok()?;
    let hours = match parts.next() {
        Some(hours) => hours.parse::<u64>().ok()?,
        None if days == 0 => 0,
        None => return None,
    };
    if parts.next().is_some() || hours >= 24 || minutes >= 60 || seconds >= 60 {
        return None;
    }
    days.checked_mul(86_400)?
        .checked_add(hours * 3600 + minutes * 60 + seconds)
}

fn parse(mut row: &str) -> Option<Sample> {
    // comm is last because macOS includes paths with spaces in them.
    let mut field = || {
        let (value, rest) = row.trim_start().split_once(char::is_whitespace)?;
        row = rest;
        Some(value)
    };
    let pid = field()?.parse().ok()?;
    let ppid = field()?.parse().ok()?;
    let rss_bytes = field()?.parse::<u64>().ok()?.checked_mul(1024)?;
    let cpu_percent = field()?.parse::<f64>().ok()?;
    let age_secs = elapsed(field()?)?;
    let state = field()?;
    if pid == 0 || !cpu_percent.is_finite() || cpu_percent < 0.0 || !state.is_ascii() {
        return None;
    }
    let name = row.trim().rsplit('/').next()?;
    // Some Chromium builds give every role the same name. The daemon can
    // identify those renderers via CDP. Linux comm can truncate at 15 bytes.
    let renderer = name.ends_with(" (Renderer)")
        || name.ends_with(" Renderer)")
        || name.starts_with("com.apple.WebKit.WebContent")
        || matches!(
            name,
            "CrRendererMain" | "WebKitWebProcess" | "WebKitWebProces"
        );
    Some(Sample {
        pid,
        ppid,
        rss_bytes,
        cpu_percent,
        age_secs,
        state: state.to_owned(),
        renderer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_helper_with_spaces_and_multicore_cpu() {
        let row =
            parse("  712  510   1792  124.5  2-03:04:05 SNs+  /A B/C Helper (Aperitif Renderer)")
                .unwrap();
        assert_eq!((row.pid, row.ppid), (712, 510));
        assert_eq!(row.rss_bytes, 1792 * 1024);
        assert_eq!(row.cpu_percent, 124.5);
        assert_eq!(row.age_secs, 183_845);
        assert_eq!(row.state, "SNs+");
        assert!(row.renderer);
    }

    #[test]
    fn linux_rows_and_ambiguous_executables() {
        let row = parse("12  1  0  0.0   01:03  Z  chrome-headless").unwrap();
        assert_eq!(row.age_secs, 63);
        assert!(!row.renderer);
        let row = parse("13 12 2 1.0 01:02:03 S< CrRendererMain").unwrap();
        assert_eq!(row.age_secs, 3723);
        assert!(row.renderer);
        assert!(
            !parse("14 12 2 0.0 00:01 S /Helper (Renderer)/node")
                .unwrap()
                .renderer
        );
    }

    #[test]
    fn invalid_samples_are_skipped() {
        assert!(parse("PID PPID RSS %CPU ELAPSED STAT COMM").is_none());
        assert!(parse("1 0 1 NaN 00:00 S node").is_none());
        assert!(parse("1 0 18446744073709551615 1.0 00:01 S node").is_none());
        assert!(elapsed("00:60").is_none());
        assert!(elapsed("18446744073709551615-23:00:00").is_none());
    }
}
