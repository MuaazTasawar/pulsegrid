//! Dashboard sign-in through an OpenID Connect provider: the whole flow
//! against a mock provider, the role from the person's groups, the session
//! cookie in the operator gate (with its CSRF header), sign-out, revoking
//! every session, the audit trail, and each way an ID token can be wrong.

mod common;

use common::oidc::{browser, location, sign_in, MockProvider, Tamper};
use common::{Stack, OPERATOR_KEY};
use serde_json::{json, Value};

async fn stack_with(provider: &MockProvider) -> Stack {
    Stack::start_with(&provider.settings()).await
}

fn alert() -> Value {
    json!({
        "lat": 24.8607, "lon": 67.0011, "radius_meters": 3000,
        "severity": "info", "title": "sso", "message": "sent by a signed-in person",
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_signs_in_and_works_as_their_group_allows() {
    let provider = MockProvider::start().await;
    let stack = stack_with(&provider).await;
    let base = stack.coordinator.base.clone();

    // The page learns that sign-in is on.
    let info: Value = stack
        .http
        .get(stack.url("/dashboard/sso"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info, json!({ "sso": true }));

    provider.sign_in_as("u-1001", "ayesha", &["pg-viewers", "pg-ops", "unrelated"]);
    let ayesha = browser();
    let callback = sign_in(&ayesha, &base).await;
    assert_eq!(callback.status(), 303);
    assert_eq!(location(&callback), "/dashboard");
    let cookie = callback.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(cookie.starts_with("pg_session="), "{cookie}");
    assert!(
        cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"),
        "{cookie}"
    );

    // The highest mapped role wins.
    let me: Value = ayesha
        .get(format!("{base}/dashboard/whoami"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["operator"], "sso:ayesha");
    assert_eq!(me["role"], "dispatcher");
    assert!(me["expires_at"].is_string());

    // A dispatcher may send, but only with the CSRF header.
    let without = ayesha
        .post(format!("{base}/alerts"))
        .json(&alert())
        .send()
        .await
        .unwrap();
    assert_eq!(without.status(), 403, "no CSRF header");
    let with = ayesha
        .post(format!("{base}/alerts"))
        .header("X-PulseGrid-CSRF", "1")
        .json(&alert())
        .send()
        .await
        .unwrap();
    assert_eq!(with.status(), 200);

    // Not an admin.
    let audit = ayesha
        .get(format!("{base}/admin/audit"))
        .send()
        .await
        .unwrap();
    assert_eq!(audit.status(), 403);

    // A key, when given, is what counts, even next to a session cookie.
    let as_key = ayesha
        .get(format!("{base}/dashboard/whoami"))
        .header("X-API-Key", OPERATOR_KEY)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(as_key["operator"], "alice");

    // The audit trail names the person.
    let entries: Vec<Value> = stack
        .operator_get("/admin/audit?operator=sso:ayesha")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let actions: Vec<&str> = entries
        .iter()
        .filter_map(|e| e["action"].as_str())
        .collect();
    assert!(actions.contains(&"session.start"), "{actions:?}");
    assert!(actions.contains(&"alert.dispatch"), "{actions:?}");
    assert!(actions.contains(&"access.denied"), "{actions:?}");

    // Signing out ends the session and points at the provider's sign-out.
    let out = ayesha
        .post(format!("{base}/dashboard/logout"))
        .header("X-PulseGrid-CSRF", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(out.status(), 200);
    assert!(out.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    let body: Value = out.json().await.unwrap();
    assert!(body["logout_url"]
        .as_str()
        .unwrap()
        .starts_with(&format!("{}/logout?", provider.issuer)));
    let after = ayesha
        .get(format!("{base}/dashboard/whoami"))
        .send()
        .await
        .unwrap();
    assert_eq!(after.status(), 401);

    let entries: Vec<Value> = stack
        .operator_get("/admin/audit?operator=sso:ayesha")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(entries.iter().any(|e| e["action"] == "session.end"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_ends_every_session_at_once() {
    let provider = MockProvider::start().await;
    let stack = stack_with(&provider).await;
    let base = stack.coordinator.base.clone();

    provider.sign_in_as("u-1", "viewer-one", &["pg-viewers"]);
    let viewer = browser();
    assert_eq!(sign_in(&viewer, &base).await.status(), 303);
    provider.sign_in_as("u-2", "boss", &["pg-admins"]);
    let admin = browser();
    assert_eq!(sign_in(&admin, &base).await.status(), 303);

    // The viewer may watch, not send.
    assert_eq!(
        viewer
            .get(format!("{base}/dashboard/whoami"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let send = viewer
        .post(format!("{base}/alerts"))
        .header("X-PulseGrid-CSRF", "1")
        .json(&alert())
        .send()
        .await
        .unwrap();
    assert_eq!(send.status(), 403);

    let revoke = admin
        .post(format!("{base}/admin/sessions/revoke"))
        .header("X-PulseGrid-CSRF", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(revoke.status(), 200);

    for (who, client) in [("viewer", &viewer), ("admin", &admin)] {
        let status = client
            .get(format!("{base}/dashboard/whoami"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 401, "{who} is signed out");
    }
    // Keys are not sessions, and still work.
    assert_eq!(
        stack
            .operator_get("/dashboard/whoami")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // A new sign-in works again.
    let again = browser();
    assert_eq!(sign_in(&again, &base).await.status(), 303);
    assert_eq!(
        again
            .get(format!("{base}/dashboard/whoami"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let entries: Vec<Value> = stack
        .operator_get("/admin/audit?operator=sso:boss")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(entries.iter().any(|e| e["action"] == "sessions.revoke"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_tokens_states_and_people_are_refused() {
    let provider = MockProvider::start().await;
    let stack = stack_with(&provider).await;
    let base = stack.coordinator.base.clone();
    provider.sign_in_as("u-9", "mallory", &["pg-admins"]);

    for tamper in [
        Tamper::WrongNonce,
        Tamper::WrongAudience,
        Tamper::WrongIssuer,
        Tamper::Expired,
        Tamper::ForeignKey,
        Tamper::Unsigned,
        Tamper::Hmac,
    ] {
        provider.tamper(tamper);
        let client = browser();
        let callback = sign_in(&client, &base).await;
        assert_eq!(callback.status(), 401, "{tamper:?} must be refused");
        assert!(
            callback.headers().get("set-cookie").is_none(),
            "{tamper:?} set a cookie"
        );
        let me = client
            .get(format!("{base}/dashboard/whoami"))
            .send()
            .await
            .unwrap();
        assert_eq!(me.status(), 401, "{tamper:?} gave a session");
    }
    provider.tamper(Tamper::None);

    // A sign-in someone else started: the link they send logs nobody in to
    // their account, also in a browser that has started one of its own, and
    // the provider is not asked.
    let stranger = browser();
    for victim_started in [false, true] {
        let start = stranger
            .get(format!("{base}/dashboard/login"))
            .send()
            .await
            .unwrap();
        let link = location(&stranger.get(location(&start)).send().await.unwrap());
        let victim = browser();
        if victim_started {
            let login = victim.get(format!("{base}/dashboard/login"));
            assert_eq!(login.send().await.unwrap().status(), 303);
        }
        let asked = provider.token_requests();
        let response = victim.get(&link).send().await.unwrap();
        assert_eq!(response.status(), 400);
        assert!(response.headers().get("set-cookie").is_none());
        assert_eq!(provider.token_requests(), asked);
    }

    // Two tabs of one browser: both sign-ins can be finished.
    let client = browser();
    let mut links = Vec::new();
    for _ in 0..2 {
        let start = client
            .get(format!("{base}/dashboard/login"))
            .send()
            .await
            .unwrap();
        let cookie = start.headers()["set-cookie"].to_str().unwrap();
        assert!(cookie.starts_with("pg_login="), "{cookie}");
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"));
        links.push(location(
            &client.get(location(&start)).send().await.unwrap(),
        ));
    }
    for link in &links {
        assert_eq!(client.get(link).send().await.unwrap().status(), 303);
    }

    // A callback works once: the same link again is refused, and the
    // provider is not even asked.
    let client = browser();
    let start = client
        .get(format!("{base}/dashboard/login"))
        .send()
        .await
        .unwrap();
    let back = location(&client.get(location(&start)).send().await.unwrap());
    assert_eq!(client.get(&back).send().await.unwrap().status(), 303);
    let asked = provider.token_requests();
    let replay = client.get(&back).send().await.unwrap();
    assert_eq!(replay.status(), 400);
    assert_eq!(
        provider.token_requests(),
        asked,
        "a used state never reaches the provider"
    );

    // A made-up state, a missing code, and an error from the provider.
    for query in [
        "code=x&state=made-up",
        "state=abc",
        "error=access_denied&state=abc",
    ] {
        let response = browser()
            .get(format!("{base}/dashboard/auth/callback?{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{query}");
        assert!(response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain"));
    }

    // Signed in at the provider, but in no mapped group.
    provider.sign_in_as("u-10", "outsider", &["staff"]);
    let outsider = browser();
    let callback = sign_in(&outsider, &base).await;
    assert_eq!(callback.status(), 403);
    assert!(callback.headers().get("set-cookie").is_none());

    // A cookie that was never issued.
    let forged = stack
        .http
        .get(stack.url("/dashboard/whoami"))
        .header(
            "Cookie",
            "pg_session=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 401);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_sign_in_settings_the_routes_say_so() {
    let stack = Stack::start().await;
    let info: Value = stack
        .http
        .get(stack.url("/dashboard/sso"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info, json!({ "sso": false }));
    let login = stack
        .http
        .get(stack.url("/dashboard/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 404);
    // A session cookie means nothing when sign-in is off.
    let cookie = stack
        .http
        .get(stack.url("/dashboard/whoami"))
        .header("Cookie", "pg_session=whatever")
        .send()
        .await
        .unwrap();
    assert_eq!(cookie.status(), 401);
}
