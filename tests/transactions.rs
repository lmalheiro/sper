//! System tests of the transactions: the order in which the rows are
//! processed, each rule applied and rejected, and the reports of rejected
//! transactions. The test of the capacity of a run, which needs a large
//! input, is in `stress.rs`.

mod common;

use common::{INPUT_HEADER, accounts, engine, expected, run};

/// The lines of an input, each ending with a line break, after the header
/// row.
fn input(rows: &[&str]) -> Vec<u8> {
    let mut input = format!("{INPUT_HEADER}\n");
    for row in rows {
        input.push_str(row);
        input.push('\n');
    }
    input.into_bytes()
}

/// The line numbers of the reports on standard error, in order, or the
/// first line that does not start with one.
fn reported_lines(stderr: &str) -> Result<Vec<u64>, String> {
    stderr
        .lines()
        .map(|line| {
            line.strip_prefix("line ")
                .and_then(|rest| rest.split_once(':'))
                .and_then(|(number, _)| number.parse().ok())
                .ok_or_else(|| format!("not a report: {line:?}"))
        })
        .collect()
}

/// Each row is decided against the accounts and disputes that the rows
/// before it left, in the order of the input.
#[test]
fn rows_are_processed_in_input_order() {
    let ran = run(
        engine().arg("-"),
        &input(&[
            "withdrawal, 1, 1, 5.0",
            "deposit, 1, 2, 10.0",
            "deposit, 2, 3, 10.0",
            "dispute, 2, 4,",
            "withdrawal, 2, 4, 4.0",
            "dispute, 2, 4,",
            "deposit, 1, 5, 1.0",
        ]),
    )
    .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        ran.stderr,
        "line 2: rejected withdrawal, client 1, tx 1: the available funds do not cover it\n\
         line 5: rejected dispute, client 2, tx 4: it references no transaction\n"
    );
    assert_eq!(
        accounts(&ran.stdout).unwrap(),
        expected(&[(1, "11", "0", "11", false), (2, "6", "4", "10", false)]).unwrap()
    );
}

/// Each rule applies its transaction, with its effects, and rejects it,
/// with no effect, in each of its cases, an amount above the limit
/// included.
#[test]
fn each_rule_is_applied_and_rejected_in_each_case() {
    let ran = run(
        engine().arg("-"),
        &input(&[
            "deposit, 1, 1, 10.0",
            "deposit, 1, 2,",
            "withdrawal, 1, 6, 10.0001",
            "withdrawal, 1, 7, 2.5",
            "deposit, 2, 1, 5.0",
            "deposit, 2, 8, 5.0",
            "withdrawal, 2, 8, 1.0",
            "deposit, 2, 2, 1.0",
            "deposit, 3, 9, 10.0",
            "withdrawal, 3, 10, 4.0",
            "dispute, 3, 9,",
            "dispute, 3, 10,",
            "dispute, 3, 10,",
            "resolve, 3, 10,",
            "resolve, 3, 10,",
            "dispute, 3, 10, 99.0",
            "deposit, 4, 11, 10.0",
            "withdrawal, 4, 12, 3.0",
            "chargeback, 4, 12,",
            "dispute, 4, 12,",
            "chargeback, 4, 12,",
            "deposit, 4, 13, 1.0",
            "dispute, 4, 12,",
            "deposit, 5, 14, 1.0",
            "dispute, 5, 10,",
            "withdrawal, 5, 15, 1.0",
            "withdrawal, 6, 16, 1.0",
            "resolve, 6, 16,",
            "deposit, 7, 17, 10000000000000",
            "deposit, 7, 18, 10000000000000.0001",
            "deposit, 6, 16, 1.0",
            "deposit, 7, 19, 10000000000000",
            "withdrawal, 7, 20, 10000000000000.0001",
        ]),
    )
    .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        reported_lines(&ran.stderr).unwrap(),
        [
            3, 4, 6, 8, 9, 12, 14, 16, 20, 23, 24, 26, 28, 29, 31, 32, 34
        ]
    );
    assert_eq!(
        accounts(&ran.stdout).unwrap(),
        expected(&[
            (1, "7.5", "0", "7.5", false),
            (2, "5", "0", "5", false),
            (3, "6", "4", "10", false),
            (4, "10", "0", "10", true),
            (5, "0", "0", "0", false),
            (7, "20000000000000", "0", "20000000000000", false),
        ])
        .unwrap()
    );
}

/// A rejected transaction is reported in one line, with its line number,
/// type, client ID, transaction ID and the condition that rejected it, for
/// each condition that an input can meet.
#[test]
fn each_rejection_is_reported_with_its_condition() {
    let ran = run(
        engine().arg("-"),
        &input(&[
            "deposit, 1, 1, 10.0",
            "withdrawal, 1, 2, 20.0",
            "deposit, 1, 1, 5.0",
            "deposit, 1, 3,",
            "dispute, 1, 9,",
            "withdrawal, 1, 4, 1.0",
            "resolve, 1, 4,",
            "dispute, 1, 4,",
            "dispute, 1, 4,",
            "chargeback, 1, 4,",
            "deposit, 1, 5, 1.0",
            "deposit, 2, 6, 10000000000000.0001",
        ]),
    )
    .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        ran.stderr,
        "line 3: rejected withdrawal, client 1, tx 2: the available funds do not cover it\n\
         line 4: rejected deposit, client 1, tx 1: its transaction ID is not new\n\
         line 5: rejected deposit, client 1, tx 3: it has no amount\n\
         line 6: rejected dispute, client 1, tx 9: it references no transaction\n\
         line 8: rejected resolve, client 1, tx 4: its referenced transaction is not under dispute\n\
         line 10: rejected dispute, client 1, tx 4: its referenced transaction is already under \
         dispute\n\
         line 12: rejected deposit, client 1, tx 5: the account is locked\n\
         line 13: rejected deposit, client 2, tx 6: its amount is greater than 10000000000000\n"
    );
}
