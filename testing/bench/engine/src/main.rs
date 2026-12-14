// SPDX-License-Identifier: AGPL-3.0-only

//! `columnite-bench` command line, for Linux. See [`columnite_bench`].

#![forbid(unsafe_code)]
#![allow(clippy::print_stdout, clippy::print_stderr)] // a command line tool

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;

    use columnite_bench::{USAGE, parse, run};
    use columnite_sys::uring::UringRuntime;

    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("error: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let runtime = match UringRuntime::new(options.directory.as_ref()) {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ended = runtime.block_on(run(runtime.env(), options));
    match ended.map_err(|e| e.to_string()).flatten() {
        Ok(report) => {
            print!("{report}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("error: columnite-bench needs Linux (io_uring)");
    std::process::ExitCode::FAILURE
}
