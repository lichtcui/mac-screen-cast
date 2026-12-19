use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "lichtcui/mac-screen-cast";
const CACHE_TTL: Duration = Duration::from_secs(86400); // 24h
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolve the per-user cache path, avoiding a shared world-writable `/tmp`
/// file. `MSC_VERSION_CACHE` overrides the location (used by tests/scripts).
fn resolve_cache_path(
    override_path: Option<PathBuf>,
    home: Option<PathBuf>,
    temp: &Path,
    user: Option<String>,
) -> PathBuf {
    if let Some(path) = override_path {
        return path;
    }
    if let Some(home) = home {
        return home.join("Library/Caches/mac-screen-cast/version-cache");
    }
    let suffix = user
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "default".into());
    temp.join(format!("mac-screen-cast-{suffix}"))
        .join("version-cache")
}

fn cache_path() -> PathBuf {
    resolve_cache_path(
        std::env::var_os("MSC_VERSION_CACHE").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
        &std::env::temp_dir(),
        std::env::var("USER").ok(),
    )
}

/// Check for newer releases on GitHub in a background thread.
///
/// Caches the latest tag in a per-user cache directory (24h TTL).
/// Prints to stderr if a newer version is found.
pub fn check() {
    std::thread::spawn(|| {
        // Respect cache TTL
        let cache = cache_path();
        if let Ok(meta) = std::fs::metadata(&cache) {
            if let Ok(modified) = meta.modified() {
                if let Ok(elapsed) = SystemTime::now().duration_since(modified) {
                    if elapsed < CACHE_TTL {
                        return;
                    }
                }
            }
        }

        // Fetch latest release with a 10s timeout so a hang doesn't block shutdown
        let url = format!("https://api.github.com/repos/{}/releases/latest", REPO);
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .build();
        let agent: ureq::Agent = config.into();
        let result = agent
            .get(&url)
            .header("User-Agent", "mac-screen-cast")
            .call();

        let tag = match result {
            Ok(mut resp) => {
                let body: String = resp.body_mut().read_to_string().unwrap_or_default();
                let body: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                match body["tag_name"].as_str() {
                    Some(t) => t.to_string(),
                    None => return, // unexpected response shape
                }
            }
            Err(ureq::Error::StatusCode(code)) if code == 404 || code == 403 => {
                return; // repo not found or rate limited — not actionable
            }
            Err(_) => {
                return; // network error or timeout — best-effort
            }
        };

        // Update cache regardless (avoids retrying on next launch)
        if let Some(parent) = cache.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&cache, &tag);

        // Compare and notify
        if let (Some(latest), Some(current)) = (parse_version(&tag), parse_version(CURRENT_VERSION))
        {
            if latest > current {
                eprintln!(
                    "  Update available: {} → {} (cargo install mac-screen-cast --force)",
                    CURRENT_VERSION, tag
                );
                eprintln!("  https://github.com/{}/releases/tag/{}\n", REPO, tag);
            }
        }
    });
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.strip_prefix('v').unwrap_or(v);
    let parts: Vec<&str> = v.splitn(3, '.').collect();
    if parts.len() == 3 {
        Some((
            parts[0].parse().ok()?,
            parts[1].parse().ok()?,
            parts[2].parse().ok()?,
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_v_prefix() {
        assert_eq!(parse_version("v0.2.4"), Some((0, 2, 4)));
    }

    #[test]
    fn parse_version_no_prefix() {
        assert_eq!(parse_version("1.15.0"), Some((1, 15, 0)));
    }

    #[test]
    fn parse_version_only_two_parts() {
        assert_eq!(parse_version("1.0"), None);
    }

    #[test]
    fn parse_version_empty() {
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn parse_version_non_numeric() {
        assert_eq!(parse_version("v0.2.4-beta"), None);
    }

    #[test]
    fn parse_version_four_parts() {
        // splitn(3, '.') only splits into 3 parts, the last contains the rest
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn parse_version_just_v() {
        assert_eq!(parse_version("v"), None);
    }

    #[test]
    fn parse_version_leading_zero() {
        assert_eq!(parse_version("0.0.0"), Some((0, 0, 0)));
    }

    #[test]
    fn parse_version_large_numbers() {
        assert_eq!(parse_version("999.888.777"), Some((999, 888, 777)));
    }

    #[test]
    fn cache_path_prefers_override_then_home_then_user_scoped_temp() {
        let temp = Path::new("/tmp");
        let override_path = PathBuf::from("/custom/cache");
        assert_eq!(
            resolve_cache_path(
                Some(override_path.clone()),
                Some(PathBuf::from("/Users/alice")),
                temp,
                Some("alice".into())
            ),
            override_path
        );
        assert_eq!(
            resolve_cache_path(None, Some(PathBuf::from("/Users/alice")), temp, None),
            PathBuf::from("/Users/alice/Library/Caches/mac-screen-cast/version-cache")
        );
        assert_eq!(
            resolve_cache_path(None, None, temp, Some("bob".into())),
            PathBuf::from("/tmp/mac-screen-cast-bob/version-cache")
        );
    }
}
