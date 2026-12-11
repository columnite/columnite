// SPDX-License-Identifier: AGPL-3.0-only

//! Fuzzes the configuration parser: any input must produce a value or a
//! `ConfigError`, never a panic, and every accepted configuration must
//! survive `to_toml` and parse back unchanged.

#![forbid(unsafe_code)]

#![no_main]

use columnite_base::config::{Config, parse_size};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let _ = parse_size(text);
    let _ = Config::default().set(text);
    if let Ok(cfg) = Config::from_toml(text) {
        assert_eq!(Config::from_toml(&cfg.to_toml()), Ok(cfg));
    }
});
