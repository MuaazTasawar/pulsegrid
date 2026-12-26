use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::Json;
use domain::device::Location;
use domain::{geo, polygon, AppError, Polygons};
use futures_util::{Stream, StreamExt};
use infra::db::DeviceSummary;
use serde::{Deserialize, Serialize};
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::wrappers::BroadcastStream;
use validator::Validate;

use crate::errors::ApiError;
use crate::extractors::operator_auth::Operator;
use crate::AppState;

const INDEX_HTML: &str = include_str!("../../dashboard/index.html");
const APP_JS: &str = include_str!("../../dashboard/app.js");
const APP_CSS: &str = include_str!("../../dashboard/app.css");

/// The page handles an operator key, so scripts may only come from this
/// server and from the one pinned Leaflet release on cdnjs; the page may only
/// talk to this server. Styles allow inline because Leaflet positions its
/// elements that way.
const CSP: &str = "default-src 'none'; \
script-src 'self' https://cdnjs.cloudflare.com; \
style-src 'self' 'unsafe-inline' https://cdnjs.cloudflare.com; \
img-src 'self' data: https://tile.openstreetmap.org https://cdnjs.cloudflare.com; \
connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// `GET /dashboard`: the page itself. It contains no secrets; the operator
/// types the API key into it.
pub async fn page() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CONTENT_SECURITY_POLICY, CSP),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            // OpenStreetMap's tile servers want a Referer that names the site.
            (REFERRER_POLICY, "strict-origin-when-cross-origin"),
            (CACHE_CONTROL, "no-store"),
        ],
        INDEX_HTML,
    )
}

/// `GET /dashboard/app.js`
pub async fn app_js() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (CACHE_CONTROL, "no-cache"),
        ],
        APP_JS,
    )
}

/// `GET /dashboard/app.css`
pub async fn app_css() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/css; charset=utf-8"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (CACHE_CONTROL, "no-cache"),
        ],
        APP_CSS,
    )
}

/// `GET /dashboard/stream` (operators): a Server-Sent Events stream with one
/// `delivery` event per shard per alert, as reported by the workers. A client
/// that falls behind gets a `lagged` event carrying how many it missed. An
/// operator of an organisation sees only the deliveries of its own alerts.
pub async fn stream(
    State(state): State<AppState>,
    operator: Operator,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let events = BroadcastStream::new(state.telemetry.subscribe()).filter_map(move |item| {
        let event = match item {
            Ok(telemetry) if !operator.scope.covers(telemetry.org.as_deref()) => None,
            Ok(telemetry) => Event::default()
                .event("delivery")
                .json_data(&telemetry)
                .ok(),
            Err(BroadcastStreamRecvError::Lagged(missed)) => {
                Some(Event::default().event("lagged").data(missed.to_string()))
            }
        };
        futures_util::future::ready(event.map(Ok::<Event, Infallible>))
    });

    Sse::new(events).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

/// The most devices one `/dashboard/devices` request returns. Positions are
/// personal data: operators get a bounded sample for the map, not a dump.
pub const MAX_DASHBOARD_DEVICES: i64 = 500;

/// Default 500, at most 500, at least 1.
pub fn clamp_device_limit(limit: Option<i64>) -> i64 {
    limit
        .unwrap_or(MAX_DASHBOARD_DEVICES)
        .clamp(1, MAX_DASHBOARD_DEVICES)
}

/// A circle (`lat`, `lon`, `radius_meters`) or a `polygon` written as
/// `lat,lon;lat,lon;...`, with `|` between several of them.
#[derive(Debug, Deserialize, Validate)]
pub struct DevicesQuery {
    #[validate(range(min = -90.0, max = 90.0))]
    pub lat: Option<f64>,
    #[validate(range(min = -180.0, max = 180.0))]
    pub lon: Option<f64>,
    #[validate(range(min = 1.0, max = 500000.0))]
    pub radius_meters: Option<f64>,
    #[validate(length(max = 30000))]
    pub polygon: Option<String>,
    pub limit: Option<i64>,
    /// Only the devices of this organisation: those its alert would reach.
    pub org: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DevicesResponse {
    pub devices: Vec<DeviceSummary>,
    /// True when more devices matched than `limit` allowed.
    pub truncated: bool,
    pub limit: i64,
}

/// `GET /dashboard/devices?lat=&lon=&radius_meters=` or `?polygon=`
/// (operators): registered devices inside the area, at most
/// `MAX_DASHBOARD_DEVICES`.
pub async fn devices(
    State(state): State<AppState>,
    operator: Operator,
    Query(query): Query<DevicesQuery>,
) -> Result<Json<DevicesResponse>, ApiError> {
    query
        .validate()
        .map_err(|e| AppError::Validation(e.to_string()))?;

    let scope = operator.scope.within(query.org.as_deref())?;
    let limit = clamp_device_limit(query.limit);
    // Ask for one more than the limit to learn whether the list was cut.
    let mut found = match (&query.polygon, query.lat, query.lon, query.radius_meters) {
        (Some(text), None, None, None) => {
            let polygons = Polygons::parse(text)?;
            let shard_prefixes = polygon::shard_prefixes(&polygons)?;
            state
                .device_repo
                .list_in_polygons(&shard_prefixes, &polygons, limit + 1, &scope)
                .await?
        }
        (None, Some(lat), Some(lon), Some(radius)) => {
            let center = Location::new(lat, lon)?;
            let shard_prefixes = geo::shard_prefixes_for_radius(&center, radius)?;
            state
                .device_repo
                .list_in_circle(&shard_prefixes, &center, radius, limit + 1, &scope)
                .await?
        }
        _ => {
            return Err(AppError::Validation(
                "give either lat, lon and radius_meters, or polygon".into(),
            )
            .into())
        }
    };
    let truncated = found.len() as i64 > limit;
    found.truncate(limit as usize);

    Ok(Json(DevicesResponse {
        devices: found,
        truncated,
        limit,
    }))
}

/// `GET /dashboard/whoami` (any role): who the presented key belongs to,
/// its role and when it expires, so the page can show it and hide what the
/// role may not do.
pub async fn whoami(operator: Operator) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "operator": &*operator.name,
        "role": operator.role,
        "org": operator.scope.org_name(),
        "expires_at": operator.expires_at,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_page_is_html_with_a_strict_content_security_policy() {
        let response = page().await.into_response();
        let headers = response.headers();
        assert_eq!(headers[CONTENT_TYPE], "text/html; charset=utf-8");
        let csp = headers[CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(csp.contains("script-src 'self' https://cdnjs.cloudflare.com;"));
        assert!(!csp.contains("script-src 'self' 'unsafe-inline'"));
        assert!(csp.contains("connect-src 'self'"));
        assert!(csp.contains("frame-ancestors 'none'"));
    }

    #[test]
    fn the_embedded_assets_are_present_and_consistent() {
        assert!(INDEX_HTML.contains("/dashboard/app.js"));
        assert!(INDEX_HTML.contains("/dashboard/app.css"));
        assert!(APP_JS.contains("/dashboard/stream"));
        assert!(APP_JS.contains("/dashboard/devices"));
        assert!(APP_JS.contains("/dashboard/logout"));
        assert!(APP_JS.contains("X-PulseGrid-CSRF"));
        assert!(APP_JS.contains("/admin/enrolment-keys"));
        assert!(INDEX_HTML.contains("/dashboard/login"));
        assert!(!APP_CSS.is_empty());
        // The only scripts allowed are our own file and the pinned Leaflet.
        assert!(!INDEX_HTML.contains("<script>"));
    }

    #[test]
    fn the_device_limit_is_clamped() {
        assert_eq!(clamp_device_limit(None), MAX_DASHBOARD_DEVICES);
        assert_eq!(clamp_device_limit(Some(10)), 10);
        assert_eq!(clamp_device_limit(Some(0)), 1);
        assert_eq!(clamp_device_limit(Some(-5)), 1);
        assert_eq!(clamp_device_limit(Some(1_000_000)), MAX_DASHBOARD_DEVICES);
    }

    #[test]
    fn the_devices_query_is_validated() {
        let ok = DevicesQuery {
            lat: Some(24.86),
            lon: Some(67.0),
            radius_meters: Some(5000.0),
            polygon: None,
            limit: None,
            org: None,
        };
        assert!(ok.validate().is_ok());

        for (lat, lon, radius) in [
            (91.0, 0.0, 1000.0),
            (0.0, 181.0, 1000.0),
            (0.0, 0.0, 0.0),
            (0.0, 0.0, 600_000.0),
        ] {
            let bad = DevicesQuery {
                lat: Some(lat),
                lon: Some(lon),
                radius_meters: Some(radius),
                polygon: None,
                limit: None,
                org: None,
            };
            assert!(bad.validate().is_err(), "{lat} {lon} {radius}");
        }
    }
}
