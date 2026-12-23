//! The transaction history: every deposit and withdrawal that the engine has
//! read, applied or rejected, kept for the whole run.
//!
//! A dispute may reference any earlier withdrawal, and a repeated transaction
//! ID must be found however far back its first use was, so the history grows
//! with the input. [`HistoryStore`] keeps it in a `redb` database, in an
//! anonymous temporary file that the operating system deletes when the run
//! ends, even if the process is killed; memory holds only the database's
//! cache. The rest of the engine reaches the records only through the
//! store's operations: look up a transaction ID, insert a record, and set or
//! clear the under-dispute flag of a record.

use std::fmt;
use std::num::NonZeroU64;

use redb::backends::FileBackend;
use redb::{
    Builder, Database, Durability, ReadableTable, StorageBackend, TableDefinition, WriteTransaction,
};
use rust_decimal::Decimal;

/// The length of a record in the table, in bytes.
const RECORD_LEN: usize = 20;

/// The table of the history: from transaction ID to the bytes of its record.
const TRANSACTIONS: TableDefinition<u32, [u8; RECORD_LEN]> = TableDefinition::new("transactions");

/// The largest number of places past the decimal point that the amount of an
/// applied record may have, as the input allows no more.
const AMOUNT_MAX_SCALE: u32 = 4;

/// The size of the store's cache, in bytes, which bounds the database's read
/// cache and write buffer together: 256 MiB.
const HISTORY_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// The number of inserts and flag changes after which the store commits its
/// write transaction: 1,000,000.
///
/// A write transaction copies each page of the database that it changes
/// once, so that a larger batch copies each page for more changes; but
/// `redb` keeps in memory, outside its cache, the list of the pages that the
/// open transaction has written, which a smaller batch keeps short.
const HISTORY_BATCH: NonZeroU64 = non_zero(1_000_000);

/// How many commits the store makes for each durable one: 1, so that every
/// commit is durable.
///
/// Until a durable commit, `redb` cannot reuse the pages that the commits
/// before it freed, and keeps in memory the lists of the pages that they
/// allocated and freed. With a batch of 1,000,000 changes, the sync of each
/// commit costs little.
const HISTORY_DURABLE_EVERY: NonZeroU64 = non_zero(1);

/// `value` as a `NonZeroU64`, for the constants above, none of which is zero.
const fn non_zero(value: u64) -> NonZeroU64 {
    match NonZeroU64::new(value) {
        Some(value) => value,
        None => NonZeroU64::MIN,
    }
}

/// The settings of a history store: the size of its cache, and when it
/// commits.
///
/// The engine uses the [`Default`]; tests can use smaller values. Neither
/// count can be zero, so no remainder of a division by one can panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistorySettings {
    /// The size of the database's cache, in bytes.
    pub cache_bytes: usize,
    /// The number of inserts and flag changes after which the store commits.
    pub batch: NonZeroU64,
    /// How many commits the store makes for each durable one.
    pub durable_every: NonZeroU64,
}

impl Default for HistorySettings {
    /// The settings that the engine starts with.
    fn default() -> HistorySettings {
        HistorySettings {
            cache_bytes: HISTORY_CACHE_BYTES,
            batch: HISTORY_BATCH,
            durable_every: HISTORY_DURABLE_EVERY,
        }
    }
}

/// The type of a transaction that the history keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A deposit.
    Deposit,
    /// A withdrawal.
    Withdrawal,
}

impl Kind {
    /// The byte that stands for the type in a record.
    fn to_byte(self) -> u8 {
        match self {
            Kind::Deposit => 0,
            Kind::Withdrawal => 1,
        }
    }

    /// The type that `byte` stands for, if any.
    fn from_byte(byte: u8) -> Option<Kind> {
        match byte {
            0 => Some(Kind::Deposit),
            1 => Some(Kind::Withdrawal),
            _ => None,
        }
    }
}

/// What became of a transaction that the history keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Applied, and not under dispute.
    Applied,
    /// Applied, and under dispute.
    UnderDispute,
    /// Rejected: kept only so that its transaction ID is no longer new.
    Rejected,
}

impl Status {
    /// The byte that stands for the status in a record.
    fn to_byte(self) -> u8 {
        match self {
            Status::Applied => 0,
            Status::UnderDispute => 1,
            Status::Rejected => 2,
        }
    }

    /// The status that `byte` stands for, if any.
    fn from_byte(byte: u8) -> Option<Status> {
        match byte {
            0 => Some(Status::Applied),
            1 => Some(Status::UnderDispute),
            2 => Some(Status::Rejected),
            _ => None,
        }
    }
}

/// The record of a deposit or a withdrawal, as the history keeps it under its
/// transaction ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    /// The client ID.
    pub client: u16,
    /// The amount of an applied transaction, greater than zero; zero for a
    /// rejected one.
    pub amount: Decimal,
    /// The type of the transaction.
    pub kind: Kind,
    /// What became of the transaction.
    pub status: Status,
}

impl Record {
    /// The 20 bytes of the record in the table:
    ///
    /// - bytes 0 and 1: the client ID, a little-endian `u16`;
    /// - bytes 2 to 17: the amount, as `Decimal::serialize` gives it;
    /// - byte 18: the type, 0 for a deposit and 1 for a withdrawal;
    /// - byte 19: the status, 0 for applied, 1 for under dispute and 2 for
    ///   rejected.
    ///
    /// The file lives for one run, and only the build that wrote it reads it,
    /// so the layout carries no version.
    fn to_bytes(self) -> [u8; RECORD_LEN] {
        let mut bytes = [0; RECORD_LEN];
        let [client_low, client_high, amount @ .., kind, status] = &mut bytes;
        [*client_low, *client_high] = self.client.to_le_bytes();
        *amount = self.amount.serialize();
        *kind = self.kind.to_byte();
        *status = self.status.to_byte();
        bytes
    }

    /// Reads a record back from the bytes that [`Record::to_bytes`] gives, or
    /// gives `None` for the bytes of a corrupt record:
    ///
    /// - a type byte that is not 0 or 1, or a status byte that is not 0, 1 or
    ///   2;
    /// - amount bytes that do not come back unchanged when
    ///   `Decimal::deserialize` reads them and `Decimal::serialize` writes the
    ///   amount again: `deserialize` never fails, but drops the bits of the
    ///   flags that `Decimal` does not use, and rounds a scale above 28;
    /// - for an applied record, under dispute or not, an amount that is not
    ///   greater than zero, or whose scale is above four; and for a rejected
    ///   record, an amount that is not zero.
    ///
    /// A corruption that leaves bytes that this accepts, such as another
    /// amount greater than zero, goes unnoticed: the layout holds no checksum.
    fn from_bytes(bytes: [u8; RECORD_LEN]) -> Option<Record> {
        let [client_low, client_high, amount_bytes @ .., kind, status] = bytes;
        let kind = Kind::from_byte(kind)?;
        let status = Status::from_byte(status)?;
        let amount = Decimal::deserialize(amount_bytes);
        if amount.serialize() != amount_bytes {
            return None;
        }
        let allowed = match status {
            Status::Applied | Status::UnderDispute => {
                amount > Decimal::ZERO && amount.scale() <= AMOUNT_MAX_SCALE
            }
            Status::Rejected => amount.is_zero(),
        };
        allowed.then_some(Record {
            client: u16::from_le_bytes([client_low, client_high]),
            amount,
            kind,
            status,
        })
    }
}

/// Why the history store failed.
#[derive(Debug)]
pub enum HistoryError {
    /// The store could not be created: its file, its database or its first
    /// write transaction.
    Create(redb::Error),
    /// A record could not be read.
    Read(redb::Error),
    /// A record could not be written, or a commit failed.
    Write(redb::Error),
    /// The bytes under the transaction ID are not those of a record.
    Corrupt(u32),
    /// The flag of the transaction ID was to be set, but it holds no applied
    /// record.
    NotApplied(u32),
    /// An earlier failure to commit left the store without a write
    /// transaction.
    Unusable,
}

impl HistoryError {
    /// A failure to create the store.
    fn create(error: impl Into<redb::Error>) -> HistoryError {
        HistoryError::Create(error.into())
    }

    /// A failure to read a record.
    fn read(error: impl Into<redb::Error>) -> HistoryError {
        HistoryError::Read(error.into())
    }

    /// A failure to write a record, or to commit.
    fn write(error: impl Into<redb::Error>) -> HistoryError {
        HistoryError::Write(error.into())
    }
}

impl fmt::Display for HistoryError {
    /// Writes the reason of a run that the failure stops, with the reason
    /// that the database or the operating system gave, if any.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HistoryError::Create(error) => {
                write!(f, "cannot create the transaction history: {error}")
            }
            HistoryError::Read(error) => write!(f, "cannot read the transaction history: {error}"),
            HistoryError::Write(error) => {
                write!(f, "cannot write the transaction history: {error}")
            }
            HistoryError::Corrupt(tx) => write!(
                f,
                "the transaction history holds a corrupt record for transaction {tx}"
            ),
            HistoryError::NotApplied(tx) => write!(
                f,
                "the transaction history holds no applied record for transaction {tx}"
            ),
            HistoryError::Unusable => write!(
                f,
                "the transaction history cannot be used after an earlier failure"
            ),
        }
    }
}

/// The history store: a `redb` database with one table, which maps each
/// transaction ID to its record, and one write transaction that the store
/// keeps open across its operations.
///
/// Every insert and flag change counts; after each [`HistorySettings::batch`]
/// of them, the store commits the write transaction and begins the next one.
/// Each [`HistorySettings::durable_every`]-th commit is durable, which writes
/// out the bookkeeping that `redb` keeps in memory for the non-durable ones.
/// [`HistoryStore::close`] aborts the open transaction: nothing of the run is
/// meant to outlive it.
pub struct HistoryStore {
    /// The open write transaction, or `None` after a failure to commit.
    ///
    /// Rust drops the fields of a struct in the order in which they are
    /// declared, so the transaction goes before its database.
    transaction: Option<WriteTransaction>,
    /// The database.
    database: Database,
    /// The settings that the store was created with.
    settings: HistorySettings,
    /// The number of inserts and flag changes so far.
    changes: u64,
    /// The number of commits so far.
    commits: u64,
}

impl fmt::Debug for HistoryStore {
    /// Writes the store's settings and counts.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryStore")
            .field("usable", &self.transaction.is_some())
            .field("settings", &self.settings)
            .field("changes", &self.changes)
            .field("commits", &self.commits)
            .finish_non_exhaustive()
    }
}

impl HistoryStore {
    /// Creates a store in an anonymous file of the system's temporary
    /// directory (`TMPDIR` on Unix), which the operating system deletes when
    /// its last handle closes.
    pub fn create(settings: HistorySettings) -> Result<HistoryStore, HistoryError> {
        let file = tempfile::tempfile().map_err(HistoryError::create)?;
        HistoryStore::with_backend(FileBackend::new(file), settings)
    }

    /// Creates a store over any storage backend of `redb`: the anonymous
    /// file of [`HistoryStore::create`], or the memory of a test.
    pub fn with_backend<B: StorageBackend>(
        backend: B,
        settings: HistorySettings,
    ) -> Result<HistoryStore, HistoryError> {
        let database = Builder::new()
            .set_cache_size(settings.cache_bytes)
            .create_with_backend(backend)
            .map_err(HistoryError::create)?;
        let transaction = begin(&database).map_err(HistoryError::create)?;
        // Opening the table in a write transaction creates it.
        transaction
            .open_table(TRANSACTIONS)
            .map_err(HistoryError::create)?;
        Ok(HistoryStore {
            transaction: Some(transaction),
            database,
            settings,
            changes: 0,
            commits: 0,
        })
    }

    /// The record under the transaction ID `tx`, or `None`.
    ///
    /// It sees every insert and flag change made before it, committed or
    /// not.
    pub fn lookup(&self, tx: u32) -> Result<Option<Record>, HistoryError> {
        let table = self
            .transaction()?
            .open_table(TRANSACTIONS)
            .map_err(HistoryError::read)?;
        let bytes = table
            .get(tx)
            .map_err(HistoryError::read)?
            .map(|value| value.value());
        bytes
            .map(|bytes| Record::from_bytes(bytes).ok_or(HistoryError::Corrupt(tx)))
            .transpose()
    }

    /// Inserts `record` under the transaction ID `tx`, if no record is there
    /// yet, and says whether it did; a record already there stays as it was.
    pub fn insert(&mut self, tx: u32, record: Record) -> Result<bool, HistoryError> {
        {
            let mut table = self
                .transaction()?
                .open_table(TRANSACTIONS)
                .map_err(HistoryError::read)?;
            if table.get(tx).map_err(HistoryError::read)?.is_some() {
                return Ok(false);
            }
            table
                .insert(tx, record.to_bytes())
                .map_err(HistoryError::write)?;
        }
        self.count_change()?;
        Ok(true)
    }

    /// Sets the under-dispute flag of the applied record under the
    /// transaction ID `tx`, if `yes`, and clears it otherwise.
    ///
    /// For no record, or a rejected one, it changes nothing, and gives
    /// [`HistoryError::NotApplied`]: the engine checks a record before it
    /// sets its flag, so that would show a fault of the engine.
    pub fn set_under_dispute(&mut self, tx: u32, yes: bool) -> Result<(), HistoryError> {
        {
            let mut table = self
                .transaction()?
                .open_table(TRANSACTIONS)
                .map_err(HistoryError::read)?;
            let bytes = table
                .get(tx)
                .map_err(HistoryError::read)?
                .map(|value| value.value());
            let record = match bytes {
                Some(bytes) => Record::from_bytes(bytes).ok_or(HistoryError::Corrupt(tx))?,
                None => return Err(HistoryError::NotApplied(tx)),
            };
            if record.status == Status::Rejected {
                return Err(HistoryError::NotApplied(tx));
            }
            let status = if yes {
                Status::UnderDispute
            } else {
                Status::Applied
            };
            table
                .insert(tx, Record { status, ..record }.to_bytes())
                .map_err(HistoryError::write)?;
        }
        self.count_change()
    }

    /// Aborts the write transaction, keeping nothing of the run, and drops
    /// the store, which closes its file.
    ///
    /// After a failed commit, there is no write transaction to abort, and
    /// this gives [`HistoryError::Unusable`], like every operation. Either
    /// way, the store is dropped.
    pub fn close(mut self) -> Result<(), HistoryError> {
        let transaction = self.transaction.take().ok_or(HistoryError::Unusable)?;
        transaction.abort().map_err(HistoryError::write)
    }

    /// The open write transaction, or [`HistoryError::Unusable`] after a
    /// failure to commit.
    fn transaction(&self) -> Result<&WriteTransaction, HistoryError> {
        self.transaction.as_ref().ok_or(HistoryError::Unusable)
    }

    /// Counts an insert or a flag change, and commits when the count reaches
    /// a multiple of the batch.
    ///
    /// A `u64` does not wrap within a run: wrapping only keeps the count from
    /// panicking.
    fn count_change(&mut self) -> Result<(), HistoryError> {
        self.changes = self.changes.wrapping_add(1);
        if self.changes % self.settings.batch == 0 {
            self.commit()?;
        }
        Ok(())
    }

    /// Commits the write transaction, durably if this commit's number is a
    /// multiple of [`HistorySettings::durable_every`], and begins the next
    /// one.
    ///
    /// A commit consumes its transaction, so the store takes it out of its
    /// `Option` first. A failure to commit, or to begin the next transaction,
    /// leaves the `Option` empty: every operation after it gives
    /// [`HistoryError::Unusable`], rather than panicking.
    fn commit(&mut self) -> Result<(), HistoryError> {
        let mut transaction = self.transaction.take().ok_or(HistoryError::Unusable)?;
        self.commits = self.commits.wrapping_add(1);
        if self.commits % self.settings.durable_every == 0 {
            transaction
                .set_durability(Durability::Immediate)
                .map_err(HistoryError::write)?;
        }
        transaction.commit().map_err(HistoryError::write)?;
        self.transaction = Some(begin(&self.database).map_err(HistoryError::write)?);
        Ok(())
    }
}

/// Begins a write transaction whose commit is not durable: `redb` keeps it in
/// memory, and skips the sync to disk, until a durable commit writes it out.
fn begin(database: &Database) -> Result<WriteTransaction, redb::Error> {
    let mut transaction = database.begin_write()?;
    transaction.set_durability(Durability::None)?;
    Ok(transaction)
}

/// The unit tests of the history store, and the failing backend that the
/// tests of the engine use too.
#[cfg(test)]
pub(crate) mod tests {
    use std::io;
    use std::num::NonZeroU64;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use redb::backends::InMemoryBackend;
    use redb::{BackendError, StorageBackend};
    use rust_decimal::Decimal;

    use super::{
        HistoryError, HistorySettings, HistoryStore, Kind, RECORD_LEN, Record, Status, TRANSACTIONS,
    };

    /// A storage backend that behaves as `redb`'s in-memory backend until it
    /// has written its budget of bytes, and fails every write after that.
    #[derive(Debug)]
    pub(crate) struct FailingBackend {
        /// The storage.
        inner: InMemoryBackend,
        /// The bytes it may still write; a test may change it through the
        /// handle that [`FailingBackend::new`] gives.
        budget: Arc<AtomicU64>,
    }

    impl FailingBackend {
        /// A backend that writes `budget` bytes, and a handle to its budget.
        pub(crate) fn new(budget: u64) -> (FailingBackend, Arc<AtomicU64>) {
            let budget = Arc::new(AtomicU64::new(budget));
            let backend = FailingBackend {
                inner: InMemoryBackend::new(),
                budget: Arc::clone(&budget),
            };
            (backend, budget)
        }
    }

    impl StorageBackend for FailingBackend {
        fn len(&self) -> Result<u64, BackendError> {
            self.inner.len()
        }

        fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
            self.inner.read(offset, out)
        }

        fn set_len(&self, len: u64) -> Result<(), BackendError> {
            self.inner.set_len(len)
        }

        fn sync_data(&self) -> Result<(), BackendError> {
            self.inner.sync_data()
        }

        /// Writes `data` if the budget allows it, and fails otherwise, and
        /// every time after that.
        fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
            let len = data.len() as u64;
            let spent = self
                .budget
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(len)
                });
            if spent.is_err() {
                self.budget.store(0, Ordering::SeqCst);
                return Err(BackendError::Io(io::Error::other(
                    "the test backend is full",
                )));
            }
            self.inner.write(offset, data)
        }
    }

    /// Settings with a small cache, and the given batch and durable commits.
    pub(crate) fn settings(batch: u64, durable_every: u64) -> HistorySettings {
        HistorySettings {
            cache_bytes: 16 * 1024 * 1024,
            batch: NonZeroU64::new(batch).unwrap(),
            durable_every: NonZeroU64::new(durable_every).unwrap(),
        }
    }

    /// A store in memory, with the given batch and durable commits.
    pub(crate) fn store(batch: u64, durable_every: u64) -> HistoryStore {
        HistoryStore::with_backend(InMemoryBackend::new(), settings(batch, durable_every)).unwrap()
    }

    /// The decimal that `text` writes.
    fn dec(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    /// An applied record.
    fn applied(client: u16, amount: Decimal, kind: Kind) -> Record {
        Record {
            client,
            amount,
            kind,
            status: Status::Applied,
        }
    }

    /// A rejected record.
    fn rejected(client: u16, kind: Kind) -> Record {
        Record {
            client,
            amount: Decimal::ZERO,
            kind,
            status: Status::Rejected,
        }
    }

    /// Writes `bytes` into the table under `tx`, bypassing the store's checks.
    fn write_raw(store: &HistoryStore, tx: u32, bytes: [u8; RECORD_LEN]) {
        let transaction = store.transaction.as_ref().unwrap();
        let mut table = transaction.open_table(TRANSACTIONS).unwrap();
        table.insert(tx, bytes).unwrap();
    }

    /// The operations of the store, in memory, with a batch of 1,000 and a
    /// durable commit every second batch: inserts, lookups, flag changes,
    /// commits, and records that cannot be read back.
    #[test]
    fn the_operations_keep_and_give_back_records() {
        let mut store = store(1_000, 2);

        // Two applied records; each insert says that it inserted.
        let deposit = applied(7, dec("1.2345"), Kind::Deposit);
        let withdrawal = applied(7, dec("0.0001"), Kind::Withdrawal);
        assert!(store.insert(1, deposit).unwrap());
        assert!(store.insert(2, withdrawal).unwrap());

        // A record already under the ID stays as it was.
        assert!(
            !store
                .insert(1, applied(8, dec("99"), Kind::Deposit))
                .unwrap()
        );
        assert_eq!(store.lookup(1).unwrap(), Some(deposit));

        // The flag, set and cleared.
        store.set_under_dispute(2, true).unwrap();
        let disputed = Record {
            status: Status::UnderDispute,
            ..withdrawal
        };
        assert_eq!(store.lookup(2).unwrap(), Some(disputed));
        store.set_under_dispute(2, false).unwrap();
        assert_eq!(store.lookup(2).unwrap(), Some(withdrawal));

        // An ID that was never inserted.
        assert_eq!(store.lookup(3).unwrap(), None);

        // A rejected record: its flag cannot be set.
        assert!(store.insert(30_000, rejected(9, Kind::Withdrawal)).unwrap());
        assert_eq!(
            store.lookup(30_000).unwrap(),
            Some(rejected(9, Kind::Withdrawal))
        );
        assert!(matches!(
            store.set_under_dispute(30_000, true),
            Err(HistoryError::NotApplied(30_000))
        ));
        assert_eq!(
            store.lookup(30_000).unwrap(),
            Some(rejected(9, Kind::Withdrawal))
        );

        // Ten batches committed, the fifth and the tenth durably.
        for tx in 3..=10_002u32 {
            let amount = match tx {
                3 => dec("0.0001"),
                10_002 => Decimal::MAX,
                _ => Decimal::new(i64::from(tx), 2),
            };
            assert!(
                store
                    .insert(tx, applied(1_000, amount, Kind::Deposit))
                    .unwrap()
            );
        }
        assert_eq!(store.changes, 10_005);
        assert_eq!(store.commits, 10);
        assert_eq!(store.lookup(1).unwrap(), Some(deposit));
        assert_eq!(store.lookup(2).unwrap(), Some(withdrawal));
        assert_eq!(
            store.lookup(3).unwrap(),
            Some(applied(1_000, dec("0.0001"), Kind::Deposit))
        );
        assert_eq!(
            store.lookup(10_002).unwrap(),
            Some(applied(1_000, Decimal::MAX, Kind::Deposit))
        );

        // Values that are not those of a record.
        let valid = applied(1, dec("1"), Kind::Deposit).to_bytes();
        let mut bad_kind = valid;
        bad_kind[18] = 2;
        let mut bad_status = valid;
        bad_status[19] = 3;
        let mut unused_flag_bit = valid;
        unused_flag_bit[2] |= 1;
        let zero = applied(1, Decimal::ZERO, Kind::Deposit).to_bytes();
        let five_places = applied(1, dec("0.00001"), Kind::Deposit).to_bytes();
        let rejected_with_amount = Record {
            amount: dec("1"),
            ..rejected(1, Kind::Withdrawal)
        }
        .to_bytes();
        for (tx, bytes) in (20_000..).zip([
            bad_kind,
            bad_status,
            unused_flag_bit,
            zero,
            five_places,
            rejected_with_amount,
        ]) {
            write_raw(&store, tx, bytes);
            assert!(
                matches!(store.lookup(tx), Err(HistoryError::Corrupt(id)) if id == tx),
                "{tx}"
            );
        }
        store.close().unwrap();
    }

    /// A store whose backend fails its writes after 1 MiB reports the failure
    /// as an error of an insert, before the last of 100,000, and does not
    /// panic; every operation after the failed commit gives `Unusable`.
    #[test]
    fn failing_writes_are_reported() {
        let (backend, _budget) = FailingBackend::new(1024 * 1024);
        let mut store = HistoryStore::with_backend(backend, settings(1_000, 2)).unwrap();
        let mut failed_at = None;
        for tx in 0..100_000u32 {
            if let Err(error) = store.insert(tx, applied(1, dec("1.5"), Kind::Deposit)) {
                assert!(matches!(error, HistoryError::Write(_)), "{error}");
                failed_at = Some(tx);
                break;
            }
        }
        let failed_at = failed_at.expect("an insert fails");
        assert!(failed_at < 99_999);
        assert!(matches!(store.lookup(0), Err(HistoryError::Unusable)));
        assert!(matches!(
            store.insert(failed_at + 1, applied(1, dec("1.5"), Kind::Deposit)),
            Err(HistoryError::Unusable)
        ));
        assert!(matches!(
            store.set_under_dispute(0, true),
            Err(HistoryError::Unusable)
        ));
        assert!(matches!(store.close(), Err(HistoryError::Unusable)));
    }

    /// A store whose backend fails at creation reports it as `Create`.
    #[test]
    fn a_store_that_cannot_be_created_is_reported() {
        let (backend, _budget) = FailingBackend::new(0);
        let result = HistoryStore::with_backend(backend, settings(1, 1));
        assert!(matches!(result, Err(HistoryError::Create(_))), "{result:?}");
    }

    /// Each type and status survives `to_bytes` and `from_bytes`, with the
    /// layout that the record's documentation gives.
    #[test]
    fn records_survive_their_bytes() {
        for kind in [Kind::Deposit, Kind::Withdrawal] {
            for status in [Status::Applied, Status::UnderDispute] {
                for amount in ["0.0001", "1", "12.34", "79228162514264337593543950335"] {
                    let record = Record {
                        client: 65_535,
                        amount: dec(amount),
                        kind,
                        status,
                    };
                    assert_eq!(Record::from_bytes(record.to_bytes()), Some(record));
                }
            }
            let record = rejected(0, kind);
            assert_eq!(Record::from_bytes(record.to_bytes()), Some(record));
        }
        let bytes = applied(0x0102, dec("1.5"), Kind::Withdrawal).to_bytes();
        assert_eq!(bytes[..2], [0x02, 0x01]);
        assert_eq!(bytes[2..18], dec("1.5").serialize());
        assert_eq!(bytes[18..], [1, 0]);
        let bytes = Record {
            status: Status::UnderDispute,
            ..rejected(0, Kind::Deposit)
        };
        assert_eq!(bytes.to_bytes()[18..], [0, 1]);
        assert_eq!(rejected(0, Kind::Deposit).to_bytes()[19], 2);
    }

    /// Each kind of value that `from_bytes` refuses.
    #[test]
    fn corrupt_records_are_refused() {
        let valid = applied(1, dec("2.5"), Kind::Deposit).to_bytes();
        for kind_byte in 2..=u8::MAX {
            let mut bytes = valid;
            bytes[18] = kind_byte;
            assert_eq!(Record::from_bytes(bytes), None, "type {kind_byte}");
        }
        for status_byte in 3..=u8::MAX {
            let mut bytes = valid;
            bytes[19] = status_byte;
            assert_eq!(Record::from_bytes(bytes), None, "status {status_byte}");
        }
        // The flags: bytes 2 to 5, a little-endian u32 whose bits 16 to 23
        // hold the scale and bit 31 the sign; every other bit is unused.
        for (byte, bit) in [(2, 0), (2, 7), (3, 0), (3, 7), (5, 0), (5, 6)] {
            let mut bytes = valid;
            bytes[byte] |= 1 << bit;
            assert_eq!(Record::from_bytes(bytes), None, "byte {byte}, bit {bit}");
        }
        // A scale above 28, which `deserialize` rounds.
        let mut bytes = valid;
        bytes[4] = 29;
        assert_eq!(Record::from_bytes(bytes), None);
        // Amounts that the status does not allow.
        for amount in ["0", "-1", "0.00001", "1.00000"] {
            for status in [Status::Applied, Status::UnderDispute] {
                let record = Record {
                    status,
                    ..applied(1, dec(amount), Kind::Withdrawal)
                };
                assert_eq!(Record::from_bytes(record.to_bytes()), None, "{amount}");
            }
        }
        for amount in ["1", "0.0001", "-1"] {
            let record = Record {
                amount: dec(amount),
                ..rejected(1, Kind::Deposit)
            };
            assert_eq!(Record::from_bytes(record.to_bytes()), None, "{amount}");
        }
    }

    /// The flag of no record, or of a rejected one, cannot be set or
    /// cleared.
    #[test]
    fn only_an_applied_record_has_a_flag() {
        let mut store = store(1_000, 2);
        assert!(matches!(
            store.set_under_dispute(5, true),
            Err(HistoryError::NotApplied(5))
        ));
        store.insert(5, rejected(1, Kind::Deposit)).unwrap();
        assert!(matches!(
            store.set_under_dispute(5, false),
            Err(HistoryError::NotApplied(5))
        ));
        assert_eq!(store.changes, 1);
    }

    /// The messages of the errors, as a stopped run gives them.
    #[test]
    fn errors_display_as_reported() {
        let reason = redb::Error::Io(io::Error::from_raw_os_error(2));
        assert_eq!(
            HistoryError::Create(reason).to_string(),
            "cannot create the transaction history: I/O error: No such file or directory (os error 2)"
        );
        assert_eq!(
            HistoryError::Corrupt(7).to_string(),
            "the transaction history holds a corrupt record for transaction 7"
        );
        assert_eq!(
            HistoryError::NotApplied(7).to_string(),
            "the transaction history holds no applied record for transaction 7"
        );
        assert_eq!(
            HistoryError::Unusable.to_string(),
            "the transaction history cannot be used after an earlier failure"
        );
    }

    /// The default settings are the engine's starting constants.
    #[test]
    fn the_default_settings_are_the_starting_constants() {
        let settings = HistorySettings::default();
        assert_eq!(settings.cache_bytes, 256 * 1024 * 1024);
        assert_eq!(settings.batch.get(), 1_000_000);
        assert_eq!(settings.durable_every.get(), 1);
    }
}
