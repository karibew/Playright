use sha2::{Digest, Sha256};

pub fn resolve_session_id(explicit: Option<&str>) -> anyhow::Result<String> {
    if let Some(id) = explicit.filter(|s| !s.is_empty()) {
        validate_session_id(id)?;
        return Ok(id.to_string());
    }
    if let Ok(val) = std::env::var("PLAYRIGHT_SESSION") {
        if !val.is_empty() {
            validate_session_id(&val)?;
            return Ok(val);
        }
    }
    for var in ["AGENT_SESSION_ID", "CLAUDE_SESSION_ID", "CODEX_THREAD_ID"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let sanitized = sanitize_id(trimmed);
                validate_session_id(&sanitized)?;
                return Ok(sanitized);
            }
        }
    }

    if let Some(tty_sig) = tty_session_signature() {
        return Ok(tty_sig);
    }

    Ok("default".to_string())
}

fn sanitize_id(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if out.is_empty() || !out.chars().next().unwrap().is_ascii_alphanumeric() {
        out.insert(0, 's');
        out.truncate(64);
    }
    out
}

pub fn validate_session_id(id: &str) -> anyhow::Result<()> {
    let mut chars = id.chars();
    let valid_first = chars
        .next()
        .map(|c| c.is_ascii_alphanumeric())
        .unwrap_or(false);
    let valid_rest = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !valid_first || !valid_rest || id.len() > 64 {
        anyhow::bail!(
            "invalid session id '{id}': must match ^[a-zA-Z0-9][a-zA-Z0-9._-]{{0,63}}$"
        );
    }
    Ok(())
}

fn tty_session_signature() -> Option<String> {
    #[cfg(unix)]
    unsafe {
        let fd = if libc::isatty(libc::STDIN_FILENO) == 1 {
            libc::STDIN_FILENO
        } else if libc::isatty(libc::STDOUT_FILENO) == 1 {
            libc::STDOUT_FILENO
        } else {
            return None;
        };
        let mut buf = [0 as libc::c_char; 256];
        if libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) != 0 {
            return None;
        }
        let tty = std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy();
        let raw_sid = libc::getsid(0);
        let scope_id = if raw_sid > 0 { raw_sid } else { libc::getppid() };
        let mut hasher = Sha256::new();
        hasher.update(tty.as_bytes());
        hasher.update(b":");
        hasher.update(scope_id.to_string().as_bytes());
        let digest = hasher.finalize();
        let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
        Some(format!("tty-{hex}"))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_session_wins_and_validates() {
        assert_eq!(resolve_session_id(Some("feat-checkout")).unwrap(), "feat-checkout");
        assert!(resolve_session_id(Some("../bad")).is_err());
        assert!(resolve_session_id(Some("-leading-dash")).is_err());
    }
}
