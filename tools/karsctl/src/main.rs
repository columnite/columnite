// SPDX-License-Identifier: AGPL-3.0-only

//! Entry point of the `karsctl` binary.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    karsctl::run(std::env::args().skip(1))
}
