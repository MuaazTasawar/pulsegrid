//! Dashboard sign-in against a real Keycloak: discovery, the login form,
//! PKCE, an RS256-signed ID token from Keycloak's own keys, and the role
//! from Keycloak's group membership.

mod common;

use common::oidc::{browser, location};
use common::Stack;
use serde_json::Value;
use testcontainers::core::{ContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};

const REALM: &[u8] = include_bytes!("fixtures/oidc/keycloak-realm.json");

/// Fills in and submits Keycloak's login form; returns Keycloak's answer.
async fn log_in(
    client: &reqwest::Client,
    login_page: &str,
    user: &str,
    password: &str,
) -> reqwest::Response {
    let page = client.get(login_page).send().await.unwrap();
    assert_eq!(page.status(), 200, "Keycloak shows its login form");
    let html = page.text().await.unwrap();
    let form = &html[html.find("kc-form-login").expect("the login form")..];
    let action = form
        .split("action=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let action = action.replace("&amp;", "&");
    client
        .post(action)
        .form(&[
            ("username", user),
            ("password", password),
            ("credentialId", ""),
        ])
        .send()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn people_sign_in_through_keycloak() {
    let keycloak = GenericImage::new("quay.io/keycloak/keycloak", "26.0")
        .with_exposed_port(ContainerPort::Tcp(8080))
        .with_wait_for(WaitFor::message_on_stdout("Listening on:"))
        .with_copy_to("/opt/keycloak/data/import/realm.json", REALM.to_vec())
        .with_cmd(["start-dev", "--import-realm"])
        .with_startup_timeout(std::time::Duration::from_secs(240))
        .start()
        .await
        .expect("keycloak");
    let port = keycloak.get_host_port_ipv4(8080).await.unwrap();
    let issuer = format!("http://127.0.0.1:{port}/realms/pulsegrid");

    let stack = Stack::start_with(&[
        ("OIDC_ISSUER_URL", issuer.clone()),
        ("OIDC_CLIENT_ID", "pulsegrid-dashboard".into()),
        (
            "OIDC_CLIENT_SECRET",
            "test-client-secret-not-for-use".into(),
        ),
        (
            "OIDC_REDIRECT_URL",
            "{coordinator}/dashboard/auth/callback".into(),
        ),
        (
            "OIDC_ROLE_MAP",
            "pg-viewers=viewer,pg-ops=dispatcher,pg-admins=admin".into(),
        ),
    ])
    .await;
    let base = stack.coordinator.base.clone();

    // ayesha is in pg-ops.
    let ayesha = browser();
    let start = ayesha
        .get(format!("{base}/dashboard/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), 303);
    let to_keycloak = location(&start);
    assert!(to_keycloak.starts_with(&format!("{issuer}/protocol/openid-connect/auth?")));
    assert!(to_keycloak.contains("code_challenge_method=S256"));

    let back = log_in(&ayesha, &to_keycloak, "ayesha", "test-password-1").await;
    assert_eq!(back.status(), 302, "Keycloak accepts the password");
    let callback = ayesha.get(location(&back)).send().await.unwrap();
    assert_eq!(
        callback.status(),
        303,
        "the coordinator accepts Keycloak's ID token"
    );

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

    // The provider's sign-out page is Keycloak's.
    let out: Value = ayesha
        .post(format!("{base}/dashboard/logout"))
        .header("X-PulseGrid-CSRF", "1")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(out["logout_url"]
        .as_str()
        .unwrap()
        .starts_with(&format!("{issuer}/protocol/openid-connect/logout?")));
    assert_eq!(
        ayesha
            .get(format!("{base}/dashboard/whoami"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // outsider is in no group.
    let outsider = browser();
    let start = outsider
        .get(format!("{base}/dashboard/login"))
        .send()
        .await
        .unwrap();
    let back = log_in(&outsider, &location(&start), "outsider", "test-password-2").await;
    assert_eq!(back.status(), 302);
    let callback = outsider.get(location(&back)).send().await.unwrap();
    assert_eq!(callback.status(), 403);
    assert_eq!(
        outsider
            .get(format!("{base}/dashboard/whoami"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
}
