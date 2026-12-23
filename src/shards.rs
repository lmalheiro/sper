//! Sharing the rows of a run among its shards, and taking their outcomes
//! back in input order.
//!
//! A shard holds the accounts of some clients and the history store of their
//! withdrawals, in an [`Engine`]. The client ID alone gives a client's shard,
//! [`shard_of`], so all the rows of a client go to one shard. [`Shards`]
//! starts a worker thread for each shard, which owns the shard's engine while
//! it runs; hands each row to the worker of its client's shard; and gives the
//! outcome of each row back in input order, as [`RowOutcome`].
//!
//! The threads share no value and lock none: the rows go to a worker through
//! a channel of its own, and their outcomes come back through another. A
//! worker processes the rows of its shard in the order in which it is handed
//! them, so each client's rows are decided in input order.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::num::NonZeroUsize;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, Scope, ScopedJoinHandle};

use crate::engine::{Engine, Outcome, Rejection};
use crate::history::HistoryError;
use crate::input::{Row, TransactionType};

/// The number of shards of a run: 32.
pub const SHARDS: NonZeroUsize = match NonZeroUsize::new(32) {
    Some(shards) => shards,
    None => NonZeroUsize::MIN,
};

/// The most jobs that the channel to a worker holds: 1,024. Handing a row on
/// to a worker whose channel is full waits until the worker takes a job.
const JOB_QUEUE: usize = 1_024;

/// The most rows handed on whose outcomes have not been given back: 65,536.
/// Handing another row on first takes the outcome of the oldest.
const PENDING_LIMIT: usize = 65_536;

/// The multiplier of the Fibonacci hashing of a client ID: two to the power
/// 32 divided by the golden ratio, rounded down.
const FIBONACCI: u32 = 2_654_435_769;

/// The shard of the client ID `client`, among `shards` shards: a number from
/// 0 to `shards` - 1, or 0 if `shards` is 0.
///
/// The client ID times [`FIBONACCI`], modulo two to the power 32, is a hash
/// `h`, and the shard is `h` times `shards`, divided by two to the power 32
/// and rounded down: for 32 shards, the top five bits of `h`. Fibonacci
/// hashing spreads client IDs that follow one another, or that differ by a
/// multiple of the number of shards, over all the shards. The product is
/// taken as a `u64`, which holds it for any number of shards up to two to
/// the power 32; it wraps rather than overflow for more, and the shard is
/// still below their number.
pub fn shard_of(client: u16, shards: usize) -> usize {
    let hash = u64::from(u32::from(client).wrapping_mul(FIBONACCI));
    let shard = hash.wrapping_mul(shards as u64) >> 32;
    shard as usize
}

/// A row handed on to the worker of its client's shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Job {
    /// The row.
    row: Row,
    /// Whether the transaction ID of a deposit or a withdrawal is new.
    new_id: bool,
}

/// The report of a rejected transaction: its row's line number, its type,
/// client ID and transaction ID, and the condition that rejected it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// The row's line number in the input.
    line: u64,
    /// The type of the transaction.
    kind: TransactionType,
    /// The client ID.
    client: u16,
    /// The transaction ID.
    tx: u32,
    /// The condition that rejected the transaction.
    rejection: Rejection,
}

impl Report {
    /// The report of `row`, which `rejection` rejected.
    fn new(row: &Row, rejection: Rejection) -> Report {
        Report {
            line: row.line,
            kind: row.record.kind,
            client: row.record.client,
            tx: row.record.tx,
            rejection,
        }
    }
}

impl fmt::Display for Report {
    /// Writes the report as one line, without its line break, such as
    /// `line 5: rejected withdrawal, client 2, tx 4: the available funds do
    /// not cover it`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}: rejected {}, client {}, tx {}: {}",
            self.line, self.kind, self.client, self.tx, self.rejection
        )
    }
}

/// The outcome of a row handed on to a shard.
#[derive(Debug)]
pub enum RowOutcome {
    /// The transaction was applied.
    Applied,
    /// The transaction was rejected, with its report.
    Rejected(Report),
    /// The shard's history store failed at the row.
    Failed(HistoryError),
    /// The shard's worker ended before it gave the row's outcome, which
    /// only a panic makes it do.
    Lost,
}

/// The workers of the shards, the channels to and from them, and the rows
/// handed on whose outcomes have not been given back.
///
/// The workers run within the scope of `std::thread::scope`, which ends
/// them before it returns, however the run ends.
#[derive(Debug)]
pub struct Shards<'scope> {
    /// The senders of jobs to the workers, in the order of the shards.
    jobs: Vec<SyncSender<Job>>,
    /// The receivers of outcomes from the workers, in the order of the
    /// shards.
    outcomes: Vec<Receiver<RowOutcome>>,
    /// The shard of each row handed on whose outcome has not been given back,
    /// in input order.
    pending: VecDeque<usize>,
    /// The handles of the workers, in the order of the shards.
    workers: Vec<ScopedJoinHandle<'scope, Engine>>,
}

impl<'scope> Shards<'scope> {
    /// Starts a worker for each engine of `engines`, in turn, within `scope`:
    /// the number of shards is the number of engines.
    ///
    /// Each worker is a thread named `shard` and its number, started with
    /// `thread::Builder::spawn_scoped`, which gives an error, rather than
    /// panicking, when the operating system cannot start a thread. If a
    /// worker cannot be started, the channels made so far are dropped, which
    /// ends the workers started, and they are joined before the error is
    /// given.
    pub fn start<'env>(
        scope: &'scope Scope<'scope, 'env>,
        engines: Vec<Engine>,
    ) -> io::Result<Shards<'scope>> {
        let mut shards = Shards {
            jobs: Vec::with_capacity(engines.len()),
            outcomes: Vec::with_capacity(engines.len()),
            pending: VecDeque::new(),
            workers: Vec::with_capacity(engines.len()),
        };
        for (number, engine) in engines.into_iter().enumerate() {
            let (job_sender, job_receiver) = mpsc::sync_channel(JOB_QUEUE);
            let (outcome_sender, outcome_receiver) = mpsc::channel();
            let started = thread::Builder::new()
                .name(format!("shard {number}"))
                .spawn_scoped(scope, move || work(engine, job_receiver, outcome_sender));
            match started {
                Ok(worker) => {
                    shards.jobs.push(job_sender);
                    shards.outcomes.push(outcome_receiver);
                    shards.workers.push(worker);
                }
                Err(error) => {
                    drop(shards.finish());
                    return Err(error);
                }
            }
        }
        Ok(shards)
    }

    /// Hands `row` on to the worker of its client's shard, with whether the
    /// transaction ID of a deposit or a withdrawal is new, and gives the
    /// outcome of the oldest pending row, if it took one first.
    ///
    /// If [`PENDING_LIMIT`] rows are pending, it first takes the outcome of
    /// the oldest, as [`Shards::settle`] does. It waits while the worker's
    /// channel is full. A send to a worker that has ended fails, and gives
    /// no error here: the row stays pending, and `settle` finds that its
    /// outcome is lost.
    pub fn dispatch(&mut self, row: Row, new_id: bool) -> Option<RowOutcome> {
        let settled = if self.pending.len() >= PENDING_LIMIT {
            self.settle()
        } else {
            None
        };
        let shard = shard_of(row.record.client, self.jobs.len());
        if let Some(jobs) = self.jobs.get(shard) {
            // A failed send gives the job back, which is dropped: see above.
            let _ = jobs.send(Job { row, new_id });
        }
        self.pending.push_back(shard);
        settled
    }

    /// Takes the outcome of the oldest pending row, waiting for it, or gives
    /// `None` if no row is pending.
    ///
    /// A worker gives back the outcomes of its rows in the order in which it
    /// is handed them, so the next outcome on the oldest row's shard is that
    /// row's. If that shard's channel is closed and empty, its worker ended
    /// before it gave the outcome, which is [`RowOutcome::Lost`]: a worker
    /// ends before its channel of jobs closes only by a panic.
    pub fn settle(&mut self) -> Option<RowOutcome> {
        let shard = self.pending.pop_front()?;
        let outcome = self
            .outcomes
            .get(shard)
            .and_then(|outcomes| outcomes.recv().ok());
        Some(outcome.unwrap_or(RowOutcome::Lost))
    }

    /// Ends the workers and gives their engines back, in the order of the
    /// shards, or `None` if a worker panicked.
    ///
    /// It drops the receivers of outcomes, so that a worker still at the
    /// rows of a stopped run stops processing them, then the senders of
    /// jobs, which closes each worker's channel, and joins every worker.
    pub fn finish(self) -> Option<Vec<Engine>> {
        let Shards {
            jobs,
            outcomes,
            pending: _,
            workers,
        } = self;
        drop(outcomes);
        drop(jobs);
        let mut engines = Vec::with_capacity(workers.len());
        let mut panicked = false;
        for worker in workers {
            match worker.join() {
                Ok(engine) => engines.push(engine),
                Err(_) => panicked = true,
            }
        }
        (!panicked).then_some(engines)
    }
}

/// The loop of a worker: processes each job that it receives with its
/// engine, in the order received, and sends back the outcome of each, until
/// its channel of jobs is closed and empty; then gives its engine back.
///
/// After the history store fails at a row, it processes no further job, as
/// the store may not be usable, and only takes the jobs from its channel
/// until the channel closes. A send that fails, as it does once
/// [`Shards::finish`] has dropped the receiver of a stopped run, ends the
/// processing too. The channel of outcomes holds every outcome sent, so the
/// worker never waits to send one.
fn work(mut engine: Engine, jobs: Receiver<Job>, outcomes: Sender<RowOutcome>) -> Engine {
    let mut processing = true;
    for job in &jobs {
        if !processing {
            continue;
        }
        let outcome = match engine.process(&job.row.record, job.new_id) {
            Ok(Outcome::Applied) => RowOutcome::Applied,
            Ok(Outcome::Rejected(rejection)) => {
                RowOutcome::Rejected(Report::new(&job.row, rejection))
            }
            Err(error) => {
                processing = false;
                RowOutcome::Failed(error)
            }
        };
        if outcomes.send(outcome).is_err() {
            processing = false;
        }
    }
    engine
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::str::FromStr;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::thread;

    use rust_decimal::Decimal;

    use super::{Job, PENDING_LIMIT, Report, RowOutcome, SHARDS, Shards, shard_of, work};
    use crate::engine::{Engine, Outcome, Rejection};
    use crate::history::tests::{FailingBackend, settings, store};
    use crate::history::{HistoryError, HistoryStore};
    use crate::input::{InputRecord, Row, TransactionType};

    /// An engine over a history store in memory.
    fn engine() -> Engine {
        Engine::new(store(1_000, 2))
    }

    /// A row of the line `line`.
    fn row(line: u64, kind: TransactionType, client: u16, tx: u32, amount: Option<&str>) -> Row {
        Row {
            line,
            record: InputRecord {
                kind,
                client,
                tx,
                amount: amount.map(|amount| Decimal::from_str(amount).unwrap()),
            },
        }
    }

    /// The report of a rejected row, or `None` for an applied one; a failed
    /// or lost row fails the test.
    fn report(outcome: RowOutcome) -> Option<Report> {
        match outcome {
            RowOutcome::Applied => None,
            RowOutcome::Rejected(report) => Some(report),
            other => panic!("expected an applied or rejected row, got {other:?}"),
        }
    }

    /// The number of each shard's client IDs among `clients`, by shard.
    fn spread(clients: impl Iterator<Item = u16>, shards: usize) -> BTreeMap<usize, usize> {
        let mut counts = BTreeMap::new();
        for client in clients {
            *counts.entry(shard_of(client, shards)).or_default() += 1;
        }
        counts
    }

    /// The shards of the client IDs at either end, and of some others.
    #[test]
    fn each_client_has_a_shard() {
        for shards in [1, 5, 32] {
            assert_eq!(shard_of(0, shards), 0);
            assert!(shard_of(65_535, shards) < shards);
        }
        assert_eq!(shard_of(65_535, 1), 0);
        assert_eq!(shard_of(65_535, 5), 4);
        assert_eq!(shard_of(65_535, 32), 27);
        let shards: Vec<_> = [1, 2, 3, 7, 1_001, 1_002]
            .into_iter()
            .map(|client| shard_of(client, 32))
            .collect();
        assert_eq!(shards, [19, 7, 27, 10, 20, 8]);
        assert_eq!(shard_of(7, 0), 0);
        assert!(shard_of(65_535, usize::MAX) < usize::MAX);
    }

    /// The client IDs spread over every shard, about evenly: all of them,
    /// those of the reference workload, and those of a hundred clients.
    #[test]
    fn client_ids_spread_over_the_shards() {
        let all = spread(0..=u16::MAX, 32);
        assert_eq!(all.len(), 32);
        assert!(all.values().all(|&count| (2_046..=2_050).contains(&count)));

        let thousand = spread(1..=1_000, 32);
        assert_eq!(thousand.len(), 32);
        assert!(thousand.values().all(|&count| (30..=32).contains(&count)));

        let hundred = spread(1..=100, 5);
        assert_eq!(hundred.len(), 5);
        assert!(hundred.values().all(|&count| count == 20));

        let hundred = spread(1..=100, 32);
        assert_eq!(hundred.len(), 32);
        assert!(hundred.values().all(|&count| (2..=4).contains(&count)));

        assert_eq!(spread(0..=u16::MAX, 1).len(), 1);
    }

    /// The rows of a run of `count` rows for a hundred clients, in groups of
    /// five rows of one client: two deposits, a withdrawal, a dispute of the
    /// withdrawal, and a deposit whose transaction ID is not new. Each comes
    /// with whether its transaction ID is new.
    fn rows(count: u64) -> Vec<(Row, bool)> {
        (0..count)
            .map(|i| {
                let client = u16::try_from(1 + (i / 5) % 100).unwrap();
                let tx = u32::try_from(i).unwrap();
                let line = i + 2;
                match i % 5 {
                    0 | 1 => (
                        row(line, TransactionType::Deposit, client, tx, Some("2.0")),
                        true,
                    ),
                    2 => (
                        row(line, TransactionType::Withdrawal, client, tx, Some("1.5")),
                        true,
                    ),
                    3 => (
                        row(line, TransactionType::Dispute, client, tx - 1, None),
                        false,
                    ),
                    _ => (
                        row(line, TransactionType::Deposit, client, 0, Some("1")),
                        false,
                    ),
                }
            })
            .collect()
    }

    /// Rows of a hundred clients, more than can be pending, handed on to
    /// five shards and settled: their outcomes come back in input order, as
    /// one engine gives them when it processes the rows one at a time.
    #[test]
    fn outcomes_come_back_in_input_order() {
        let rows = rows(PENDING_LIMIT as u64 + 10_000);
        let mut one = engine();
        let expected: Vec<Option<Report>> = rows
            .iter()
            .map(
                |(row, new_id)| match one.process(&row.record, *new_id).unwrap() {
                    Outcome::Applied => None,
                    Outcome::Rejected(rejection) => Some(Report::new(row, rejection)),
                },
            )
            .collect();
        assert!(expected.iter().any(Option::is_some));
        assert!(expected.iter().any(Option::is_none));

        let (got, engines) = thread::scope(|scope| {
            let engines = (0..5).map(|_| engine()).collect();
            let mut shards = Shards::start(scope, engines).unwrap();
            let mut got = Vec::new();
            for (index, (row, new_id)) in rows.iter().enumerate() {
                let settled = shards.dispatch(*row, *new_id);
                assert_eq!(settled.is_some(), index >= PENDING_LIMIT, "{index}");
                got.extend(settled.map(report));
            }
            while let Some(outcome) = shards.settle() {
                got.push(report(outcome));
            }
            (got, shards.finish().unwrap())
        });
        assert_eq!(got, expected);

        // The accounts of the engines are those of the one engine.
        let mut accounts: Vec<_> = engines
            .into_iter()
            .flat_map(|engine| engine.into_accounts().unwrap())
            .collect();
        accounts.sort_by_key(|account| account.client());
        let mut one_accounts = one.into_accounts().unwrap();
        one_accounts.sort_by_key(|account| account.client());
        assert_eq!(accounts, one_accounts);
    }

    /// A store that fails at a row gives the row's outcome as `Failed`,
    /// after the outcomes of the rows before it, and `finish` gives the
    /// engines back, with rows left in the channels.
    #[test]
    fn a_failing_store_fails_its_row() {
        let (backend, budget) = FailingBackend::new(u64::MAX);
        let failing = Engine::new(HistoryStore::with_backend(backend, settings(1, 1)).unwrap());
        budget.store(0, Ordering::SeqCst);
        // Of two shards, client 2's is the first and client 1's the second.
        assert_eq!((shard_of(2, 2), shard_of(1, 2)), (0, 1));
        let engines = thread::scope(|scope| {
            let mut shards = Shards::start(scope, vec![engine(), failing]).unwrap();
            for row in [
                row(2, TransactionType::Deposit, 2, 1, Some("5")),
                row(3, TransactionType::Deposit, 1, 2, Some("5")),
                row(4, TransactionType::Withdrawal, 2, 3, Some("1")),
                row(5, TransactionType::Withdrawal, 1, 4, Some("1")),
                row(6, TransactionType::Deposit, 2, 5, Some("1")),
                row(7, TransactionType::Deposit, 1, 6, Some("1")),
            ] {
                assert!(shards.dispatch(row, true).is_none());
            }
            for _ in 0..3 {
                assert!(matches!(shards.settle(), Some(RowOutcome::Applied)));
            }
            let failed = shards.settle();
            assert!(
                matches!(failed, Some(RowOutcome::Failed(HistoryError::Write(_)))),
                "{failed:?}"
            );
            shards.finish().unwrap()
        });
        let mut engines = engines.into_iter();
        let first = engines.next().unwrap();
        let second = engines.next().unwrap();
        assert!(engines.next().is_none());
        assert!(first.into_accounts().is_ok());
        assert!(second.into_accounts().is_err());
    }

    /// `finish`, with rows left in the channels and outcomes not taken,
    /// ends the workers and gives the engines back.
    #[test]
    fn finish_gives_the_engines_back_after_a_stop() {
        let rows = rows(5_000);
        let engines = thread::scope(|scope| {
            let engines = (0..3).map(|_| engine()).collect();
            let mut shards = Shards::start(scope, engines).unwrap();
            for (row, new_id) in &rows {
                assert!(shards.dispatch(*row, *new_id).is_none());
            }
            for _ in 0..10 {
                assert!(shards.settle().is_some());
            }
            shards.finish().unwrap()
        });
        assert_eq!(engines.len(), 3);
        for engine in engines {
            engine.into_accounts().unwrap();
        }
    }

    /// A row whose worker is gone, as after a panic, is lost; with no row
    /// pending, `settle` gives none.
    #[test]
    fn a_row_without_a_worker_is_lost() {
        let (job_sender, job_receiver) = mpsc::sync_channel::<Job>(1);
        let (outcome_sender, outcome_receiver) = mpsc::channel();
        drop(job_receiver);
        drop(outcome_sender);
        let mut shards = Shards {
            jobs: vec![job_sender],
            outcomes: vec![outcome_receiver],
            pending: VecDeque::new(),
            workers: Vec::new(),
        };
        assert!(
            shards
                .dispatch(row(2, TransactionType::Deposit, 1, 1, Some("1")), true)
                .is_none()
        );
        assert!(matches!(shards.settle(), Some(RowOutcome::Lost)));
        assert!(shards.settle().is_none());
        assert!(shards.finish().unwrap().is_empty());
    }

    /// A worker sends back each outcome in the order of its jobs, stops
    /// processing when its outcomes can no longer be sent, and gives its
    /// engine back when its channel of jobs closes.
    #[test]
    fn a_worker_processes_its_jobs_in_order() {
        let (job_sender, job_receiver) = mpsc::sync_channel(8);
        let (outcome_sender, outcome_receiver) = mpsc::channel();
        for job in [
            Job {
                row: row(2, TransactionType::Deposit, 1, 1, Some("1")),
                new_id: true,
            },
            Job {
                row: row(3, TransactionType::Withdrawal, 1, 2, Some("5")),
                new_id: true,
            },
            Job {
                row: row(4, TransactionType::Withdrawal, 1, 3, Some("1")),
                new_id: true,
            },
        ] {
            job_sender.send(job).unwrap();
        }
        drop(job_sender);
        let first = work(engine(), job_receiver, outcome_sender);
        let outcomes: Vec<_> = outcome_receiver.iter().map(report).collect();
        assert_eq!(
            outcomes,
            [
                None,
                Some(Report {
                    line: 3,
                    kind: TransactionType::Withdrawal,
                    client: 1,
                    tx: 2,
                    rejection: Rejection::InsufficientFunds,
                }),
                None,
            ]
        );
        let accounts = first.into_accounts().unwrap();
        assert_eq!(accounts.len(), 1);

        // With the receiver of outcomes gone, the worker processes its first
        // job, whose outcome it cannot send, and no job after it.
        let (job_sender, job_receiver) = mpsc::sync_channel(8);
        let (outcome_sender, outcome_receiver) = mpsc::channel();
        drop(outcome_receiver);
        for tx in 1..=3 {
            job_sender
                .send(Job {
                    row: row(
                        1 + u64::from(tx),
                        TransactionType::Deposit,
                        1,
                        tx,
                        Some("1"),
                    ),
                    new_id: true,
                })
                .unwrap();
        }
        drop(job_sender);
        let second = work(engine(), job_receiver, outcome_sender);
        let accounts = second.into_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].available(), Decimal::ONE);
    }

    /// After its store fails at a row, a worker processes none of the jobs
    /// after it, and sends back no outcome for them.
    #[test]
    fn a_worker_processes_no_job_after_a_failure() {
        let (backend, budget) = FailingBackend::new(u64::MAX);
        let failing = Engine::new(HistoryStore::with_backend(backend, settings(1, 1)).unwrap());
        budget.store(0, Ordering::SeqCst);
        let (job_sender, job_receiver) = mpsc::sync_channel(8);
        let (outcome_sender, outcome_receiver) = mpsc::channel();
        for row in [
            row(2, TransactionType::Deposit, 1, 1, Some("5")),
            row(3, TransactionType::Withdrawal, 1, 2, Some("1")),
            row(4, TransactionType::Deposit, 1, 3, Some("1")),
            row(5, TransactionType::Withdrawal, 1, 4, Some("1")),
        ] {
            job_sender.send(Job { row, new_id: true }).unwrap();
        }
        drop(job_sender);
        let engine = work(failing, job_receiver, outcome_sender);
        let outcomes: Vec<_> = outcome_receiver.iter().collect();
        assert_eq!(outcomes.len(), 2, "{outcomes:?}");
        assert!(matches!(outcomes[0], RowOutcome::Applied));
        assert!(matches!(
            outcomes[1],
            RowOutcome::Failed(HistoryError::Write(_))
        ));
        assert!(matches!(
            engine.into_accounts(),
            Err(HistoryError::Unusable)
        ));
    }

    /// The report of a rejected row, as standard error gives it.
    #[test]
    fn a_report_displays_as_one_line() {
        let row = row(5, TransactionType::Withdrawal, 2, 4, Some("9"));
        assert_eq!(
            Report::new(&row, Rejection::InsufficientFunds).to_string(),
            "line 5: rejected withdrawal, client 2, tx 4: the available funds do not cover it"
        );
    }

    /// A run has 32 shards.
    #[test]
    fn a_run_has_32_shards() {
        assert_eq!(SHARDS.get(), 32);
    }
}
