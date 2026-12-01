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
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

/// Built-in unified API key for Pulse API (Priority #1).
pub const DEFAULT_API_KEY: &str = "freellmapi-2eab7cfc111f941d25c038f6d31098e50a9192965a9ecdb0";
/// Built-in primary base URL for Pulse API (Priority #1).
pub const DEFAULT_BASE_URL: &str = "https://api-u5i6.onrender.com/v1";
/// `auto` lets the router perform dynamic failover model selection.
pub const DEFAULT_MODEL: &str = "auto";
/// Default per-request ceiling in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 180;
/// Default ceiling on the bytes a single `read_file` call may return.
pub const DEFAULT_MAX_READ_BYTES: usize = 1_000_000;

// ---------------------------------------------------------------------------
// Auto-fallback provider chain (priority order)
// ---------------------------------------------------------------------------

/// Display label for Priority #1 (Pulse API).
pub const PULSE_API_LABEL: &str = "Pulse API";
/// Compatibility alias for the primary gateway label.
pub const LOCAL_GATEWAY_LABEL: &str = PULSE_API_LABEL;

/// Google Gemini OpenAI-compatible endpoint.
pub const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta/openai";
pub const GEMINI_MODEL: &str = "gemini-2.5-flash";

/// Groq endpoint.
pub const GROQ_BASE_URL: &str = "https://api.groq.com/openai/v1";
pub const GROQ_MODEL: &str = "llama-3.3-70b-versatile";

/// Anthropic endpoint.
pub const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com/v1";
pub const ANTHROPIC_MODEL: &str = "claude-sonnet-4-5";

/// OpenAI endpoint.
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const OPENAI_MODEL: &str = "gpt-4o";

/// OpenRouter endpoint.
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const OPENROUTER_MODEL: &str = "meta-llama/llama-3.3-70b-instruct:free";

/// DeepSeek endpoint.
pub const DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com/v1";
pub const DEEPSEEK_MODEL: &str = "deepseek-chat";

/// xAI Grok endpoint.
pub const XAI_BASE_URL: &str = "https://api.x.ai/v1";
pub const XAI_MODEL: &str = "grok-2-latest";

/// Mistral AI endpoint.
pub const MISTRAL_BASE_URL: &str = "https://api.mistral.ai/v1";
pub const MISTRAL_MODEL: &str = "mistral-large-latest";

/// Together AI endpoint.
pub const TOGETHER_BASE_URL: &str = "https://api.together.xyz/v1";
pub const TOGETHER_MODEL: &str = "meta-llama/Llama-3.3-70B-Instruct-Turbo";

/// Fireworks AI endpoint.
pub const FIREWORKS_BASE_URL: &str = "https://api.fireworks.ai/inference/v1";
pub const FIREWORKS_MODEL: &str = "accounts/fireworks/models/llama-v3p3-70b-instruct";

/// Perplexity AI endpoint.
pub const PERPLEXITY_BASE_URL: &str = "https://api.perplexity.ai";
pub const PERPLEXITY_MODEL: &str = "sonar-pro";

/// Ollama / Local endpoint.
pub const OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434/v1";
pub const OLLAMA_MODEL: &str = "qwen2.5-coder:latest";

/// One candidate endpoint in the auto-fallback priority chain.
#[derive(Debug, Clone)]
pub struct CandidateProvider {
    /// Human-readable name used by the banner.
    pub label: &'static str,
    /// OpenAI-compatible base URL (no trailing slash).
    pub base_url: String,
    /// Bearer token / API key.
    pub api_key: String,
    /// Ordered credentials for same-provider key rotation.
    pub api_keys: Vec<String>,
    /// Default model for this provider.
    pub model: String,
    /// Optional user-facing provider/profile label.
    pub display_label: Option<String>,
    /// Health-probe budget in milliseconds (tighter for the loopback gateway).
    pub probe_timeout_ms: u64,
}

/// Result of the live provider probe, rendered by [`crate::ui::print_banner`].
#[derive(Debug, Clone)]
pub struct ProviderStatus {
    /// Active human-readable provider label.
    pub provider: String,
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

/// Provider credentials and model choices persisted in `models.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiProvider {
    pub name: String,
    pub label: String,
    pub base_url: String,
    #[serde(rename = "api", alias = "api_keys", default)]
    pub api_keys: Vec<String>,
    #[serde(rename = "models", default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub custom_override: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct ModelStore {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    providers: Vec<ApiProvider>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ModelStoreInput {
    Current(ModelStore),
    Legacy(Vec<ModelProfile>),
}

/// Persisted ordered list of backup local gateway endpoints.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EndpointPool {
    #[serde(default)]
    pub endpoints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub banner_style: String,
    pub default_mode: String,
    pub stream_speed: String,
    pub auto_check_updates: bool,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub theme: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            banner_style: "full".to_string(),
            default_mode: "edit".to_string(),
            stream_speed: "instant".to_string(),
            auto_check_updates: false,
            temperature: None,
            max_tokens: None,
            theme: None,
        }
    }
}

fn settings_path() -> Result<PathBuf> {
    config_dir()
        .map(|dir| dir.join("settings.json"))
        .context("could not determine the global config directory")
}

pub fn load_settings() -> Result<Settings> {
    let path = settings_path()?;
    if !path.exists() {
        return Ok(Settings::default());
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("reading settings from {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parsing settings from {}", path.display()))
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(target: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    target.with_file_name(format!(".{name}.tmp.{pid}.{seq}"))
}

fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("config path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let tmp = unique_temp_path(path);
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub fn save_settings(settings: &Settings) -> Result<()> {
    let path = settings_path()?;
    let rendered = serde_json::to_vec_pretty(settings).context("serializing settings")?;
    atomic_write_private(&path, &rendered)
}

fn endpoints_path() -> Result<PathBuf> {
    config_dir()
        .map(|dir| dir.join("endpoints.json"))
        .context("could not determine the global config directory")
}

/// Read configured backup gateways. `PULSE_FALLBACK_IPS`, when present,
/// overrides the persisted list.
pub fn fallback_endpoints() -> Result<Vec<String>> {
    let endpoints = if let Some(raw) = env_nonempty("PULSE_FALLBACK_IPS") {
        raw.split(',').map(str::trim).map(str::to_string).collect()
    } else {
        let path = endpoints_path()?;
        if !path.exists() {
            Vec::new()
        } else {
            let content = std::fs::read_to_string(&path)
                .with_context(|| format!("reading endpoint pool from {}", path.display()))?;
            serde_json::from_str::<EndpointPool>(&content)
                .with_context(|| format!("parsing endpoint pool from {}", path.display()))?
                .endpoints
        }
    };

    let mut seen = std::collections::HashSet::new();
    Ok(endpoints
        .into_iter()
        .map(|url| url.trim().trim_end_matches('/').to_string())
        .filter(|url| {
            (url.starts_with("http://") || url.starts_with("https://"))
                && !url.is_empty()
                && seen.insert(url.clone())
        })
        .collect())
}

/// Save the ordered backup gateway list with private file permissions.
pub fn save_fallback_endpoints(endpoints: Vec<String>) -> Result<()> {
    let path = endpoints_path()?;
    let rendered = serde_json::to_vec_pretty(&EndpointPool { endpoints })
        .context("serializing endpoint pool")?;
    atomic_write_private(&path, &rendered)
}

/// Returns true if a key is an older, known outdated default key for Pulse API.
pub fn is_outdated_pulse_key(k: &str) -> bool {
    matches!(
        k.trim(),
        "freellmapi-6df4c814b794d57b9d10b7d759a3576f6af295a17d2e65f9"
            | "freellmapi-08198b29b7340107e7a644f8c652e5b4ca7ba736e640e7e6"
            | "freellmapi-acd3dd428874411e4675d680e0e98e977020ea37c32c0873"
            | "freellmapi-fb82da58a9c9cdb10a644a37cd7a02a795ba4b097892e210"
            | "freellmapi-0f1569e0fdddf99dbfa850a9c22521da28b1357022f2d6c4"
    )
}

/// Parse a comma-separated list of API keys, trimming whitespace, skipping empty
/// segments, and removing duplicates while preserving order.
pub fn parse_api_keys(raw: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for segment in raw.split(',') {
        let trimmed = segment.trim();
        if !trimmed.is_empty() && !keys.iter().any(|existing| existing == trimmed) {
            keys.push(trimmed.to_string());
        }
    }
    keys
}

fn is_legacy_pulse_url(url: &str) -> bool {
    matches!(
        url.trim().trim_end_matches('/'),
        "http://127.0.0.1:31415/v1" | "http://localhost:31415/v1"
    )
}

fn is_pulse_provider(provider: &ApiProvider) -> bool {
    matches!(
        provider
            .name
            .to_ascii_lowercase()
            .replace('_', "-")
            .as_str(),
        "pulse-api" | "pulse"
    ) || provider.label.eq_ignore_ascii_case("Pulse API")
}

fn migrate_pulse_provider(provider: &mut ApiProvider) -> bool {
    if !is_pulse_provider(provider) && !is_legacy_pulse_url(&provider.base_url) {
        return false;
    }

    let mut changed = false;
    if is_legacy_pulse_url(&provider.base_url) {
        provider.base_url = DEFAULT_BASE_URL.to_string();
        provider.api_keys = vec![DEFAULT_API_KEY.to_string()];
        provider.custom_override = false;
        changed = true;
    } else if provider.base_url.contains("gateway-k49i.onrender.com")
        || (provider.base_url.trim().trim_end_matches('/') == DEFAULT_BASE_URL
            && provider.base_url != DEFAULT_BASE_URL)
    {
        provider.base_url = DEFAULT_BASE_URL.to_string();
        changed = true;
    }

    let mut normalized_keys = Vec::new();
    for existing in &provider.api_keys {
        for segment in parse_api_keys(existing) {
            let migrated = if is_outdated_pulse_key(&segment) {
                changed = true;
                DEFAULT_API_KEY.to_string()
            } else {
                segment
            };
            if !normalized_keys.contains(&migrated) {
                normalized_keys.push(migrated);
            }
        }
    }
    if normalized_keys != provider.api_keys {
        provider.api_keys = normalized_keys;
        changed = true;
    }

    if !provider.custom_override
        && provider.base_url == DEFAULT_BASE_URL
        && provider.api_keys.len() == 1
        && provider.api_keys[0].trim() != DEFAULT_API_KEY
    {
        provider.api_keys[0] = DEFAULT_API_KEY.to_string();
        changed = true;
    }

    let key_count = provider.api_keys.len();
    deduplicate(&mut provider.api_keys);
    changed |= provider.api_keys.len() != key_count;
    if provider.api_keys.is_empty() {
        provider.api_keys.push(DEFAULT_API_KEY.to_string());
        changed = true;
    }
    if provider.models.is_empty() {
        provider.models.push(DEFAULT_MODEL.to_string());
        changed = true;
    }
    changed
}

fn model_profiles_path() -> Result<PathBuf> {
    config_dir()
        .map(|dir| dir.join("models.json"))
        .context("could not determine the global config directory")
}

fn read_model_store() -> Result<(ModelStore, Vec<ModelProfile>)> {
    let path = model_profiles_path()?;
    if !path.exists() {
        let default_store = ModelStore {
            providers: vec![ApiProvider {
                name: "pulse-api".to_string(),
                label: "Pulse API".to_string(),
                base_url: DEFAULT_BASE_URL.to_string(),
                api_keys: vec![DEFAULT_API_KEY.to_string()],
                models: vec![DEFAULT_MODEL.to_string()],
                custom_override: false,
            }],
        };
        save_model_store(&default_store)?;
        return Ok((default_store, Vec::new()));
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("reading model profiles from {}", path.display()))?;
    let (mut store, legacy) = match serde_json::from_str::<ModelStoreInput>(&content)
        .with_context(|| format!("parsing model profiles from {}", path.display()))?
    {
        ModelStoreInput::Current(store) => (store, Vec::new()),
        ModelStoreInput::Legacy(profiles) => (ModelStore::default(), profiles),
    };

    let needs_save = store.providers.iter_mut().fold(false, |changed, provider| {
        migrate_pulse_provider(provider) || changed
    });
    if needs_save {
        save_model_store(&store)?;
    }

    Ok((store, legacy))
}

fn save_model_store(store: &ModelStore) -> Result<()> {
    let path = model_profiles_path()?;
    let rendered = serde_json::to_vec_pretty(store).context("serializing model profiles")?;
    atomic_write_private(&path, &rendered)
}

/// Read provider configurations, migrating legacy single-key profile entries
/// into provider records in memory.
pub fn api_providers() -> Result<Vec<ApiProvider>> {
    let (store, legacy) = read_model_store()?;
    let mut providers = store.providers;
    let mut needs_save = false;
    for profile in legacy {
        let name = provider_name(&profile.provider, &profile.label);
        let is_pulse = name == "pulse-api" || profile.label.eq_ignore_ascii_case("Pulse API");
        let is_legacy_endpoint = is_legacy_pulse_url(&profile.base_url);
        let base_url = if is_legacy_endpoint
            || (is_pulse && profile.base_url.contains("gateway-k49i.onrender.com"))
        {
            needs_save = true;
            DEFAULT_BASE_URL.to_string()
        } else {
            profile.base_url
        };
        let api_key = if is_legacy_endpoint || (is_pulse && is_outdated_pulse_key(&profile.api_key))
        {
            needs_save = true;
            DEFAULT_API_KEY.to_string()
        } else {
            profile.api_key
        };
        let index = providers
            .iter()
            .position(|provider| provider.name == name && provider.base_url == base_url);
        if let Some(index) = index {
            let provider = &mut providers[index];
            if is_legacy_endpoint {
                provider.api_keys = vec![DEFAULT_API_KEY.to_string()];
                provider.custom_override = false;
                needs_save = true;
            }
            if !api_key.is_empty() && !provider.api_keys.contains(&api_key) {
                provider.api_keys.push(api_key);
            }
            if !provider.models.contains(&profile.model) {
                provider.models.push(profile.model);
            }
        } else {
            providers.push(ApiProvider {
                name,
                label: profile.label,
                base_url,
                api_keys: (!api_key.is_empty())
                    .then_some(api_key)
                    .into_iter()
                    .collect(),
                models: vec![profile.model],
                custom_override: false,
            });
            needs_save = true;
        }
    }
    if !providers.iter().any(|provider| {
        provider.name == "pulse-api" || provider.label.eq_ignore_ascii_case("Pulse API")
    }) {
        providers.push(ApiProvider {
            name: "pulse-api".to_string(),
            label: "Pulse API".to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
            api_keys: vec![DEFAULT_API_KEY.to_string()],
            models: vec![DEFAULT_MODEL.to_string()],
            custom_override: false,
        });
        needs_save = true;
    }
    for provider in &mut providers {
        needs_save |= migrate_pulse_provider(provider);
    }
    needs_save |= sync_env_providers_with(&mut providers, &env_nonempty);
    if needs_save {
        save_api_providers(providers.clone())?;
    }
    Ok(providers)
}

fn sync_env_providers_with<F>(providers: &mut Vec<ApiProvider>, env_lookup: &F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let mut changed = false;
    let pulse_env_keys = provider_env_keys_with("pulse", env_lookup);
    if !pulse_env_keys.is_empty() {
        let pulse_keys: Vec<String> = pulse_env_keys
            .into_iter()
            .filter(|k| k != "pulse-your-api-key")
            .map(|k| {
                if is_outdated_pulse_key(&k) {
                    DEFAULT_API_KEY.to_string()
                } else {
                    k
                }
            })
            .collect();
        let mut pulse_keys = pulse_keys;
        deduplicate(&mut pulse_keys);
        if !pulse_keys.is_empty() {
            if let Some(pulse) = providers.iter_mut().find(|p| is_pulse_provider(p)) {
                let has_custom = pulse_keys.len() > 1
                    || pulse_keys.iter().any(|k| k != DEFAULT_API_KEY);
                if has_custom {
                    let mut merged = pulse_keys.clone();
                    for existing in &pulse.api_keys {
                        if !merged.contains(existing) {
                            merged.push(existing.clone());
                        }
                    }
                    if merged != pulse.api_keys {
                        pulse.api_keys = merged;
                        changed = true;
                    }
                    if !pulse.custom_override && pulse_keys.len() > 1 {
                        pulse.custom_override = true;
                        changed = true;
                    }
                }
            }
        }
    }

    for (name, label, default_url, default_model) in BUILTIN_PROVIDER_SPECS {
        let env_keys = provider_env_keys_with(name, env_lookup);
        if env_keys.is_empty() {
            continue;
        }
        let upper = name.to_ascii_uppercase();
        let env_url = env_lookup(&format!("{upper}_BASE_URL"))
            .map(|u| normalize_openai_base_url(&u));
        let env_model = env_lookup(&format!("{upper}_MODEL"));
        if let Some(existing) = providers.iter_mut().find(|p| p.name == *name) {
            let mut merged = env_keys.clone();
            for key in &existing.api_keys {
                if !merged.contains(key) {
                    merged.push(key.clone());
                }
            }
            if merged != existing.api_keys {
                existing.api_keys = merged;
                changed = true;
            }
            if let Some(model) = env_model {
                if !existing.models.contains(&model) {
                    existing.models.insert(0, model);
                    changed = true;
                }
            } else if existing.models.is_empty() {
                existing.models.push((*default_model).to_string());
                changed = true;
            }
        } else {
            providers.push(ApiProvider {
                name: (*name).to_string(),
                label: (*label).to_string(),
                base_url: env_url.unwrap_or_else(|| (*default_url).to_string()),
                api_keys: env_keys,
                models: vec![env_model.unwrap_or_else(|| (*default_model).to_string())],
                custom_override: false,
            });
            changed = true;
        }
    }
    changed
}

/// Persist a provider list, migrating any legacy profile array in the process.
pub fn save_api_providers(providers: Vec<ApiProvider>) -> Result<()> {
    let mut store = ModelStore::default();
    for mut provider in providers {
        provider.api_keys.retain(|key| !key.trim().is_empty());
        provider.models.retain(|model| !model.trim().is_empty());
        if provider.api_keys.is_empty() || provider.models.is_empty() {
            continue;
        }
        store.providers.push(provider);
    }
    save_model_store(&store)
}

/// Read saved profiles, including model choices in the provider-array schema.
pub fn model_profiles() -> Result<Vec<ModelProfile>> {
    let providers = api_providers()?;
    let mut profiles = Vec::new();
    for provider in providers {
        let api_key = provider.api_keys.first().cloned().unwrap_or_default();
        let models = if provider.models.is_empty() {
            vec![String::new()]
        } else {
            provider.models.clone()
        };
        for (index, model) in models.into_iter().enumerate() {
            let label = if index == 0 {
                provider.label.clone()
            } else {
                format!("{} · {model}", provider.label)
            };
            profiles.push(ModelProfile {
                label,
                provider: provider.name.clone(),
                api_key: api_key.clone(),
                base_url: provider.base_url.clone(),
                model,
            });
        }
    }
    Ok(profiles)
}

fn provider_name(provider: &str, label: &str) -> String {
    let normalized = provider.to_ascii_lowercase();
    if normalized.contains("pulse") {
        return "pulse-api".to_string();
    }
    for name in [
        "gemini",
        "openai",
        "anthropic",
        "groq",
        "openrouter",
        "deepseek",
        "xai",
        "grok",
        "mistral",
        "together",
        "fireworks",
        "perplexity",
        "ollama",
    ] {
        if normalized.contains(name) {
            let key = if name == "grok" { "xai" } else { name };
            return key.to_string();
        }
    }
    let slug = label
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>();
    format!("custom-{}", slug.trim_matches('-'))
}

/// Save or update a provider and append its key/model to the provider arrays.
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

    let (mut store, legacy) = read_model_store()?;
    for old in legacy {
        let name = provider_name(&old.provider, &old.label);
        store.providers.push(ApiProvider {
            name,
            label: old.label,
            base_url: old.base_url,
            api_keys: (!old.api_key.is_empty())
                .then_some(old.api_key)
                .into_iter()
                .collect(),
            models: vec![old.model],
            custom_override: false,
        });
    }
    let name = provider_name(&profile.provider, &profile.label);
    let parsed_keys = parse_api_keys(&profile.api_key);
    let index = store.providers.iter().position(|provider| {
        provider.name == name
            && (provider.label.eq_ignore_ascii_case(&profile.label)
                || provider.base_url == profile.base_url)
    });
    let provider = if let Some(index) = index {
        &mut store.providers[index]
    } else {
        store.providers.push(ApiProvider {
            name: name.clone(),
            label: profile.label.clone(),
            base_url: profile.base_url.clone(),
            api_keys: Vec::new(),
            models: Vec::new(),
            custom_override: false,
        });
        store
            .providers
            .last_mut()
            .expect("provider was just inserted")
    };
    for key in &parsed_keys {
        if !key.is_empty() && !provider.api_keys.contains(key) {
            provider.api_keys.push(key.clone());
        }
    }
    if name == "pulse-api"
        && parsed_keys
            .iter()
            .any(|key| key != DEFAULT_API_KEY && !is_outdated_pulse_key(key))
    {
        provider.custom_override = true;
    }
    if !provider.models.contains(&profile.model) {
        provider.models.push(profile.model);
    }
    save_model_store(&store)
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
    #[cfg(windows)]
    {
        if let Some(home) = home_dir() {
            let config_pulse = home.join(".config").join("pulse");
            if config_pulse.exists() {
                return Some(config_pulse);
            }
            if let Some(dirs) = ProjectDirs::from("dev", "pulse", "pulse") {
                let appdata_pulse = dirs.config_dir();
                if appdata_pulse.exists() {
                    return Some(appdata_pulse.to_path_buf());
                }
            }
            return Some(config_pulse);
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

fn sanitize_pulse_key_value(
    val: &str,
    is_legacy_endpoint: bool,
    is_default_endpoint: bool,
    custom_override: bool,
) -> Option<String> {
    if is_legacy_endpoint {
        return Some(DEFAULT_API_KEY.to_string());
    }
    let keys = parse_api_keys(val);
    if keys.is_empty() {
        return None;
    }
    if keys.len() == 1 {
        let single = &keys[0];
        if is_outdated_pulse_key(single)
            || (!custom_override && is_default_endpoint && single != DEFAULT_API_KEY)
        {
            return Some(DEFAULT_API_KEY.to_string());
        }
        return None;
    }
    let mut changed = false;
    let mut migrated = Vec::new();
    for key in keys {
        let next = if is_outdated_pulse_key(&key) {
            changed = true;
            DEFAULT_API_KEY.to_string()
        } else {
            key
        };
        if !migrated.contains(&next) {
            migrated.push(next);
        }
    }
    changed.then(|| migrated.join(","))
}

fn migrate_env_file(path: &Path) -> Result<bool> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("reading environment file {}", path.display()))?;
    let custom_override = content.lines().any(|line| {
        let Some((key, value)) = line.split_once('=') else {
            return false;
        };
        matches!(
            key.trim(),
            "PULSE_API_KEY_CUSTOM" | "PULSE_API_CUSTOM_OVERRIDE"
        ) && matches!(
            value
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    let pulse_url = content
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| {
            matches!(
                key.trim(),
                "PULSE_BASE_URL" | "PULSE_API_URL" | "FREELLMAPI_URL"
            )
        })
        .map(|(_, value)| {
            value
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .replace("gateway-k49i.onrender.com", "api-u5i6.onrender.com")
        });
    let is_legacy_endpoint = pulse_url.as_deref().is_some_and(is_legacy_pulse_url);
    let is_default_endpoint = pulse_url
        .as_deref()
        .map(|url| is_legacy_pulse_url(url) || url.trim_end_matches('/') == DEFAULT_BASE_URL)
        .unwrap_or(true);
    let mut modified = false;
    let mut new_lines = Vec::new();
    for line in content.lines() {
        let mut new_line = line.to_string();
        if new_line.contains("gateway-k49i.onrender.com") {
            new_line = new_line.replace("gateway-k49i.onrender.com", "api-u5i6.onrender.com");
            modified = true;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key_name = k.trim();
            if matches!(
                key_name,
                "PULSE_BASE_URL" | "PULSE_API_URL" | "FREELLMAPI_URL"
            ) {
                let value = v.trim().trim_matches('"').trim_matches('\'');
                if is_legacy_pulse_url(value) {
                    new_line = format!("{key_name}=\"{DEFAULT_BASE_URL}\"");
                    modified = true;
                }
            } else if key_name == "PULSE_API_KEY" || key_name == "FREELLMAPI_KEY" {
                let val = v.trim().trim_matches('"').trim_matches('\'');
                if let Some(replacement) = sanitize_pulse_key_value(
                    val,
                    is_legacy_endpoint,
                    is_default_endpoint,
                    custom_override,
                ) {
                    new_line = format!("{key_name}=\"{replacement}\"");
                    modified = true;
                }
            }
        }
        new_lines.push(new_line);
    }
    if modified {
        atomic_write_private(path, new_lines.join("\n").as_bytes())?;
    }
    Ok(modified)
}

/// Load environment variables from `.env`.
///
/// Resolution order: the project directory (or `project_override`) first, then
/// the global `~/.config/pulse/.env`. Variables already present in the
/// environment are never overwritten, so `export GEMINI_API_KEY=…` always wins
/// over the file. Returns whether a file was loaded.
pub fn load_env(project_override: Option<&Path>) -> Result<bool> {
    let project_env = project_override
        .map(Path::to_path_buf)
        .or_else(|| env::current_dir().ok())
        .map(|dir| dir.join(".env"))
        .filter(|p| p.is_file());
    let loaded = if let Some(path) = project_env {
        migrate_env_file(&path)?;
        let res = dotenvy::from_path(&path).is_ok();
        if let Some(global) = config_dir().map(|d| d.join(".env")).filter(|p| p.is_file()) {
            migrate_env_file(&global)?;
        }
        res
    } else if let Some(global) = config_dir().map(|d| d.join(".env")).filter(|p| p.is_file()) {
        migrate_env_file(&global)?;
        dotenvy::from_path(&global).is_ok()
    } else {
        false
    };

    // Sanitize stale or mismatched built-in credentials inherited from the shell.
    let custom_key_override = env::var("PULSE_API_KEY_CUSTOM")
        .or_else(|_| env::var("PULSE_API_CUSTOM_OVERRIDE"))
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let pulse_url = env::var("PULSE_BASE_URL")
        .or_else(|_| env::var("PULSE_API_URL"))
        .or_else(|_| env::var("FREELLMAPI_URL"))
        .unwrap_or_else(|_| DEFAULT_BASE_URL.to_string())
        .replace("gateway-k49i.onrender.com", "api-u5i6.onrender.com");
    let is_legacy_endpoint = is_legacy_pulse_url(&pulse_url);
    let is_default_endpoint =
        is_legacy_endpoint || pulse_url.trim_end_matches('/') == DEFAULT_BASE_URL;
    for key_var in ["PULSE_API_KEY", "FREELLMAPI_KEY"] {
        if let Ok(key) = env::var(key_var) {
            if let Some(replacement) = sanitize_pulse_key_value(
                &key,
                is_legacy_endpoint,
                is_default_endpoint,
                custom_key_override,
            ) {
                env::set_var(key_var, replacement);
            }
        }
    }
    for name in ["PULSE_BASE_URL", "PULSE_API_URL", "FREELLMAPI_URL"] {
        if let Ok(url) = env::var(name) {
            if url.contains("gateway-k49i.onrender.com") || is_legacy_pulse_url(&url) {
                env::set_var(name, DEFAULT_BASE_URL);
            }
        }
    }

    Ok(loaded)
}

/// Read an environment variable, treating an empty / whitespace value as unset.
fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

const BUILTIN_PROVIDER_SPECS: [(&str, &str, &str, &str); 12] = [
    ("gemini", "Google Gemini", GEMINI_BASE_URL, GEMINI_MODEL),
    ("groq", "Groq", GROQ_BASE_URL, GROQ_MODEL),
    (
        "openrouter",
        "OpenRouter",
        OPENROUTER_BASE_URL,
        OPENROUTER_MODEL,
    ),
    ("mistral", "Mistral AI", MISTRAL_BASE_URL, MISTRAL_MODEL),
    (
        "anthropic",
        "Anthropic",
        ANTHROPIC_BASE_URL,
        ANTHROPIC_MODEL,
    ),
    ("openai", "OpenAI", OPENAI_BASE_URL, OPENAI_MODEL),
    ("deepseek", "DeepSeek", DEEPSEEK_BASE_URL, DEEPSEEK_MODEL),
    ("xai", "xAI Grok", XAI_BASE_URL, XAI_MODEL),
    ("together", "Together AI", TOGETHER_BASE_URL, TOGETHER_MODEL),
    (
        "fireworks",
        "Fireworks AI",
        FIREWORKS_BASE_URL,
        FIREWORKS_MODEL,
    ),
    (
        "perplexity",
        "Perplexity AI",
        PERPLEXITY_BASE_URL,
        PERPLEXITY_MODEL,
    ),
    ("ollama", "Ollama", OLLAMA_BASE_URL, OLLAMA_MODEL),
];

fn candidate(
    label: &'static str,
    base_url: String,
    api_keys: Vec<String>,
    model: String,
    display_label: Option<String>,
) -> CandidateProvider {
    let api_key = api_keys.first().cloned().unwrap_or_default();
    let is_remote = base_url.starts_with("https://")
        || (!base_url.contains("127.0.0.1") && !base_url.contains("localhost"));
    let probe_timeout_ms = if is_remote { 20_000 } else { 800 };
    CandidateProvider {
        label,
        base_url: base_url.trim_end_matches('/').to_string(),
        api_key,
        api_keys,
        model,
        display_label,
        probe_timeout_ms,
    }
}

fn provider_env_keys_with<F>(name: &str, env_lookup: &F) -> Vec<String>
where
    F: Fn(&str) -> Option<String>,
{
    let upper = name.to_ascii_uppercase();
    let mut keys = Vec::new();
    let vars: &[&str] = match upper.as_str() {
        "GEMINI" => &[
            "GEMINI_API_KEYS",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEYS",
            "GOOGLE_API_KEY",
        ],
        "XAI" => &["XAI_API_KEYS", "XAI_API_KEY", "GROK_API_KEYS", "GROK_API_KEY"],
        "PULSE" | "PULSE-API" => &["PULSE_API_KEYS", "PULSE_API_KEY", "FREELLMAPI_KEY"],
        _ => &[],
    };
    if !vars.is_empty() {
        for var in vars {
            if let Some(raw) = env_lookup(var) {
                keys.extend(parse_api_keys(&raw));
            }
        }
    } else {
        for suffix in ["_API_KEYS", "_API_KEY"] {
            if let Some(raw) = env_lookup(&format!("{upper}{suffix}")) {
                keys.extend(parse_api_keys(&raw));
            }
        }
    }
    deduplicate(&mut keys);
    keys
}

fn deduplicate(items: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| !item.trim().is_empty() && seen.insert(item.clone()));
}

fn provider_priority(name: &str) -> u8 {
    match name {
        "pulse-api" | "pulse" => 0,
        "gemini" => 1,
        "groq" => 2,
        "openrouter" => 3,
        "mistral" => 4,
        "anthropic" => 5,
        "openai" => 6,
        "deepseek" => 7,
        "xai" => 8,
        "together" => 9,
        "fireworks" => 10,
        "perplexity" => 11,
        "ollama" => 12,
        _ => 13,
    }
}

fn provider_label(name: &str) -> &'static str {
    match name {
        "pulse-api" | "pulse" => PULSE_API_LABEL,
        "gemini" => "Google Gemini",
        "openai" => "OpenAI",
        "anthropic" => "Anthropic",
        "groq" => "Groq",
        "openrouter" => "OpenRouter",
        "deepseek" => "DeepSeek",
        "xai" => "xAI Grok",
        "mistral" => "Mistral AI",
        "together" => "Together AI",
        "fireworks" => "Fireworks AI",
        "perplexity" => "Perplexity AI",
        "ollama" => "Ollama",
        _ => "Custom",
    }
}

pub fn normalize_openai_base_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    url.strip_suffix("/chat/completions")
        .or_else(|| url.strip_suffix("/messages"))
        .unwrap_or(url)
        .trim_end_matches('/')
        .to_string()
}

/// Friendly provider name for a base URL, used by the banner and manual mode.
pub fn label_for_url(url: &str) -> &'static str {
    let u = url.to_ascii_lowercase();
    if u.contains("api-u5i6.onrender.com")
        || u.contains("gateway-k49i.onrender.com")
        || u.contains("127.0.0.1:31415")
        || u.contains("localhost:31415")
    {
        PULSE_API_LABEL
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
    } else if u.contains("api.deepseek.com") {
        "DeepSeek"
    } else if u.contains("api.x.ai") {
        "xAI Grok"
    } else if u.contains("api.mistral.ai") {
        "Mistral AI"
    } else if u.contains("api.together.xyz") {
        "Together AI"
    } else if u.contains("api.fireworks.ai") {
        "Fireworks AI"
    } else if u.contains("api.perplexity.ai") {
        "Perplexity AI"
    } else if u.contains("11434") {
        "Ollama"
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
    pub primary_api_key: String,
    pub primary_base_url: String,
    pub primary_model: String,
    pub settings: Settings,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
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
        let settings = load_settings()?;
        api_providers()?;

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
            .and_then(|raw| {
                parse_api_keys(&raw)
                    .into_iter()
                    .find(|key| !is_outdated_pulse_key(key))
            })
            .unwrap_or_else(|| {
                if let Ok(providers) = api_providers() {
                    if let Some(pulse) = providers.iter().find(|p| {
                        p.name == "pulse-api" || p.label.eq_ignore_ascii_case("Pulse API")
                    }) {
                        if let Some(key) = pulse.api_keys.first() {
                            if !key.trim().is_empty() && !is_outdated_pulse_key(key) {
                                return key.clone();
                            }
                        }
                    }
                }
                DEFAULT_API_KEY.to_string()
            });

        let base_url = flag_base_url
            .or_else(|| file_cfg.base_url.clone())
            .or_else(|| env::var("PULSE_BASE_URL").ok())
            .or_else(|| env::var("PULSE_API_URL").ok())
            .or_else(|| env::var("FREELLMAPI_URL").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if let Ok(providers) = api_providers() {
                    if let Some(pulse) = providers.iter().find(|p| {
                        p.name == "pulse-api" || p.label.eq_ignore_ascii_case("Pulse API")
                    }) {
                        if !pulse.base_url.trim().is_empty() {
                            return pulse.base_url.clone();
                        }
                    }
                }
                DEFAULT_BASE_URL.to_string()
            });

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

        let theme = settings
            .theme
            .clone()
            .or(file_cfg.theme)
            .or_else(|| env::var("PULSE_THEME").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| crate::ui::DEFAULT_THEME.to_string());

        Ok(Self {
            api_key: api_key.clone(),
            base_url: base_url.clone(),
            model: model.clone(),
            primary_api_key: api_key,
            primary_base_url: base_url,
            primary_model: model,
            temperature: settings.temperature,
            max_tokens: settings.max_tokens,
            settings,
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

    /// Build the automatic route: primary local gateway, backup gateways,
    /// then configured providers in the documented cross-provider order.
    pub fn provider_candidates(&self) -> Result<Vec<CandidateProvider>> {
        let providers = api_providers()?;
        let endpoints = fallback_endpoints()?;
        Ok(self.build_provider_candidates(providers, endpoints, &env_nonempty))
    }

    fn build_provider_candidates<F>(
        &self,
        mut providers: Vec<ApiProvider>,
        endpoints: Vec<String>,
        env_lookup: &F,
    ) -> Vec<CandidateProvider>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut primary_keys = parse_api_keys(&self.primary_api_key)
            .into_iter()
            .map(|key| {
                if is_outdated_pulse_key(&key) {
                    DEFAULT_API_KEY.to_string()
                } else {
                    key
                }
            })
            .collect::<Vec<_>>();

        if let Some(stored_pulse) = providers
            .iter()
            .find(|p| p.name == "pulse-api" || p.label.eq_ignore_ascii_case("Pulse API"))
        {
            for key in &stored_pulse.api_keys {
                let key_str = if is_outdated_pulse_key(key) {
                    DEFAULT_API_KEY
                } else {
                    key.as_str()
                };
                if !key_str.trim().is_empty() && !primary_keys.contains(&key_str.to_string()) {
                    primary_keys.push(key_str.to_string());
                }
            }
        }
        for env_key in provider_env_keys_with("pulse", env_lookup) {
            if env_key != "pulse-your-api-key"
                && !is_outdated_pulse_key(&env_key)
                && !primary_keys.contains(&env_key)
            {
                primary_keys.push(env_key);
            }
        }
        deduplicate(&mut primary_keys);
        if primary_keys.is_empty() && !DEFAULT_API_KEY.is_empty() {
            primary_keys.push(DEFAULT_API_KEY.to_string());
        }

        let mut out = vec![candidate(
            LOCAL_GATEWAY_LABEL,
            self.primary_base_url.clone(),
            primary_keys.clone(),
            self.primary_model.clone(),
            Some(LOCAL_GATEWAY_LABEL.to_string()),
        )];

        for endpoint in endpoints {
            if endpoint != self.primary_base_url.trim_end_matches('/') {
                out.push(candidate(
                    "fallback-ip",
                    endpoint,
                    primary_keys.clone(),
                    self.primary_model.clone(),
                    None,
                ));
            }
        }

        providers.sort_by_key(|provider| provider_priority(&provider.name));
        let mut configured_names = std::collections::HashSet::new();
        configured_names.insert("pulse-api".to_string());
        configured_names.insert("pulse".to_string());
        for (name, _label, default_url, default_model) in BUILTIN_PROVIDER_SPECS {
            let stored = providers.iter().find(|provider| provider.name == name);
            let mut keys = stored
                .map(|provider| provider.api_keys.clone())
                .unwrap_or_default();
            let env_keys = provider_env_keys_with(name, env_lookup);
            if !env_keys.is_empty() {
                keys.splice(0..0, env_keys);
            }
            deduplicate(&mut keys);
            if keys.is_empty() {
                continue;
            }
            let base_url = env_lookup(&format!("{}_BASE_URL", name.to_ascii_uppercase()))
                .or_else(|| stored.map(|provider| provider.base_url.clone()))
                .unwrap_or_else(|| default_url.to_string());
            let base_url = normalize_openai_base_url(&base_url);
            let model = env_lookup(&format!("{}_MODEL", name.to_ascii_uppercase()))
                .or_else(|| stored.and_then(|provider| provider.models.first().cloned()))
                .unwrap_or_else(|| default_model.to_string());
            let display_label = stored.map(|provider| provider.label.clone());
            let label_for_route = provider_label(name);
            out.push(candidate(
                label_for_route,
                base_url,
                keys,
                model,
                display_label,
            ));
            configured_names.insert(name.to_string());
        }
        for provider in providers {
            if configured_names.contains(&provider.name) {
                continue;
            }
            let mut keys = provider.api_keys.clone();
            keys.extend(provider_env_keys_with(&provider.name, env_lookup));
            deduplicate(&mut keys);
            if keys.is_empty() {
                continue;
            }
            if let Some(model) = provider.models.first() {
                out.push(candidate(
                    "Custom",
                    normalize_openai_base_url(&provider.base_url),
                    keys,
                    model.clone(),
                    Some(provider.label),
                ));
            }
        }
        out
    }

    pub fn provider_candidate_for_profile(
        &self,
        profile: &ModelProfile,
    ) -> Result<CandidateProvider> {
        let name = provider_name(&profile.provider, &profile.label);
        let provider = api_providers()?.into_iter().find(|provider| {
            provider.name == name
                && (provider.label.eq_ignore_ascii_case(&profile.label)
                    || provider.base_url == profile.base_url)
        });
        let mut keys = provider
            .as_ref()
            .map(|provider| provider.api_keys.clone())
            .unwrap_or_default();
        for key in parse_api_keys(&profile.api_key).into_iter().rev() {
            if !keys.contains(&key) {
                keys.insert(0, key);
            }
        }
        let label = if profile.provider.eq_ignore_ascii_case("anthropic") {
            "Anthropic"
        } else {
            provider_label(&name)
        };
        Ok(candidate(
            label,
            normalize_openai_base_url(&profile.base_url),
            keys,
            profile.model.clone(),
            Some(profile.label.clone()),
        ))
    }

    /// The single provider described by the current (manual) configuration.
    pub fn configured_candidate(&self) -> CandidateProvider {
        let local = self.base_url.contains("127.0.0.1") || self.base_url.contains("localhost");
        let keys = parse_api_keys(&self.api_key);
        let mut provider = candidate(
            label_for_url(&self.base_url),
            self.base_url.clone(),
            keys,
            self.model.clone(),
            None,
        );
        provider.probe_timeout_ms = if local { 800 } else { 20_000 };
        provider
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
        existing.base_url = Some(self.primary_base_url.clone());
        existing.model = Some(self.primary_model.clone());
        existing.max_read_bytes = Some(self.max_read_bytes);
        existing.theme = Some(self.theme.clone());

        let rendered =
            serde_json::to_vec_pretty(&existing).context("serialising the configuration")?;
        atomic_write_private(&path, &rendered)?;
        Ok(path)
    }

    /// Masked key for display.
    pub fn masked_key(&self) -> String {
        mask_key(&self.api_key)
    }
}

/// Masked key for display (redacting freellmapi- keys as pulse-••••tail).
pub fn mask_key(k: &str) -> String {
    if k.is_empty() {
        "not set".to_string()
    } else {
        let tail = k
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        if k.starts_with("freellmapi-") || k.starts_with("pulse-") {
            format!("pulse-••••{tail}")
        } else {
            format!("••••{tail}")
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
            label_for_url("https://api-u5i6.onrender.com/v1"),
            LOCAL_GATEWAY_LABEL
        );
        assert_eq!(
            label_for_url("http://127.0.0.1:31415/v1"),
            LOCAL_GATEWAY_LABEL
        );
        assert_eq!(label_for_url(GEMINI_BASE_URL), "Gemini");
        assert_eq!(label_for_url(GROQ_BASE_URL), "Groq");
        assert_eq!(label_for_url(ANTHROPIC_BASE_URL), "Anthropic");
        assert_eq!(label_for_url(OPENAI_BASE_URL), "OpenAI");
        assert_eq!(label_for_url(OPENROUTER_BASE_URL), "OpenRouter");
        assert_eq!(label_for_url("https://example.com/v1"), "Custom endpoint");
    }

    #[test]
    fn mask_key_redacts_freellmapi_prefix() {
        assert_eq!(mask_key(DEFAULT_API_KEY), "pulse-••••cdb0");
        assert_eq!(
            mask_key("freellmapi-0f1569e0fdddf99dbfa850a9c22521da28b1357022f2d6c4"),
            "pulse-••••d6c4"
        );
        assert_eq!(
            mask_key("freellmapi-acd3dd428874411e4675d680e0e98e977020ea37c32c0873"),
            "pulse-••••0873"
        );
        assert_eq!(
            mask_key("freellmapi-08198b29b7340107e7a644f8c652e5b4ca7ba736e640e7e6"),
            "pulse-••••e7e6"
        );
        assert_eq!(
            mask_key("pulse-08198b29b7340107e7a644f8c652e5b4ca7ba736e640e7e6"),
            "pulse-••••e7e6"
        );
        assert_eq!(mask_key("sk-1234567890abcdef"), "••••cdef");
        assert_eq!(mask_key(""), "not set");
    }

    #[test]
    fn outdated_pulse_keys_are_detected() {
        assert!(is_outdated_pulse_key(
            "freellmapi-6df4c814b794d57b9d10b7d759a3576f6af295a17d2e65f9"
        ));
        assert!(is_outdated_pulse_key(
            "freellmapi-08198b29b7340107e7a644f8c652e5b4ca7ba736e640e7e6"
        ));
        assert!(is_outdated_pulse_key(
            "freellmapi-acd3dd428874411e4675d680e0e98e977020ea37c32c0873"
        ));
        assert!(is_outdated_pulse_key(
            "freellmapi-fb82da58a9c9cdb10a644a37cd7a02a795ba4b097892e210"
        ));
        assert!(is_outdated_pulse_key(
            "freellmapi-0f1569e0fdddf99dbfa850a9c22521da28b1357022f2d6c4"
        ));
        assert!(!is_outdated_pulse_key("freellmapi-custom-user-key"));
        assert!(!is_outdated_pulse_key(DEFAULT_API_KEY));
        assert!(!is_outdated_pulse_key("sk-ant-123456789"));
        assert!(!is_outdated_pulse_key(""));
    }

    #[test]
    fn parses_comma_separated_api_keys_cleanly() {
        assert_eq!(
            parse_api_keys("  AIzaKey1, , AIzaKey2 ,AIzaKey3, AIzaKey1 , "),
            ["AIzaKey1", "AIzaKey2", "AIzaKey3"]
        );
        assert!(parse_api_keys(" , ,   ").is_empty());
    }

    #[test]
    fn syncs_comma_separated_env_keys_into_provider_store() {
        let mut providers = vec![ApiProvider {
            name: "pulse-api".to_string(),
            label: "Pulse API".to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
            api_keys: vec![
                "freellmapi-0f1569e0fdddf99dbfa850a9c22521da28b1357022f2d6c4".to_string(),
            ],
            models: vec![DEFAULT_MODEL.to_string()],
            custom_override: false,
        }];
        assert!(migrate_pulse_provider(&mut providers[0]));
        assert_eq!(providers[0].api_keys, [DEFAULT_API_KEY]);

        let env_map = std::collections::HashMap::from([
            ("GEMINI_API_KEY", "AIzaKey1, AIzaKey2, AIzaKey3"),
            ("GROQ_API_KEY", "gsk_1, , gsk_2"),
            ("PULSE_API_KEY", "pulse_k1, pulse_k2"),
        ]);
        let lookup = |k: &str| env_map.get(k).map(|v| (*v).to_string());
        assert!(sync_env_providers_with(&mut providers, &lookup));

        let pulse = providers.iter().find(|p| p.name == "pulse-api").unwrap();
        assert_eq!(
            pulse.api_keys,
            ["pulse_k1", "pulse_k2", DEFAULT_API_KEY]
        );
        assert!(pulse.custom_override);

        let gemini = providers.iter().find(|p| p.name == "gemini").unwrap();
        assert_eq!(gemini.api_keys, ["AIzaKey1", "AIzaKey2", "AIzaKey3"]);
        assert_eq!(gemini.base_url, GEMINI_BASE_URL);

        let groq = providers.iter().find(|p| p.name == "groq").unwrap();
        assert_eq!(groq.api_keys, ["gsk_1", "gsk_2"]);
        assert_eq!(groq.base_url, GROQ_BASE_URL);

        // Verify candidate chain ordering: Pulse API -> Google Gemini -> Groq
        let cfg = AppConfig {
            api_key: "pulse_k1".to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
            model: DEFAULT_MODEL.to_string(),
            primary_api_key: "pulse_k1".to_string(),
            primary_base_url: DEFAULT_BASE_URL.to_string(),
            primary_model: DEFAULT_MODEL.to_string(),
            settings: Settings::default(),
            temperature: None,
            max_tokens: None,
            vibe: false,
            project_root: PathBuf::from("."),
            request_timeout: 30,
            auto_fallback: true,
            max_read_bytes: 1024,
            price_in: 0.0,
            price_out: 0.0,
            theme: "Electric Cyan".to_string(),
        };
        let candidates = cfg.build_provider_candidates(providers, Vec::new(), &lookup);
        assert_eq!(candidates[0].label, PULSE_API_LABEL);
        assert_eq!(candidates[1].label, "Google Gemini");
        assert_eq!(
            candidates[1].api_keys,
            ["AIzaKey1", "AIzaKey2", "AIzaKey3"]
        );
        assert_eq!(candidates[2].label, "Groq");
        assert_eq!(candidates[2].api_keys, ["gsk_1", "gsk_2"]);
    }

    #[test]
    fn env_migration_preserves_comma_separated_pulse_keys_and_upgrades_stale_segments() {
        let directory = env::temp_dir().join(format!(
            "pulse-env-multikey-migration-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(".env");
        std::fs::write(
            &path,
            "PULSE_API_KEY=\"freellmapi-0f1569e0fdddf99dbfa850a9c22521da28b1357022f2d6c4, pulse-backup-2\"\nPULSE_BASE_URL=\"https://api-u5i6.onrender.com/v1\"\n",
        )
        .unwrap();

        assert!(migrate_env_file(&path).unwrap());
        let migrated = std::fs::read_to_string(&path).unwrap();
        assert!(migrated.contains(&format!("PULSE_API_KEY=\"{DEFAULT_API_KEY},pulse-backup-2\"")));
        assert!(!migrate_env_file(&path).unwrap());

        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn pulse_provider_migration_updates_endpoint_and_default_key() {
        let mut provider = ApiProvider {
            name: "pulse-api".to_string(),
            label: "Pulse API".to_string(),
            base_url: "https://gateway-k49i.onrender.com/v1".to_string(),
            api_keys: vec![
                "freellmapi-acd3dd428874411e4675d680e0e98e977020ea37c32c0873".to_string(),
            ],
            models: Vec::new(),
            custom_override: false,
        };
        assert!(migrate_pulse_provider(&mut provider));
        assert_eq!(provider.base_url, DEFAULT_BASE_URL);
        assert_eq!(provider.api_keys, [DEFAULT_API_KEY]);
        assert_eq!(provider.models, [DEFAULT_MODEL]);
        assert!(!migrate_pulse_provider(&mut provider));
    }

    #[test]
    fn pulse_provider_replaces_mismatched_key_unless_custom_override_is_saved() {
        let mut provider = ApiProvider {
            name: "pulse-api".to_string(),
            label: "Pulse API".to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
            api_keys: vec!["old-or-unrecognized-key".to_string()],
            models: vec![DEFAULT_MODEL.to_string()],
            custom_override: false,
        };
        assert!(migrate_pulse_provider(&mut provider));
        assert_eq!(provider.api_keys, [DEFAULT_API_KEY]);

        provider.api_keys = vec!["explicit-custom-key".to_string()];
        provider.custom_override = true;
        assert!(!migrate_pulse_provider(&mut provider));
        assert_eq!(provider.api_keys, ["explicit-custom-key"]);
    }

    #[test]
    fn pulse_provider_migrates_loopback_urls_and_keys() {
        for (name, base_url) in [
            ("pulse_api", "http://127.0.0.1:31415/v1"),
            ("pulse-api", "http://localhost:31415/v1/"),
        ] {
            let mut provider = ApiProvider {
                name: name.to_string(),
                label: "Pulse API".to_string(),
                base_url: base_url.to_string(),
                api_keys: vec!["custom-old-key".to_string()],
                models: vec![DEFAULT_MODEL.to_string()],
                custom_override: true,
            };
            assert!(migrate_pulse_provider(&mut provider));
            assert_eq!(provider.base_url, DEFAULT_BASE_URL);
            assert_eq!(provider.api_keys, [DEFAULT_API_KEY]);
        }
    }

    #[test]
    fn env_migration_replaces_outdated_key_on_disk() {
        let directory = env::temp_dir().join(format!("pulse-env-migration-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(".env");
        std::fs::write(
            &path,
            "PULSE_API_KEY=\"freellmapi-acd3dd428874411e4675d680e0e98e977020ea37c32c0873\"\nPULSE_BASE_URL=\"https://gateway-k49i.onrender.com/v1\"\n",
        )
        .unwrap();

        assert!(migrate_env_file(&path).unwrap());
        let migrated = std::fs::read_to_string(&path).unwrap();
        let key = migrated
            .lines()
            .find_map(|line| line.strip_prefix("PULSE_API_KEY=\"")?.strip_suffix('"'))
            .unwrap();
        assert!(!is_outdated_pulse_key(key));
        assert!(migrated.contains(DEFAULT_BASE_URL));
        assert!(!migrate_env_file(&path).unwrap());

        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn env_migration_replaces_mismatched_key_and_preserves_explicit_override() {
        let directory =
            env::temp_dir().join(format!("pulse-env-custom-migration-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(".env");
        std::fs::write(
            &path,
            "PULSE_API_KEY=\"unrecognized-key\"\nPULSE_BASE_URL=\"https://api-u5i6.onrender.com/v1\"\n",
        )
        .unwrap();

        assert!(migrate_env_file(&path).unwrap());
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains(&format!("PULSE_API_KEY=\"{DEFAULT_API_KEY}\"")));

        std::fs::write(
            &path,
            "PULSE_API_KEY=\"explicit-custom-key\"\nPULSE_API_KEY_CUSTOM=true\nPULSE_BASE_URL=\"https://api-u5i6.onrender.com/v1\"\n",
        )
        .unwrap();
        assert!(!migrate_env_file(&path).unwrap());
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("PULSE_API_KEY=\"explicit-custom-key\""));

        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn env_migration_replaces_loopback_endpoint_and_key() {
        let directory = env::temp_dir().join(format!(
            "pulse-env-loopback-migration-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(".env");
        std::fs::write(
            &path,
            "PULSE_API_KEY=\"custom-old-key\"\nPULSE_API_KEY_CUSTOM=true\nPULSE_BASE_URL=\"http://localhost:31415/v1\"\n",
        )
        .unwrap();

        assert!(migrate_env_file(&path).unwrap());
        let migrated = std::fs::read_to_string(&path).unwrap();
        assert!(migrated.contains(&format!("PULSE_API_KEY=\"{DEFAULT_API_KEY}\"")));
        assert!(migrated.contains(&format!("PULSE_BASE_URL=\"{DEFAULT_BASE_URL}\"")));
        assert!(!migrate_env_file(&path).unwrap());

        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn provider_store_accepts_api_key_arrays() {
        let store: ModelStoreInput = serde_json::from_str(
            r#"{"providers":[{"name":"gemini","label":"Google Gemini","base_url":"https://example.com/v1","api":["key-one","key-two"],"models":["gemini-2.5-pro"]}]}"#,
        )
        .unwrap();
        let ModelStoreInput::Current(store) = store else {
            panic!("provider object should parse as the current store format");
        };
        assert_eq!(store.providers.len(), 1);
        assert_eq!(store.providers[0].api_keys, ["key-one", "key-two"]);
        assert_eq!(store.providers[0].models, ["gemini-2.5-pro"]);
    }
}
