//! System tests of the transaction history: kept for the whole run, within
//! a bounded memory, in a file that no run leaves behind, and reported when
//! it cannot be created.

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
    use std::fs::{self, File};
    use std::io::BufWriter;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::common::{Running, accounts, engine, generate, spawn};

    /// The size of the history store's cache, as the engine sets it.
    const CACHE_BYTES: u64 = 256 * 1024 * 1024;

    /// The memory that the engine may use beyond the cache.
    const ALLOWANCE_BYTES: u64 = 128 * 1024 * 1024;

    /// The peak resident set size of the process `pid`, in bytes, as
    /// `/proc` gives it while the process runs.
    fn peak_resident_bytes(pid: u32) -> Option<u64> {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
        let kib: u64 = line
            .trim_start_matches("VmHWM:")
            .trim()
            .strip_suffix(" kB")?
            .parse()
            .ok()?;
        kib.checked_mul(1024)
    }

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

    /// The engine's peak memory stays within the store's cache plus an
    /// allowance, on 5,000,000 and on 25,000,000 deposits. The measurements
    /// are printed: `--nocapture` shows them.
    #[test]
    #[ignore = "cargo test --release -- --ignored"]
    fn memory_stays_within_the_cache_and_an_allowance() {
        if cfg!(debug_assertions) {
            panic!("run on the release build: cargo test --release -- --ignored");
        }
        for rows in [5_000_000, 25_000_000] {
            let started = Instant::now();
            let mut running: Running =
                spawn(engine().arg("-"), move |pipe| generate(rows, pipe)).unwrap();
            let pid = running.child.id();
            let mut peak = 0;
            while running.child.try_wait().unwrap().is_none() {
                peak = peak_resident_bytes(pid).unwrap_or(peak).max(peak);
                thread::sleep(Duration::from_millis(10));
            }
            let ran = running.wait().unwrap();
            let elapsed = started.elapsed();

            let started = Instant::now();
            generate(rows, BufWriter::new(File::create("/dev/null").unwrap())).unwrap();
            let generator = started.elapsed();
            println!(
                "{rows} deposits: peak resident set {} MiB, engine {:.1} s, generator alone \
                 {:.1} s",
                peak / (1024 * 1024),
                elapsed.as_secs_f64(),
                generator.as_secs_f64()
            );

            assert!(ran.status.success(), "{ran:?}");
            let accounts = accounts(&ran.stdout).unwrap();
            assert_eq!(accounts.len(), 1_000);
            let each = rust_decimal::Decimal::from(rows / 1_000);
            for (client, balances) in &accounts {
                assert!((1..=1_000).contains(client), "{client}");
                assert_eq!(balances.available, each, "{client}");
                assert!(balances.held.is_zero(), "{client}");
                assert_eq!(balances.total, each, "{client}");
                assert!(!balances.locked, "{client}");
            }
            assert!(peak > 0, "no peak resident set was read");
            assert!(
                peak <= CACHE_BYTES + ALLOWANCE_BYTES,
                "{rows} deposits: peak resident set {peak} bytes"
            );
        }
    }

    /// The history is a file without a name in the temporary directory,
    /// which grows while the engine runs, and which nothing leaves behind:
    /// neither a run that finishes nor one that is killed.
    #[test]
    #[ignore = "cargo test --release -- --ignored"]
    fn no_history_file_outlives_the_run() {
        if cfg!(debug_assertions) {
            panic!("run on the release build: cargo test --release -- --ignored");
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
        assert!(ran.status.success(), "{ran:?}");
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
        while deleted_file_size(pid, &dir).is_none_or(|size| size <= 64 * 1024 * 1024) {
            assert!(
                running.child.try_wait().unwrap().is_none(),
                "the run ended before its file grew past 64 MiB"
            );
            thread::sleep(Duration::from_millis(10));
        }
        running.child.kill().unwrap();
        let ran = running.wait().unwrap();
        assert!(!ran.status.success(), "{ran:?}");
        assert!(is_empty(&dir));
    }
}
