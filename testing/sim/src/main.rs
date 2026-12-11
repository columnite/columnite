// SPDX-License-Identifier: AGPL-3.0-only

//! `columnite-sim` command line. See [`columnite_sim::cli`].

fn main() -> std::process::ExitCode {
    columnite_sim::cli::main(&std::env::args().skip(1).collect::<Vec<_>>())
}
