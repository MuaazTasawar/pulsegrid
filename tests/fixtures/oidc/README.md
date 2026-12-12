# Test-only signing keys

Two P-256 keys made for the end-to-end sign-in tests (`tests/sso_test.rs`)
and nothing else: `provider-key.pem` signs the ID tokens of the mock identity
provider in `tests/common/oidc.rs`, and `attacker-key.pem` signs tokens that
must be refused. They protect nothing and must never be used outside these
tests.
