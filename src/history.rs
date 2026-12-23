//! The transaction history of a shard: every withdrawal of the shard's
//! clients that the engine applied, kept for the whole run.
//!
//! A dispute may reference any earlier withdrawal of its client, however far
//! back, so the history grows with the input. [`HistoryStore`] keeps it in a
//! `redb` database, in an anonymous temporary file that the operating system
//! deletes when the run ends, even if the process is killed; memory holds
//! only the database's cache. The rest of the engine reaches the withdrawals
//! only through the store's operations: look up a transaction ID, insert a
//! withdrawal, and set or clear the under-dispute flag of a withdrawal.
//!
//! No deposit is kept, nor any rejected withdrawal: whether a transaction ID
//! is new is decided before a row reaches the engine.

use std::fmt;
use std::num::NonZeroU64;

use redb::backends::FileBackend;
use redb::{
    Builder, Database, Durability, ReadableTable, StorageBackend, TableDefinition, WriteTransaction,
};
use rust_decimal::Decimal;

/// The length of a record in the table, in bytes.
const RECORD_LEN: usize = 19;

/// The table of the history: from transaction ID to the bytes of the
/// withdrawal's record.
const WITHDRAWALS: TableDefinition<u32, [u8; RECORD_LEN]> = TableDefinition::new("withdrawals");

/// The largest number of places past the decimal point that the amount of a
/// withdrawal may have, as the input allows no more.
const AMOUNT_MAX_SCALE: u32 = 4;

/// The size of a store's cache, in bytes, which bounds the database's read
/// cache and write buffer together: 8 MiB, so that the stores of the 32
/// shards take 256 MiB among them.
const HISTORY_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// The number of inserts and flag changes after which a store commits its
/// write transaction: 1,000,000.
///
/// A write transaction copies each page of the database that it changes
/// once, so that a larger batch copies each page for more changes; but
/// `redb` keeps in memory, outside its cache, the list of the pages that the
/// open transaction has written, which a smaller batch keeps short.
const HISTORY_BATCH: NonZeroU64 = non_zero(1_000_000);

/// How many commits a store makes for each durable one: 1, so that every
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
    /// The settings that the engine starts each store with.
    fn default() -> HistorySettings {
        HistorySettings {
            cache_bytes: HISTORY_CACHE_BYTES,
            batch: HISTORY_BATCH,
            durable_every: HISTORY_DURABLE_EVERY,
        }
    }
}

/// A withdrawal that the engine applied, as the history keeps it under its
/// transaction ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Withdrawal {
    /// The client ID.
    pub client: u16,
    /// The amount: greater than zero, with at most four places past the
    /// decimal point.
    pub amount: Decimal,
    /// Whether the withdrawal is under dispute.
    pub under_dispute: bool,
}

impl Withdrawal {
    /// The 19 bytes of the record in the table:
    ///
    /// - bytes 0 and 1: the client ID, a little-endian `u16`;
    /// - bytes 2 to 17: the amount, as `Decimal::serialize` gives it;
    /// - byte 18: the under-dispute flag, 0 for no and 1 for yes.
    ///
    /// The file lives for one run, and only the build that wrote it reads it,
    /// so the layout carries no version.
    fn to_bytes(self) -> [u8; RECORD_LEN] {
        let mut bytes = [0; RECORD_LEN];
        let [client_low, client_high, amount @ .., flag] = &mut bytes;
        [*client_low, *client_high] = self.client.to_le_bytes();
        *amount = self.amount.serialize();
        *flag = u8::from(self.under_dispute);
        bytes
    }

    /// Reads a withdrawal back from the bytes that [`Withdrawal::to_bytes`]
    /// gives, or gives `None` for the bytes of a corrupt record:
    ///
    /// - a flag byte that is not 0 or 1;
    /// - amount bytes that do not come back unchanged when
    ///   `Decimal::deserialize` reads them and `Decimal::serialize` writes the
    ///   amount again: `deserialize` never fails, but drops the bits of the
    ///   flags that `Decimal` does not use, and rounds a scale above 28;
    /// - an amount that is not greater than zero, or whose scale is above
    ///   four, which no withdrawal has.
    ///
    /// A corruption that leaves bytes that this accepts, such as another
    /// amount greater than zero, goes unnoticed: the layout holds no checksum.
    fn from_bytes(bytes: [u8; RECORD_LEN]) -> Option<Withdrawal> {
        let [client_low, client_high, amount_bytes @ .., flag] = bytes;
        let under_dispute = match flag {
            0 => false,
            1 => true,
            _ => return None,
        };
        let amount = Decimal::deserialize(amount_bytes);
        let valid = amount.serialize() == amount_bytes
            && amount > Decimal::ZERO
            && amount.scale() <= AMOUNT_MAX_SCALE;
        valid.then_some(Withdrawal {
            client: u16::from_le_bytes([client_low, client_high]),
            amount,
            under_dispute,
        })
    }
}

/// Why a history store failed.
#[derive(Debug)]
pub enum HistoryError {
    /// The store could not be created: its file, its database or its first
    /// write transaction.
    Create(redb::Error),
    /// A record could not be read.
    Read(redb::Error),
    /// A record could not be written, or a commit failed.
    Write(redb::Error),
    /// The bytes under the transaction ID are not those of a withdrawal.
    Corrupt(u32),
    /// A withdrawal was to be inserted under the transaction ID, which
    /// already holds one.
    Duplicate(u32),
    /// The flag of the withdrawal under the transaction ID was to be set,
    /// but the ID holds none.
    Missing(u32),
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
            HistoryError::Duplicate(tx) => write!(
                f,
                "the transaction history already holds a withdrawal for transaction {tx}"
            ),
            HistoryError::Missing(tx) => write!(
                f,
                "the transaction history holds no withdrawal for transaction {tx}"
            ),
            HistoryError::Unusable => write!(
                f,
                "the transaction history cannot be used after an earlier failure"
            ),
        }
    }
}

/// A history store: a `redb` database with one table, which maps the
/// transaction ID of each withdrawal to its record, and one write
/// transaction that the store keeps open across its operations.
///
/// Every insert and flag change counts; after each [`HistorySettings::batch`]
/// of them, the store commits the write transaction and begins the next one.
/// Each [`HistorySettings::durable_every`]-th commit is durable, which writes
/// out the bookkeeping that `redb` keeps in memory for the non-durable ones.
/// [`HistoryStore::close`] aborts the open transaction: nothing of the run is
/// meant to outlive it.
///
/// The store is `Send`, as the database and its write transaction are: it is
/// created on one thread and used on the worker thread of its shard.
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
            .open_table(WITHDRAWALS)
            .map_err(HistoryError::create)?;
        Ok(HistoryStore {
            transaction: Some(transaction),
            database,
            settings,
            changes: 0,
            commits: 0,
        })
    }

    /// The withdrawal under the transaction ID `tx`, or `None`.
    ///
    /// It sees every insert and flag change made before it, committed or
    /// not.
    pub fn lookup(&self, tx: u32) -> Result<Option<Withdrawal>, HistoryError> {
        let table = self
            .transaction()?
            .open_table(WITHDRAWALS)
            .map_err(HistoryError::read)?;
        let bytes = table
            .get(tx)
            .map_err(HistoryError::read)?
            .map(|value| value.value());
        bytes
            .map(|bytes| Withdrawal::from_bytes(bytes).ok_or(HistoryError::Corrupt(tx)))
            .transpose()
    }

    /// Inserts `withdrawal` under the transaction ID `tx`, with one search
    /// of the table.
    ///
    /// If the ID already holds a withdrawal, `redb`'s insert gives it back:
    /// the store puts it back, and gives [`HistoryError::Duplicate`]. The
    /// engine inserts only under a transaction ID that is new, so that would
    /// show a fault of the engine, which stops the run rather than replace a
    /// withdrawal.
    pub fn insert(&mut self, tx: u32, withdrawal: Withdrawal) -> Result<(), HistoryError> {
        {
            let mut table = self
                .transaction()?
                .open_table(WITHDRAWALS)
                .map_err(HistoryError::read)?;
            let replaced = table
                .insert(tx, withdrawal.to_bytes())
                .map_err(HistoryError::write)?
                .map(|value| value.value());
            if let Some(bytes) = replaced {
                table.insert(tx, bytes).map_err(HistoryError::write)?;
                return Err(HistoryError::Duplicate(tx));
            }
        }
        self.count_change()
    }

    /// Sets the under-dispute flag of the withdrawal under the transaction
    /// ID `tx`, if `yes`, and clears it otherwise.
    ///
    /// For no withdrawal, it changes nothing, and gives
    /// [`HistoryError::Missing`]: the engine looks a withdrawal up before it
    /// sets its flag, so that would show a fault of the engine.
    pub fn set_under_dispute(&mut self, tx: u32, yes: bool) -> Result<(), HistoryError> {
        {
            let mut table = self
                .transaction()?
                .open_table(WITHDRAWALS)
                .map_err(HistoryError::read)?;
            let bytes = table
                .get(tx)
                .map_err(HistoryError::read)?
                .map(|value| value.value());
            let withdrawal = match bytes {
                Some(bytes) => Withdrawal::from_bytes(bytes).ok_or(HistoryError::Corrupt(tx))?,
                None => return Err(HistoryError::Missing(tx)),
            };
            let changed = Withdrawal {
                under_dispute: yes,
                ..withdrawal
            };
            table
                .insert(tx, changed.to_bytes())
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

/// The unit tests of the history store, and what the tests of the engine,
/// of the shards and of the crate root take from them: the failing backend,
/// the settings and the store in memory.
#[cfg(test)]
pub(crate) mod tests {
    use std::io;
    use std::num::NonZeroU64;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    use redb::backends::InMemoryBackend;
    use redb::{BackendError, StorageBackend};
    use rust_decimal::Decimal;

    use super::{HistoryError, HistorySettings, HistoryStore, RECORD_LEN, WITHDRAWALS, Withdrawal};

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
            cache_bytes: 1024 * 1024,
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

    /// A withdrawal not under dispute.
    fn withdrawal(client: u16, amount: Decimal) -> Withdrawal {
        Withdrawal {
            client,
            amount,
            under_dispute: false,
        }
    }

    /// Writes `bytes` into the table under `tx`, bypassing the store's checks.
    fn write_raw(store: &HistoryStore, tx: u32, bytes: [u8; RECORD_LEN]) {
        let transaction = store.transaction.as_ref().unwrap();
        let mut table = transaction.open_table(WITHDRAWALS).unwrap();
        table.insert(tx, bytes).unwrap();
    }

    /// The operations of the store, in memory, with a batch of 1,000 and a
    /// durable commit every second batch: inserts, lookups, flag changes,
    /// commits, and records that cannot be read back.
    #[test]
    fn the_operations_keep_and_give_back_withdrawals() {
        let mut store = store(1_000, 2);

        // Two withdrawals of client 7.
        let first = withdrawal(7, dec("1.2345"));
        let second = withdrawal(7, dec("0.0001"));
        store.insert(1, first).unwrap();
        store.insert(2, second).unwrap();

        // A second insert under an ID is refused, and the withdrawal already
        // there stays as it was.
        assert!(matches!(
            store.insert(1, withdrawal(8, dec("99"))),
            Err(HistoryError::Duplicate(1))
        ));
        assert_eq!(store.lookup(1).unwrap(), Some(first));

        // The flag, set and cleared.
        store.set_under_dispute(2, true).unwrap();
        let disputed = Withdrawal {
            under_dispute: true,
            ..second
        };
        assert_eq!(store.lookup(2).unwrap(), Some(disputed));
        store.set_under_dispute(2, false).unwrap();
        assert_eq!(store.lookup(2).unwrap(), Some(second));

        // An ID that was never inserted: no withdrawal, and no flag.
        assert_eq!(store.lookup(3).unwrap(), None);
        assert!(matches!(
            store.set_under_dispute(3, true),
            Err(HistoryError::Missing(3))
        ));
        assert_eq!(store.lookup(3).unwrap(), None);

        // Ten batches committed, every second one durably.
        for tx in 3..=10_002u32 {
            let amount = match tx {
                3 => dec("0.0001"),
                10_002 => Decimal::MAX,
                _ => Decimal::new(i64::from(tx), 2),
            };
            store.insert(tx, withdrawal(1_000, amount)).unwrap();
        }
        assert_eq!(store.changes, 10_004);
        assert_eq!(store.commits, 10);
        assert_eq!(store.lookup(1).unwrap(), Some(first));
        assert_eq!(store.lookup(2).unwrap(), Some(second));
        assert_eq!(
            store.lookup(3).unwrap(),
            Some(withdrawal(1_000, dec("0.0001")))
        );
        assert_eq!(
            store.lookup(10_002).unwrap(),
            Some(withdrawal(1_000, Decimal::MAX))
        );

        // Values that are not those of a withdrawal.
        let mut bad_flag = withdrawal(1, dec("1")).to_bytes();
        bad_flag[18] = 2;
        let mut unused_flag_bit = withdrawal(1, dec("1")).to_bytes();
        unused_flag_bit[2] |= 1;
        let zero = withdrawal(1, Decimal::ZERO).to_bytes();
        let five_places = withdrawal(1, dec("0.00001")).to_bytes();
        let negative = withdrawal(1, dec("-1")).to_bytes();
        for (tx, bytes) in (20_000..).zip([bad_flag, unused_flag_bit, zero, five_places, negative])
        {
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
            if let Err(error) = store.insert(tx, withdrawal(1, dec("1.5"))) {
                assert!(matches!(error, HistoryError::Write(_)), "{error}");
                failed_at = Some(tx);
                break;
            }
        }
        let failed_at = failed_at.expect("an insert fails");
        assert!(failed_at < 99_999);
        assert!(matches!(store.lookup(0), Err(HistoryError::Unusable)));
        assert!(matches!(
            store.insert(failed_at + 1, withdrawal(1, dec("1.5"))),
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

    /// Each value of the flag survives `to_bytes` and `from_bytes`, with the
    /// layout that the record's documentation gives.
    #[test]
    fn withdrawals_survive_their_bytes() {
        for under_dispute in [false, true] {
            for amount in ["0.0001", "1", "12.34", "79228162514264337593543950335"] {
                for client in [0, 7, 65_535] {
                    let withdrawal = Withdrawal {
                        client,
                        amount: dec(amount),
                        under_dispute,
                    };
                    assert_eq!(
                        Withdrawal::from_bytes(withdrawal.to_bytes()),
                        Some(withdrawal)
                    );
                }
            }
        }
        let bytes = withdrawal(0x0102, dec("1.5")).to_bytes();
        assert_eq!(bytes[..2], [0x02, 0x01]);
        assert_eq!(bytes[2..18], dec("1.5").serialize());
        assert_eq!(bytes[18], 0);
        let disputed = Withdrawal {
            under_dispute: true,
            ..withdrawal(0, dec("1.5"))
        };
        assert_eq!(disputed.to_bytes()[18], 1);
    }

    /// Each kind of value that `from_bytes` refuses.
    #[test]
    fn corrupt_records_are_refused() {
        let valid = withdrawal(1, dec("2.5")).to_bytes();
        for flag in 2..=u8::MAX {
            let mut bytes = valid;
            bytes[18] = flag;
            assert_eq!(Withdrawal::from_bytes(bytes), None, "flag {flag}");
        }
        // The flags of the amount: bytes 2 to 5, a little-endian u32 whose
        // bits 16 to 23 hold the scale and bit 31 the sign; every other bit
        // is unused.
        for (byte, bit) in [(2, 0), (2, 7), (3, 0), (3, 7), (5, 0), (5, 6)] {
            let mut bytes = valid;
            bytes[byte] |= 1 << bit;
            assert_eq!(
                Withdrawal::from_bytes(bytes),
                None,
                "byte {byte}, bit {bit}"
            );
        }
        // A scale above 28, which `deserialize` rounds.
        let mut bytes = valid;
        bytes[4] = 29;
        assert_eq!(Withdrawal::from_bytes(bytes), None);
        // Amounts that no withdrawal has, whatever the flag.
        for amount in ["0", "-1", "-0.0001", "0.00001", "1.00000"] {
            for under_dispute in [false, true] {
                let withdrawal = Withdrawal {
                    under_dispute,
                    ..withdrawal(1, dec(amount))
                };
                assert_eq!(
                    Withdrawal::from_bytes(withdrawal.to_bytes()),
                    None,
                    "{amount}"
                );
            }
        }
    }

    /// A refused insert and a missing withdrawal change nothing, and count
    /// no change.
    #[test]
    fn refused_operations_change_nothing() {
        let mut store = store(1_000, 2);
        store.insert(5, withdrawal(1, dec("3"))).unwrap();
        assert!(matches!(
            store.insert(5, withdrawal(2, dec("4"))),
            Err(HistoryError::Duplicate(5))
        ));
        assert!(matches!(
            store.set_under_dispute(6, false),
            Err(HistoryError::Missing(6))
        ));
        assert_eq!(store.lookup(5).unwrap(), Some(withdrawal(1, dec("3"))));
        assert_eq!(store.lookup(6).unwrap(), None);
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
            HistoryError::Duplicate(7).to_string(),
            "the transaction history already holds a withdrawal for transaction 7"
        );
        assert_eq!(
            HistoryError::Missing(7).to_string(),
            "the transaction history holds no withdrawal for transaction 7"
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
        assert_eq!(settings.cache_bytes, 8 * 1024 * 1024);
        assert_eq!(settings.batch.get(), 1_000_000);
        assert_eq!(settings.durable_every.get(), 1);
    }

    /// A store can be handed to another thread, as the crate root hands one
    /// to the worker of each shard.
    #[test]
    fn a_store_can_move_to_another_thread() {
        let mut store = store(1_000, 2);
        store.insert(1, withdrawal(3, dec("2"))).unwrap();
        let store = thread::spawn(move || {
            store.set_under_dispute(1, true).unwrap();
            store
        })
        .join()
        .unwrap();
        assert_eq!(
            store.lookup(1).unwrap(),
            Some(Withdrawal {
                under_dispute: true,
                ..withdrawal(3, dec("2"))
            })
        );
    }
}
