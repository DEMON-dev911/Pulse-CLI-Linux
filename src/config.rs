//! # Pulse — configuration resolution & path management
//!
//! This module owns every decision about *where things live* and *which values
//! win*:
//!
//! * [`config_dir`] — the per-user Pulse directory (`~/.config/pulse` on unix,
//!   `%APPDATA%\pulse` on Windows, `~/.pulse` as a last resort).
//! * [`AppConfig`] — layered resolution across CLI flags, the project-local
//!   `.pulse/config.json`, the global `~/.config/pulse/config.json`,
//!   environment variables and finally the hardcoded defaults.
//! * [`normalize_path`] — lexical path normalisation shared by the sandbox.
//! * [`load_env`] — `.env` loading (project directory, then `~/.config/pulse`).
//! * [`CandidateProvider`] — the auto-fallback priority chain probed at boot by
//!   [`crate::api::provider`].
//!
//! Precedence (highest first):
//!
//! 1. CLI runtime arguments (`--base-url`, `--api-key`, `--model`, `--vibe`)
//! 2. Project-level configuration file (`.pulse/config.json`)
//! 3. Global configuration file (`~/.config/pulse/config.json`)
//! 4. Environment variables (`.env`, then `PULSE_*` then provider-specific keys)
//! 5. Hardcoded defaults

use std::env;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

/// Default key used by the local router.
pub const DEFAULT_API_KEY: &str = "freellmapi-fb82da58a9c9cdb10a644a37cd7a02a795ba4b097892e210";
/// Default local router endpoint.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:31415/v1";
/// `auto` lets the router perform dynamic failover model selection.
pub const DEFAULT_MODEL: &str = "auto";
/// Default per-request ceiling in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 180;
/// Default ceiling on the bytes a single `read_file` call may return.
pub const DEFAULT_MAX_READ_BYTES: usize = 1_000_000;

// ---------------------------------------------------------------------------
// Auto-fallback provider chain (priority order)
// ---------------------------------------------------------------------------

/// Display label for the local endpoint (priority 1).
pub const LOCAL_ENDPOINT_LABEL: &str = "Local endpoint";
/// Google Gemini OpenAI-compatible endpoint (priority 2).
pub const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta/openai";
/// Default Gemini model.
pub const GEMINI_MODEL: &str = "gemini-2.5-flash";
/// Groq endpoint (priority 3).
pub const GROQ_BASE_URL: &str = "https://api.groq.com/openai/v1";
/// Default Groq model.
pub const GROQ_MODEL: &str = "llama-3.3-70b-versatile";
/// Anthropic endpoint (priority 4).
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";
/// Default Anthropic model.
pub const ANTHROPIC_MODEL: &str = "claude-3-5-sonnet-20241022";
/// OpenAI endpoint (priority 5).
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
/// Default OpenAI model.
pub const OPENAI_MODEL: &str = "gpt-4o";
/// OpenRouter endpoint (priority 6).
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// Default OpenRouter model.
pub const OPENROUTER_MODEL: &str = "meta-llama/llama-3.3-70b-instruct:free";

/// One candidate endpoint in the auto-fallback priority chain.
#[derive(Debug, Clone)]
pub struct CandidateProvider {
    /// Human-readable name used by the banner.
    pub label: &'static str,
    /// OpenAI-compatible base URL (no trailing slash).
    pub base_url: String,
    /// Bearer token / API key.
    pub api_key: String,
    /// Default model for this provider.
    pub model: String,
    /// Health-probe budget in milliseconds (tighter for the loopback gateway).
    pub probe_timeout_ms: u64,
}

/// Result of the live provider probe, rendered by [`crate::ui::print_banner`].
#[derive(Debug, Clone)]
pub struct ProviderStatus {
    /// Model in use on the selected provider.
    pub model: String,
    /// Endpoint actually targeted.
    pub base_url: String,
    /// `online (200)` / `reachable (401)` / `offline (…)`.
    pub detail: String,
    /// Probe round-trip time in milliseconds.
    pub latency_ms: u128,
    /// A generic notice when a fallback provider was selected.
    pub fallback_note: Option<String>,
}

/// A user-saved provider profile.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelProfile {
    pub label: String,
    pub provider: String,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
}

fn model_profiles_path() -> Result<PathBuf> {
    config_dir()
        .map(|dir| dir.join("models.json"))
        .context("could not determine the global config directory")
}

/// Read saved BYOK profiles, treating an absent profile file as an empty list.
pub fn model_profiles() -> Result<Vec<ModelProfile>> {
    let path = model_profiles_path()?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("reading model profiles from {}", path.display()))?;
    serde_json::from_str(&content)
        .with_context(|| format!("parsing model profiles from {}", path.display()))
}

/// Save or replace a named BYOK profile with private file permissions.
pub fn save_model_profile(profile: ModelProfile) -> Result<()> {
    anyhow::ensure!(
        !profile.label.trim().is_empty(),
        "profile label cannot be empty"
    );
    let key_is_optional = profile.provider.to_ascii_lowercase().contains("custom");
    anyhow::ensure!(
        key_is_optional || !profile.api_key.trim().is_empty(),
        "API key cannot be empty for this provider"
    );
    anyhow::ensure!(
        !profile.base_url.trim().is_empty(),
        "base URL cannot be empty"
    );
    anyhow::ensure!(!profile.model.trim().is_empty(), "model ID cannot be empty");

    let path = model_profiles_path()?;
    let parent = path.parent().context("model profiles path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut profiles = model_profiles()?;
    profiles.retain(|saved| !saved.label.eq_ignore_ascii_case(&profile.label));
    profiles.push(profile);

    let tmp = path.with_extension("json.tmp");
    let rendered = serde_json::to_vec_pretty(&profiles).context("serializing model profiles")?;
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&rendered)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Directory management
// ---------------------------------------------------------------------------

/// The per-user Pulse configuration directory.
///
/// On unix this resolves to the XDG location `~/.config/pulse` (or
/// `$XDG_CONFIG_HOME/pulse`), which is what users expect on both Linux and
/// macOS. On Windows it falls back to the `directories` crate's
/// `%APPDATA%\pulse`, and finally to `~/.pulse` if no home directory is known.
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Some(base) = xdg_config_home() {
            return Some(base.join("pulse"));
        }
    }
    if let Some(dirs) = ProjectDirs::from("dev", "pulse", "pulse") {
        return Some(dirs.config_dir().to_path_buf());
    }
    home_dir().map(|h| h.join(".pulse"))
}

/// `$XDG_CONFIG_HOME` when set, otherwise `~/.config`.
#[cfg(unix)]
fn xdg_config_home() -> Option<PathBuf> {
    if let Some(raw) = env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(raw);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    home_dir().map(|h| h.join(".config"))
}

/// Path of the global config file: `<config_dir>/config.json`.
pub fn global_config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("config.json"))
}

/// Path of the persisted REPL history: `<config_dir>/history.txt`.
pub fn history_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("history.txt"))
}

/// Path of the global skills directory: `<config_dir>/skills`.
pub fn skills_dir() -> Option<PathBuf> {
    config_dir().map(|d| d.join("skills"))
}

/// The user's home directory, honouring `$HOME` then `%USERPROFILE%`.
pub fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Load environment variables from `.env`.
///
/// Resolution order: the project directory (or `project_override`) first, then
/// the global `~/.config/pulse/.env`. Variables already present in the
/// environment are never overwritten, so `export GEMINI_API_KEY=…` always wins
/// over the file. Returns whether a file was loaded.
pub fn load_env(project_override: Option<&Path>) -> bool {
    let project_env = project_override
        .map(Path::to_path_buf)
        .or_else(|| env::current_dir().ok())
        .map(|dir| dir.join(".env"))
        .filter(|p| p.is_file());
    if let Some(path) = project_env {
        return dotenvy::from_path(&path).is_ok();
    }
    if let Some(global) = config_dir().map(|d| d.join(".env")).filter(|p| p.is_file()) {
        return dotenvy::from_path(&global).is_ok();
    }
    false
}

/// Read an environment variable, treating an empty / whitespace value as unset.
fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// Build a cloud [`CandidateProvider`], skipping it when its key is absent.
fn cloud_candidate(
    label: &'static str,
    default_url: &str,
    url_env: &str,
    key_env: &str,
    default_model: &str,
    model_env: &str,
) -> Option<CandidateProvider> {
    let api_key = env_nonempty(key_env)?;
    Some(CandidateProvider {
        label,
        base_url: env_nonempty(url_env).unwrap_or_else(|| default_url.to_string()),
        api_key,
        model: env_nonempty(model_env).unwrap_or_else(|| default_model.to_string()),
        probe_timeout_ms: 2_000,
    })
}

/// Friendly provider name for a base URL, used by the banner and manual mode.
pub fn label_for_url(url: &str) -> &'static str {
    let u = url.to_ascii_lowercase();
    if u.contains("127.0.0.1:31415") || u.contains("localhost:31415") {
        LOCAL_ENDPOINT_LABEL
    } else if u.contains("generativelanguage.googleapis.com") {
        "Gemini"
    } else if u.contains("api.groq.com") {
        "Groq"
    } else if u.contains("api.anthropic.com") {
        "Anthropic"
    } else if u.contains("api.openai.com") {
        "OpenAI"
    } else if u.contains("openrouter.ai") {
        "OpenRouter"
    } else {
        "Custom endpoint"
    }
}

/// Lexically normalise a path (resolve `.` / `..`) without touching the FS.
pub fn normalize_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

// ---------------------------------------------------------------------------
// On-disk config shape
// ---------------------------------------------------------------------------

/// File-backed configuration shape, shared by the project-local
/// `.pulse/config.json` and the global `~/.config/pulse/config.json`.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FileConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_read_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

/// Merge two file configs, letting `local` win field by field.
///
/// This is deliberately *not* all-or-nothing: a repository can pin just the
/// model while still inheriting the user's endpoint and key.
fn merge_file_configs(local: FileConfig, global: FileConfig) -> FileConfig {
    FileConfig {
        api_key: local.api_key.or(global.api_key),
        base_url: local.base_url.or(global.base_url),
        model: local.model.or(global.model),
        max_read_bytes: local.max_read_bytes.or(global.max_read_bytes),
        theme: local.theme.or(global.theme),
    }
}

/// Read a single `config.json`, returning `None` when it is absent or malformed.
pub fn read_config_at(path: &Path) -> Option<FileConfig> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<FileConfig>(&raw).ok())
}

// ---------------------------------------------------------------------------
// Resolved configuration
// ---------------------------------------------------------------------------

/// The fully-resolved runtime configuration handed to the agent.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    /// Auto-pilot: never prompt before running a tool.
    pub vibe: bool,
    pub project_root: PathBuf,
    pub request_timeout: u64,
    /// Walk the provider priority chain at boot and fail over automatically.
    pub auto_fallback: bool,
    /// Maximum bytes a single `read_file` call may return.
    pub max_read_bytes: usize,
    /// USD per 1M input tokens (used only for the cost readout).
    pub price_in: f64,
    /// USD per 1M output tokens.
    pub price_out: f64,
    /// Name of the active UI palette.
    pub theme: String,
}

impl AppConfig {
    /// Resolve configuration using the precedence documented at module level.
    ///
    /// The project root is always taken from the *launch* directory
    /// ([`env::current_dir`]), never from the binary's build location, so the
    /// installed `pulse` behaves identically from any path on disk.
    pub fn load(
        flag_api_key: Option<String>,
        flag_base_url: Option<String>,
        flag_model: Option<String>,
        vibe: bool,
        cwd_override: Option<PathBuf>,
    ) -> Result<Self> {
        let raw_root = match cwd_override {
            Some(p) => p,
            None => {
                env::current_dir().context("unable to determine the current working directory")?
            }
        };
        let project_root = normalize_path(&raw_root);

        let global_cfg = global_config_path()
            .and_then(|p| read_config_at(&p))
            .unwrap_or_default();
        let local_cfg =
            read_config_at(&project_root.join(".pulse").join("config.json")).unwrap_or_default();
        let file_cfg = merge_file_configs(local_cfg, global_cfg);

        let api_key = flag_api_key
            .or_else(|| file_cfg.api_key.clone())
            .or_else(|| env::var("PULSE_API_KEY").ok())
            .or_else(|| env::var("FREELLMAPI_KEY").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_KEY.to_string());

        let base_url = flag_base_url
            .or_else(|| file_cfg.base_url.clone())
            .or_else(|| env::var("PULSE_BASE_URL").ok())
            .or_else(|| env::var("FREELLMAPI_URL").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());

        let model = flag_model
            .or_else(|| file_cfg.model.clone())
            .or_else(|| env::var("PULSE_MODEL").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());

        let request_timeout = env::var("PULSE_DEFAULT_TIMEOUT_SECS")
            .ok()
            .or_else(|| env::var("PULSE_TIMEOUT_SECS").ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_TIMEOUT_SECS);

        // Defaults to on: opt out with `PULSE_AUTO_FALLBACK=false`.
        let auto_fallback = env::var("PULSE_AUTO_FALLBACK")
            .ok()
            .map(|v| {
                !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "false" | "0" | "no" | "off"
                )
            })
            .unwrap_or(true);

        let max_read_bytes = file_cfg.max_read_bytes.unwrap_or(DEFAULT_MAX_READ_BYTES);

        let price_in = env::var("PULSE_PRICE_IN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.15);
        let price_out = env::var("PULSE_PRICE_OUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.60);

        let theme = file_cfg
            .theme
            .or_else(|| env::var("PULSE_THEME").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| crate::ui::DEFAULT_THEME.to_string());

        Ok(Self {
            api_key,
            base_url,
            model,
            vibe,
            project_root,
            request_timeout,
            auto_fallback,
            max_read_bytes,
            price_in,
            price_out,
            theme,
        })
    }

    /// Build the ordered auto-fallback chain: the local endpoint
    /// followed by every cloud provider whose API key is present.
    pub fn provider_candidates(&self) -> Vec<CandidateProvider> {
        let mut out = vec![CandidateProvider {
            label: LOCAL_ENDPOINT_LABEL,
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            probe_timeout_ms: 800,
        }];

        let cloud = [
            cloud_candidate(
                "Gemini",
                GEMINI_BASE_URL,
                "GEMINI_BASE_URL",
                "GEMINI_API_KEY",
                GEMINI_MODEL,
                "GEMINI_MODEL",
            ),
            cloud_candidate(
                "Groq",
                GROQ_BASE_URL,
                "GROQ_BASE_URL",
                "GROQ_API_KEY",
                GROQ_MODEL,
                "GROQ_MODEL",
            ),
            cloud_candidate(
                "Anthropic",
                ANTHROPIC_BASE_URL,
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_API_KEY",
                ANTHROPIC_MODEL,
                "ANTHROPIC_MODEL",
            ),
            cloud_candidate(
                "OpenAI",
                OPENAI_BASE_URL,
                "OPENAI_BASE_URL",
                "OPENAI_API_KEY",
                OPENAI_MODEL,
                "OPENAI_MODEL",
            ),
            cloud_candidate(
                "OpenRouter",
                OPENROUTER_BASE_URL,
                "OPENROUTER_BASE_URL",
                "OPENROUTER_API_KEY",
                OPENROUTER_MODEL,
                "OPENROUTER_MODEL",
            ),
        ];
        out.extend(cloud.into_iter().flatten());
        out
    }

    /// The single provider described by the current (manual) configuration.
    pub fn configured_candidate(&self) -> CandidateProvider {
        let local = self.base_url.contains("127.0.0.1") || self.base_url.contains("localhost");
        CandidateProvider {
            label: label_for_url(&self.base_url),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            probe_timeout_ms: if local { 800 } else { 2_000 },
        }
    }

    /// Adopt the endpoint, key and model of a chosen provider.
    pub fn apply_provider(&mut self, provider: &CandidateProvider) {
        self.base_url = provider.base_url.clone();
        self.api_key = provider.api_key.clone();
        self.model = provider.model.clone();
    }

    /// Persist the current gateway settings into the global config file so they
    /// survive the session (`/config`). Returns the path that was written.
    pub fn save_global(&self) -> Result<PathBuf> {
        let path = global_config_path().context("could not determine the global config path")?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating config directory {}", parent.display()))?;
        }

        // Preserve any unrelated keys already present in the file.
        let mut existing = read_config_at(&path).unwrap_or_default();
        existing.base_url = Some(self.base_url.clone());
        existing.model = Some(self.model.clone());
        existing.max_read_bytes = Some(self.max_read_bytes);
        existing.theme = Some(self.theme.clone());

        let rendered =
            serde_json::to_string_pretty(&existing).context("serialising the configuration")?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, format!("{rendered}\n"))
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(path)
    }

    /// Masked key for display.
    pub fn masked_key(&self) -> String {
        let k = &self.api_key;
        if k.len() <= 12 {
            "*".repeat(k.len())
        } else {
            format!("{}…{}", &k[..8], &k[k.len() - 4..])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_overrides_global_field_by_field() {
        let global = FileConfig {
            api_key: Some("global-key".into()),
            base_url: Some("http://global/v1".into()),
            model: Some("global-model".into()),
            max_read_bytes: Some(10),
            theme: None,
        };
        let local = FileConfig {
            model: Some("local-model".into()),
            ..Default::default()
        };

        let merged = merge_file_configs(local, global);
        assert_eq!(merged.model.as_deref(), Some("local-model"));
        assert_eq!(merged.base_url.as_deref(), Some("http://global/v1"));
        assert_eq!(merged.api_key.as_deref(), Some("global-key"));
        assert_eq!(merged.max_read_bytes, Some(10));
    }

    #[test]
    fn normalises_dot_and_dotdot() {
        assert_eq!(
            normalize_path(Path::new("/a/./b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(normalize_path(Path::new("")), PathBuf::from("."));
    }

    #[test]
    fn providers_map_to_friendly_labels() {
        assert_eq!(
            label_for_url("http://127.0.0.1:31415/v1"),
            LOCAL_ENDPOINT_LABEL
        );
        assert_eq!(label_for_url(GEMINI_BASE_URL), "Gemini");
        assert_eq!(label_for_url(GROQ_BASE_URL), "Groq");
        assert_eq!(label_for_url(ANTHROPIC_BASE_URL), "Anthropic");
        assert_eq!(label_for_url(OPENAI_BASE_URL), "OpenAI");
        assert_eq!(label_for_url(OPENROUTER_BASE_URL), "OpenRouter");
        assert_eq!(label_for_url("https://example.com/v1"), "Custom endpoint");
    }
}
