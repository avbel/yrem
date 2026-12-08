//! `yrem doctor`: resolved config, connectivity, auth, server version, 501 operations.

use serde_json::{Value, json};

use crate::client::{Client, ConflictsQuery, CorrectRequest};
use crate::config::Config;
use crate::error::Error;

/// Builds the doctor report. Problems are reported in the JSON, not as errors.
pub async fn run(config: &Config) -> Value {
    let mut cfg = json!({
        "url": config.url,
        "url_from": config.url_origin,
        "token": config.token.as_ref().map(|_| "<redacted>"),
        "token_from": config.token_origin,
        "file": config.file.as_ref().map(|p| p.display().to_string()),
    });
    if config.fallback_url.is_some() || config.fallback_token.is_some() {
        cfg["fallback_url"] = json!(config.fallback_url);
        cfg["fallback_url_from"] = json!(config.fallback_url_origin);
        cfg["fallback_token"] = json!(config.fallback_token.as_ref().map(|_| "<redacted>"));
        cfg["fallback_token_from"] = json!(config.fallback_token_origin);
    }
    let mut report = json!({ "config": cfg });
    let client = match Client::new(config) {
        Ok(c) => c,
        Err(e) => {
            report["ok"] = false.into();
            report["error"] = e.to_string().into();
            return report;
        }
    };
    let health = client.health_deep().await;
    report["connectivity"] = match &health {
        Ok(_) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    };
    if client.fallback_base().is_some() {
        report["connectivity"]["active_url"] =
            json!(client.active_base().as_str().trim_end_matches('/'));
        report["connectivity"]["using_fallback"] = json!(client.using_fallback());
    }
    if let Ok(h) = &health {
        report["server_version"] = h["version"].clone();
        report["health"] = h.clone();
    }
    let auth = client
        .conflicts(&ConflictsQuery {
            limit: Some(1),
            ..Default::default()
        })
        .await;
    report["auth"] = match &auth {
        Ok(_) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    };
    let mut unsupported = Vec::new();
    // An empty rid can never be a real record: the probe has no side effect.
    let probe = CorrectRequest {
        rid: String::new(),
        reason: "yrem doctor probe".into(),
        ..Default::default()
    };
    if let Err(Error::Unsupported { operation, .. }) = client.correct(&probe).await {
        unsupported.push(operation);
    }
    if let Err(Error::Unsupported { operation, .. }) = client.graph_edges("yrem-doctor-probe").await
    {
        unsupported.push(operation);
    }
    report["unsupported"] = unsupported.into();
    report["ok"] = (health.is_ok() && auth.is_ok()).into();
    report
}
