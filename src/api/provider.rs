//! # Pulse — dynamic provider selection
//!
//! Walks the auto-fallback priority chain built by
//! [`crate::config::AppConfig::provider_candidates`] and returns the first
//! provider that answers a lightweight `GET /models` probe within its budget.
//!
//! A provider counts as *usable* when the probe either succeeds (`online`) or
//! the server answers with any HTTP status (`reachable`, e.g. `401`). Only
//! connection errors and timeouts mark it offline and push the chain forward.

use std::time::{Duration, Instant};

use reqwest::Client;

use crate::config::CandidateProvider;

/// Outcome of a single provider health probe.
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    /// Server answered `2xx`.
    pub online: bool,
    /// Human-readable detail: `online (200)` / `reachable (401)` / `offline (…)`.
    pub detail: String,
    /// Round-trip time of the probe.
    pub latency: Duration,
}

impl ProbeOutcome {
    /// Whether the provider should be selected (answered at all).
    pub fn usable(&self) -> bool {
        self.online || self.detail.starts_with("reachable")
    }
}

/// The provider chosen by the chain plus the probes that were skipped.
#[derive(Debug, Clone)]
pub struct ActiveProvider {
    /// The selected candidate (endpoint, key, model).
    pub provider: CandidateProvider,
    /// Probe result for the selected candidate.
    pub probe: ProbeOutcome,
    /// Providers that were probed and failed, in order.
    pub skipped: Vec<(&'static str, String)>,
}

impl ActiveProvider {
    /// `Some("FreeLLMAPI offline -> switched to Gemini")` when a fallback fired.
    pub fn fallback_note(&self) -> Option<String> {
        if self.skipped.is_empty() {
            return None;
        }
        let names = self
            .skipped
            .iter()
            .map(|(label, _)| *label)
            .collect::<Vec<_>>()
            .join(" & ");
        Some(format!("{names} offline -> switched to {}", self.provider.label))
    }
}

/// Probe `{base_url}/models` with a bounded budget.
async fn probe(client: &Client, provider: &CandidateProvider) -> ProbeOutcome {
    let started = Instant::now();
    let url = format!("{}/models", provider.base_url.trim_end_matches('/'));
    let request = client.get(&url).bearer_auth(&provider.api_key).send();

    let outcome = tokio::time::timeout(Duration::from_millis(provider.probe_timeout_ms), request).await;
    match outcome {
        Err(_) => ProbeOutcome {
            online: false,
            detail: "offline (timeout)".to_string(),
            latency: started.elapsed(),
        },
        Ok(Err(e)) => ProbeOutcome {
            online: false,
            detail: format!("offline ({e})"),
            latency: started.elapsed(),
        },
        Ok(Ok(resp)) => {
            let code = resp.status().as_u16();
            let online = resp.status().is_success();
            ProbeOutcome {
                online,
                detail: if online {
                    format!("online ({code})")
                } else {
                    format!("reachable ({code})")
                },
                latency: started.elapsed(),
            }
        }
    }
}

/// Walk `candidates` in priority order and return the first usable provider.
///
/// Returns `None` when every candidate is unreachable, leaving the caller to
/// fall back to the statically-configured endpoint.
pub async fn resolve(candidates: Vec<CandidateProvider>) -> Option<ActiveProvider> {
    let client = Client::builder()
        .connect_timeout(Duration::from_millis(1_500))
        .build()
        .ok()?;

    let mut skipped: Vec<(&'static str, String)> = Vec::new();
    for provider in candidates {
        let outcome = probe(&client, &provider).await;
        if outcome.usable() {
            return Some(ActiveProvider {
                provider,
                probe: outcome,
                skipped,
            });
        }
        skipped.push((provider.label, outcome.detail));
    }
    None
}
