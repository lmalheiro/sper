//! sper, a payments engine for a credit card transaction processor: it
//! reads transactions as CSV, applies them to the accounts of the
//! processor's clients, and writes the accounts as CSV.
//!
//! [`run`] carries out a run, from the check of its arguments to the
//! accounts written, and returns the [`Stop`] that ends it early, if one
//! does. The binary crate connects it to the process: its arguments, its
//! standard streams and its exit status. The modules below are private.
//!
//! The thread that calls [`run`] reads the input, decides whether the
//! transaction ID of each deposit and withdrawal is new, and hands each row
//! on to the shard of its client, whose worker thread decides and applies
//! it; it takes the outcomes of the rows back in input order, writes the
//! reports of the rejected transactions, and writes the accounts once the
//! last row is processed. Each row thus gets the outcome that processing the
//! rows one at a time, in input order, gives it.

mod account;
mod args;
mod engine;
mod history;
mod ids;
mod input;
mod output;
mod shards;

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::num::NonZeroUsize;
use std::thread;

use crate::args::{Source, WrongArguments};
use crate::engine::Engine;
use crate::history::{HistoryError, HistorySettings, HistoryStore};
use crate::ids::{Admission, CAPACITY, TransactionIds};
use crate::input::{Condition, InputError, LINE_LIMIT, Rows, TransactionType};
use crate::shards::{RowOutcome, SHARDS, Shards};

/// Why a run stopped: each value gives one reason, and its `Display` gives
/// the line that the run writes to standard error.
#[derive(Debug)]
pub enum Stop {
    /// The engine was not started with exactly one argument.
    Arguments,
    /// The input could not be opened or read, with the operating system's
    /// reason.
    Input(io::Error),
    /// A history store failed.
    History(HistoryError),
    /// The first line of the input holds more bytes than a line may, so it
    /// is not the header row.
    HeaderTooLong,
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
    /// A deposit or a withdrawal has a new transaction ID, and the deposits
    /// and withdrawals before it have as many distinct transaction IDs as
    /// the run can keep.
    Capacity {
        /// The row's line number in the input, counting the header row as
        /// line 1.
        line: u64,
        /// The number of transaction IDs that the run can keep.
        capacity: u64,
    },
    /// The report of a rejected transaction could not be written to
    /// standard error.
    Report(io::Error),
    /// The accounts could not be written to standard output.
    Output(io::Error),
    /// A worker thread could not be started, with the operating system's
    /// reason.
    Thread(io::Error),
    /// A worker thread panicked. Only a fault of a dependency could make it:
    /// the crate's own code does not panic. The panic hook of Rust writes
    /// the panic's own message to standard error first.
    Worker,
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
            Stop::HeaderTooLong => write!(
                f,
                "the first line of the input holds more than {LINE_LIMIT} bytes, the most that a \
                 line may hold"
            ),
            Stop::Header => {
                f.write_str("the input does not start with the header row type, client, tx, amount")
            }
            Stop::Malformed { line, condition } => {
                write!(f, "line {line} is malformed: {condition}")
            }
            Stop::Capacity { line, capacity } => write!(
                f,
                "line {line} is past the capacity of a run: {capacity} transaction IDs of \
                 deposits and withdrawals"
            ),
            Stop::Report(error) => write!(f, "cannot write to standard error: {error}"),
            Stop::Output(error) => write!(f, "cannot write to standard output: {error}"),
            Stop::Thread(error) => write!(f, "cannot start a thread: {error}"),
            Stop::Worker => f.write_str("a worker thread panicked"),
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
            InputError::HeaderTooLong => Stop::HeaderTooLong,
            InputError::Header => Stop::Header,
            InputError::Malformed { line, condition } => Stop::Malformed { line, condition },
        }
    }
}

impl From<HistoryError> for Stop {
    /// The stop for a failure of a history store.
    fn from(error: HistoryError) -> Stop {
        Stop::History(error)
    }
}

/// Carries out a run: finds the input in `args`, the arguments without the
/// program's path; reads its transactions, from `stdin` or from the file
/// that the argument names; applies them, writing the report of each
/// rejected one to `stderr`, in input order; and writes the accounts to
/// `stdout`.
///
/// It returns the [`Stop`] that ends the run, if one does, at the first
/// failure. Nothing is written to `stdout` before the accounts, so a run
/// that stops before them writes nothing there. The rows are shared among
/// 32 shards, each with a history store created with its default settings,
/// and the run keeps the transaction IDs of up to 50,000,000 deposits and
/// withdrawals. None of the parameters leaves the calling thread, so none
/// needs to be `Send`.
pub fn run<A, R, W, E>(args: A, stdin: R, stdout: W, stderr: E) -> Result<(), Stop>
where
    A: IntoIterator<Item = OsString>,
    R: BufRead,
    W: Write,
    E: Write,
{
    run_with(
        args,
        stdin,
        stdout,
        stderr,
        || HistoryStore::create(HistorySettings::default()),
        CAPACITY,
        SHARDS,
    )
}

/// Carries out a run as [`run`] does, with `shards` shards, each with the
/// history store that `create_history` creates, and a set of transaction
/// IDs of capacity `capacity`, so that the unit tests can give it stores in
/// memory, or one that fails, a capacity they can reach, and other numbers
/// of shards.
fn run_with<A, R, W, E, H>(
    args: A,
    stdin: R,
    stdout: W,
    mut stderr: E,
    mut create_history: H,
    capacity: u64,
    shards: NonZeroUsize,
) -> Result<(), Stop>
where
    A: IntoIterator<Item = OsString>,
    R: BufRead,
    W: Write,
    E: Write,
    H: FnMut() -> Result<HistoryStore, HistoryError>,
{
    // Open: the input, either one held alike; an engine over a new history
    // store for each shard, in turn; and the set of transaction IDs.
    let input: Box<dyn BufRead + '_> = match args::source(args)? {
        Source::Stdin => Box::new(stdin),
        Source::File(path) => Box::new(BufReader::new(File::open(path).map_err(Stop::Input)?)),
    };
    let mut engines = Vec::with_capacity(shards.get());
    for _ in 0..shards.get() {
        engines.push(Engine::new(create_history()?));
    }
    let mut ids = TransactionIds::new(capacity);

    // Header.
    let rows = Rows::new(input)?;

    // Rows: the workers run within the scope, which ends them all before it
    // returns, however the step ends.
    let engines = thread::scope(|scope| {
        let mut shards = Shards::start(scope, engines).map_err(Stop::Thread)?;
        let rows_stop = read_rows(rows, &mut ids, &mut shards, &mut stderr);
        let engines = shards.finish();
        rows_stop?;
        engines.ok_or(Stop::Worker)
    })?;

    // Accounts.
    let mut accounts = Vec::new();
    for engine in engines {
        accounts.extend(engine.into_accounts()?);
    }
    output::write(stdout, accounts).map_err(Stop::Output)
}

/// The Rows step, but for the workers' start and end: reads each row, tells
/// whether the transaction ID of a deposit or a withdrawal is new, hands the
/// row on to its shard, and handles the outcomes of the rows in input order,
/// until the end of the input or the first stop.
///
/// A deposit or a withdrawal with a new transaction ID past the capacity, a
/// malformed row, and a failure to read stop the run at their row, once the
/// outcomes of the rows before it are handled: a stop among those comes
/// first.
fn read_rows<R: BufRead, E: Write>(
    rows: Rows<R>,
    ids: &mut TransactionIds,
    shards: &mut Shards<'_>,
    stderr: &mut E,
) -> Result<(), Stop> {
    for row in rows {
        let row = match row {
            Ok(row) => row,
            Err(error) => {
                settle_all(shards, stderr)?;
                return Err(error.into());
            }
        };
        let new_id = match row.record.kind {
            TransactionType::Deposit | TransactionType::Withdrawal => {
                match ids.admit(row.record.tx) {
                    Admission::New => true,
                    Admission::Repeated => false,
                    Admission::PastCapacity => {
                        settle_all(shards, stderr)?;
                        return Err(Stop::Capacity {
                            line: row.line,
                            capacity: ids.capacity(),
                        });
                    }
                }
            }
            // Its transaction ID names the withdrawal that it references.
            TransactionType::Dispute | TransactionType::Resolve | TransactionType::Chargeback => {
                false
            }
        };
        if let Some(outcome) = shards.dispatch(row, new_id) {
            handle(outcome, stderr)?;
        }
    }
    settle_all(shards, stderr)
}

/// Takes the outcomes of all the pending rows, in input order, and handles
/// each, until none is left or one stops the run.
fn settle_all<E: Write>(shards: &mut Shards<'_>, stderr: &mut E) -> Result<(), Stop> {
    while let Some(outcome) = shards.settle() {
        handle(outcome, stderr)?;
    }
    Ok(())
}

/// Handles the outcome of a row: writes the report of a rejected
/// transaction to `stderr`, as one line, and gives the stop of a store that
/// failed, of a worker that panicked, or of a report that cannot be written.
fn handle<E: Write>(outcome: RowOutcome, stderr: &mut E) -> Result<(), Stop> {
    match outcome {
        RowOutcome::Applied => Ok(()),
        RowOutcome::Rejected(report) => writeln!(stderr, "{report}").map_err(Stop::Report),
        RowOutcome::Failed(error) => Err(Stop::History(error)),
        RowOutcome::Lost => Err(Stop::Worker),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::ffi::OsString;
    use std::fs;
    use std::io::{self, Write};
    use std::num::NonZeroUsize;
    use std::sync::atomic::Ordering;

    use super::{Stop, run, run_with};
    use crate::history::tests::{FailingBackend, settings, store};
    use crate::history::{HistoryError, HistoryStore};
    use crate::ids;
    use crate::input::Condition;

    /// The capacity of a run in most tests below: `INPUT` takes two
    /// transaction IDs, and a third stops the run.
    const CAPACITY: u64 = 2;

    /// The numbers of shards of the runs in memory: one, and three, among
    /// which the clients 1, 2 and 3 have a shard each.
    const SHARD_COUNTS: [usize; 2] = [1, 3];

    /// `count` as a number of shards.
    fn shards(count: usize) -> NonZeroUsize {
        NonZeroUsize::new(count).unwrap()
    }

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

    /// Carries out a run with `arguments`, and `input` as standard input,
    /// writing to `stdout` and `stderr`, with `count` shards, stores in
    /// memory and a capacity of `CAPACITY`.
    fn run_in_memory<W: Write, E: Write>(
        arguments: &[&str],
        input: &str,
        stdout: W,
        stderr: E,
        count: usize,
    ) -> Result<(), Stop> {
        run_with(
            args(arguments),
            input.as_bytes(),
            stdout,
            stderr,
            || Ok(store(1_000, 2)),
            CAPACITY,
            shards(count),
        )
    }

    /// What a run gave: its result, standard output and standard error.
    struct Ran {
        /// What the run returned.
        result: Result<(), Stop>,
        /// What it wrote to standard output.
        stdout: String,
        /// What it wrote to standard error.
        stderr: String,
    }

    /// Carries out a run as `run_in_memory` does, and keeps what it writes.
    fn ran(arguments: &[&str], input: &str, count: usize) -> Ran {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = run_in_memory(arguments, input, &mut stdout, &mut stderr, count);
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

    /// The input of the complete run, whose deposits and withdrawals have
    /// two distinct transaction IDs.
    const INPUT: &str = "type, client, tx, amount\n\
                         deposit, 1, 1, 10.0\n\
                         deposit, 2, 2, 5.0\n\
                         withdrawal, 2, 1, 9.0\n\
                         dispute, 1, 2,\n\
                         deposit, 2, 1,\n";

    /// The reports of the rejected transactions of `INPUT`.
    const REPORTS: &str = "line 4: rejected withdrawal, client 2, tx 1: its transaction ID is not new\n\
                           line 5: rejected dispute, client 1, tx 2: it references no transaction\n\
                           line 6: rejected deposit, client 2, tx 1: it has no amount\n";

    /// The lines of the output of `INPUT`, sorted.
    const OUTPUT: [&str; 3] = [
        "1,10.0,0,10.0,false",
        "2,5.0,0,5.0,false",
        "client,available,held,total,locked",
    ];

    /// A complete run writes the accounts to standard output, after the
    /// header row, and the reports to standard error.
    #[test]
    fn a_complete_run_writes_the_accounts_and_the_reports() {
        for count in SHARD_COUNTS {
            let ran = ran(&["-"], INPUT, count);
            ran.result.unwrap();
            assert_eq!(sorted_lines(&ran.stdout), OUTPUT, "{count}");
            assert!(
                ran.stdout
                    .starts_with("client,available,held,total,locked\n")
            );
            assert_eq!(ran.stderr, REPORTS, "{count}");
        }
    }

    /// `run` carries out the same run with its own stores, in temporary
    /// files, its own capacity, which the input does not reach, and its own
    /// number of shards.
    #[test]
    fn run_carries_out_a_complete_run_with_its_own_stores() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run(args(&["-"]), INPUT.as_bytes(), &mut stdout, &mut stderr).unwrap();
        assert_eq!(sorted_lines(&String::from_utf8(stdout).unwrap()), OUTPUT);
        assert_eq!(String::from_utf8(stderr).unwrap(), REPORTS);
    }

    /// A run with a path reads the file, not standard input.
    #[test]
    fn a_run_reads_the_file_that_its_argument_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transactions.csv");
        fs::write(&path, INPUT).unwrap();
        for count in SHARD_COUNTS {
            let ran = ran(
                &[path.to_str().unwrap()],
                "type, client, tx, amount\ndeposit, 9, 1, 1.0\n",
                count,
            );
            ran.result.unwrap();
            assert_eq!(sorted_lines(&ran.stdout), OUTPUT, "{count}");
            assert_eq!(ran.stderr, REPORTS, "{count}");
        }
    }

    /// Each stop of the steps before the accounts writes nothing to standard
    /// output, and its line says why.
    #[test]
    fn each_stop_writes_no_account() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.csv");
        let directory = dir.path().to_str().unwrap();
        let header = "type, client, tx, amount\n";
        let long_header = format!("type, client, tx, amount{}\n", " ".repeat(1_001));
        let arguments = "sper takes one argument: the path of the input file, or a dash (-) to \
                         read standard input";
        let wrong_header = "the input does not start with the header row type, client, tx, amount";
        for count in SHARD_COUNTS {
            for (arguments, input, line) in [
                (&[][..], INPUT, arguments),
                (&["-", "-"], INPUT, arguments),
                (
                    &[missing.to_str().unwrap()],
                    INPUT,
                    "cannot read the input: No such file or directory (os error 2)",
                ),
                (
                    &["-"],
                    &format!("{long_header}deposit, 1, 1, 1.0\n"),
                    "the first line of the input holds more than 1024 bytes, the most that a line \
                     may hold",
                ),
                (&["-"], "", wrong_header),
                (
                    &["-"],
                    "type, client, tx\ndeposit, 1, 1, 1.0\n",
                    wrong_header,
                ),
                (
                    &["-"],
                    &format!("{header}deposit, 1, 1, 1.0\n{}\n", "a".repeat(1_025)),
                    "line 3 is malformed: it holds more than 1024 bytes, the most that a line \
                     may hold",
                ),
                (
                    &["-"],
                    &format!("{header}deposit, 1, 1, 1.0\n\nwithdrawal, 1, 2, 5.0\n"),
                    "line 3 is malformed: the line is blank",
                ),
                (
                    &["-"],
                    &format!("{header}deposit, 1, 1, 1.0\ndeposit, 1, 2, 1e3\n"),
                    "line 3 is malformed: its amount is not a number greater than zero with at \
                     most four places past the decimal point",
                ),
                (
                    &["-"],
                    &format!("{INPUT}deposit, 3, 3, 1.0\n"),
                    "line 7 is past the capacity of a run: 2 transaction IDs of deposits and \
                     withdrawals",
                ),
            ] {
                let ran = ran(arguments, input, count);
                let stop = ran.result.unwrap_err();
                assert_eq!(stop.to_string(), line, "{count} {arguments:?} {input:?}");
                assert_eq!(ran.stdout, "", "{count} {line}");
            }

            // A directory opens, on Linux, but cannot be read.
            let ran = ran(&[directory], INPUT, count);
            let stop = ran.result.unwrap_err();
            assert!(matches!(stop, Stop::Input(_)), "{stop:?}");
            assert!(
                stop.to_string().starts_with("cannot read the input: "),
                "{stop}"
            );
            assert_eq!(ran.stdout, "");
            assert_eq!(ran.stderr, "");
        }
    }

    /// The malformed row is given with its line number and condition, and
    /// the reports of the rows before it are written.
    #[test]
    fn a_malformed_row_stops_the_run_after_the_reports_before_it() {
        let input = "type, client, tx, amount\n\
                     withdrawal, 1, 1, 1.0\n\
                     withdrawal, 2, 2, 1.0\n\
                     deposit, x, 3, 1.0\n\
                     withdrawal, 1, 4, 1.0\n";
        for count in SHARD_COUNTS {
            let ran = ran(&["-"], input, count);
            assert!(
                matches!(
                    ran.result,
                    Err(Stop::Malformed {
                        line: 4,
                        condition: Condition::Client
                    })
                ),
                "{count}"
            );
            assert_eq!(ran.stdout, "");
            assert_eq!(
                ran.stderr,
                "line 2: rejected withdrawal, client 1, tx 1: the available funds do not cover \
                 it\n\
                 line 3: rejected withdrawal, client 2, tx 2: the available funds do not cover \
                 it\n",
                "{count}"
            );
        }
    }

    /// The deposit or withdrawal with a third new transaction ID stops the
    /// run, even one that a rule would reject, with its line number and the
    /// capacity; the reports of the rows before it are written, and a row
    /// that adds no transaction ID does not stop it.
    #[test]
    fn a_new_id_past_the_capacity_stops_the_run_after_the_reports_before_it() {
        for count in SHARD_COUNTS {
            let ran = ran(
                &["-"],
                &format!(
                    "{INPUT}deposit, 1, 2, 1.0\nresolve, 1, 7,\nwithdrawal, 3, 7, 1.0\n\
                     deposit, 1, 8, 1.0\n"
                ),
                count,
            );
            assert!(
                matches!(
                    ran.result,
                    Err(Stop::Capacity {
                        line: 9,
                        capacity: 2
                    })
                ),
                "{count}: {:?}",
                ran.result
            );
            assert_eq!(ran.stdout, "");
            assert_eq!(
                ran.stderr,
                format!(
                    "{REPORTS}line 7: rejected deposit, client 1, tx 2: its transaction ID is \
                     not new\n\
                     line 8: rejected resolve, client 1, tx 7: it references no transaction\n"
                ),
                "{count}"
            );
        }
    }

    /// A store that cannot be created stops the run, whichever shard's it
    /// is.
    #[test]
    fn a_store_that_cannot_be_created_stops_the_run() {
        for count in SHARD_COUNTS {
            let created = Cell::new(0);
            let mut stdout = Vec::new();
            let result = run_with(
                args(&["-"]),
                INPUT.as_bytes(),
                &mut stdout,
                io::sink(),
                || {
                    created.set(created.get() + 1);
                    let budget = if created.get() < count { u64::MAX } else { 0 };
                    HistoryStore::with_backend(FailingBackend::new(budget).0, settings(1, 1))
                },
                CAPACITY,
                shards(count),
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
            assert_eq!(created.get(), count);
            assert!(stdout.is_empty());
        }
    }

    /// A store that fails at a row stops the run there: the reports of the
    /// rows before it are written, and those of the rows after it are not.
    #[test]
    fn a_failing_store_stops_the_run_at_its_row() {
        let input = format!("{INPUT}withdrawal, 1, 3, 1.0\ndispute, 2, 99,\n");
        for count in SHARD_COUNTS {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let result = run_with(
                args(&["-"]),
                input.as_bytes(),
                &mut stdout,
                &mut stderr,
                || {
                    let (backend, budget) = FailingBackend::new(u64::MAX);
                    let store = HistoryStore::with_backend(backend, settings(1, 1));
                    budget.store(0, Ordering::SeqCst);
                    store
                },
                10,
                shards(count),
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
            assert_eq!(String::from_utf8(stderr).unwrap(), REPORTS, "{count}");
        }
    }

    /// A report that cannot be written stops the run there; the reports
    /// before it stay written.
    #[test]
    fn a_report_that_cannot_be_written_stops_the_run() {
        let first = REPORTS.lines().next().unwrap().len() + 1;
        for count in SHARD_COUNTS {
            for limit in [0, 10, first, first + 10] {
                let mut stdout = Vec::new();
                let mut stderr = Limited::new(limit);
                let result = run_in_memory(&["-"], INPUT, &mut stdout, &mut stderr, count);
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
    }

    /// Accounts that cannot be written stop the run.
    #[test]
    fn accounts_that_cannot_be_written_stop_the_run() {
        for count in SHARD_COUNTS {
            for limit in [0, 10] {
                let mut stdout = Limited::new(limit);
                let mut stderr = Vec::new();
                let result = run_in_memory(&["-"], INPUT, &mut stdout, &mut stderr, count);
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
    }

    /// The lines of the stops that the runs above do not reach, as `main`
    /// writes them.
    #[test]
    fn stops_display_their_reason() {
        assert_eq!(
            Stop::History(HistoryError::Unusable).to_string(),
            "the transaction history cannot be used after an earlier failure"
        );
        assert_eq!(
            Stop::Capacity {
                line: 50_000_006,
                capacity: ids::CAPACITY
            }
            .to_string(),
            "line 50000006 is past the capacity of a run: 50000000 transaction IDs of deposits \
             and withdrawals"
        );
        assert_eq!(
            Stop::Report(io::Error::from_raw_os_error(28)).to_string(),
            "cannot write to standard error: No space left on device (os error 28)"
        );
        assert_eq!(
            Stop::Output(io::Error::from_raw_os_error(32)).to_string(),
            "cannot write to standard output: Broken pipe (os error 32)"
        );
        assert_eq!(
            Stop::Thread(io::Error::from_raw_os_error(11)).to_string(),
            "cannot start a thread: Resource temporarily unavailable (os error 11)"
        );
        assert_eq!(Stop::Worker.to_string(), "a worker thread panicked");
    }

    /// A generator of pseudo-random numbers, SplitMix64: the same seed draws
    /// the same numbers on every machine.
    struct SplitMix64(u64);

    impl SplitMix64 {
        /// The next number, from 0 to 2^64 - 1.
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        /// A number from 0 to `n - 1`; `n` is far below 2^64, so that every
        /// number is about as likely.
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        /// Whether an event of probability `per_10_000` in 10,000 happens.
        fn chance(&mut self, per_10_000: u64) -> bool {
            self.below(10_000) < per_10_000
        }

        /// One of `items`, drawn at random, or `None` if there is none.
        fn pick(&mut self, items: &[u32]) -> Option<u32> {
            if items.is_empty() {
                return None;
            }
            let index = self.below(items.len() as u64) as usize;
            items.get(index).copied()
        }
    }

    /// The seed of the inputs drawn below.
    const SEED: u64 = 20_261_223;

    /// The transaction IDs from which a dispute, resolve or chargeback draws
    /// one that no row has: no deposit or withdrawal takes an ID this large.
    const UNUSED_IDS: u32 = 4_000_000_000;

    /// Draws `rows` rows for the client IDs 1 to 100, each row's client
    /// drawn at random, without their line breaks.
    ///
    /// A row is a deposit or a withdrawal, with an amount from 0.0001 to 100,
    /// or a dispute, resolve or chargeback that references a withdrawal
    /// written before it, most often one of the same client. So that each
    /// condition that an input can meet rejects some rows, some deposits and
    /// withdrawals have an amount above the limit, or none, or the
    /// transaction ID of an earlier deposit or withdrawal, of the same client
    /// or of another; some disputes, resolves and chargebacks reference a
    /// transaction ID that no row has, or a withdrawal of another client; and
    /// the chargebacks, which lock their accounts, are rare. The other
    /// deposits and withdrawals have distinct transaction IDs.
    fn draw(rows: usize) -> Vec<String> {
        let mut random = SplitMix64(SEED);
        // The IDs of the deposits and withdrawals of all clients, and of
        // each; the IDs of the withdrawals of all clients, and of each.
        let mut ids = Vec::new();
        let mut client_ids = vec![Vec::new(); 101];
        let mut withdrawals = Vec::new();
        let mut client_withdrawals = vec![Vec::new(); 101];
        let mut next_id = 0;
        (0..rows)
            .map(|_| {
                let client = 1 + random.below(100) as usize;
                let kind = random.below(10_000);
                if kind < 8_000 {
                    let kind = if kind < 4_500 {
                        "deposit"
                    } else {
                        "withdrawal"
                    };
                    let repeated = if !random.chance(100) {
                        None
                    } else if random.chance(5_000) {
                        random.pick(&client_ids[client])
                    } else {
                        random.pick(&ids)
                    };
                    let tx = repeated.unwrap_or_else(|| {
                        next_id += 1;
                        ids.push(next_id);
                        client_ids[client].push(next_id);
                        if kind == "withdrawal" {
                            withdrawals.push(next_id);
                            client_withdrawals[client].push(next_id);
                        }
                        next_id
                    });
                    let amount = if random.chance(100) {
                        String::new()
                    } else if random.chance(100) {
                        format!(
                            "{}.{:04}",
                            10_000_000_000_000 + random.below(1_000),
                            1 + random.below(9_999)
                        )
                    } else {
                        let units = 1 + random.below(1_000_000);
                        format!("{}.{:04}", units / 10_000, units % 10_000)
                    };
                    return format!("{kind}, {client}, {tx}, {amount}");
                }
                let kind = match kind {
                    8_000..=9_197 => "dispute",
                    9_198..=9_997 => "resolve",
                    _ => "chargeback",
                };
                let referenced = if random.chance(500) {
                    None
                } else if random.chance(1_000) {
                    random.pick(&withdrawals)
                } else {
                    random.pick(&client_withdrawals[client])
                };
                let tx = referenced.unwrap_or_else(|| UNUSED_IDS + random.below(1_000_000) as u32);
                format!("{kind}, {client}, {tx},")
            })
            .collect()
    }

    /// The input of the header row and `rows`, each with its line break.
    fn input_of(rows: &[String]) -> String {
        let mut input = String::from("type, client, tx, amount\n");
        for row in rows {
            input.push_str(row);
            input.push('\n');
        }
        input
    }

    /// What a run in memory on `input` gives, with `count` shards and a
    /// capacity of `capacity`: its result, as the line of its stop; its
    /// accounts, sorted; and its standard error.
    fn outcome_of(
        input: &str,
        count: usize,
        capacity: u64,
    ) -> (Result<(), String>, Vec<String>, String) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = run_with(
            args(&["-"]),
            input.as_bytes(),
            &mut stdout,
            &mut stderr,
            || Ok(store(1_000, 2)),
            capacity,
            shards(count),
        );
        let stdout = String::from_utf8(stdout).unwrap();
        let mut accounts: Vec<String> = stdout.lines().map(str::to_owned).collect();
        accounts.sort_unstable();
        (
            result.map_err(|stop| stop.to_string()),
            accounts,
            String::from_utf8(stderr).unwrap(),
        )
    }

    /// A run gives every row the same outcome with one shard, five and 32:
    /// the same accounts, the same reports, in the same order, and the same
    /// stop, on 50,000 rows of a hundred clients, which every condition that
    /// an input can meet rejects some of; on the same rows with a malformed
    /// one; and with a capacity of 20,000 transaction IDs.
    #[test]
    fn the_number_of_shards_changes_no_outcome() {
        let rows = draw(50_000);
        let whole = input_of(&rows);
        let mut malformed_rows = rows.clone();
        malformed_rows[39_999] = String::from("deposit, 1, x, 1.0");
        let malformed = input_of(&malformed_rows);

        for (input, capacity, stop) in [
            (&whole, ids::CAPACITY, None),
            (
                &malformed,
                ids::CAPACITY,
                Some(
                    "line 40001 is malformed: its transaction ID is not an integer from 0 to \
                     4294967295 written in decimal digits",
                ),
            ),
            (&whole, 20_000, Some("is past the capacity of a run: 20000")),
        ] {
            let one = outcome_of(input, 1, capacity);
            match stop {
                None => assert_eq!(one.0, Ok(()), "{capacity}"),
                Some(stop) => {
                    let line = one.0.clone().unwrap_err();
                    assert!(line.contains(stop), "{line}");
                    assert_eq!(one.1, Vec::<String>::new(), "{line}");
                }
            }
            for count in [5, 32] {
                assert!(outcome_of(input, count, capacity) == one, "{count} shards");
            }
        }

        // The run on the whole input with one shard rejects rows for each
        // condition that an input can meet.
        let (_, accounts, reports) = outcome_of(&whole, 1, ids::CAPACITY);
        for condition in [
            "the account is locked",
            "it has no amount",
            "its amount is greater than 10000000000000",
            "its transaction ID is not new",
            "the available funds do not cover it",
            "it references no transaction",
            "its referenced transaction is already under dispute",
            "its referenced transaction is not under dispute",
        ] {
            assert!(
                reports
                    .lines()
                    .any(|report| report.ends_with(&format!(": {condition}"))),
                "no row rejected: {condition}"
            );
        }
        // The header row, and an account for each of the hundred clients.
        assert_eq!(accounts.len(), 101);
    }
}
