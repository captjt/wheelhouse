//! Review round 5 (spec/review-m2-c-r5.md) regression tests: S-A, S-B, S-C,
//! S-D, and N1 through N6.

use super::tests::{Pane, driver};
use super::*;
use crate::worker::local::{forward_agent_target, parse_agent_segments};
use crate::worker::remote::tests::{entries, pair, until_phase};

/// r5-S-A: unit check of segment parsing and route rebuilding.
#[test]
fn r5_sa_agent_route_parser_rejects_traversal_and_rebuilds_known_routes() {
    for bad in [
        "/agent/v1/../../api/dockets/S-2/brief",
        "/agent/v1/%2e%2e/%2e%2e/api/dockets/S-2/brief",
        "/agent/v1/%2E%2E/api/settings",
        "/agent/v1/./brief",
        "/agent/v1//brief",
        "/agent/v1/brief/",
        "/agent/v1/images/sha256:aa%2fbb",
        "/agent/v1/images/sha256:aa%5cbb",
        "/agent/v1/images/sha256:aa\\bb",
        "/agent/v1/",
    ] {
        assert!(parse_agent_segments(bad).is_none(), "must reject {bad}");
    }
    let segs = parse_agent_segments("/agent/v1/messages/42/reply").unwrap();
    assert_eq!(forward_agent_target("POST", &segs, None).as_deref(), Some("/agent/v1/messages/42/reply"));
    assert_eq!(forward_agent_target("GET", &segs, None), None, "wrong method");
    let wait = parse_agent_segments("/agent/v1/messages/wait").unwrap();
    assert_eq!(forward_agent_target("GET", &wait, Some("thread=7&timeout=30")).as_deref(), Some("/agent/v1/messages/wait?thread=7&timeout=30"));
    assert_eq!(forward_agent_target("GET", &wait, Some("thread=bad")), None);
    let img = parse_agent_segments("/agent/v1/images/sha256%3Adeadbeef").unwrap();
    assert_eq!(forward_agent_target("GET", &img, None).as_deref(), Some("/agent/v1/images/sha256%3Adeadbeef"));
    let bad_img = parse_agent_segments("/agent/v1/images/not-hex").unwrap();
    assert_eq!(forward_agent_target("GET", &bad_img, None), None);
    let unknown = parse_agent_segments("/agent/v1/approve").unwrap();
    assert_eq!(forward_agent_target("POST", &unknown, None), None);
}

/// r5-S-A (probe P1): dot segments (raw `..` and percent-encoded `%2e%2e`),
/// percent-encoded slashes, empty segments, and unknown `/agent/v1/*` paths
/// are refused with 404 by the worker's proxy before any forward.
#[tokio::test]
async fn r5_sa_proxy_refuses_path_traversal_and_unknown_routes() {
    let _lock = crate::settings::ENV_LOCK.lock().await;
    let (_d, a, b, pin) = pair("r5sa").await;
    driver(&b);
    let run = a.submit(pin.worker, &b.work, "First");
    until_phase(&b, &a, run, 1, AttemptPhase::Running).await;
    let run2 = a.submit(pin.worker, &b.work, "Second secret plan");
    until_phase(&b, &a, run2, 1, AttemptPhase::Running).await;
    let docket2 = a.run(run2).docket;
    let mut p = Pane::of(&b, run);

    // P1 spelling 1: raw dot segments attempting to read another docket's brief.
    let read_raw = format!(
        "curl -s --path-as-is -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" http://localhost/agent/v1/../../api/dockets/{docket2}/brief"
    );
    let (_, out, err) = p.sh(&read_raw).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "404", "raw .. read must be 404: {out} {err}");
    assert!(!out.contains("Second secret plan"), "must not leak docket2 brief: {out}");

    // P1 spelling 2: percent-encoded dot segments (`%2e%2e`, uppercase `%2E%2E`).
    for path in [
        format!("/agent/v1/%2e%2e/%2e%2e/api/dockets/{docket2}/brief"),
        format!("/agent/v1/%2E%2E/%2E%2E/api/dockets/{docket2}/brief"),
        format!("/agent/v1/./brief"),
        format!("/agent/v1//brief"),
        format!("/agent/v1/images/sha256:aa%2f..%2fbrief"),
        format!("/agent/v1/approve"),
    ] {
        let cmd =
            format!("curl -s --path-as-is -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" http://localhost{path}");
        let (_, out, err) = p.sh(&cmd).await;
        let code = out.lines().last().unwrap_or_default().trim();
        assert_eq!(code, "404", "path {path} must be 404: {out} {err}");
    }

    // P1 write attempt: must not write another docket's intent.
    let write_raw = format!(
        "curl -s --path-as-is -w '\\n%{{http_code}}' --unix-socket \"$WH_SOCKET\" -H \"Authorization: Bearer $(cat \"$WH_RUN_TOKEN_FILE\")\" -H 'Content-Type: application/json' -H 'X-Wheelhouse: cli' -d '{{\"body\":\"PWNED by run 1\"}}' http://localhost/agent/v1/../../api/dockets/{docket2}/intent"
    );
    let (_, out, err) = p.sh(&write_raw).await;
    let code = out.lines().last().unwrap_or_default().trim();
    assert_eq!(code, "404", "raw .. write must be 404: {out} {err}");
    assert!(!entries(&a, &docket2).iter().any(|x| x.body.as_deref() == Some("PWNED by run 1")), "docket2 must be untouched");

    // Legitimate `/agent/v1/brief` still works.
    let (_, out, err) = p.wh("brief").await;
    assert!(out.contains("First"), "own brief still works: {out} {err}");
}
