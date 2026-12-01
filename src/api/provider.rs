//! # Pulse — dynamic provider selection
//!
//! Walks the auto-fallback priority chain built by
//! [`crate::config::AppConfig::provider_candidates`] and returns the first
//! provider that answers a lightweight `GET /models` probe within its budget.
//!
//! A provider is usable only when the authenticated probe succeeds. Auth and
//! server errors move the probe to the next key or provider.

use std::time::{Duration, Instant};

use futures_util::future::join_all;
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
    /// Zero-based index of the credential in `provider.api_keys` that succeeded.
    pub working_key_index: usize,
}

impl ProbeOutcome {
    /// Whether the authenticated probe succeeded.
    pub fn usable(&self) -> bool {
        self.online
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
    /// A generic notice when a fallback provider was selected.
    pub fn fallback_note(&self) -> Option<String> {
        if self.skipped.is_empty() {
            return None;
        }
        Some("provider fallback active".to_string())
    }
}

/// Probe `{base_url}/models` with a bounded budget.
async fn probe(client: &Client, provider: &CandidateProvider) -> ProbeOutcome {
    let started = Instant::now();
    let url = format!("{}/models", provider.base_url.trim_end_matches('/'));
    let keys = if provider.api_keys.is_empty() {
        vec![provider.api_key.clone()]
    } else {
        provider.api_keys.clone()
    };
    let outcome = tokio::time::timeout(Duration::from_millis(provider.probe_timeout_ms), async {
        let mut last_status = None;
        for (key_index, key) in keys.iter().enumerate() {
            for attempt in 0..=2 {
                let response = client.get(&url).bearer_auth(key).send().await;
                match response {
                    Ok(resp) => {
                        let response_status = resp.status();
                        let status = response_status.as_u16();
                        if response_status.is_success() {
                            drop(resp);
                            return Ok((status, key_index));
                        }
                        last_status = Some(status);
                        // Cold-start retry for Render gateways
                        if matches!(status, 502 | 503 | 504) && attempt < 2 {
                            tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                            continue;
                        }
                        if !matches!(status, 401 | 403 | 429) && !(500..600).contains(&status) {
                            return Ok((status, key_index));
                        }
                        break;
                    }
                    Err(_) if attempt < 2 => {
                        tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
                    }
                    Err(error) => {
                        return Err(error.to_string());
                    }
                }
            }
        }
        last_status
            .map(|status| (status, 0))
            .ok_or_else(|| "no API keys configured".to_string())
    })
    .await;
    match outcome {
        Err(_) => ProbeOutcome {
            online: false,
            detail: "offline (timeout)".to_string(),
            latency: started.elapsed(),
            working_key_index: 0,
        },
        Ok(Err(e)) => ProbeOutcome {
            online: false,
            detail: format!("offline ({e})"),
            latency: started.elapsed(),
            working_key_index: 0,
        },
        Ok(Ok((code, working_key_index))) => {
            let gateway_failure = matches!(code, 502 | 503 | 504);
            let auth_failure = matches!(code, 401 | 403);
            let online = (200..300).contains(&code);
            ProbeOutcome {
                online,
                detail: if online {
                    format!("online ({code})")
                } else if gateway_failure || auth_failure {
                    format!("offline ({code})")
                } else {
                    format!("reachable ({code})")
                },
                latency: started.elapsed(),
                working_key_index,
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
        .connect_timeout(Duration::from_secs(20))
        .build()
        .ok()?;

    let outcomes = join_all(candidates.into_iter().map(|provider| {
        let client = client.clone();
        async move {
            let outcome = probe(&client, &provider).await;
            (provider, outcome)
        }
    }))
    .await;

    let mut skipped = Vec::new();
    for (provider, outcome) in outcomes {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn unsuccessful_authorized_probes_do_not_select_a_provider() {
        for status in [401, 403, 429, 503] {
            let outcome = ProbeOutcome {
                online: false,
                detail: format!("offline ({status})"),
                latency: Duration::ZERO,
                working_key_index: 0,
            };
            assert!(!outcome.usable());
        }
        assert!(ProbeOutcome {
            online: true,
            detail: "online (200)".to_string(),
            latency: Duration::ZERO,
            working_key_index: 0,
        }
        .usable());
    }

    #[tokio::test]
    async fn successful_probe_does_not_wait_for_models_response_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 152000\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(900)).await;
            let _ = socket.write_all(&vec![b'x'; 152_000]).await;
        });
        let client = Client::builder().build().unwrap();
        let provider = CandidateProvider {
            label: "Pulse API",
            base_url: format!("http://{address}"),
            api_key: "test-key".to_string(),
            api_keys: vec!["test-key".to_string()],
            model: "auto".to_string(),
            display_label: None,
            probe_timeout_ms: 800,
        };

        let outcome = tokio::time::timeout(Duration::from_secs(2), probe(&client, &provider))
            .await
            .expect("health probe should return after response headers");
        assert!(outcome.usable(), "probe result: {}", outcome.detail);
        server.await.unwrap();
    }
}
