//! sper, a payments engine for a credit card transaction processor: it
//! reads transactions as CSV, applies them to the accounts of the
//! processor's clients, and writes the accounts as CSV.
//!
//! [`run`] carries out a run, from the check of its arguments to the
//! accounts written, and returns the [`Stop`] that ends it early, if one
//! does. The binary crate connects it to the process: its arguments, its
//! standard streams and its exit status. The modules below are private.

mod account;
mod args;
mod engine;
mod history;
mod input;
mod output;

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};

use crate::args::{Source, WrongArguments};
use crate::engine::{Engine, Outcome};
use crate::history::{HistoryError, HistorySettings, HistoryStore};
use crate::input::{Condition, InputError, Row, Rows};

/// Why a run stopped: each value gives one reason, and its `Display` gives
/// the line that the run writes to standard error.
#[derive(Debug)]
pub enum Stop {
    /// The engine was not started with exactly one argument.
    Arguments,
    /// The input could not be opened or read, with the operating system's
    /// reason.
    Input(io::Error),
    /// The transaction history failed.
    History(HistoryError),
    /// The input does not start with the header row.
    Header,
    /// A row of the input is malformed.
    Malformed {
        /// The row's line number in the input, counting the header row as
        /// line 1.
        line: u64,
        /// The first condition that the row meets.
        condition: Condition,
    },
    /// The report of a rejected transaction could not be written to
    /// standard error.
    Report(io::Error),
    /// The accounts could not be written to standard output.
    Output(io::Error),
}

impl fmt::Display for Stop {
    /// Writes the reason of the stop, as one line without its line break.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stop::Arguments => f.write_str(
                "sper takes one argument: the path of the input file, or a dash (-) to read \
                 standard input",
            ),
            Stop::Input(error) => write!(f, "cannot read the input: {error}"),
            Stop::History(error) => write!(f, "{error}"),
            Stop::Header => {
                f.write_str("the input does not start with the header row type, client, tx, amount")
            }
            Stop::Malformed { line, condition } => {
                write!(f, "line {line} is malformed: {condition}")
            }
            Stop::Report(error) => write!(f, "cannot write to standard error: {error}"),
            Stop::Output(error) => write!(f, "cannot write to standard output: {error}"),
        }
    }
}

impl From<WrongArguments> for Stop {
    /// The stop for arguments that are not exactly one.
    fn from(_: WrongArguments) -> Stop {
        Stop::Arguments
    }
}

impl From<InputError> for Stop {
    /// The stop for an input that cannot be read on, for the same reason.
    fn from(error: InputError) -> Stop {
        match error {
            InputError::Read(error) => Stop::Input(error),
            InputError::Header => Stop::Header,
            InputError::Malformed { line, condition } => Stop::Malformed { line, condition },
        }
    }
}

impl From<HistoryError> for Stop {
    /// The stop for a failure of the transaction history.
    fn from(error: HistoryError) -> Stop {
        Stop::History(error)
    }
}

/// Carries out a run: finds the input in `args`, the arguments without the
/// program's path; reads its transactions, from `stdin` or from the file
/// that the argument names; applies them, writing the report of each
/// rejected one to `stderr` as it comes; and writes the accounts to `stdout`.
///
/// It returns the [`Stop`] that ends the run, if one does, at the first
/// failure. Nothing is written to `stdout` before the accounts, so a run
/// that stops before them writes nothing there. The transaction history is
/// created with its default settings.
pub fn run<A, R, W, E>(args: A, stdin: R, stdout: W, stderr: E) -> Result<(), Stop>
where
    A: IntoIterator<Item = OsString>,
    R: BufRead,
    W: Write,
    E: Write,
{
    run_with(args, stdin, stdout, stderr, || {
        HistoryStore::create(HistorySettings::default())
    })
}

/// Carries out a run as [`run`] does, with the transaction history that
/// `create_history` creates, so that the unit tests can give it one that
/// fails.
fn run_with<A, R, W, E, H>(
    args: A,
    stdin: R,
    stdout: W,
    mut stderr: E,
    create_history: H,
) -> Result<(), Stop>
where
    A: IntoIterator<Item = OsString>,
    R: BufRead,
    W: Write,
    E: Write,
    H: FnOnce() -> Result<HistoryStore, HistoryError>,
{
    // Open: the input, either one held alike, and the history.
    let input: Box<dyn BufRead + '_> = match args::source(args)? {
        Source::Stdin => Box::new(stdin),
        Source::File(path) => Box::new(BufReader::new(File::open(path).map_err(Stop::Input)?)),
    };
    let mut engine = Engine::new(create_history()?);

    // Header.
    let rows = Rows::new(input)?;

    // Rows.
    for row in rows {
        let Row { line, record } = row?;
        if let Outcome::Rejected(rejection) = engine.process(&record)? {
            writeln!(
                stderr,
                "line {line}: rejected {}, client {}, tx {}: {rejection}",
                record.kind, record.client, record.tx
            )
            .map_err(Stop::Report)?;
        }
    }

    // Accounts.
    let accounts = engine.into_accounts()?;
    output::write(stdout, accounts).map_err(Stop::Output)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::io::{self, Write};
    use std::sync::atomic::Ordering;

    use super::{Stop, run, run_with};
    use crate::history::tests::{FailingBackend, settings};
    use crate::history::{HistoryError, HistoryStore};
    use crate::input::Condition;

    /// The arguments, as the process would give them.
    fn args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    /// An output that takes `limit` bytes, and fails every write after
    /// them.
    struct Limited {
        /// The bytes written.
        written: Vec<u8>,
        /// The number of bytes it takes.
        limit: usize,
    }

    impl Limited {
        /// An output that takes `limit` bytes.
        fn new(limit: usize) -> Limited {
            Limited {
                written: Vec::new(),
                limit,
            }
        }
    }

    impl Write for Limited {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let room = self.limit.saturating_sub(self.written.len());
            if room == 0 {
                return Err(io::Error::other("no room left"));
            }
            let len = buf.len().min(room);
            self.written.extend_from_slice(&buf[..len]);
            Ok(len)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What a run gave: its result, standard output and standard error.
    struct Ran {
        /// What `run` returned.
        result: Result<(), Stop>,
        /// What it wrote to standard output.
        stdout: String,
        /// What it wrote to standard error.
        stderr: String,
    }

    /// Runs the engine with `arguments` and `input` as standard input, in
    /// memory.
    fn ran(arguments: &[&str], input: &str) -> Ran {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = run(args(arguments), input.as_bytes(), &mut stdout, &mut stderr);
        Ran {
            result,
            stdout: String::from_utf8(stdout).unwrap(),
            stderr: String::from_utf8(stderr).unwrap(),
        }
    }

    /// The lines of `text`, sorted.
    fn sorted_lines(text: &str) -> Vec<&str> {
        let mut lines: Vec<_> = text.lines().collect();
        lines.sort_unstable();
        lines
    }

    /// The input of the complete run.
    const INPUT: &str = "type, client, tx, amount\n\
                         deposit, 1, 1, 10.0\n\
                         deposit, 2, 2, 5.0\n\
                         withdrawal, 1, 3, 4.0\n\
                         withdrawal, 2, 4, 9.0\n\
                         dispute, 1, 3,\n\
                         dispute, 1, 99,\n\
                         deposit, 2, 1, 1.0\n";

    /// The reports of the rejected transactions of `INPUT`.
    const REPORTS: &str = "line 5: rejected withdrawal, client 2, tx 4: the available funds do not cover it\n\
                           line 7: rejected dispute, client 1, tx 99: it references no transaction\n\
                           line 8: rejected deposit, client 2, tx 1: its transaction ID is not new\n";

    /// A complete run writes the accounts to standard output and the
    /// reports to standard error.
    #[test]
    fn a_complete_run_writes_the_accounts_and_the_reports() {
        let ran = ran(&["-"], INPUT);
        ran.result.unwrap();
        assert_eq!(
            sorted_lines(&ran.stdout),
            [
                "1,6.0,4.0,10.0,false",
                "2,5.0,0,5.0,false",
                "client,available,held,total,locked",
            ]
        );
        assert!(
            ran.stdout
                .starts_with("client,available,held,total,locked\n")
        );
        assert_eq!(ran.stderr, REPORTS);
    }

    /// A run with a path reads the file, not standard input.
    #[test]
    fn a_run_reads_the_file_that_its_argument_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transactions.csv");
        fs::write(&path, INPUT).unwrap();
        let ran = ran(
            &[path.to_str().unwrap()],
            "type, client, tx, amount\ndeposit, 9, 1, 1.0\n",
        );
        ran.result.unwrap();
        assert_eq!(sorted_lines(&ran.stdout).len(), 3);
        assert!(!ran.stdout.contains("\n9,"));
        assert_eq!(ran.stderr, REPORTS);
    }

    /// Each stop of the steps before the accounts writes nothing to standard
    /// output, and its line says why.
    #[test]
    fn each_stop_writes_no_account() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.csv");
        let directory = dir.path().to_str().unwrap();
        let header = "type, client, tx, amount\n";
        for (arguments, input, line) in [
            (
                &[][..],
                INPUT,
                "sper takes one argument: the path of the input file, or a dash (-) to read \
                 standard input",
            ),
            (
                &["-", "-"],
                INPUT,
                "sper takes one argument: the path of the input file, or a dash (-) to read \
                 standard input",
            ),
            (
                &[missing.to_str().unwrap()],
                INPUT,
                "cannot read the input: No such file or directory (os error 2)",
            ),
            (
                &["-"],
                "",
                "the input does not start with the header row type, client, tx, amount",
            ),
            (
                &["-"],
                "type, client, tx\ndeposit, 1, 1, 1.0\n",
                "the input does not start with the header row type, client, tx, amount",
            ),
            (
                &["-"],
                &format!("{header}deposit, 1, 1, 1.0\n\nwithdrawal, 1, 2, 5.0\n"),
                "line 3 is malformed: the line is blank",
            ),
            (
                &["-"],
                &format!("{header}deposit, 1, 1, 1.0\ndeposit, 1, 2, 1e3\n"),
                "line 3 is malformed: its amount is not a number greater than zero with at most \
                 four places past the decimal point",
            ),
        ] {
            let ran = ran(arguments, input);
            let stop = ran.result.unwrap_err();
            assert_eq!(stop.to_string(), line, "{arguments:?} {input:?}");
            assert_eq!(ran.stdout, "", "{line}");
        }

        // A directory opens, on Linux, but cannot be read.
        let ran = ran(&[directory], INPUT);
        let stop = ran.result.unwrap_err();
        assert!(matches!(stop, Stop::Input(_)), "{stop:?}");
        assert!(
            stop.to_string().starts_with("cannot read the input: "),
            "{stop}"
        );
        assert_eq!(ran.stdout, "");
        assert_eq!(ran.stderr, "");
    }

    /// The malformed row is given with its line number and condition, and
    /// the reports of the rows before it are written.
    #[test]
    fn a_malformed_row_stops_the_run_after_the_reports_before_it() {
        let input = "type, client, tx, amount\n\
                     withdrawal, 1, 1, 1.0\n\
                     deposit, x, 2, 1.0\n\
                     withdrawal, 1, 3, 1.0\n";
        let ran = ran(&["-"], input);
        assert!(matches!(
            ran.result,
            Err(Stop::Malformed {
                line: 3,
                condition: Condition::Client
            })
        ));
        assert_eq!(ran.stdout, "");
        assert_eq!(
            ran.stderr,
            "line 2: rejected withdrawal, client 1, tx 1: the available funds do not cover it\n"
        );
    }

    /// A history that cannot be created, or that fails during the rows,
    /// stops the run.
    #[test]
    fn a_failing_history_stops_the_run() {
        let mut stdout = Vec::new();
        let result = run_with(
            args(&["-"]),
            INPUT.as_bytes(),
            &mut stdout,
            io::sink(),
            || HistoryStore::with_backend(FailingBackend::new(0).0, settings(1, 1)),
        );
        let stop = result.unwrap_err();
        assert!(
            matches!(stop, Stop::History(HistoryError::Create(_))),
            "{stop:?}"
        );
        assert!(
            stop.to_string()
                .starts_with("cannot create the transaction history: ")
        );
        assert!(stdout.is_empty());

        let result = run_with(
            args(&["-"]),
            INPUT.as_bytes(),
            &mut stdout,
            io::sink(),
            || {
                let (backend, budget) = FailingBackend::new(u64::MAX);
                let store = HistoryStore::with_backend(backend, settings(1, 1));
                budget.store(0, Ordering::SeqCst);
                store
            },
        );
        let stop = result.unwrap_err();
        assert!(
            matches!(stop, Stop::History(HistoryError::Write(_))),
            "{stop:?}"
        );
        assert!(
            stop.to_string()
                .starts_with("cannot write the transaction history: ")
        );
        assert!(stdout.is_empty());
    }

    /// A report that cannot be written stops the run there; the reports
    /// before it stay written.
    #[test]
    fn a_report_that_cannot_be_written_stops_the_run() {
        let first = REPORTS.lines().next().unwrap().len() + 1;
        for limit in [0, 10, first, first + 10] {
            let mut stdout = Vec::new();
            let mut stderr = Limited::new(limit);
            let result = run(args(&["-"]), INPUT.as_bytes(), &mut stdout, &mut stderr);
            let stop = result.unwrap_err();
            assert!(matches!(stop, Stop::Report(_)), "{stop:?}");
            assert_eq!(
                stop.to_string(),
                "cannot write to standard error: no room left"
            );
            assert!(stdout.is_empty(), "{limit}");
            assert_eq!(stderr.written, REPORTS.as_bytes()[..limit], "{limit}");
        }
    }

    /// Accounts that cannot be written stop the run.
    #[test]
    fn accounts_that_cannot_be_written_stop_the_run() {
        for limit in [0, 10] {
            let mut stdout = Limited::new(limit);
            let mut stderr = Vec::new();
            let result = run(args(&["-"]), INPUT.as_bytes(), &mut stdout, &mut stderr);
            let stop = result.unwrap_err();
            assert!(matches!(stop, Stop::Output(_)), "{stop:?}");
            assert_eq!(
                stop.to_string(),
                "cannot write to standard output: no room left"
            );
            assert_eq!(stdout.written.len(), limit);
            assert_eq!(stderr, REPORTS.as_bytes());
        }
    }

    /// The line of a history that fails, and of a report that cannot be
    /// written, as `main` writes them.
    #[test]
    fn stops_display_their_reason() {
        assert_eq!(
            Stop::History(HistoryError::Unusable).to_string(),
            "the transaction history cannot be used after an earlier failure"
        );
        assert_eq!(
            Stop::Report(io::Error::from_raw_os_error(28)).to_string(),
            "cannot write to standard error: No space left on device (os error 28)"
        );
        assert_eq!(
            Stop::Output(io::Error::from_raw_os_error(32)).to_string(),
            "cannot write to standard output: Broken pipe (os error 32)"
        );
    }
}
