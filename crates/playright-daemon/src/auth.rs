use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use playright_engine::{CookieRecord, EngineError, OriginStorageSnapshot};
use playright_protocol::{AuthProfileSummary, ErrorCode};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthProfile {
    pub name: String,
    pub created_at_unix_ms: u64,
    pub origin_hint: String,
    pub cookies: Vec<CookieRecord>,
    pub origin_storage: Vec<OriginStorageSnapshot>,
}

fn validate_profile_name(name: &str) -> Result<(), EngineError> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("invalid profile name '{name}'"),
            false,
        ));
    }
    Ok(())
}

fn profile_path(profiles_dir: &Path, name: &str) -> PathBuf {
    profiles_dir.join(format!("{name}.json"))
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn save_profile(
    profiles_dir: &Path,
    name: &str,
    origin_hint: String,
    cookies: Vec<CookieRecord>,
    origin_storage: Vec<OriginStorageSnapshot>,
) -> Result<AuthProfileSummary, EngineError> {
    validate_profile_name(name)?;
    let profile = AuthProfile {
        name: name.to_string(),
        created_at_unix_ms: now_unix_ms(),
        origin_hint: origin_hint.clone(),
        cookies,
        origin_storage,
    };
    let path = profile_path(profiles_dir, name);
    let data = serde_json::to_vec_pretty(&profile)
        .map_err(|e| EngineError::Internal(format!("failed to serialize auth profile: {e}")))?;
    std::fs::write(&path, data)
        .map_err(|e| EngineError::Internal(format!("failed to write {}: {e}", path.display())))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    Ok(AuthProfileSummary {
        name: profile.name,
        origin_hint: profile.origin_hint,
        created_at_unix_ms: profile.created_at_unix_ms,
        cookie_count: profile.cookies.len(),
        origin_count: profile.origin_storage.len(),
    })
}

pub fn load_profile(profiles_dir: &Path, name: &str) -> Result<AuthProfile, EngineError> {
    validate_profile_name(name)?;
    let path = profile_path(profiles_dir, name);
    if !path.exists() {
        return Err(EngineError::coded(
            ErrorCode::ProfileNotFound,
            format!("auth profile '{name}' not found"),
            false,
        ));
    }
    let bytes = std::fs::read(&path)
        .map_err(|e| EngineError::Internal(format!("failed to read {}: {e}", path.display())))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| EngineError::Internal(format!("corrupt auth profile '{name}': {e}")))
}

pub fn list_profiles(profiles_dir: &Path) -> Result<Vec<AuthProfileSummary>, EngineError> {
    let mut out = Vec::new();
    let entries = std::fs::read_dir(profiles_dir)
        .map_err(|e| EngineError::Internal(format!("failed to list profiles: {e}")))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&p) {
            if let Ok(prof) = serde_json::from_slice::<AuthProfile>(&bytes) {
                out.push(AuthProfileSummary {
                    name: prof.name,
                    origin_hint: prof.origin_hint,
                    created_at_unix_ms: prof.created_at_unix_ms,
                    cookie_count: prof.cookies.len(),
                    origin_count: prof.origin_storage.len(),
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn remove_profile(profiles_dir: &Path, name: &str) -> Result<(), EngineError> {
    validate_profile_name(name)?;
    let path = profile_path(profiles_dir, name);
    if !path.exists() {
        return Err(EngineError::coded(
            ErrorCode::ProfileNotFound,
            format!("auth profile '{name}' not found"),
            false,
        ));
    }
    std::fs::remove_file(&path)
        .map_err(|e| EngineError::Internal(format!("failed to remove profile '{name}': {e}")))?;
    Ok(())
}
