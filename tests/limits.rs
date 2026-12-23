//! System tests of the limits of a run: the rate at which the engine
//! processes its rows, and the temporary disk space that its history takes.
//! Both run on the release build and Linux, and the rate only passes on a
//! machine as fast as the one the limit was set on.

mod common;

/// Runs on the release build and Linux, which can limit the size of the
/// files that the engine writes.
#[cfg(target_os = "linux")]
mod release {
    use std::fs::File;
    use std::io::BufWriter;
    use std::time::{Duration, Instant};

    use rust_decimal::Decimal;

    use crate::common::{Ran, accounts, engine, engine_after, file_size_limit, generate, spawn};

    /// Checks that a run on `rows` generated deposits of 1.0 completed, and
    /// wrote the accounts of the clients 1 to 1,000, each with `rows / 1,000`
    /// available and in total, none held, and not locked.
    fn assert_generated_accounts(ran: &Ran, rows: u64) -> Result<(), String> {
        if !ran.status.success() || !ran.stderr.is_empty() {
            return Err(format!("{}: {}", ran.status, ran.stderr));
        }
        let accounts = accounts(&ran.stdout)?;
        let each = Decimal::from(rows / 1_000);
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

    /// The engine processes 25,000,000 deposits at more than 80,000 rows a
    /// second, in less than 312.5 s, with no other work running; and the
    /// generator alone writes them in less than a tenth of that time, so
    /// that the rate is the engine's. The times are printed: `--nocapture`
    /// shows them.
    #[test]
    #[ignore = "cargo test --release -- --ignored --test-threads=1"]
    fn twenty_five_million_deposits_run_at_more_than_80_000_rows_a_second() {
        if cfg!(debug_assertions) {
            panic!("run on the release build: cargo test --release -- --ignored --test-threads=1");
        }
        const ROWS: u64 = 25_000_000;
        let started = Instant::now();
        let running = spawn(engine().arg("-"), |pipe| generate(ROWS, pipe)).unwrap();
        let ran = running.wait().unwrap();
        let engine_time = started.elapsed();

        let started = Instant::now();
        generate(ROWS, BufWriter::new(File::create("/dev/null").unwrap())).unwrap();
        let generator_time = started.elapsed();
        println!(
            "{ROWS} deposits: engine {:.1} s, {:.0} rows a second; generator alone {:.1} s",
            engine_time.as_secs_f64(),
            ROWS as f64 / engine_time.as_secs_f64(),
            generator_time.as_secs_f64()
        );

        assert_generated_accounts(&ran, ROWS).unwrap();
        assert!(
            engine_time < Duration::from_millis(312_500),
            "{engine_time:?}"
        );
        assert!(
            generator_time < engine_time / 10,
            "generator {generator_time:?}, engine {engine_time:?}"
        );
    }

    /// The history's file stays within 1 MiB and 128 bytes for each
    /// transaction ID, on inputs far from the capacity of a run, where the
    /// fixed 1 MiB weighs most: the file size limit lets the engine write no
    /// more, and each run completes.
    #[test]
    #[ignore = "cargo test --release -- --ignored --test-threads=1"]
    fn the_history_file_stays_within_its_disk_allowance() {
        if cfg!(debug_assertions) {
            panic!("run on the release build: cargo test --release -- --ignored --test-threads=1");
        }
        for (rows, blocks) in [(1_000, 2_298), (100_000, 27_048), (5_000_000, 1_252_048)] {
            let limit = file_size_limit(1024 * 1024 + 128 * rows).unwrap();
            assert_eq!(limit, format!("ulimit -f {blocks} && trap '' XFSZ"));
            let running = spawn(engine_after(&limit).arg("-"), move |pipe| {
                generate(rows, pipe)
            })
            .unwrap();
            let ran = running.wait().unwrap();
            assert_generated_accounts(&ran, rows)
                .unwrap_or_else(|error| panic!("{rows} deposits: {error}"));
        }
    }
}
