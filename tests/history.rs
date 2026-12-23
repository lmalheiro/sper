//! System tests of the transaction history: kept for the whole run, within
//! a bounded memory and disk space at the capacity of a run, in a file that
//! no run leaves behind, and reported when it cannot be created.

mod common;

use common::{accounts, engine, expected, run, spawn};

/// A deposit and a withdrawal stay known after a million transactions: a
/// dispute and a chargeback still reference the withdrawal, and neither
/// transaction ID can be used again.
#[test]
fn deposits_and_withdrawals_stay_known_for_the_whole_run() {
    let running = spawn(engine().arg("-"), |pipe| {
        pipe.write_all(
            b"type, client, tx, amount\n\
              deposit, 1, 1, 10.0\n\
              deposit, 3, 2, 8.0\n\
              withdrawal, 3, 3, 2.0\n",
        )?;
        for tx in 4..=1_000_003 {
            writeln!(pipe, "deposit, 2, {tx}, 1.0")?;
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
        expected(&[
            (1, "10", "0", "10", false),
            (2, "1000000", "0", "1000000", false),
            (3, "8", "0", "8", true),
        ])
        .unwrap()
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

/// Large inputs, on the release build and Linux, whose `/proc` shows the
/// engine's memory and open files.
#[cfg(target_os = "linux")]
mod large {
    use std::fs;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use rust_decimal::Decimal;

    use crate::common::{accounts, engine, engine_after, file_size_limit, generate, spawn, stress};

    /// A mebibyte, in bytes.
    const MIB: u64 = 1024 * 1024;

    /// The size of the file in `dir` that the process `pid` holds open, and
    /// that `/proc` marks as deleted, if there is one.
    fn deleted_file_size(pid: u32, dir: &Path) -> Option<u64> {
        let dir = dir.to_string_lossy();
        fs::read_dir(format!("/proc/{pid}/fd"))
            .ok()?
            .flatten()
            .find_map(|link| {
                let target = fs::read_link(link.path()).ok()?;
                let target = target.to_string_lossy();
                if !target.starts_with(&*dir) || !target.ends_with(" (deleted)") {
                    return None;
                }
                fs::metadata(link.path()).ok().map(|meta| meta.len())
            })
    }

    /// Whether `dir` has no entry.
    fn is_empty(dir: &Path) -> bool {
        fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
    }

    /// At the capacity of a run, with half of its 50,000,000 transactions
    /// withdrawals under dispute and an account for each of the 65,536
    /// client IDs, the engine's peak resident set size stays within 512 MiB,
    /// and its history's file within 1 MiB and 128 bytes for each
    /// transaction, the size past which the engine cannot write it. The
    /// peak and the time are printed: `--nocapture` shows them.
    #[test]
    #[ignore = "cargo test --release -- --ignored --test-threads=1"]
    fn memory_and_disk_stay_within_their_limits_at_the_capacity() {
        if cfg!(debug_assertions) {
            panic!("run on the release build: cargo test --release -- --ignored --test-threads=1");
        }
        let limit = file_size_limit(MIB + 128 * 50_000_000).unwrap();
        assert_eq!(limit, "ulimit -f 12502048 && trap '' XFSZ");
        let started = Instant::now();
        let running = spawn(engine_after(&limit).arg("-"), |pipe| stress(pipe)).unwrap();
        let (ran, peak) = running.watch().unwrap();
        let elapsed = started.elapsed();
        let peak = peak.unwrap();
        println!(
            "stress input: peak resident set {} MiB, engine {:.1} s",
            peak / MIB,
            elapsed.as_secs_f64()
        );

        assert!(ran.status.success(), "{}: {}", ran.status, ran.stderr);
        let accounts = accounts(&ran.stdout).unwrap();
        assert_eq!(accounts.len(), 65_536);
        for (&client, balances) in &accounts {
            let groups = Decimal::from(if client <= 30_783 { 382 } else { 381 });
            assert_eq!(balances.available, groups, "{client}");
            assert_eq!(balances.held, groups, "{client}");
            assert_eq!(balances.total, groups + groups, "{client}");
            assert!(!balances.locked, "{client}");
        }
        assert!(peak <= 512 * MIB, "peak resident set {peak} bytes");
    }

    /// The history is a file without a name in the temporary directory,
    /// which grows while the engine runs, and which nothing leaves behind:
    /// neither a run that finishes nor one that is killed.
    #[test]
    #[ignore = "cargo test --release -- --ignored --test-threads=1"]
    fn no_history_file_outlives_the_run() {
        if cfg!(debug_assertions) {
            panic!("run on the release build: cargo test --release -- --ignored --test-threads=1");
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();

        let mut running = spawn(engine().arg("-").env("TMPDIR", &dir), |pipe| {
            generate(5_000_000, pipe)
        })
        .unwrap();
        let pid = running.child.id();
        let mut sizes = Vec::new();
        while running.child.try_wait().unwrap().is_none() {
            assert!(is_empty(&dir), "the temporary directory has an entry");
            sizes.extend(deleted_file_size(pid, &dir));
            thread::sleep(Duration::from_millis(50));
        }
        let ran = running.wait().unwrap();
        assert!(ran.status.success(), "{}: {}", ran.status, ran.stderr);
        assert!(
            sizes.windows(2).any(|pair| pair[0] < pair[1]),
            "the file did not grow: {sizes:?}"
        );
        assert!(is_empty(&dir));

        let mut running = spawn(engine().arg("-").env("TMPDIR", &dir), |pipe| {
            generate(5_000_000, pipe)
        })
        .unwrap();
        let pid = running.child.id();
        while deleted_file_size(pid, &dir).is_none_or(|size| size <= 64 * MIB) {
            assert!(
                running.child.try_wait().unwrap().is_none(),
                "the run ended before its file grew past 64 MiB"
            );
            thread::sleep(Duration::from_millis(10));
        }
        running.child.kill().unwrap();
        let ran = running.wait().unwrap();
        assert!(!ran.status.success(), "{}: {}", ran.status, ran.stderr);
        assert!(is_empty(&dir));
    }
}
