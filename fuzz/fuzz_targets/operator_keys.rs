//! Any OPERATOR_API_KEYS value and any presented key: parsing answers or
//! refuses cleanly, a match is always one of the listed keys, and the
//! operator it names is a valid name.
#![no_main]

use arbitrary::Arbitrary;
use domain::auth::{is_valid_operator_name, split_key_entry, ApiKeys};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input<'a> {
    csv: &'a str,
    presented: &'a str,
}

fuzz_target!(|input: Input<'_>| {
    if let Ok(keys) = ApiKeys::from_csv(input.csv, false) {
        if let Some(found) = keys.identify(input.presented) {
            assert!(is_valid_operator_name(found.name));
            assert!(input
                .csv
                .split(',')
                .any(|entry| split_key_entry(entry).1 == input.presented));
        }
    }
});
