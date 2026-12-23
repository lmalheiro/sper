//! System tests of the output: the accounts that a run writes, and what a
//! stopped run writes.

mod common;

use common::{OUTPUT_HEADER, Ran, accounts, engine, expected, run};

/// The header row and the row `deposit, 1, 1, 1.0`.
const ONE_DEPOSIT: &[u8] = b"type, client, tx, amount\ndeposit, 1, 1, 1.0\n";

/// Checks that a run stopped with nothing on standard output, a single line
/// on standard error that starts with `start`, and a non-zero exit status.
fn assert_stopped(ran: &Ran, start: &str) {
    assert_eq!(ran.stdout, b"", "{ran:?}");
    assert!(ran.stderr.starts_with(start), "{ran:?}");
    assert!(ran.stderr.ends_with(")\n"), "{ran:?}");
    assert_eq!(ran.stderr.lines().count(), 1, "{ran:?}");
    assert!(!ran.status.success(), "{ran:?}");
}

/// The output is the header row, then one record for each account, with
/// amounts in plain decimal form and the lock as `true` or `false`.
#[test]
fn the_output_has_the_header_row_and_one_record_per_account() {
    let input = "type, client, tx, amount\n\
                 deposit, 1, 1, 0.1\n\
                 deposit, 1, 2, 0.2\n\
                 deposit, 1, 3, 0.0001\n\
                 deposit, 2, 4, 10.0\n\
                 withdrawal, 2, 5, 4.0\n\
                 dispute, 2, 5,\n\
                 deposit, 3, 6, 5.0\n\
                 withdrawal, 3, 7, 2.0\n\
                 dispute, 3, 7,\n\
                 chargeback, 3, 7,\n\
                 deposit, 4, 8, 10000000000000.0\n";
    let ran = run(engine().arg("-"), input.as_bytes()).unwrap();
    assert!(ran.status.success(), "{ran:?}");
    let text = String::from_utf8(ran.stdout.clone()).unwrap();
    assert_eq!(text.lines().next(), Some(OUTPUT_HEADER));
    // `accounts` also checks that each amount is digits, with at most one
    // decimal point and four places past it, so no exponent; and that each
    // lock is `true` or `false`.
    assert_eq!(
        accounts(&ran.stdout).unwrap(),
        expected(&[
            (1, "0.3001", "0", "0.3001", false),
            (2, "6", "4", "10", false),
            (3, "5", "0", "5", true),
            (4, "10000000000000", "0", "10000000000000", false),
        ])
        .unwrap()
    );
}

/// A file that does not exist stops the run before it reads any input.
#[test]
fn a_missing_input_file_stops_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let ran = run(engine().arg(dir.path().join("missing.csv")), ONE_DEPOSIT).unwrap();
    assert_stopped(&ran, "cannot read the input: ");
}

/// Runs that need Linux: a file size limit and an ignored signal, set
/// through the shell, and `/dev/full`, where every write fails.
#[cfg(target_os = "linux")]
mod linux {
    use std::fs::OpenOptions;

    use super::{ONE_DEPOSIT, assert_stopped};
    use crate::common::{
        accounts, engine, engine_after, expected, file_size_limit, generate, run, spawn,
    };

    /// 64 MiB, in bytes: the size past which the tests below let the engine
    /// write no file.
    const SIXTY_FOUR_MIB: u64 = 64 * 1024 * 1024;

    /// The limit leaves room for the transaction history at the start of
    /// a run.
    #[test]
    fn a_file_size_limit_of_64_mib_leaves_room_for_the_history() {
        let limit = file_size_limit(SIXTY_FOUR_MIB).unwrap();
        assert_eq!(limit, "ulimit -f 131072 && trap '' XFSZ");
        let ran = run(engine_after(&limit).arg("-"), ONE_DEPOSIT).unwrap();
        assert!(ran.status.success(), "{ran:?}");
        assert_eq!(
            accounts(&ran.stdout).unwrap(),
            expected(&[(1, "1", "0", "1", false)]).unwrap()
        );
    }

    /// A history that cannot grow past the limit stops the run part-way.
    #[test]
    #[ignore = "cargo test --release -- --ignored --test-threads=1"]
    fn a_history_that_cannot_grow_stops_the_run_part_way() {
        if cfg!(debug_assertions) {
            panic!("run on the release build: cargo test --release -- --ignored --test-threads=1");
        }
        let limit = file_size_limit(SIXTY_FOUR_MIB).unwrap();
        let running = spawn(engine_after(&limit).arg("-"), |pipe| {
            generate(5_000_000, pipe)
        })
        .unwrap();
        let ran = running.wait().unwrap();
        assert_stopped(&ran, "cannot write the transaction history: ");
        assert!(ran.stderr.ends_with("(os error 27)\n"), "{ran:?}");
    }

    /// Standard output that cannot be written stops the run.
    #[test]
    fn standard_output_that_cannot_be_written_stops_the_run() {
        let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
        let ran = run(engine().arg("-").stdout(full), ONE_DEPOSIT).unwrap();
        assert_stopped(&ran, "cannot write to standard output: ");
        assert!(ran.stderr.ends_with("(os error 28)\n"), "{ran:?}");
    }

    /// Standard error that cannot be written stops the run at the first
    /// report of a rejected transaction, and only then.
    #[test]
    fn standard_error_that_cannot_be_written_stops_the_run_at_a_report() {
        let full = || OpenOptions::new().write(true).open("/dev/full").unwrap();
        let input = b"type, client, tx, amount\ndeposit, 1, 1, 1.0\nwithdrawal, 1, 2, 5.0\n";
        let ran = run(engine().arg("-").stderr(full()), input).unwrap();
        assert_eq!(ran.stdout, b"", "{ran:?}");
        assert!(!ran.status.success(), "{ran:?}");

        let ran = run(engine().arg("-").stderr(full()), ONE_DEPOSIT).unwrap();
        assert!(ran.status.success(), "{ran:?}");
        assert_eq!(
            accounts(&ran.stdout).unwrap(),
            expected(&[(1, "1", "0", "1", false)]).unwrap()
        );
    }
}
