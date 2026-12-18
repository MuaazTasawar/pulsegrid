//! Who may do what: operator keys, device tokens and one-time tickets.

mod common;

use std::time::Duration;

use common::{
    connect_with_ticket, http_status, Frame, Stack, DISPATCHER_KEY, EXPIRED_KEY, OPERATOR_KEY,
    VIEWER_KEY,
};
use reqwest::Method;
use serde_json::json;
use uuid::Uuid;

const CENTER: (f64, f64) = (24.8607, 67.0011);

fn refused(status: u16) -> bool {
    matches!(status, 401 | 403)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operator_endpoints_refuse_requests_without_a_valid_key() {
    let stack = Stack::start().await;
    let id = Uuid::new_v4();
    let alert = json!({
        "lat": 24.86, "lon": 67.0, "radius_meters": 1000,
        "severity": "info", "title": "t", "message": "m",
    });
    let cases: Vec<(Method, String)> = vec![
        (Method::POST, "/alerts".to_owned()),
        (Method::PATCH, format!("/alerts/{id}")),
        (Method::POST, format!("/alerts/{id}/cancel")),
        (Method::GET, "/alerts".to_owned()),
        (Method::GET, format!("/alerts/{id}")),
        (Method::GET, "/dashboard/stream".to_owned()),
        (
            Method::GET,
            "/dashboard/devices?lat=1&lon=1&radius_meters=1000".to_owned(),
        ),
        (Method::POST, format!("/admin/devices/{id}/revoke")),
        (Method::DELETE, format!("/admin/devices/{id}")),
        (Method::GET, "/admin/audit".to_owned()),
        (Method::POST, "/admin/enrolment-keys".to_owned()),
        (Method::GET, "/admin/enrolment-keys".to_owned()),
        (Method::POST, format!("/admin/enrolment-keys/{id}/revoke")),
    ];

    for (method, path) in &cases {
        for key in [None, Some("not-the-key")] {
            let mut request = stack
                .http
                .request(method.clone(), stack.url(path))
                .json(&alert);
            if let Some(key) = key {
                request = request.header("X-API-Key", key);
            }
            let status = request.send().await.expect("request").status().as_u16();
            assert!(
                refused(status),
                "{method} {path} with key {key:?} answered {status}"
            );
        }
    }
}

/// Each operator route against each role. A refused request must be 403
/// for a role that is too low, and an expired key must be 401 everywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_role_reaches_only_its_own_routes() {
    let stack = Stack::start().await;
    let id = Uuid::new_v4();
    let alert = json!({
        "lat": CENTER.0, "lon": CENTER.1, "radius_meters": 1000,
        "severity": "info", "title": "roles", "message": "m",
    });
    // (method, path, least role: 0 viewer, 1 dispatcher, 2 admin)
    let routes: Vec<(Method, String, u8)> = vec![
        (Method::GET, "/alerts".to_owned(), 0),
        (Method::GET, format!("/alerts/{id}"), 0),
        (
            Method::GET,
            "/dashboard/devices?lat=1&lon=1&radius_meters=1000".to_owned(),
            0,
        ),
        (Method::GET, "/dashboard/whoami".to_owned(), 0),
        (Method::POST, "/alerts".to_owned(), 1),
        (Method::PATCH, format!("/alerts/{id}"), 1),
        (Method::POST, format!("/alerts/{id}/cancel"), 1),
        (Method::POST, format!("/admin/devices/{id}/revoke"), 2),
        (Method::DELETE, format!("/admin/devices/{id}"), 2),
        (Method::GET, "/admin/audit".to_owned(), 2),
        (Method::POST, "/admin/enrolment-keys".to_owned(), 2),
        (Method::GET, "/admin/enrolment-keys".to_owned(), 2),
        (
            Method::POST,
            format!("/admin/enrolment-keys/{id}/revoke"),
            2,
        ),
    ];
    let keys = [(VIEWER_KEY, 0u8), (DISPATCHER_KEY, 1), (OPERATOR_KEY, 2)];

    for (method, path, least) in &routes {
        for (key, level) in keys {
            let status = stack
                .http
                .request(method.clone(), stack.url(path))
                .header("X-API-Key", key)
                .json(&alert)
                .send()
                .await
                .expect("request")
                .status()
                .as_u16();
            if level < *least {
                assert_eq!(status, 403, "{method} {path} as level {level}");
            } else {
                // Let through: whatever the handler answers, it is not a
                // refusal (the device ids do not exist, so 404 is fine).
                assert!(
                    !refused(status),
                    "{method} {path} as level {level}: {status}"
                );
            }
        }
        let status = stack
            .http
            .request(method.clone(), stack.url(path))
            .header("X-API-Key", EXPIRED_KEY)
            .json(&alert)
            .send()
            .await
            .expect("request")
            .status()
            .as_u16();
        assert_eq!(status, 401, "{method} {path} with an expired key");
    }

    // The page learns who it is talking to.
    let me: serde_json::Value = stack
        .http
        .get(stack.url("/dashboard/whoami"))
        .header("X-API-Key", DISPATCHER_KEY)
        .send()
        .await
        .expect("whoami")
        .json()
        .await
        .expect("json");
    assert_eq!(me["operator"], "dan");
    assert_eq!(me["role"], "dispatcher");
    assert!(me["expires_at"]
        .as_str()
        .unwrap_or("")
        .starts_with("3000-01-01"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn device_endpoints_refuse_missing_or_forged_tokens() {
    let stack = Stack::start().await;

    let no_token = stack
        .http
        .post(stack.url("/devices/ws-ticket"))
        .send()
        .await
        .expect("request");
    assert!(refused(no_token.status().as_u16()));

    let forged = stack
        .http
        .post(stack.url("/devices/ws-ticket"))
        .bearer_auth("not.a.token")
        .send()
        .await
        .expect("request");
    assert!(refused(forged.status().as_u16()));

    let delete = stack
        .http
        .delete(stack.url("/devices/me"))
        .send()
        .await
        .expect("request");
    assert!(refused(delete.status().as_u16()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ticket_works_once_and_only_for_its_own_device() {
    let stack = Stack::start().await;
    let a = stack.register(CENTER.0, CENTER.1).await;
    let b = stack.register(CENTER.0, CENTER.1).await;

    let first = stack.ticket(&a).await;
    let ws_url = first["ws_url"].as_str().expect("ws_url").to_owned();
    let ticket = first["ticket"].as_str().expect("ticket").to_owned();

    let _connected = match connect_with_ticket(&ws_url, a.id, &ticket).await {
        Ok(socket) => socket,
        Err(e) => panic!("the first use of a ticket must work: {e}"),
    };

    let reuse = connect_with_ticket(&ws_url, a.id, &ticket)
        .await
        .err()
        .expect("a ticket must not work twice");
    assert_eq!(http_status(&reuse), Some(401), "{reuse:?}");

    let other = stack.ticket(&a).await;
    let borrowed = connect_with_ticket(&ws_url, b.id, other["ticket"].as_str().expect("ticket"))
        .await
        .err()
        .expect("a ticket must not work for another device");
    assert_eq!(http_status(&borrowed), Some(403), "{borrowed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoking_a_device_closes_its_socket_and_blocks_new_tickets() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    let revoke = stack
        .http
        .post(stack.url(&format!("/admin/devices/{}/revoke", device.id)))
        .header("X-API-Key", OPERATOR_KEY)
        .send()
        .await
        .expect("revoke request");
    assert_eq!(revoke.status().as_u16(), 204);

    // The device is told, then disconnected.
    let mut told = false;
    loop {
        match socket.next_frame(Duration::from_secs(10)).await {
            Some(Frame::Control(control)) if control["type"] == "revoked" => told = true,
            Some(Frame::Control(_)) | Some(Frame::Alert(_)) => {}
            Some(Frame::Closed) => break,
            None => panic!("the socket stayed open after the device was revoked"),
        }
    }
    assert!(
        told,
        "the device was closed without being told it was revoked"
    );

    // And its token no longer buys a ticket.
    let again = stack
        .http
        .post(stack.url("/devices/ws-ticket"))
        .bearer_auth(&device.token)
        .send()
        .await
        .expect("ticket request");
    assert!(refused(again.status().as_u16()), "{}", again.status());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_worker_closes_a_socket_that_sends_an_oversized_message() {
    let stack = Stack::start().await;

    // A device that sends far more than an acknowledgement is disconnected
    // instead of making the worker buffer it.
    let noisy = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&noisy).await;
    socket.finish_replay().await;
    socket.send_text("x".repeat(64 * 1024)).await;
    loop {
        match socket.next_frame(Duration::from_secs(10)).await {
            Some(Frame::Closed) => break,
            Some(_) => {}
            None => panic!("the socket stayed open after a 64 KiB message"),
        }
    }

    // An ordinary device still gets the largest alert there can be (2,000
    // and 200 characters, each four bytes: over 8 KiB, twice the worker's
    // socket buffer), and its acknowledgement keeps the connection open.
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;
    let message = "\u{1D11E}".repeat(2000);
    let title = "\u{1D11E}".repeat(200);
    let response = stack
        .http
        .post(stack.url("/alerts"))
        .header("X-API-Key", OPERATOR_KEY)
        .json(&json!({
            "lat": CENTER.0,
            "lon": CENTER.1,
            "radius_meters": 1000.0,
            "severity": "warning",
            "title": title,
            "message": message,
        }))
        .send()
        .await
        .expect("alert request");
    assert!(
        response.status().is_success(),
        "alert answered {}",
        response.status()
    );
    let alert = socket
        .next_alert(Duration::from_secs(10))
        .await
        .expect("the long alert arrived");
    assert_eq!(alert["message"].as_str(), Some(message.as_str()));
    assert_eq!(alert["title"].as_str(), Some(title.as_str()));
    socket.ack(&alert).await;
    assert!(
        !matches!(
            socket.next_frame(Duration::from_secs(2)).await,
            Some(Frame::Closed)
        ),
        "an acknowledgement closed the socket"
    );
}
