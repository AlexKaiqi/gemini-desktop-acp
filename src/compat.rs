//! Upstream Gemini Desktop release tracking and compatibility baseline checks.

use serde::{Deserialize, Serialize};
use std::time::Duration;

const RAW_COMPAT_TOML: &str = include_str!("../compatibility.toml");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompatBaseline {
    pub tested_gemini_version: String,
    pub tested_date: String,
    pub upstream_cask_api: String,
    pub upstream_cask_repo: String,
    pub upstream_cask_path: String,
    pub release_notes_url: String,
}

impl CompatBaseline {
    pub fn embedded() -> Self {
        parse_compat_toml(RAW_COMPAT_TOML)
    }
}

pub fn parse_compat_toml(raw: &str) -> CompatBaseline {
    let mut tested_gemini_version = String::new();
    let mut tested_date = String::new();
    let mut upstream_cask_api = String::from("https://formulae.brew.sh/api/cask/google-gemini.json");
    let mut upstream_cask_repo = String::from("Homebrew/homebrew-cask");
    let mut upstream_cask_path = String::from("Casks/g/google-gemini.rb");
    let mut release_notes_url = String::from("https://gemini.google/release-notes/");

    for line in raw.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = s.split_once('=') {
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            match k.trim() {
                "tested_gemini_version" => tested_gemini_version = val,
                "tested_date" => tested_date = val,
                "upstream_cask_api" => upstream_cask_api = val,
                "upstream_cask_repo" => upstream_cask_repo = val,
                "upstream_cask_path" => upstream_cask_path = val,
                "release_notes_url" => release_notes_url = val,
                _ => {}
            }
        }
    }

    CompatBaseline {
        tested_gemini_version,
        tested_date,
        upstream_cask_api,
        upstream_cask_repo,
        upstream_cask_path,
        release_notes_url,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompatReport {
    pub status: String, // "up_to_date" | "upgrade_available" | "drift_detected" | "upstream_unreachable"
    pub needs_probe: bool,
    pub tested_version: String,
    pub installed_version: Option<String>,
    pub upstream_version: Option<String>,
    pub upstream_cask_api: String,
    pub release_notes_url: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectorProbe {
    pub name: String,
    pub found: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxProbeReport {
    pub ok: bool,
    pub gemini_version: Option<String>,
    pub tested_version: String,
    pub version_drift: bool,
    pub selectors: Vec<SelectorProbe>,
    pub failed_selectors: Vec<String>,
    pub error: Option<String>,
}

pub fn fetch_upstream_cask_version(api_url: &str) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(15))
        .user_agent("gemini-desktop-acp/compat-check")
        .build();
    let resp = agent
        .get(api_url)
        .call()
        .map_err(|e| format!("failed to fetch {api_url}: {e}"))?;
    let body = resp
        .into_string()
        .map_err(|e| format!("failed reading response body: {e}"))?;
    let val: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("invalid JSON from {api_url}: {e}"))?;
    val.get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing `version` field in Homebrew Cask API JSON".to_string())
}

pub fn check_compatibility(installed_version: Option<String>) -> CompatReport {
    let base = CompatBaseline::embedded();
    let upstream = fetch_upstream_cask_version(&base.upstream_cask_api);

    match upstream {
        Err(err) => {
            let drift = installed_version
                .as_deref()
                .map(|v| v != base.tested_gemini_version)
                .unwrap_or(false);
            CompatReport {
                status: if drift {
                    "drift_detected".to_string()
                } else {
                    "upstream_unreachable".to_string()
                },
                needs_probe: drift,
                tested_version: base.tested_gemini_version,
                installed_version,
                upstream_version: None,
                upstream_cask_api: base.upstream_cask_api,
                release_notes_url: base.release_notes_url,
                message: format!("Could not query upstream Homebrew Cask API: {err}"),
            }
        }
        Ok(up_ver) => {
            let installed_drift = installed_version
                .as_deref()
                .map(|v| v != base.tested_gemini_version)
                .unwrap_or(false);
            let upstream_newer = up_ver != base.tested_gemini_version;

            let (status, needs_probe, message) = if installed_drift {
                (
                    "drift_detected",
                    true,
                    format!(
                        "Installed Gemini.app ({}) differs from tested baseline ({}); run `probe-ax` to verify UI selectors.",
                        installed_version.as_deref().unwrap_or("unknown"),
                        base.tested_gemini_version
                    ),
                )
            } else if upstream_newer {
                (
                    "upgrade_available",
                    true,
                    format!(
                        "New Gemini Desktop release detected upstream: {} (baseline: {}). Upgrade & run `probe-ax` to verify compatibility.",
                        up_ver, base.tested_gemini_version
                    ),
                )
            } else {
                (
                    "up_to_date",
                    false,
                    format!(
                        "Gemini Desktop {} matches tested baseline ({}).",
                        up_ver, base.tested_gemini_version
                    ),
                )
            };

            CompatReport {
                status: status.to_string(),
                needs_probe,
                tested_version: base.tested_gemini_version,
                installed_version,
                upstream_version: Some(up_ver),
                upstream_cask_api: base.upstream_cask_api,
                release_notes_url: base.release_notes_url,
                message,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_compat_toml_parses() {
        let b = CompatBaseline::embedded();
        assert!(!b.tested_gemini_version.is_empty());
        assert!(b.upstream_cask_api.contains("google-gemini.json"));
    }
}
