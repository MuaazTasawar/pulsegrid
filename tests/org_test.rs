//! Several organisations on one deployment: an alert reaches the devices of
//! its own organisation only, and an operator of one sees and changes
//! nothing of another's.

mod common;

use std::time::Duration;

use common::oidc::{browser, sign_in, sign_in_with, MockProvider};
use common::{Dependencies, Device, Socket, Stack};
use reqwest::Method;
use serde_json::{json, Value};

/// Karachi, inside shard tkrt.
const CENTER: (f64, f64) = (24.8607, 67.0011);
const SOON: Duration = Duration::from_secs(10);
/// How long to wait for something that must not come. What was sent to the
/// others in the meantime has arrived by then.
const QUIET: Duration = Duration::from_millis(1500);

const ACME: &str = "acme-admin-key-for-tests";
const BOLT: &str = "bolt-admin-key-for-tests";

/// A stack with alice, who runs the deployment, and an admin of each of two
/// organisations. The worker has the same keys.
async fn start() -> Stack {
    let keys = format!(
        "{},ann;org=acme:{ACME},ben;org=bolt:{BOLT}",
        common::operator_keys()
    );
    Stack::start_on(Dependencies {
        shared_settings: vec![("OPERATOR_API_KEYS", keys)],
        ..Default::default()
    })
    .await
}

async fn send_as(
    stack: &Stack,
    key: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut request = stack
        .http
        .request(method, stack.url(path))
        .header("X-API-Key", key);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

fn alert(title: &str) -> Value {
    json!({
        "lat": CENTER.0, "lon": CENTER.1, "radius_meters": 3000,
        "severity": "warning", "title": title, "message": "m",
    })
}

/// Sends an alert with this key; the answer.
async fn dispatch(stack: &Stack, key: &str, title: &str) -> Value {
    let (status, sent) = send_as(stack, key, Method::POST, "/alerts", Some(alert(title))).await;
    assert_eq!(status, 200, "{sent}");
    sent
}

/// Makes an enrolment key as this admin and registers a device with it.
async fn enrol(stack: &Stack, admin: &str) -> (Device, Value) {
    let body = json!({ "name": "devices" });
    let (status, key) = send_as(
        stack,
        admin,
        Method::POST,
        "/admin/enrolment-keys",
        Some(body),
    )
    .await;
    assert_eq!(status, 201, "{key}");
    let secret = key["key"].as_str().expect("key").to_owned();
    let (status, body) = stack.try_register(CENTER.0, CENTER.1, Some(&secret)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["org"], key["org"], "the device is its key's");
    let device = Device {
        id: body["device_id"].as_str().unwrap().parse().unwrap(),
        token: body["token"].as_str().unwrap().to_owned(),
    };
    (device, key)
}

async fn title(socket: &mut Socket, within: Duration) -> Option<String> {
    let alert = socket.next_alert(within).await?;
    Some(alert["title"].as_str().expect("title").to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_alert_reaches_only_its_organisation_live_and_by_replay() {
    let mut stack = start().await;
    let (acme, acme_key) = enrol(&stack, ACME).await;
    let (bolt, _) = enrol(&stack, BOLT).await;
    assert_eq!(acme_key["org"], "acme");
    let nobodys = stack.register(CENTER.0, CENTER.1).await;

    let mut acme_socket = stack.connect(&acme).await;
    let mut bolt_socket = stack.connect(&bolt).await;
    let mut other_socket = stack.connect(&nobodys).await;
    for socket in [&mut acme_socket, &mut bolt_socket, &mut other_socket] {
        socket.finish_replay().await;
    }

    // Counted, delivered and called off within acme.
    let sent = dispatch(&stack, ACME, "acme only").await;
    assert_eq!(sent["devices_in_radius"], 1);
    assert_eq!(sent["devices_in_targeted_shards"], 1);
    let got = acme_socket.next_alert(SOON).await.expect("acme's alert");
    assert_eq!(
        (&got["title"], &got["org"]),
        (&json!("acme only"), &json!("acme"))
    );
    let cancel = format!("/alerts/{}/cancel", sent["alert_id"].as_str().unwrap());
    let (status, _) = send_as(&stack, ACME, Method::POST, &cancel, None).await;
    assert_eq!(status, 200);
    assert!(acme_socket.next_cancellation(SOON).await.is_some());
    for socket in [&mut bolt_socket, &mut other_socket] {
        let frame = socket.next_frame(QUIET).await;
        assert!(frame.is_none(), "another organisation's: {frame:?}");
    }

    // The deployment's alert is for everyone; it can also name one.
    let sent = dispatch(&stack, common::OPERATOR_KEY, "everyone").await;
    assert_eq!(sent["devices_in_radius"], 3);
    for socket in [&mut acme_socket, &mut bolt_socket, &mut other_socket] {
        assert_eq!(title(socket, SOON).await.unwrap(), "everyone");
    }
    let mut for_bolt = alert("bolt only");
    for_bolt["org"] = json!("bolt");
    let (status, _) = stack
        .operator_send(Method::POST, "/alerts", Some(for_bolt))
        .await;
    assert_eq!(status, 200);
    assert_eq!(title(&mut bolt_socket, SOON).await.unwrap(), "bolt only");
    assert!(title(&mut acme_socket, QUIET).await.is_none());

    // What was sent while the worker was away comes by replay, to the same
    // devices, although all of it is stored together. A move writes the
    // device's record anew, which must keep the organisation.
    drop((acme_socket, bolt_socket, other_socket));
    stack.stop_worker().await;
    let moved = stack
        .http
        .put(stack.url("/devices/location"))
        .bearer_auth(&bolt.token)
        .json(&json!({ "lat": CENTER.0 + 0.001, "lon": CENTER.1 }))
        .send()
        .await
        .expect("move");
    assert!(moved.status().is_success());
    let missed = dispatch(&stack, ACME, "missed").await;
    let cancel = format!("/alerts/{}/cancel", missed["alert_id"].as_str().unwrap());
    dispatch(&stack, ACME, "missed too").await;
    send_as(&stack, ACME, Method::POST, &cancel, None).await;
    stack.start_worker().await;

    let titles = |replay: &common::Replay| -> Vec<String> {
        let title = |a: &Value| a["title"].as_str().unwrap().to_owned();
        replay.alerts.iter().map(title).collect()
    };
    let replay = stack.connect(&acme).await.finish_replay().await;
    assert_eq!(titles(&replay), ["everyone", "missed too"]);
    assert_eq!(replay.cancellations.len(), 2);
    let replay = stack.connect(&bolt).await.finish_replay().await;
    assert_eq!(titles(&replay), ["everyone", "bolt only"]);
    assert!(replay.cancellations.is_empty(), "acme's cancellations");
    let replay = stack.connect(&nobodys).await.finish_replay().await;
    assert_eq!(titles(&replay), ["everyone"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_operator_sees_and_changes_nothing_of_another_organisation() {
    let stack = start().await;
    let (acme, acme_key) = enrol(&stack, ACME).await;
    let (bolt, bolt_key) = enrol(&stack, BOLT).await;
    let mut acme_socket = stack.connect(&acme).await;
    acme_socket.finish_replay().await;

    let mut bens_stream = stack.open_stream_as(BOLT, "/dashboard/stream").await;

    let acmes = dispatch(&stack, ACME, "acme").await;
    let bolts = dispatch(&stack, BOLT, "bolt").await;
    let everyones = dispatch(&stack, common::OPERATOR_KEY, "everyone").await;
    let id = |sent: &Value| sent["alert_id"].as_str().unwrap().to_owned();

    // Alerts: ben has his own, and the others do not exist for him.
    let (_, listed) = send_as(&stack, BOLT, Method::GET, "/alerts", None).await;
    let titles: Vec<&Value> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|a| &a["title"])
        .collect();
    assert_eq!(titles, ["bolt"]);
    let (_, listed) = stack.operator_send(Method::GET, "/alerts", None).await;
    assert_eq!(listed.as_array().unwrap().len(), 3, "alice sees all");
    for sent in [&acmes, &everyones] {
        let path = format!("/alerts/{}", id(sent));
        let title = Some(json!({ "title": "taken over" }));
        for (method, path, body) in [
            (Method::GET, path.clone(), None),
            (Method::PATCH, path.clone(), title),
            (Method::POST, format!("{path}/cancel"), None),
        ] {
            let (status, body) = send_as(&stack, BOLT, method.clone(), &path, body).await;
            assert_eq!(status, 404, "{method} {path}: {body}");
        }
    }
    let (status, own) = send_as(
        &stack,
        BOLT,
        Method::GET,
        &format!("/alerts/{}", id(&bolts)),
        None,
    )
    .await;
    assert_eq!((status, &own["alert"]["org"]), (200, &json!("bolt")));
    let (_, details) = stack
        .operator_send(Method::GET, &format!("/alerts/{}", id(&acmes)), None)
        .await;
    assert_eq!(details["alert"]["title"], "acme", "nothing was changed");
    assert_eq!(details["alert"]["status"], "active");
    let mut disguised = alert("from ben");
    disguised["org"] = json!("acme");
    let (status, _) = send_as(&stack, BOLT, Method::POST, "/alerts", Some(disguised)).await;
    assert_eq!(status, 403);

    // The live stream has the deliveries of his alert and no others.
    let event = bens_stream.next_event("delivery", SOON).await.expect("his");
    assert_eq!(event["alert_id"], bolts["alert_id"]);
    assert!(bens_stream.next_event("delivery", QUIET).await.is_none());

    // Devices, on the map and one by one.
    let area = format!(
        "/dashboard/devices?lat={}&lon={}&radius_meters=3000",
        CENTER.0, CENTER.1
    );
    let polygon = "/dashboard/devices?polygon=24.8,66.9;24.8,67.1;24.9,67.1;24.9,66.9";
    for path in [area.as_str(), polygon] {
        let (_, found) = send_as(&stack, BOLT, Method::GET, path, None).await;
        let ids: Vec<&Value> = found["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| &d["id"])
            .collect();
        assert_eq!(ids, [&json!(bolt.id)], "{path}");
    }
    let revoke = format!("/admin/devices/{}/revoke", acme.id);
    let delete = format!("/admin/devices/{}", acme.id);
    for (method, path) in [(Method::POST, &revoke), (Method::DELETE, &delete)] {
        let (status, _) = send_as(&stack, BOLT, method, path, None).await;
        assert_eq!(status, 404);
    }
    // Still there and still connected.
    stack.ticket(&acme).await;
    dispatch(&stack, ACME, "still here").await;
    while title(&mut acme_socket, SOON).await.expect("connected") != "still here" {}

    // Enrolment keys.
    let (_, keys) = send_as(&stack, BOLT, Method::GET, "/admin/enrolment-keys", None).await;
    assert_eq!(keys.as_array().unwrap().len(), 1);
    assert_eq!(keys[0]["id"], bolt_key["id"]);
    let path = format!(
        "/admin/enrolment-keys/{}/revoke",
        acme_key["id"].as_str().unwrap()
    );
    let body = Some(json!({ "revoke_devices": true }));
    let (status, _) = send_as(&stack, BOLT, Method::POST, &path, body).await;
    assert_eq!(status, 404);
    let body = Some(json!({ "name": "x", "org": "acme" }));
    let (status, _) = send_as(&stack, BOLT, Method::POST, "/admin/enrolment-keys", body).await;
    assert_eq!(status, 403);

    // The audit trail, also when he asks for ann's entries by name.
    let (_, trail) = send_as(&stack, BOLT, Method::GET, "/admin/audit", None).await;
    let trail = trail.as_array().unwrap();
    assert!(!trail.is_empty());
    assert!(trail
        .iter()
        .all(|e| e["operator"] == "ben" && e["org"] == "bolt"));
    let (_, anns) = send_as(&stack, BOLT, Method::GET, "/admin/audit?operator=ann", None).await;
    assert_eq!(anns, json!([]));

    // What concerns another organisation or the whole deployment is not his.
    let sessions = "/admin/sessions/revoke?org=acme";
    let (status, _) = send_as(&stack, BOLT, Method::POST, sessions, None).await;
    assert_eq!(status, 403);
    let worker = stack
        .worker
        .as_ref()
        .unwrap()
        .ws_url
        .replace("ws://", "http://");
    for (key, expected) in [(BOLT, 403), (common::OPERATOR_KEY, 200)] {
        let presence = stack
            .http
            .get(format!("{worker}/admin/presence/{}", acme.id))
            .header("X-API-Key", key)
            .send()
            .await
            .expect("presence");
        assert_eq!(presence.status().as_u16(), expected);
    }

    // Within his own organisation he can do all of it.
    let (_, me) = send_as(&stack, BOLT, Method::GET, "/dashboard/whoami", None).await;
    assert_eq!((&me["org"], &me["role"]), (&json!("bolt"), &json!("admin")));
    let revoke = format!("/admin/devices/{}/revoke", bolt.id);
    let (status, _) = send_as(&stack, BOLT, Method::POST, &revoke, None).await;
    assert_eq!(status, 204);
}

/// A request of a signed-in browser.
async fn browse(
    person: &reqwest::Client,
    stack: &Stack,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut request = person
        .request(method, stack.url(path))
        .header("X-PulseGrid-CSRF", "1");
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn people_sign_in_to_the_organisation_of_their_group() {
    let provider = MockProvider::start().await;
    let mut settings = provider.settings();
    settings.retain(|(name, _)| *name != "OIDC_ROLE_MAP");
    settings.push((
        "OIDC_ROLE_MAP",
        "watch=viewer,acme-admins=admin@acme,bolt-ops=dispatcher@bolt".to_owned(),
    ));
    let keys = format!(
        "{},ann;org=acme:{ACME},ben;org=bolt:{BOLT}",
        common::operator_keys()
    );
    let stack = Stack::start_on(Dependencies {
        shared_settings: vec![("OPERATOR_API_KEYS", keys)],
        coordinator_settings: settings,
        ..Default::default()
    })
    .await;
    let base = stack.coordinator.base.clone();
    let (acme, _) = enrol(&stack, ACME).await;
    let (bolt, _) = enrol(&stack, BOLT).await;
    let mut acme_socket = stack.connect(&acme).await;
    let mut bolt_socket = stack.connect(&bolt).await;
    acme_socket.finish_replay().await;
    bolt_socket.finish_replay().await;
    let bolts = dispatch(&stack, BOLT, "bolt").await;
    assert_eq!(title(&mut bolt_socket, SOON).await.unwrap(), "bolt");

    // One group, one organisation: straight in, and only there.
    provider.sign_in_as("u-1", "aisha", &["acme-admins"]);
    let aisha = browser();
    assert_eq!(sign_in(&aisha, &base).await.status(), 303);
    let (_, me) = browse(&aisha, &stack, Method::GET, "/dashboard/whoami", None).await;
    assert_eq!((&me["org"], &me["role"]), (&json!("acme"), &json!("admin")));
    let (_, seen) = browse(&aisha, &stack, Method::GET, "/alerts", None).await;
    assert_eq!(seen, json!([]));
    let path = format!("/alerts/{}/cancel", bolts["alert_id"].as_str().unwrap());
    let (status, _) = browse(&aisha, &stack, Method::POST, &path, None).await;
    assert_eq!(status, 404);
    let body = Some(alert("from aisha"));
    let (status, sent) = browse(&aisha, &stack, Method::POST, "/alerts", body).await;
    assert_eq!((status, &sent["devices_in_radius"]), (200, &json!(1)));
    assert_eq!(title(&mut acme_socket, SOON).await.unwrap(), "from aisha");
    assert!(title(&mut bolt_socket, QUIET).await.is_none());
    // The entries are acme's.
    let (_, trail) = send_as(&stack, ACME, Method::GET, "/admin/audit", None).await;
    let entries = trail.as_array().unwrap();
    assert!(entries
        .iter()
        .any(|e| e["operator"] == "sso:aisha" && e["action"] == "session.start"));
    let elsewhere = sign_in_with(&aisha, &base, "/dashboard/login?org=bolt").await;
    assert_eq!(elsewhere.status(), 403, "no role in bolt");

    // Several: asked first, and there is no session until they have chosen.
    provider.sign_in_as("u-2", "omar", &["watch", "acme-admins", "bolt-ops"]);
    let omar = browser();
    let asked = sign_in(&omar, &base).await;
    assert_eq!(asked.status(), 200);
    assert!(asked.headers().get("set-cookie").is_none());
    let page = asked.text().await.unwrap();
    for link in ["org=*", "org=acme", "org=bolt"] {
        let link = format!("href=\"/dashboard/login?{link}\"");
        assert!(page.contains(&link), "{link} missing from {page}");
    }
    let (status, _) = browse(&omar, &stack, Method::GET, "/dashboard/whoami", None).await;
    assert_eq!(status, 401);
    for (choice, org, role) in [
        ("bolt", json!("bolt"), "dispatcher"),
        ("*", Value::Null, "viewer"),
        ("acme", json!("acme"), "admin"),
    ] {
        let link = format!("/dashboard/login?org={choice}");
        assert_eq!(sign_in_with(&omar, &base, &link).await.status(), 303);
        let (_, me) = browse(&omar, &stack, Method::GET, "/dashboard/whoami", None).await;
        assert_eq!((&me["org"], &me["role"]), (&org, &json!(role)));
    }
    let bad = omar
        .get(stack.url("/dashboard/login?org=Not%20Valid"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);

    // Ending sessions: an admin of an organisation ends those of its own,
    // and whoever runs the deployment those of one or of all.
    let signed_in = |person: reqwest::Client| {
        let whoami = stack.url("/dashboard/whoami");
        async move { person.get(whoami).send().await.unwrap().status() == 200 }
    };
    let revoke = "/admin/sessions/revoke";
    provider.sign_in_as("u-3", "bilal", &["bolt-ops"]);
    let bilal = browser();
    assert_eq!(sign_in(&bilal, &base).await.status(), 303);
    provider.sign_in_as("u-4", "wasim", &["watch"]);
    let wasim = browser();
    assert_eq!(sign_in(&wasim, &base).await.status(), 303);

    let (status, ended) = browse(&aisha, &stack, Method::POST, revoke, None).await;
    assert_eq!((status, &ended["org"]), (200, &json!("acme")));
    assert!(!signed_in(aisha.clone()).await, "her own is one of them");
    assert!(!signed_in(omar.clone()).await, "omar had chosen acme");
    assert!(signed_in(bilal.clone()).await && signed_in(wasim.clone()).await);
    provider.sign_in_as("u-1", "aisha", &["acme-admins"]);
    assert_eq!(sign_in(&aisha, &base).await.status(), 303);
    assert!(signed_in(aisha.clone()).await, "she can sign in again");

    let of_bolt = format!("{revoke}?org=bolt");
    let (status, _) = browse(&aisha, &stack, Method::POST, &of_bolt, None).await;
    assert_eq!(status, 403);
    let (status, _) = stack.operator_send(Method::POST, &of_bolt, None).await;
    assert_eq!(status, 200);
    assert!(!signed_in(bilal).await);
    assert!(signed_in(aisha.clone()).await && signed_in(wasim.clone()).await);
    let (_, ended) = stack.operator_send(Method::POST, revoke, None).await;
    assert_eq!(ended["org"], Value::Null);
    assert!(!signed_in(aisha).await && !signed_in(wasim).await);

    // The map shows whoever runs the deployment the devices of the
    // organisation they are about to warn, and others only their own.
    let area = format!(
        "/dashboard/devices?lat={}&lon={}&radius_meters=3000",
        CENTER.0, CENTER.1
    );
    let count = |body: &Value| body["devices"].as_array().map(Vec::len);
    let (_, all) = stack.operator_send(Method::GET, &area, None).await;
    assert_eq!(count(&all), Some(2));
    let of_acme = format!("{area}&org=acme");
    let (_, some) = stack.operator_send(Method::GET, &of_acme, None).await;
    assert_eq!(count(&some), Some(1));
    assert_eq!(some["devices"][0]["id"], json!(acme.id));
    let (status, _) = send_as(&stack, BOLT, Method::GET, &of_acme, None).await;
    assert_eq!(status, 403);
}
