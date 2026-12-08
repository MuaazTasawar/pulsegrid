//! Whatever is sent as a device token is refused as unauthorized, never with
//! a panic (with HS256 and Ed25519 verifiers).
#![no_main]

use domain::auth::TokenVerifier;
use domain::AppError;
use libfuzzer_sys::fuzz_target;

// TEST-ONLY throwaway Ed25519 public key (the one the unit tests use).
const TEST_PUB: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAUaSbdJyBNsZkUote1GDMqT99UGSCwto0HHs3sMPEZxY=\n-----END PUBLIC KEY-----\n";

fuzz_target!(|data: &[u8]| {
    let Ok(token) = std::str::from_utf8(data) else {
        return;
    };
    let hs = TokenVerifier::hs256("a-fuzzing-secret");
    assert!(matches!(hs.verify(token), Err(AppError::Unauthorized)));
    let ed = TokenVerifier::eddsa_from_pem(TEST_PUB.as_bytes()).unwrap();
    assert!(matches!(ed.verify(token), Err(AppError::Unauthorized)));
});
