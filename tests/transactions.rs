//! System tests of the transactions: the order in which the rows are
//! processed, each rule applied and rejected, the reports of rejected
//! transactions, the capacity of a run, and separate runs on inputs split
//! by client.

mod common;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use common::{INPUT_HEADER, accounts, deposits, engine, expected, run, scrambled, spawn};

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

/// A generator of pseudo-random numbers, SplitMix64: the same seed draws the
/// same numbers on every machine.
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
    fn pick(&mut self, items: &[u64]) -> Option<u64> {
        let len = u64::try_from(items.len()).ok()?;
        if len == 0 {
            return None;
        }
        let index = usize::try_from(self.below(len)).ok()?;
        items.get(index).copied()
    }
}

/// The rows of the input split by client: 1,000,000 rows for the client IDs
/// 1 to 100.
const SPLIT_ROWS: u64 = 1_000_000;

/// The seed of the rows of the input split by client.
const SPLIT_SEED: u64 = 20_261_223;

/// The transaction IDs from which a dispute, resolve or chargeback draws one
/// that no row has: no deposit or withdrawal takes an ID this large.
const UNUSED_IDS: u64 = 4_000_000_000;

/// The transaction IDs that the deposits and withdrawals of each client have
/// taken, and those of its withdrawals.
#[derive(Default)]
struct Taken {
    /// The IDs of the client's deposits and withdrawals.
    ids: Vec<u64>,
    /// The IDs of the client's withdrawals.
    withdrawals: Vec<u64>,
}

/// Draws one row of the input split by client, for `client`, whose IDs are
/// in `taken`, with `next_id` the next new transaction ID.
///
/// A row is a deposit or a withdrawal, with an amount from 0.0001 to 100, or
/// a dispute, resolve or chargeback of a withdrawal of the same client
/// written before it. So that each condition that rejects a transaction
/// rejects some rows, some deposits and withdrawals have an amount above
/// the limit, or none, or the transaction ID of an earlier deposit or
/// withdrawal of the same client; some disputes, resolves and chargebacks
/// reference a transaction ID that no row has; and the chargebacks, which
/// lock their accounts, are rare. The other deposits and withdrawals have
/// new transaction IDs.
fn split_row(random: &mut SplitMix64, client: u64, taken: &mut Taken, next_id: &mut u64) -> String {
    let kind = random.below(10_000);
    if kind < 8_000 {
        let kind = if kind < 4_500 {
            "deposit"
        } else {
            "withdrawal"
        };
        let repeated = if random.chance(100) {
            random.pick(&taken.ids)
        } else {
            None
        };
        let tx = repeated.unwrap_or_else(|| {
            *next_id += 1;
            *next_id
        });
        if repeated.is_none() {
            taken.ids.push(tx);
            if kind == "withdrawal" {
                taken.withdrawals.push(tx);
            }
        }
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
    } else {
        random.pick(&taken.withdrawals)
    };
    let tx = referenced.unwrap_or_else(|| UNUSED_IDS + random.below(1_000_000));
    format!("{kind}, {client}, {tx},")
}

/// Draws the input of `SPLIT_ROWS` rows for the client IDs 1 to 100 into
/// `w.csv` in `dir`, and splits it into `a.csv`, the rows of the clients 1
/// to 50, and `b.csv`, those of the clients 51 to 100, in the order of
/// `w.csv`; each starts with the header row. Gives the paths of the three.
fn draw_split_inputs(dir: &Path) -> io::Result<(PathBuf, PathBuf, PathBuf)> {
    let paths = (dir.join("w.csv"), dir.join("a.csv"), dir.join("b.csv"));
    let mut w = BufWriter::new(File::create(&paths.0)?);
    let mut a = BufWriter::new(File::create(&paths.1)?);
    let mut b = BufWriter::new(File::create(&paths.2)?);
    for out in [&mut w, &mut a, &mut b] {
        writeln!(out, "{INPUT_HEADER}")?;
    }
    let mut random = SplitMix64(SPLIT_SEED);
    let mut taken: BTreeMap<u64, Taken> = BTreeMap::new();
    let mut next_id = 0;
    for _ in 0..SPLIT_ROWS {
        let client = 1 + random.below(100);
        let row = split_row(
            &mut random,
            client,
            taken.entry(client).or_default(),
            &mut next_id,
        );
        writeln!(w, "{row}")?;
        writeln!(if client <= 50 { &mut a } else { &mut b }, "{row}")?;
    }
    for out in [&mut w, &mut a, &mut b] {
        out.flush()?;
    }
    Ok(paths)
}

/// The reports of standard error, each without the line number that starts
/// it, sorted: what a run on another input with the same rows of a client
/// reports alike.
fn reports_without_line_numbers(stderr: &str) -> Result<Vec<&str>, String> {
    let mut reports = stderr
        .lines()
        .map(|line| {
            line.strip_prefix("line ")
                .and_then(|rest| rest.split_once(": "))
                .map(|(_, report)| report)
                .ok_or_else(|| format!("not a report: {line:?}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    reports.sort_unstable();
    Ok(reports)
}

/// Two runs at the same time, on inputs that hold the rows of different
/// clients, give together the accounts and the reports of one run on an
/// input that holds all their rows, in which each condition that an input
/// can meet rejects some.
#[test]
#[ignore = "cargo test --release -- --ignored --test-threads=1"]
fn separate_runs_on_inputs_split_by_client_give_the_same_results() {
    if cfg!(debug_assertions) {
        panic!("run on the release build: cargo test --release -- --ignored --test-threads=1");
    }
    let dir = tempfile::tempdir().unwrap();
    let (w, a, b) = draw_split_inputs(dir.path()).unwrap();

    let whole = spawn(engine().arg(&w), |_| Ok(())).unwrap().wait().unwrap();
    let mut on_a = spawn(engine().arg(&a), |_| Ok(())).unwrap();
    let on_b = spawn(engine().arg(&b), |_| Ok(())).unwrap();
    assert!(
        on_a.child.try_wait().unwrap().is_none(),
        "the run on A ended before the run on B started"
    );
    let on_a = on_a.wait().unwrap();
    let on_b = on_b.wait().unwrap();

    for ran in [&whole, &on_a, &on_b] {
        assert!(ran.status.success(), "{}", ran.status);
    }
    let mut together = accounts(&on_a.stdout).unwrap();
    together.extend(accounts(&on_b.stdout).unwrap());
    assert_eq!(together, accounts(&whole.stdout).unwrap());

    let apart = format!("{}{}", on_a.stderr, on_b.stderr);
    let apart_reports = reports_without_line_numbers(&apart).unwrap();
    let whole_reports = reports_without_line_numbers(&whole.stderr).unwrap();
    assert!(
        apart_reports == whole_reports,
        "{} reports apart, {} together",
        apart_reports.len(),
        whole_reports.len()
    );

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
        let count = whole_reports
            .iter()
            .filter(|report| report.ends_with(&format!(": {condition}")))
            .count();
        println!("{count} rows rejected: {condition}");
        assert!(count > 0, "no row rejected: {condition}");
    }
    let locked = together.values().filter(|balances| balances.locked).count();
    println!("{} accounts, {locked} locked", together.len());
}

/// Once the deposits and withdrawals before it have 50,000,000 distinct
/// transaction IDs, rejected ones included, the run stops at a deposit or
/// a withdrawal with a new one, even one that a rule would reject, with its
/// line number and the capacity; the rows that add no ID are processed as
/// before it.
#[test]
#[ignore = "cargo test --release -- --ignored --test-threads=1"]
fn a_new_transaction_id_past_the_capacity_stops_the_run() {
    if cfg!(debug_assertions) {
        panic!("run on the release build: cargo test --release -- --ignored --test-threads=1");
    }
    // The transaction ID of the first generated deposit, line 7.
    let first = scrambled(1);
    let running = spawn(engine().arg("-"), move |pipe| {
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
