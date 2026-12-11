// SPDX-License-Identifier: AGPL-3.0-only

//! Entry point of the `columnite` server binary.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    columnite_server::run(std::env::args().skip(1))
}
