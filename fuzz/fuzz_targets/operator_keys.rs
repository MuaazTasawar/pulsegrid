//! Any OPERATOR_API_KEYS value and any presented key: parsing answers or
//! refuses cleanly, and a match is always one of the listed keys.
#![no_main]

use arbitrary::Arbitrary;
use domain::auth::{split_key_entry, ApiKeys};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input<'a> {
    csv: &'a str,
    presented: &'a str,
}

fuzz_target!(|input: Input<'_>| {
    if let Ok(keys) = ApiKeys::from_csv(input.csv, false) {
        if keys.identify(input.presented).is_some() {
            assert!(input
                .csv
                .split(',')
                .any(|entry| split_key_entry(entry).1 == input.presented));
        }
    }
});
