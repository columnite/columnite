// SPDX-License-Identifier: AGPL-3.0-only

//! Entry point of the `kars` server binary.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    kars_server::run(std::env::args().skip(1))
}
