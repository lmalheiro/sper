//! System tests of the transaction history: kept for the whole run, and
//! reported when it cannot be created. The tests of the history on large
//! inputs, its memory, its disk space and its files, are in `stress.rs`.

mod common;

use common::{accounts, engine, expected, run, spawn};

/// A deposit and a withdrawal stay known after a million transactions: a
/// dispute and a chargeback still reference the withdrawal, among the
/// million withdrawals of its client kept after it, and neither transaction
/// ID can be used again, by any client.
#[test]
fn deposits_and_withdrawals_stay_known_for_the_whole_run() {
    let running = spawn(engine().arg("-"), |pipe, _| {
        pipe.write_all(
            b"type, client, tx, amount\n\
              deposit, 1, 1, 10.0\n\
              deposit, 3, 2, 1000008.0\n\
              withdrawal, 3, 3, 2.0\n",
        )?;
        for tx in 4..=1_000_003 {
            writeln!(pipe, "withdrawal, 3, {tx}, 1.0")?;
        }
        pipe.write_all(
            b"dispute, 3, 3,\n\
              chargeback, 3, 3,\n\
              deposit, 2, 1, 5.0\n\
              withdrawal, 1, 3, 1.0\n",
        )
    })
    .unwrap();
    let ran = running.wait().unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        ran.stderr,
        "line 1000007: rejected deposit, client 2, tx 1: its transaction ID is not new\n\
         line 1000008: rejected withdrawal, client 1, tx 3: its transaction ID is not new\n"
    );
    assert_eq!(
        accounts(&ran.stdout).unwrap(),
        expected(&[(1, "10", "0", "10", false), (3, "8", "0", "8", true)]).unwrap()
    );
}

/// A temporary directory that does not exist stops the run, with the
/// operating system's reason, and no panic.
#[cfg(unix)]
#[test]
fn a_missing_temporary_directory_stops_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let ran = run(
        engine().arg("-").env("TMPDIR", dir.path().join("missing")),
        b"type, client, tx, amount\ndeposit, 1, 1, 1.0\n",
    )
    .unwrap();
    assert!(!ran.status.success(), "{ran:?}");
    assert_eq!(ran.stdout, b"", "{ran:?}");
    assert_eq!(
        ran.stderr,
        "cannot create the transaction history: I/O error: No such file or directory (os \
         error 2)\n"
    );
}
