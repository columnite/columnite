// SPDX-License-Identifier: AGPL-3.0-only

//! `kars-sim` command line. See [`kars_sim::cli`].

fn main() -> std::process::ExitCode {
    kars_sim::cli::main(&std::env::args().skip(1).collect::<Vec<_>>())
}
