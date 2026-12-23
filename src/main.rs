//! The program `sper`: it runs the payments engine with the arguments and
//! the standard streams of the process, and gives the process its exit
//! status.

use std::env;
use std::io::{self, LineWriter, Write};
use std::process::ExitCode;

/// Runs the engine on the input that the only argument names: a path, or a
/// dash for standard input. It writes the accounts to standard output, and
/// the report of each rejected transaction to standard error, and exits with
/// status zero; or, if the run stops, writes its reason to standard error as
/// one line, and exits with status 1.
///
/// The standard streams are locked once, for the whole run. Standard error,
/// which the standard library does not buffer, goes through a `LineWriter`,
/// so that each line reaches it with one write, as soon as it ends.
fn main() -> ExitCode {
    let mut stderr = LineWriter::new(io::stderr().lock());
    let result = sper::run(
        env::args_os().skip(1),
        io::stdin().lock(),
        io::stdout().lock(),
        &mut stderr,
    );
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(stop) => match writeln!(stderr, "{stop}") {
            Ok(()) => ExitCode::FAILURE,
            // Standard error cannot be written either: the exit status is
            // the only report of the stop left.
            Err(_) => ExitCode::FAILURE,
        },
    }
}
