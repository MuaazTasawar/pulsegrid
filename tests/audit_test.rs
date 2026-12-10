//! Who did what: every privileged change is recorded with the operator
//! whose key was used, and can be read back from `GET /admin/audit`.

mod common;

use common::{Stack, EXPIRED_KEY, OPERATOR_KEY, SECOND_OPERATOR_KEY, VIEWER_KEY};
use serde_json::{json, Value};
use uuid::Uuid;

const CENTER: (f64, f64) = (24.8607, 67.0011);

async fn audit(stack: &Stack, query: &str) -> Vec<Value> {
    let response = stack
        .operator_get(&format!("/admin/audit{query}"))
        .send()
        .await
        .expect("audit request");
    assert_eq!(response.status().as_u16(), 200, "GET /admin/audit{query}");
    response.json().await.expect("audit json")
}

async fn admin_call(
    stack: &Stack,
    method: reqwest::Method,
    path: &str,
    key: &str,
    request_id: &str,
) -> u16 {
    stack
        .http
        .request(method, stack.url(path))
        .header("X-API-Key", key)
        .header("X-Request-Id", request_id)
        .send()
        .await
        .expect("admin request")
        .status()
        .as_u16()
}

fn summary(entry: &Value) -> (String, String, String, String) {
    let field = |k: &str| entry[k].as_str().unwrap_or_default().to_owned();
    (
        field("operator"),
        field("action"),
        field("target"),
        field("outcome"),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_privileged_action_is_recorded_with_the_operator_who_did_it() {
    let stack = Stack::start().await;
    let (lat, lon) = CENTER;
    let revoked = stack.register(lat, lon).await;
    let deleted = stack.register(lat, lon).await;

    // alice dispatches an alert.
    let response = stack
        .http
        .post(stack.url("/alerts"))
        .header("X-API-Key", OPERATOR_KEY)
        .header("X-Request-Id", "audit-alert-1")
        .json(&json!({
            "lat": lat, "lon": lon, "radius_meters": 3000,
            "severity": "info", "title": "audit", "message": "audit test",
        }))
        .send()
        .await
        .expect("alert request");
    assert_eq!(response.status().as_u16(), 200);
    let alert: Value = response.json().await.expect("alert json");
    let alert_id = alert["alert_id"].as_str().expect("alert id").to_owned();

    // bob revokes one device, alice deletes the other.
    let revoke_path = format!("/admin/devices/{}/revoke", revoked.id);
    let status = admin_call(
        &stack,
        reqwest::Method::POST,
        &revoke_path,
        SECOND_OPERATOR_KEY,
        "audit-revoke-1",
    )
    .await;
    assert_eq!(status, 204);
    let delete_path = format!("/admin/devices/{}", deleted.id);
    let status = admin_call(
        &stack,
        reqwest::Method::DELETE,
        &delete_path,
        OPERATOR_KEY,
        "audit-delete-1",
    )
    .await;
    assert_eq!(status, 204);

    // Newest first, each with who, what, to what, and the request id.
    let all = audit(&stack, "").await;
    let got: Vec<_> = all.iter().map(summary).collect();
    let expect = |op: &str, action: &str, target: &str| {
        (op.into(), action.into(), target.into(), "ok".into())
    };
    assert_eq!(
        got,
        vec![
            expect("alice", "device.delete", &deleted.id.to_string()),
            expect("bob", "device.revoke", &revoked.id.to_string()),
            expect("alice", "alert.dispatch", &alert_id),
        ]
    );
    let request_ids: Vec<_> = all.iter().map(|e| e["request_id"].clone()).collect();
    assert_eq!(
        request_ids,
        [
            json!("audit-delete-1"),
            json!("audit-revoke-1"),
            json!("audit-alert-1")
        ]
    );
    assert!(all.iter().all(|e| e["at"].is_string() && e["id"].is_i64()));

    // Filters.
    let bob = audit(&stack, "?operator=bob").await;
    assert_eq!(
        bob.iter().map(summary).collect::<Vec<_>>(),
        [got[1].clone()]
    );
    let dispatches = audit(&stack, "?action=alert.dispatch").await;
    assert_eq!(
        dispatches.iter().map(summary).collect::<Vec<_>>(),
        [got[2].clone()]
    );
    let about_device = audit(&stack, &format!("?target={}", revoked.id)).await;
    assert_eq!(about_device.len(), 1);
    assert!(audit(&stack, "?operator=carol").await.is_empty());

    // Paging backwards with limit and before.
    let first_page = audit(&stack, "?limit=2").await;
    assert_eq!(first_page.len(), 2);
    let oldest_id = first_page[1]["id"].as_i64().expect("id");
    let second_page = audit(&stack, &format!("?limit=2&before={oldest_id}")).await;
    assert_eq!(
        second_page.iter().map(summary).collect::<Vec<_>>(),
        [got[2].clone()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_and_failed_actions_leave_no_audit_entry() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let revoke_path = format!("/admin/devices/{}/revoke", device.id);

    // A wrong key is refused before anything happens.
    let status = admin_call(
        &stack,
        reqwest::Method::POST,
        &revoke_path,
        "not-a-key",
        "nope-1",
    )
    .await;
    assert_eq!(status, 401);
    // A valid key, but the device does not exist: nothing changed.
    let missing = format!("/admin/devices/{}/revoke", Uuid::new_v4());
    let status = admin_call(
        &stack,
        reqwest::Method::POST,
        &missing,
        OPERATOR_KEY,
        "nope-2",
    )
    .await;
    assert_eq!(status, 404);

    assert!(audit(&stack, "").await.is_empty());

    // The audit trail itself needs an operator key, and bad filters are
    // reported rather than silently matching nothing.
    let anonymous = stack
        .http
        .get(stack.url("/admin/audit"))
        .send()
        .await
        .expect("request");
    assert_eq!(anonymous.status().as_u16(), 401);
    for query in [
        "?action=device.explode",
        "?operator=not%20a%20name",
        "?before=0",
    ] {
        let response = stack
            .operator_get(&format!("/admin/audit{query}"))
            .send()
            .await
            .expect("request");
        assert_eq!(response.status().as_u16(), 400, "{query}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn known_operators_who_are_refused_are_recorded_with_their_role() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let revoke_path = format!("/admin/devices/{}/revoke", device.id);

    // vera may only read.
    let status = admin_call(
        &stack,
        reqwest::Method::POST,
        &revoke_path,
        VIEWER_KEY,
        "denied-1",
    )
    .await;
    assert_eq!(status, 403);
    // olga's key has expired.
    let status = admin_call(
        &stack,
        reqwest::Method::GET,
        "/admin/audit",
        EXPIRED_KEY,
        "denied-2",
    )
    .await;
    assert_eq!(status, 401);
    // A stranger is refused too, but there is no one to record.
    let status = admin_call(
        &stack,
        reqwest::Method::GET,
        "/admin/audit",
        "not-a-key",
        "denied-3",
    )
    .await;
    assert_eq!(status, 401);
    // alice (no role in her entry, so an admin) does the revoke.
    let status = admin_call(
        &stack,
        reqwest::Method::POST,
        &revoke_path,
        OPERATOR_KEY,
        "allowed-1",
    )
    .await;
    assert_eq!(status, 204);

    let entries = audit(&stack, "").await;
    let got: Vec<_> = entries
        .iter()
        .map(|e| {
            (
                e["operator"].as_str().unwrap_or_default().to_owned(),
                e["role"].as_str().unwrap_or_default().to_owned(),
                e["action"].as_str().unwrap_or_default().to_owned(),
                e["target"].as_str().unwrap_or_default().to_owned(),
                e["outcome"].as_str().unwrap_or_default().to_owned(),
                e["request_id"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let row = |op: &str, role: &str, action: &str, target: &str, outcome: &str, rid: &str| {
        (
            op.to_owned(),
            role.to_owned(),
            action.to_owned(),
            target.to_owned(),
            outcome.to_owned(),
            rid.to_owned(),
        )
    };
    assert_eq!(
        got,
        [
            row(
                "alice",
                "admin",
                "device.revoke",
                &device.id.to_string(),
                "ok",
                "allowed-1"
            ),
            row(
                "olga",
                "admin",
                "access.denied",
                "GET /admin/audit",
                "expired",
                "denied-2"
            ),
            row(
                "vera",
                "viewer",
                "access.denied",
                &format!("POST {revoke_path}"),
                "forbidden",
                "denied-1"
            ),
        ]
    );

    // Refusals can be listed on their own.
    let denied = audit(&stack, "?action=access.denied").await;
    assert_eq!(denied.len(), 2);
}
