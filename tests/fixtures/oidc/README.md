# Sign-in test fixtures

`keycloak-realm.json` is the realm the Keycloak test (`tests/sso_keycloak_test.rs`) imports: one confidential client with a groups mapper, the three PulseGrid groups, and two test users. Its client secret and passwords are for that throwaway container only.

The mock provider in `tests/common/oidc.rs` makes its signing keys fresh in each test run, so no private key is kept here.
