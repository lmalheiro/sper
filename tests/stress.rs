//! System tests on large inputs, which take minutes: the capacity of a run;
//! the memory and the temporary disk space at the volume limit, and the
//! disk space on smaller inputs; the files that a run leaves; the
//! processing rate; and a run that a history store that cannot grow stops
//! part-way.
//!
//! They need the release build, and Linux, whose `/proc` shows the engine's
//! memory and files. Only the feature `stress` builds them, and they run
//! alone, one at a time, so that no test measures a time or a peak while
//! another runs:
//!
//! ```text
//! cargo test --release --features stress --test stress -- --test-threads=1
//! ```
//!
//! `TMPDIR` must name a directory on a disk with at least 8 GiB free. Each
//! test prints what it measures, which `--nocapture` shows.
#![cfg(target_os = "linux")]

mod common;

use std::fs::{self, File};
use std::io::{self, BufWriter};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;

use common::{
    INPUT_HEADER, OpenFile, Ran, accounts, deposits, engine, engine_after, file_bytes,
    file_size_limit, hold, mixed, open_files, scrambled, spawn, stress,
};

/// A mebibyte, in bytes.
const MIB: u64 = 1024 * 1024;

/// The part of the temporary disk space for the history stores that does
/// not depend on the input: 2.5 MiB.
const DISK_FIXED: u64 = 2_621_440;

/// The part of the temporary disk space for the history stores for each
/// transaction ID of the deposits and withdrawals: 128 bytes.
const DISK_PER_ID: u64 = 128;

/// The most memory that a run may take, as its peak resident set size:
/// 512 MiB.
const MEMORY_LIMIT: u64 = 512 * MIB;

/// The number of shards of a run, each with a history store in a file of
/// its own.
const SHARDS: usize = 32;

/// An error on a build with debug assertions, which is not the release
/// build that the limits are set for: each test unwraps it first, and so
/// fails at once on any other build.
fn release_build() -> Result<(), &'static str> {
    if cfg!(debug_assertions) {
        return Err(
            "run on the release build: cargo test --release --features stress --test stress -- \
             --test-threads=1",
        );
    }
    Ok(())
}

/// Checks that a run on `groups` groups of the reference workload completed,
/// with nothing on standard error, and wrote the accounts of the clients 1
/// to 1,000, each with available and total `groups` / 1,000, held 0, and
/// not locked.
fn check_mixed_run(ran: &Ran, groups: u64) -> Result<(), String> {
    if !ran.status.success() || !ran.stderr.is_empty() {
        return Err(format!("{}: {}", ran.status, ran.stderr));
    }
    let accounts = accounts(&ran.stdout)?;
    let each = Decimal::from(groups / 1_000);
    let clients: Vec<u16> = accounts.keys().copied().collect();
    if clients != (1..=1_000).collect::<Vec<u16>>() {
        return Err(format!(
            "{} accounts, not those of 1 to 1,000",
            clients.len()
        ));
    }
    match accounts.iter().find(|(_, balances)| {
        balances.available != each
            || !balances.held.is_zero()
            || balances.total != each
            || balances.locked
    }) {
        Some((client, balances)) => Err(format!("client {client}: {balances:?}")),
        None => Ok(()),
    }
}

/// Whether `dir` has no entry.
fn is_empty(dir: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(dir)?.next().is_none())
}

/// Once the deposits and withdrawals before it have 50,000,000 distinct
/// transaction IDs, rejected ones included, the run stops at a deposit or
/// a withdrawal with a new one, even one that a rule would reject, with its
/// line number and the capacity; the rows that add no ID are processed as
/// before it.
#[test]
fn a_new_transaction_id_past_the_capacity_stops_the_run() {
    release_build().unwrap();
    // The transaction ID of the first generated deposit, line 7.
    let first = scrambled(1);
    let started = Instant::now();
    let running = spawn(engine().arg("-"), move |pipe, _| {
        writeln!(pipe, "{INPUT_HEADER}")?;
        pipe.write_all(
            b"deposit, 1001, 1, 10.0\n\
              withdrawal, 1001, 2, 5.0\n\
              dispute, 1001, 2,\n\
              chargeback, 1001, 2,\n\
              withdrawal, 1002, 3, 1.0\n",
        )?;
        deposits(1..=49_999_997, pipe)?;
        write!(
            pipe,
            "deposit, 1, {first}, 1.0\n\
             dispute, 1, 4294967295,\n\
             deposit, 1001, 0, 1.0\n\
             deposit, 1, {first}, 1.0\n"
        )
    })
    .unwrap();
    let ran = running.wait().unwrap();
    println!(
        "capacity: stopped after {:.1} s",
        started.elapsed().as_secs_f64()
    );
    assert_eq!(ran.stdout, b"");
    assert_eq!(
        ran.stderr,
        format!(
            "line 6: rejected withdrawal, client 1002, tx 3: the available funds do not cover \
             it\n\
             line 50000004: rejected deposit, client 1, tx {first}: its transaction ID is not \
             new\n\
             line 50000005: rejected dispute, client 1, tx 4294967295: it references no \
             transaction\n\
             line 50000006 is past the capacity of a run: 50000000 transaction IDs of deposits \
             and withdrawals\n"
        )
    );
    assert!(!ran.status.success(), "{}", ran.status);
}

/// At the volume limit, 50,000,000 transaction IDs, half of them those of
/// withdrawals under dispute, with an account for each of the 65,536 client
/// IDs, the engine's peak resident set size stays within 512 MiB, and the
/// files of the history stores within 2.5 MiB and 128 bytes for each
/// transaction ID; and the accounts are right. The peaks and the time are
/// printed.
#[test]
fn memory_and_disk_stay_within_their_limits_at_the_volume_limit() {
    release_build().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    let held = dir.clone();
    let started = Instant::now();
    let running = spawn(engine().arg("-").env("TMPDIR", &dir), move |pipe, pid| {
        stress(pipe)?;
        hold(pid, &held);
        Ok(())
    })
    .unwrap();
    let (ran, peaks) = running.watch(&dir).unwrap();
    println!(
        "stress input: peak resident set {} MiB, files {} MiB, engine {:.1} s",
        peaks.resident / MIB,
        peaks.files / MIB,
        started.elapsed().as_secs_f64()
    );

    assert!(ran.status.success(), "{}: {}", ran.status, ran.stderr);
    assert_eq!(ran.stderr, "");
    let accounts = accounts(&ran.stdout).unwrap();
    assert_eq!(accounts.len(), 65_536);
    for (&client, balances) in &accounts {
        let groups = Decimal::from(if client <= 30_783 { 382 } else { 381 });
        assert_eq!(balances.available, groups, "{client}");
        assert_eq!(balances.held, groups, "{client}");
        assert_eq!(balances.total, groups + groups, "{client}");
        assert!(!balances.locked, "{client}");
    }
    assert!(peaks.resident > 0 && peaks.files > 0, "{peaks:?}");
    let disk_limit = DISK_FIXED + DISK_PER_ID * 50_000_000;
    assert_eq!(disk_limit, 6_402_621_440);
    assert!(
        peaks.files <= disk_limit,
        "files of {} bytes, past {disk_limit}",
        peaks.files
    );
    assert!(
        peaks.resident <= MEMORY_LIMIT,
        "peak resident set {} bytes",
        peaks.resident
    );
}

/// On inputs far from the volume limit, where the fixed 2.5 MiB weighs
/// most, the files of the history stores stay within 2.5 MiB and 128 bytes
/// for each transaction ID, and the accounts are right. The largest totals
/// are printed.
#[test]
fn the_files_of_the_stores_stay_within_their_disk_allowance() {
    release_build().unwrap();
    for (groups, limit) in [
        (1_000, 2_877_440),
        (100_000, 28_221_440),
        (2_500_000, 642_621_440),
    ] {
        // Each group has two transaction IDs.
        assert_eq!(limit, DISK_FIXED + DISK_PER_ID * 2 * groups);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let held = dir.clone();
        let running = spawn(engine().arg("-").env("TMPDIR", &dir), move |pipe, pid| {
            mixed(groups, pipe)?;
            hold(pid, &held);
            Ok(())
        })
        .unwrap();
        let (ran, peaks) = running.watch(&dir).unwrap();
        println!(
            "{groups} groups: files {} bytes, of {limit} allowed",
            peaks.files
        );
        check_mixed_run(&ran, groups).unwrap_or_else(|error| panic!("{groups} groups: {error}"));
        assert!(peaks.files > 0, "{groups} groups: no file read");
        assert!(
            peaks.files <= limit,
            "{groups} groups: files of {} bytes",
            peaks.files
        );
    }
}

/// The history stores are files with no name in the temporary directory,
/// one for each shard, which grow while the engine runs; nothing is left in
/// the directory once the run ends, whether it finishes or is killed.
#[test]
fn no_history_file_outlives_the_run() {
    release_build().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();

    // A run that finishes. The totals are those read while the engine held
    // the files of all the shards open.
    let mut running = spawn(engine().arg("-").env("TMPDIR", &dir), |pipe, _| {
        mixed(1_250_000, pipe)
    })
    .unwrap();
    let pid = running.child.id();
    let mut totals = Vec::new();
    while running.child.try_wait().unwrap().is_none() {
        assert!(
            is_empty(&dir).unwrap(),
            "the temporary directory has an entry"
        );
        let files = open_files(pid, &dir).unwrap_or_default();
        assert!(files.len() <= SHARDS, "{files:?}");
        assert!(files.iter().all(OpenFile::is_deleted), "{files:?}");
        if files.len() == SHARDS {
            totals.push(files.iter().map(|file| file.bytes).sum::<u64>());
        }
        thread::sleep(Duration::from_millis(10));
    }
    let ran = running.wait().unwrap();
    println!(
        "a run that finishes: {} readings of {SHARDS} files, from {:?} to {:?} bytes",
        totals.len(),
        totals.first(),
        totals.last()
    );
    check_mixed_run(&ran, 1_250_000).unwrap();
    assert!(
        totals.windows(2).any(|pair| pair[0] < pair[1]),
        "the files did not grow: {} readings",
        totals.len()
    );
    assert!(is_empty(&dir).unwrap());

    // A run killed part-way, once its files have grown past 16 MiB.
    let mut running = spawn(engine().arg("-").env("TMPDIR", &dir), |pipe, _| {
        mixed(1_250_000, pipe)
    })
    .unwrap();
    let pid = running.child.id();
    while file_bytes(pid, &dir).is_none_or(|bytes| bytes <= 16 * MIB) {
        assert!(
            running.child.try_wait().unwrap().is_none(),
            "the run ended before its files grew past 16 MiB"
        );
        thread::sleep(Duration::from_millis(10));
    }
    running.child.kill().unwrap();
    let ran = running.wait().unwrap();
    assert!(!ran.status.success(), "{}: {}", ran.status, ran.stderr);
    assert!(is_empty(&dir).unwrap());
}

/// The engine processes 25,000,000 rows of the reference workload at more
/// than 80,000 rows a second, in less than 312.5 s, with no other work
/// running; and the generator alone writes them in less than a tenth of
/// that time, so that the rate is the engine's. The times are printed.
#[test]
fn twenty_five_million_rows_run_at_more_than_80_000_rows_a_second() {
    release_build().unwrap();
    const GROUPS: u64 = 6_250_000;
    const ROWS: u64 = 4 * GROUPS;
    let started = Instant::now();
    let running = spawn(engine().arg("-"), |pipe, _| mixed(GROUPS, pipe)).unwrap();
    let ran = running.wait().unwrap();
    let engine_time = started.elapsed();

    let started = Instant::now();
    mixed(GROUPS, BufWriter::new(File::create("/dev/null").unwrap())).unwrap();
    let generator_time = started.elapsed();
    println!(
        "{ROWS} rows: engine {:.1} s, {:.0} rows a second; generator alone {:.1} s",
        engine_time.as_secs_f64(),
        ROWS as f64 / engine_time.as_secs_f64(),
        generator_time.as_secs_f64()
    );

    check_mixed_run(&ran, GROUPS).unwrap();
    assert!(
        engine_time < Duration::from_millis(312_500),
        "{engine_time:?}"
    );
    assert!(
        generator_time < engine_time / 10,
        "generator {generator_time:?}, engine {engine_time:?}"
    );
}

/// A history store that cannot grow past a file size limit of 1 MiB stops
/// the run part-way, with one line that gives the operating system's reason
/// and nothing on standard output; the writer then ends on a broken pipe.
#[test]
fn a_history_that_cannot_grow_stops_the_run_part_way() {
    release_build().unwrap();
    let limit = file_size_limit(MIB).unwrap();
    assert_eq!(limit, "ulimit -f 2048 && trap '' XFSZ");
    let running = spawn(engine_after(&limit).arg("-"), |pipe, _| {
        mixed(2_500_000, pipe)
    })
    .unwrap();
    let ran = running.wait().unwrap();
    println!("stopped part-way: {}", ran.stderr.trim_end());
    assert_eq!(ran.stdout, b"", "{}", ran.stderr);
    assert!(
        ran.stderr
            .starts_with("cannot write the transaction history: "),
        "{}",
        ran.stderr
    );
    assert!(ran.stderr.ends_with("(os error 27)\n"), "{}", ran.stderr);
    assert_eq!(ran.stderr.lines().count(), 1, "{}", ran.stderr);
    assert!(!ran.status.success(), "{}", ran.status);
}
