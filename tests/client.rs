#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_server::{FakeServer, Step, TOKEN};
use yrem::Error;
use yrem::client::{Client, ConflictsQuery, RecallRequest};
use yrem::config::{Config, Origin};

fn config(url: &str) -> Config {
    Config {
        url: url.to_owned(),
        token: Some(TOKEN.to_owned()),
        url_origin: Origin::Flag,
        token_origin: Origin::Flag,
        fallback_url: None,
        fallback_token: None,
        fallback_url_origin: Origin::Unset,
        fallback_token_origin: Origin::Unset,
        file: None,
    }
}

fn config_with_fallback(url: &str, fallback_url: &str, fallback_token: Option<&str>) -> Config {
    Config {
        url: url.to_owned(),
        token: Some(TOKEN.to_owned()),
        url_origin: Origin::Flag,
        token_origin: Origin::Flag,
        fallback_url: Some(fallback_url.to_owned()),
        fallback_token: fallback_token.map(str::to_owned),
        fallback_url_origin: Origin::Flag,
        fallback_token_origin: if fallback_token.is_some() {
            Origin::Flag
        } else {
            Origin::Unset
        },
        file: None,
    }
}

fn dead_addr() -> (std::net::SocketAddr, String) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    (addr, format!("http://{addr}"))
}

fn dead_url() -> String {
    dead_addr().1
}

fn scratch_dir(tag: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "yrem-client-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn client(srv: &FakeServer) -> Client {
    Client::new(&config(&srv.url)).unwrap()
}

async fn err_for(status: u16, body: Value) -> Error {
    let srv = FakeServer::start(vec![Step::get("/v1/health").status(status).json(body)]);
    let e = client(&srv).health().await.unwrap_err();
    srv.assert_done();
    e
}

#[tokio::test(flavor = "current_thread")]
async fn status_to_error_table() {
    assert!(matches!(
        err_for(401, json!({"error": "bad token"})).await,
        Error::Auth { status: 401, ref message } if message == "bad token"
    ));
    assert!(matches!(
        err_for(403, json!({})).await,
        Error::Auth { status: 403, .. }
    ));
    assert!(
        matches!(err_for(404, json!({"error": "nope"})).await, Error::NotFound(m) if m == "nope")
    );
    assert!(matches!(err_for(429, json!({})).await, Error::Quota(_)));
    assert!(
        matches!(err_for(503, json!({"error": "ro"})).await, Error::Unavailable(m) if m == "ro")
    );
    assert!(matches!(
        err_for(503, json!({"error": "full", "reason": "capacity", "retry_after_ms": 200})).await,
        Error::Busy(m) if m == "full"
    ));
    assert!(matches!(
        err_for(429, json!({"error": "full", "retry_after_ms": 200})).await,
        Error::Busy(_)
    ));
    assert!(matches!(
        err_for(500, json!({"x": 1})).await,
        Error::Http { status: 500, ref body } if body.contains("\"x\"")
    ));
    assert!(matches!(
        err_for(418, json!({})).await,
        Error::Http { status: 418, .. }
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn unsupported_501() {
    let e = err_for(
        501,
        json!({"error": "not_yet_available_over_http", "operation": "correct", "reason": "r"}),
    )
    .await;
    assert!(
        matches!(&e, Error::Unsupported { operation, reason } if operation == "correct" && reason == "r"),
        "{e:?}"
    );
    let e = err_for(501, json!({"error": "nope"})).await;
    assert!(
        matches!(&e, Error::Unsupported { operation, reason } if operation == "health" && reason == "nope"),
        "{e:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn both_error_envelopes() {
    let e = err_for(
        404,
        json!({"error": {"code": "x", "message": "nested msg"}}),
    )
    .await;
    assert!(matches!(e, Error::NotFound(m) if m == "nested msg"));
    let e = err_for(404, json!({"message": "top msg"})).await;
    assert!(matches!(e, Error::NotFound(m) if m == "top msg"));
    // Non-JSON body falls back to the trimmed text.
    let srv = FakeServer::start(vec![Step::get("/v1/health").status(404).raw("  plain \n")]);
    let e = client(&srv).health().await.unwrap_err();
    assert!(matches!(e, Error::NotFound(m) if m == "plain"));
}

#[tokio::test(flavor = "current_thread")]
async fn connection_refused_is_unavailable() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let c = Client::new(&config(&format!("http://127.0.0.1:{port}"))).unwrap();
    let e = c.health().await.unwrap_err();
    assert!(
        matches!(&e, Error::Unavailable(m) if m.to_lowercase().contains("connection refused")),
        "the OS cause must reach the message: {e}"
    );
    assert!(e.is_retryable());
}

#[tokio::test(flavor = "current_thread")]
async fn timeout_is_unavailable() {
    let srv = FakeServer::start(vec![Step::get("/v1/health").delay(Duration::from_secs(2))]);
    let c = Client::with_timeouts(
        &config(&srv.url),
        Duration::from_secs(1),
        Duration::from_millis(200),
    )
    .unwrap();
    let e = c.health().await.unwrap_err();
    assert!(
        matches!(&e, Error::Unavailable(m) if m.contains("timed out")),
        "{e:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_json_is_decode_and_empty_is_null() {
    let srv = FakeServer::start(vec![
        Step::get("/v1/health").raw("not json"),
        Step::get("/v1/health").raw(""),
        Step::get("/v1/health").raw("  \n"),
    ]);
    let c = client(&srv);
    assert!(matches!(c.health().await.unwrap_err(), Error::Decode(_)));
    assert_eq!(c.health().await.unwrap(), Value::Null);
    assert_eq!(c.health().await.unwrap(), Value::Null);
    srv.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn recall_decode_is_lenient() {
    let srv = FakeServer::start(vec![Step::post("/v1/recall").json(json!({
        "results": [{"rid": "r1", "text": "t", "score": 0.5, "created_at": 1.0, "weird": {"a": 1}}],
        "engine": "v2",
    }))]);
    let r = client(&srv)
        .recall(&RecallRequest {
            query: "q".into(),
            ..RecallRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(r.results.len(), 1);
    assert_eq!(r.results[0].rid, "r1");
    assert_eq!(r.results[0].score, Some(0.5));
    assert_eq!(r.results[0].extra["weird"], json!({"a": 1}));
    assert_eq!(r.extra["engine"], "v2");
    srv.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn recall_wrong_shape_is_decode() {
    let srv = FakeServer::start(vec![Step::post("/v1/recall").json(json!({"results": 5}))]);
    let e = client(&srv)
        .recall(&RecallRequest::default())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Decode(_)), "{e:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn headers_sent() {
    let srv = FakeServer::start(vec![Step::get("/v1/health").json(json!({"ok": true}))]);
    assert_eq!(client(&srv).health().await.unwrap(), json!({"ok": true}));
    let reqs = srv.requests();
    assert_eq!(
        reqs[0].header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert!(reqs[0].header("user-agent").unwrap().starts_with("yrem/"));
    srv.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn no_token_sends_no_auth_header() {
    let srv = FakeServer::start(vec![Step::get("/v1/health").auth(None)]);
    let mut cfg = config(&srv.url);
    cfg.token = None;
    Client::new(&cfg).unwrap().health().await.unwrap();
    assert!(srv.requests()[0].header("authorization").is_none());
}

#[test]
fn debug_does_not_leak_token() {
    let c = Client::new(&config("http://127.0.0.1:1")).unwrap();
    assert!(!format!("{c:?}").contains(TOKEN));
}

#[test]
fn invalid_token_characters() {
    let mut cfg = config("http://127.0.0.1:1");
    cfg.token = Some("bad\ntoken".into());
    assert!(matches!(Client::new(&cfg), Err(Error::Invalid(_))));
}

#[test]
fn invalid_urls() {
    for url in ["ftp://host", "not a url", "", "file:///x"] {
        let r = Client::new(&config(url));
        assert!(matches!(r, Err(Error::Invalid(_))), "{url}");
    }
}

#[cfg(not(feature = "tls"))]
#[test]
fn https_without_tls_is_invalid() {
    let e = Client::new(&config("https://host")).unwrap_err();
    assert!(
        matches!(&e, Error::Invalid(m) if m.contains("TLS")),
        "{e:?}"
    );
}

#[cfg(feature = "tls")]
#[test]
fn https_accepted_with_tls() {
    assert!(Client::new(&config("https://host")).is_ok());
}

#[tokio::test(flavor = "current_thread")]
async fn conflicts_query_string() {
    // serde_json::Map is alphabetical, so `limit` precedes `status`; nulls are skipped.
    let srv = FakeServer::start(vec![
        Step::get("/v1/conflicts?limit=5&status=open").json(json!({"conflicts": []})),
        Step::get("/v1/conflicts"),
    ]);
    let c = client(&srv);
    c.conflicts(&ConflictsQuery {
        status: Some("open".into()),
        limit: Some(5),
        ..ConflictsQuery::default()
    })
    .await
    .unwrap();
    c.conflicts(&ConflictsQuery::default()).await.unwrap();
    srv.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn path_segments_are_percent_encoded() {
    let srv = FakeServer::start(vec![
        Step::get("/v1/memory/a%20b%2Fc").json(json!({"rid": "a b/c"})),
    ]);
    let m = client(&srv).memory_get("a b/c").await.unwrap();
    assert_eq!(m.rid, "a b/c");
    srv.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn graph_edges_404_is_unsupported() {
    let srv = FakeServer::start(vec![
        Step::post("/v1/graph").status(404),
        Step::post("/v1/graph").status(405).raw("no"),
        Step::post("/v1/graph").json(json!({"edges": []})),
    ]);
    let c = client(&srv);
    for _ in 0..2 {
        let e = c.graph_edges("x").await.unwrap_err();
        assert!(
            matches!(&e, Error::Unsupported { operation, .. } if operation == "graph_edges"),
            "{e:?}"
        );
    }
    assert_eq!(c.graph_edges("x").await.unwrap(), json!({"edges": []}));
}

#[tokio::test(flavor = "current_thread")]
async fn base_url_with_path_prefix() {
    let srv = FakeServer::start(vec![
        Step::get("/prefix/v1/health"),
        Step::get("/prefix/v1/conflicts?limit=1"),
    ]);
    let c = Client::new(&config(&format!("{}/prefix", srv.url))).unwrap();
    c.health().await.unwrap();
    c.conflicts(&ConflictsQuery {
        limit: Some(1),
        ..ConflictsQuery::default()
    })
    .await
    .unwrap();
    srv.assert_done();
    assert_eq!(c.base().path(), "/prefix");
}

#[test]
fn exit_codes_and_retryable() {
    fn raw_transport() -> Error {
        // Builder errors surface as reqwest::Error without needing the network.
        let e = reqwest::Client::new().get("http://[").build().unwrap_err();
        Error::Transport(e)
    }
    let partial = |inner: Error| Error::PartialCorrect {
        cascade: false,
        old_rid: "o".into(),
        new_rid: "n".into(),
        source: Box::new(inner),
    };
    // (error, exit code, retryable)
    let cases: Vec<(Error, u8, bool)> = vec![
        (Error::Invalid("x".into()), 2, false),
        (
            Error::Auth {
                status: 401,
                message: String::new(),
            },
            3,
            false,
        ),
        (
            Error::Unsupported {
                operation: "o".into(),
                reason: "r".into(),
            },
            4,
            false,
        ),
        (Error::Unavailable("x".into()), 5, true),
        (Error::Busy("x".into()), 5, true),
        (partial(Error::NotFound("x".into())), 6, false),
        (Error::NotFound("x".into()), 1, false),
        (Error::Quota("x".into()), 1, true),
        (
            Error::Http {
                status: 500,
                body: String::new(),
            },
            1,
            true,
        ),
        (
            Error::Http {
                status: 502,
                body: String::new(),
            },
            1,
            true,
        ),
        (
            Error::Http {
                status: 400,
                body: String::new(),
            },
            1,
            false,
        ),
        (Error::Decode("x".into()), 1, false),
        (raw_transport(), 1, true),
    ];
    for (e, code, retry) in cases {
        assert_eq!(e.exit_code(), code, "{e:?}");
        assert_eq!(e.is_retryable(), retry, "{e:?}");
        assert_ne!(e.to_string(), "");
    }
}

// ------------------------------------------------------------ failover

#[tokio::test(flavor = "current_thread")]
async fn failover_switches_on_connect_error_and_stays_on_fallback_within_interval() {
    let primary_url = dead_url();
    let fallback = FakeServer::start(vec![
        Step::get("/v1/stats").json(json!({"source": "fallback-1"})),
        Step::get("/v1/stats").json(json!({"source": "fallback-2"})),
    ]);
    let cfg = config_with_fallback(&primary_url, &fallback.url, None);
    let c = Client::new(&cfg)
        .unwrap()
        .with_failover_options(None, Duration::from_secs(600));

    assert_eq!(c.base().as_str().trim_end_matches('/'), primary_url);
    assert_eq!(
        c.fallback_base().unwrap().as_str().trim_end_matches('/'),
        fallback.url
    );
    assert!(!c.using_fallback());
    assert_eq!(c.active_base().as_str().trim_end_matches('/'), primary_url);

    let r1 = c.stats().await.unwrap();
    assert_eq!(r1["source"], "fallback-1");
    assert!(c.using_fallback());
    assert_eq!(c.base().as_str().trim_end_matches('/'), primary_url);
    assert_eq!(c.active_base().as_str().trim_end_matches('/'), fallback.url);

    let r2 = c.stats().await.unwrap();
    assert_eq!(r2["source"], "fallback-2");
    fallback.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn failover_probes_primary_after_interval_and_restores_when_available() {
    let (primary_addr, primary_url) = dead_addr();
    let fallback = FakeServer::start(vec![
        Step::get("/v1/stats").json(json!({"source": "fallback-1"})),
        Step::get("/v1/stats").json(json!({"source": "fallback-2"})),
    ]);
    let cfg = config_with_fallback(&primary_url, &fallback.url, None);
    let c = Client::with_timeouts(&cfg, Duration::from_millis(200), Duration::from_millis(500))
        .unwrap()
        .with_failover_options(None, Duration::from_millis(80));

    // Step 1 fails to connect to closed primary -> switches to fallback.
    assert_eq!(c.stats().await.unwrap()["source"], "fallback-1");
    assert!(c.using_fallback());

    // Step 2 within interval goes straight to fallback without touching primary.
    assert_eq!(c.stats().await.unwrap()["source"], "fallback-2");
    assert!(c.using_fallback());

    // Primary comes back online on its address; after probe interval, /v1/health restores it.
    let primary = FakeServer::start_at(
        primary_addr,
        vec![
            Step::get("/v1/health").json(json!({"status": "ok"})),
            Step::get("/v1/stats").json(json!({"source": "primary-restored"})),
            Step::get("/v1/stats").json(json!({"source": "primary-steady"})),
        ],
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(c.stats().await.unwrap()["source"], "primary-restored");
    assert!(!c.using_fallback());
    assert_eq!(c.active_base().as_str().trim_end_matches('/'), primary.url);

    // Subsequent calls go straight to primary.
    assert_eq!(c.stats().await.unwrap()["source"], "primary-steady");

    primary.assert_done();
    fallback.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn failover_failed_probe_stays_on_fallback_and_resets_interval() {
    let (primary_addr, primary_url) = dead_addr();
    let fallback = FakeServer::start(vec![
        Step::get("/v1/stats").json(json!({"source": "fb-1"})),
        Step::get("/v1/stats").json(json!({"source": "fb-2"})),
        Step::get("/v1/stats").json(json!({"source": "fb-3"})),
    ]);
    let cfg = config_with_fallback(&primary_url, &fallback.url, None);
    let c = Client::with_timeouts(&cfg, Duration::from_millis(200), Duration::from_millis(500))
        .unwrap()
        .with_failover_options(None, Duration::from_millis(80));

    // Initial failover (primary port closed).
    assert_eq!(c.stats().await.unwrap()["source"], "fb-1");

    // Primary starts up unhealthy (503 on /v1/health), then becomes healthy.
    let primary = FakeServer::start_at(
        primary_addr,
        vec![
            Step::get("/v1/health")
                .status(503)
                .json(json!({"error": "booting"})),
            Step::get("/v1/health").json(json!({"status": "ok"})),
            Step::get("/v1/stats").json(json!({"source": "primary-ok"})),
        ],
    );

    // Wait for first probe: /v1/health returns 503 -> stays on fallback.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(c.stats().await.unwrap()["source"], "fb-2");
    assert!(c.using_fallback());

    // Immediate next call must NOT probe primary again (timer was reset).
    assert_eq!(c.stats().await.unwrap()["source"], "fb-3");

    // Wait for second probe: /v1/health returns 200 -> restores primary.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(c.stats().await.unwrap()["source"], "primary-ok");
    assert!(!c.using_fallback());

    primary.assert_done();
    fallback.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn failover_does_not_switch_on_post_connect_response_timeout() {
    let primary = FakeServer::start(vec![
        Step::post("/v1/remember").delay(Duration::from_millis(400)),
    ]);
    let fallback = FakeServer::start(vec![]);
    let cfg = config_with_fallback(&primary.url, &fallback.url, None);
    let c = Client::with_timeouts(&cfg, Duration::from_secs(2), Duration::from_millis(120))
        .unwrap()
        .with_failover_options(None, Duration::from_secs(600));

    let req = yrem::client::RememberRequest {
        text: "fact".into(),
        ..Default::default()
    };
    let err = c.remember(&req).await.unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)), "{err:?}");
    // Primary accepted TCP and received the POST: must NOT switch to fallback or replay the write.
    assert!(!c.using_fallback());
    primary.assert_done();
    fallback.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn failover_probe_is_capped_by_connect_timeout() {
    let (primary_addr, primary_url) = dead_addr();
    let fallback = FakeServer::start(vec![
        Step::get("/v1/stats").json(json!({"source": "fb-1"})),
        Step::get("/v1/stats").json(json!({"source": "fb-2"})),
    ]);
    let cfg = config_with_fallback(&primary_url, &fallback.url, None);
    // Short connect timeout (100ms) vs long total timeout (5s).
    let c = Client::with_timeouts(&cfg, Duration::from_millis(100), Duration::from_secs(5))
        .unwrap()
        .with_failover_options(None, Duration::from_millis(60));

    assert_eq!(c.stats().await.unwrap()["source"], "fb-1");

    // Primary accepts TCP but stalls /v1/health for 2s; probe must time out in ~100ms, not 5s.
    let primary = FakeServer::start_at(
        primary_addr,
        vec![Step::get("/v1/health").delay(Duration::from_secs(2))],
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    let started = std::time::Instant::now();
    assert_eq!(c.stats().await.unwrap()["source"], "fb-2");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "probe blocked for {:?} instead of connect timeout",
        started.elapsed()
    );
    assert!(c.using_fallback());
    primary.assert_done();
    fallback.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn failover_does_not_switch_on_http_error_responses() {
    let primary = FakeServer::start(vec![
        Step::get("/v1/health")
            .status(401)
            .json(json!({"error": "bad token"})),
        Step::get("/v1/health")
            .status(404)
            .json(json!({"error": "nope"})),
        Step::get("/v1/health")
            .status(503)
            .json(json!({"error": "ro"})),
    ]);
    let fallback = FakeServer::start(vec![]);
    let cfg = config_with_fallback(&primary.url, &fallback.url, None);
    let c = Client::new(&cfg)
        .unwrap()
        .with_failover_options(None, Duration::from_secs(600));

    assert!(matches!(
        c.health().await,
        Err(Error::Auth { status: 401, .. })
    ));
    assert!(matches!(c.health().await, Err(Error::NotFound(_))));
    assert!(matches!(c.health().await, Err(Error::Unavailable(_))));
    assert!(!c.using_fallback());

    primary.assert_done();
    fallback.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn failover_uses_separate_fallback_token_and_validates_fallback_config() {
    let primary_url = dead_url();
    let fallback = FakeServer::start(vec![
        Step::get("/v1/stats")
            .auth(Some("Bearer fb_custom_tok"))
            .json(json!({"ok": true})),
    ]);
    let cfg = config_with_fallback(&primary_url, &fallback.url, Some("fb_custom_tok"));
    let c = Client::new(&cfg)
        .unwrap()
        .with_failover_options(None, Duration::from_secs(600));

    assert_eq!(c.stats().await.unwrap()["ok"], true);
    fallback.assert_done();

    let bad_url = config_with_fallback("http://127.0.0.1:1", "not a url", None);
    assert!(matches!(Client::new(&bad_url), Err(Error::Invalid(_))));

    let bad_scheme = config_with_fallback("http://127.0.0.1:1", "ftp://example.com", None);
    assert!(matches!(Client::new(&bad_scheme), Err(Error::Invalid(_))));

    let bad_tok = config_with_fallback("http://127.0.0.1:1", "http://127.0.0.1:2", Some("a\nb"));
    assert!(matches!(Client::new(&bad_tok), Err(Error::Invalid(_))));
}

#[tokio::test(flavor = "current_thread")]
async fn failover_reports_both_errors_and_does_not_activate_unreachable_fallback() {
    let dir = scratch_dir("both-down");
    let cfg = config_with_fallback(&dead_url(), &dead_url(), None);
    let c = Client::new(&cfg)
        .unwrap()
        .with_failover_options(Some(dir.clone()), Duration::from_secs(600));
    let err = c.health().await.unwrap_err();
    assert!(
        matches!(&err, Error::Unavailable(m) if m.contains("primary failed") && m.contains("fallback failed")),
        "{err:?}"
    );
    // Must not lock onto an unreachable fallback when both endpoints failed to connect.
    assert!(!c.using_fallback());
    assert!(!dir.exists());

    // Fallback HTTP response (e.g. 401) means fallback IS reachable -> activates fallback & preserves error.
    let fallback = FakeServer::start(vec![
        Step::get("/v1/health")
            .status(401)
            .json(json!({"error": "wrong fallback token"})),
    ]);
    let cfg2 = config_with_fallback(&dead_url(), &fallback.url, None);
    let c2 = Client::new(&cfg2)
        .unwrap()
        .with_failover_options(None, Duration::from_secs(600));
    assert!(matches!(
        c2.health().await,
        Err(Error::Auth { status: 401, .. })
    ));
    assert!(c2.using_fallback());
    fallback.assert_done();
}

#[tokio::test(flavor = "current_thread")]
async fn failover_persists_state_across_clients_and_clones() {
    let dir = scratch_dir("persist");
    let (primary_addr, primary_url) = dead_addr();
    let fallback = FakeServer::start(vec![
        Step::get("/v1/stats").json(json!({"source": "fb-from-c1"})),
        Step::get("/v1/stats").json(json!({"source": "fb-from-c2"})),
    ]);
    let cfg = config_with_fallback(&primary_url, &fallback.url, None);

    let c1 = Client::with_timeouts(&cfg, Duration::from_millis(200), Duration::from_millis(500))
        .unwrap()
        .with_failover_options(Some(dir.clone()), Duration::from_millis(80));
    let c1_clone = c1.clone();

    assert_eq!(c1.stats().await.unwrap()["source"], "fb-from-c1");
    assert!(c1_clone.using_fallback());

    // A fresh Client (simulating another CLI or hook process) sees fallback active on disk.
    let c2 = Client::with_timeouts(&cfg, Duration::from_millis(200), Duration::from_millis(500))
        .unwrap()
        .with_failover_options(Some(dir.clone()), Duration::from_millis(80));
    assert!(c2.using_fallback());
    assert_eq!(c2.stats().await.unwrap()["source"], "fb-from-c2");

    // Primary recovers; after the interval, c2 probes and restores primary; c1 observes it from disk.
    let primary = FakeServer::start_at(
        primary_addr,
        vec![
            Step::get("/v1/health").json(json!({"status": "ok"})),
            Step::get("/v1/stats").json(json!({"source": "primary-back"})),
        ],
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(c2.stats().await.unwrap()["source"], "primary-back");
    assert!(!c2.using_fallback());
    assert!(!c1.using_fallback());

    primary.assert_done();
    fallback.assert_done();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn failover_concurrent_calls_probe_primary_only_once() {
    let (primary_addr, primary_url) = dead_addr();
    let fallback = FakeServer::start(vec![
        Step::get("/v1/stats").json(json!({"source": "fb-init"})),
        Step::get("/v1/stats").json(json!({"source": "fb-concurrent"})),
    ]);
    let cfg = config_with_fallback(&primary_url, &fallback.url, None);
    let c = Client::with_timeouts(&cfg, Duration::from_millis(250), Duration::from_millis(500))
        .unwrap()
        .with_failover_options(None, Duration::from_millis(80));

    assert_eq!(c.stats().await.unwrap()["source"], "fb-init");

    let primary = FakeServer::start_at(
        primary_addr,
        vec![
            Step::get("/v1/health")
                .delay(Duration::from_millis(50))
                .json(json!({"status": "ok"})),
            Step::get("/v1/stats").json(json!({"source": "primary"})),
        ],
    );
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Two concurrent calls: one probes primary and restores it; the other uses fallback immediately.
    let (r1, r2) = tokio::join!(c.stats(), c.stats());
    let sources: Vec<String> = [r1.unwrap(), r2.unwrap()]
        .into_iter()
        .map(|v| v["source"].as_str().unwrap().to_owned())
        .collect();
    assert!(sources.contains(&"primary".to_owned()), "{sources:?}");
    assert!(sources.contains(&"fb-concurrent".to_owned()), "{sources:?}");

    primary.assert_done();
    fallback.assert_done();
}

#[test]
fn with_failover_options_is_noop_without_fallback() {
    let c = Client::new(&config("http://127.0.0.1:1"))
        .unwrap()
        .with_failover_options(None, Duration::from_secs(1));
    assert!(c.fallback_base().is_none());
    assert!(!c.using_fallback());
}
