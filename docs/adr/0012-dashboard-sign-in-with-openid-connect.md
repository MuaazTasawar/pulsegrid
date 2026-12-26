# 0012. Dashboard sign-in through an OpenID Connect provider

[← All decisions](README.md)

**Status:** Accepted

## Context

Operators used the dashboard by pasting an operator key into it. The audit trail named whoever the key was handed to, which is only as trustworthy as the person handing out keys. Removing someone meant editing the key list and restarting every coordinator. Most organisations already have an identity provider (Keycloak, Entra ID, Okta, Google) that knows who works there and which teams they are in, and that ends their access when they leave.

## Decision

- Setting `OIDC_ISSUER_URL` turns on **sign-in through that provider** for the dashboard. It uses the authorization code flow with **PKCE (S256)**, a one-time `state` and a `nonce`, and a confidential client (`client_secret_basic`). Operator keys keep working alongside: scripts and the load generator use them, and so can the dashboard.
- **A sign-in can only be finished in the browser that started it.** Starting one sets a random `HttpOnly` cookie for ten minutes, and its SHA-256 is kept with the `state`. A callback without that cookie is refused before the provider is asked. The `state` alone does not stop someone from starting a sign-in, stopping at the callback link and sending that link to a colleague, who would then work in the sender's account without noticing.
- The coordinator checks the **ID token** itself. The signature must be by a key from the provider's published key set, with an asymmetric algorithm; `none` and HMAC are refused, since HMAC would let anyone who has the client secret mint tokens. Issuer, audience, the authorized party when there are several audiences, expiry and the nonce are checked too, with 60 seconds of clock leeway. Keys are fetched again when a token names an unknown key id, at most once a minute.
- **Roles come from the provider's groups**: `OIDC_ROLE_MAP=group=role,...` against the claim in `OIDC_ROLE_CLAIM` (default `groups`). Someone in several mapped groups gets the highest role. Someone in none is **not let in**: being in the company directory is not the same as being an operator. Since [ADR 0021](0021-several-organisations.md) a group can also be for one organisation (`group=role@organisation`).
- A session is a random 256-bit value in an **`HttpOnly`, `SameSite=Lax` cookie**. It is `Secure` and `__Host-` prefixed when the callback is https, which production requires. Redis keeps the session under the **SHA-256 of the cookie**, so a Redis dump holds no usable cookies. Sessions last `OIDC_SESSION_TTL_SECS` (8 hours by default) and do not renew themselves.
- The operator gate accepts a session wherever it accepts a key. A key, when present, takes precedence. A cookie-authenticated request that changes something must carry **`X-PulseGrid-CSRF: 1`**. A page on another site cannot add a custom header to a cross-site request without a CORS preflight, and the coordinator never answers one. `SameSite=Lax` is the second layer.
- The audit trail records signed-in people as **`sso:<username>`** (or their email, or the provider's subject). It also records sign-in (`session.start`) and sign-out (`session.end`). Refusals use `access.denied`, the same as for keys.
- `POST /admin/sessions/revoke` **ends every session at once**, by raising a generation counter that each session is checked against. It is for an incident, or for when a role mapping was too generous. With `?org=`, or when an admin of an organisation asks, it ends only the sessions limited to that organisation, which has a counter of its own.

## Consequences

- Joining and leaving are handled in the identity provider, with no restart and no key to hand out. The audit trail names real accounts.
- Access ends when the session ends. A person removed from a group at the provider keeps their session until it expires or an admin revokes all sessions. The role is fixed at sign-in.
- The coordinator needs to reach the provider (discovery, keys, token endpoint) for sign-ins only. Signed-in sessions keep working while the provider is down. Sessions live in Redis, so a Redis outage refuses cookie requests with `503`, while operator keys keep working.
- The dashboard page cannot read the cookie, so a script injected into it could still act as the person for the length of the session. The strict Content-Security-Policy is what stands against that.

## Alternatives

- **An authenticating proxy in front (oauth2-proxy, an ingress with OIDC)**: no code in the coordinator. But the coordinator would have to trust a header naming the user, every deployment would need the proxy set up correctly, and the audit trail would rest on that header.
- **Signed self-contained cookies (a JWT as the session)**: no Redis lookup per request, but no way to end a session early short of rotating the signing key.
- **The ID token as a bearer token in the page**: the page would hold a credential that scripts can read, which an `HttpOnly` cookie avoids.
- **Roles from a provider role claim only (`realm_access.roles`)**: possible by setting `OIDC_ROLE_CLAIM`, but nested claims differ by provider. A flat list of groups is the most portable default.
