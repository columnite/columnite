// SPDX-License-Identifier: AGPL-3.0-only

//! Entry point of the `columnitectl` binary.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    columnitectl::run(std::env::args().skip(1))
}
