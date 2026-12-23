//! Deciding and applying transactions.
//!
//! [`Engine`] owns the accounts of the clients and the transaction history.
//! For each transaction, it takes the client's account, and the withdrawal
//! that the transaction references, if any; checks the conditions that
//! reject a transaction, in a fixed order; and either applies the
//! transaction, or gives the first condition that it meets, as a
//! [`Rejection`]. A deposit or a withdrawal with a new transaction ID that
//! the engine has no room to keep gives instead [`Outcome::PastCapacity`],
//! at which the run stops.
//!
//! The limits on an amount and on the total of an account keep every amount
//! of an account exact: the engine checks them before it computes the
//! account that a transaction leaves.

use std::collections::HashMap;
use std::fmt;

use rust_decimal::Decimal;

use crate::account::Account;
use crate::history::{HistoryError, HistoryStore, Kind, Record, Status};
use crate::input::{InputRecord, TransactionType};

/// The number of distinct transaction IDs of deposits and withdrawals that
/// the engine of a run keeps: 50,000,000.
pub const CAPACITY: u64 = 50_000_000;

/// The largest amount of a deposit or a withdrawal: 10,000,000,000,000.
const AMOUNT_LIMIT: Decimal = whole(10_u128.pow(13));

/// The largest total of an account: ten to the power 24,
/// 1,000,000,000,000,000,000,000,000.
///
/// A `Decimal` holds exactly every number with at most four places past the
/// decimal point up to about 7.9 times ten to the power 24. Every amount of
/// an account is thus exact, and so is every sum that adds to one of them an
/// amount within [`AMOUNT_LIMIT`].
const TOTAL_LIMIT: Decimal = whole(10_u128.pow(24));

/// `value` as a `Decimal` with no places past the decimal point, for the
/// limits above.
///
/// `Decimal::from_parts` takes the three words of 32 bits of the 96-bit
/// mantissa, lowest first; the masks keep each word to its own bits. Both
/// limits are below two to the power 96, so no bit of theirs is lost.
const fn whole(value: u128) -> Decimal {
    const WORD: u128 = 0xFFFF_FFFF;
    Decimal::from_parts(
        (value & WORD) as u32,
        ((value >> 32) & WORD) as u32,
        ((value >> 64) & WORD) as u32,
        false,
        0,
    )
}

/// What became of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The transaction was applied.
    Applied,
    /// The transaction was rejected, for the condition given, and changed no
    /// account.
    Rejected(Rejection),
    /// The transaction is a deposit or a withdrawal with a new transaction
    /// ID, and the engine already keeps as many as its capacity: the run
    /// stops at it. No condition was checked, and nothing changed.
    PastCapacity,
}

/// A condition that rejects a transaction, in the order in which the
/// conditions are checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    /// The client's account is locked.
    Locked,
    /// A deposit or withdrawal has no amount.
    NoAmount,
    /// The amount of a deposit or withdrawal is greater than
    /// [`AMOUNT_LIMIT`].
    AmountLimit,
    /// A deposit or withdrawal has the transaction ID of an earlier deposit
    /// or withdrawal, applied or rejected.
    IdNotNew,
    /// The available amount is less than the amount of a withdrawal.
    InsufficientFunds,
    /// No applied withdrawal of the same client has the transaction ID of a
    /// dispute, resolve or chargeback.
    NoReferencedTransaction,
    /// The withdrawal that a dispute references is already under dispute.
    AlreadyUnderDispute,
    /// The withdrawal that a resolve or chargeback references is not under
    /// dispute.
    NotUnderDispute,
    /// A deposit, or a dispute, would take the total of the account above
    /// [`TOTAL_LIMIT`]. No input reaches it: a run keeps at most
    /// [`CAPACITY`] deposits, of at most [`AMOUNT_LIMIT`] each, far less in
    /// all.
    TotalLimit,
}

impl fmt::Display for Rejection {
    /// Writes the condition as the report of a rejected transaction gives
    /// it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejection::Locked => f.write_str("the account is locked"),
            Rejection::NoAmount => f.write_str("it has no amount"),
            Rejection::AmountLimit => write!(f, "its amount is greater than {AMOUNT_LIMIT}"),
            Rejection::IdNotNew => f.write_str("its transaction ID is not new"),
            Rejection::InsufficientFunds => f.write_str("the available funds do not cover it"),
            Rejection::NoReferencedTransaction => f.write_str("it references no transaction"),
            Rejection::AlreadyUnderDispute => {
                f.write_str("its referenced transaction is already under dispute")
            }
            Rejection::NotUnderDispute => {
                f.write_str("its referenced transaction is not under dispute")
            }
            Rejection::TotalLimit => write!(
                f,
                "it would take the total of the account above {TOTAL_LIMIT}"
            ),
        }
    }
}

/// A transaction that references an earlier withdrawal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reference {
    /// A dispute.
    Dispute,
    /// A resolve.
    Resolve,
    /// A chargeback.
    Chargeback,
}

impl Reference {
    /// The account that the transaction leaves, from the amount of the
    /// withdrawal that it references.
    fn apply(self, account: &Account, amount: Decimal) -> Account {
        match self {
            Reference::Dispute => account.dispute(amount),
            Reference::Resolve => account.resolve(amount),
            Reference::Chargeback => account.charge_back(amount),
        }
    }
}

/// What the conditions of a deposit or a withdrawal decide, before the
/// history tells whether its transaction ID is new.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    /// A condition checked before the transaction ID rejects it, whatever
    /// the ID.
    Rejected(Rejection),
    /// A condition checked after the transaction ID holds: it rejects the
    /// transaction if its transaction ID is new, and the ID does otherwise.
    RejectedIfNew(Rejection),
    /// The transaction is applied if its transaction ID is new: its amount,
    /// and the account that it leaves.
    Applied(Decimal, Account),
}

/// Checks the conditions of a deposit or a withdrawal, as `kind` says, in
/// order, but for its transaction ID, which the history tells.
///
/// The limit on the amount is checked before the account is computed, and so
/// is the limit on the total of a deposit, so that every sum is exact.
fn decide_new(record: &InputRecord, account: &Account, kind: Kind) -> Pending {
    if account.is_locked() {
        return Pending::Rejected(Rejection::Locked);
    }
    let Some(amount) = record.amount else {
        return Pending::Rejected(Rejection::NoAmount);
    };
    if amount > AMOUNT_LIMIT {
        return Pending::Rejected(Rejection::AmountLimit);
    }
    match kind {
        Kind::Deposit if account.total().saturating_add(amount) > TOTAL_LIMIT => {
            Pending::RejectedIfNew(Rejection::TotalLimit)
        }
        Kind::Deposit => Pending::Applied(amount, account.deposit(amount)),
        Kind::Withdrawal if account.available() < amount => {
            Pending::RejectedIfNew(Rejection::InsufficientFunds)
        }
        Kind::Withdrawal => Pending::Applied(amount, account.withdraw(amount)),
    }
}

/// The engine: the account of each client that has one, and the
/// transaction history.
#[derive(Debug)]
pub struct Engine {
    /// The accounts, by client ID. A client's account enters the map with
    /// the first of the client's transactions that is applied.
    accounts: HashMap<u16, Account>,
    /// The transaction history.
    history: HistoryStore,
    /// The most records that the history is to hold: one for each distinct
    /// transaction ID of a deposit or withdrawal.
    capacity: u64,
    /// The number of records that the engine has inserted into the history,
    /// which never exceeds `capacity`.
    kept: u64,
}

impl Engine {
    /// An engine with no account yet, which keeps its transaction history in
    /// `history`, and up to `capacity` records there.
    pub fn new(history: HistoryStore, capacity: u64) -> Engine {
        Engine {
            accounts: HashMap::new(),
            history,
            capacity,
            kept: 0,
        }
    }

    /// Decides one transaction, applies it if no condition rejects it, and
    /// gives its outcome; or returns the error of the history store, if the
    /// store fails.
    ///
    /// The conditions are checked in the order of the variants of
    /// [`Rejection`], each where it applies to the transaction's type, and
    /// the first one met rejects the transaction. A deposit or a withdrawal
    /// with a new transaction ID, once the history holds `capacity` records,
    /// gives [`Outcome::PastCapacity`] before any condition is checked.
    pub fn process(&mut self, record: &InputRecord) -> Result<Outcome, HistoryError> {
        let account = self
            .accounts
            .get(&record.client)
            .copied()
            .unwrap_or_else(|| Account::new(record.client));
        match record.kind {
            TransactionType::Deposit => self.process_new(record, account, Kind::Deposit),
            TransactionType::Withdrawal => self.process_new(record, account, Kind::Withdrawal),
            TransactionType::Dispute => self.process_reference(record, account, Reference::Dispute),
            TransactionType::Resolve => self.process_reference(record, account, Reference::Resolve),
            TransactionType::Chargeback => {
                self.process_reference(record, account, Reference::Chargeback)
            }
        }
    }

    /// Closes the history store, and gives the accounts, in the map's order,
    /// which is no particular one.
    pub fn into_accounts(self) -> Result<Vec<Account>, HistoryError> {
        self.history.close()?;
        Ok(self.accounts.into_values().collect())
    }

    /// Decides and applies a deposit or a withdrawal, as `kind` says.
    ///
    /// Its transaction ID is new if the history holds no record under it.
    /// While the history holds fewer records than the capacity, the engine
    /// finds out by inserting a record under the ID, which the history does
    /// only if the ID is new, keeping a record already there: the applied
    /// record, with the transaction's amount, if no other condition rejects
    /// the transaction, and otherwise a rejected record, with the amount
    /// zero. A rejected deposit or withdrawal thus takes its transaction ID
    /// as an applied one does. Once the history holds as many records as the
    /// capacity, the engine first looks the ID up, and gives
    /// [`Outcome::PastCapacity`] for a new one, inserting nothing.
    fn process_new(
        &mut self,
        record: &InputRecord,
        account: Account,
        kind: Kind,
    ) -> Result<Outcome, HistoryError> {
        if self.kept >= self.capacity && self.history.lookup(record.tx)?.is_none() {
            return Ok(Outcome::PastCapacity);
        }
        let pending = decide_new(record, &account, kind);
        let (amount, status) = match pending {
            Pending::Applied(amount, _) => (amount, Status::Applied),
            Pending::Rejected(_) | Pending::RejectedIfNew(_) => (Decimal::ZERO, Status::Rejected),
        };
        let kept = Record {
            client: record.client,
            amount,
            kind,
            status,
        };
        let id_is_new = self.history.insert(record.tx, kept)?;
        if id_is_new {
            // Below the capacity, as a new ID at the capacity returned above.
            self.kept += 1;
        }
        Ok(match (pending, id_is_new) {
            (Pending::Rejected(rejection), _) => Outcome::Rejected(rejection),
            (Pending::RejectedIfNew(_) | Pending::Applied(..), false) => {
                Outcome::Rejected(Rejection::IdNotNew)
            }
            (Pending::RejectedIfNew(rejection), true) => Outcome::Rejected(rejection),
            (Pending::Applied(_, after), true) => {
                self.accounts.insert(record.client, after);
                Outcome::Applied
            }
        })
    }

    /// Decides and applies a dispute, a resolve or a chargeback, as
    /// `reference` says.
    ///
    /// An applied dispute sets the under-dispute flag of the withdrawal that
    /// it references; an applied resolve or chargeback clears it. A rejected
    /// one changes nothing.
    fn process_reference(
        &mut self,
        record: &InputRecord,
        account: Account,
        reference: Reference,
    ) -> Result<Outcome, HistoryError> {
        match self.decide_reference(record, &account, reference)? {
            Ok(after) => {
                self.history
                    .set_under_dispute(record.tx, reference == Reference::Dispute)?;
                self.accounts.insert(record.client, after);
                Ok(Outcome::Applied)
            }
            Err(rejection) => Ok(Outcome::Rejected(rejection)),
        }
    }

    /// Checks the conditions of a dispute, a resolve or a chargeback, in
    /// order, and gives the account that it would leave, or the first
    /// condition that rejects it.
    ///
    /// The referenced transaction is the record under the transaction ID,
    /// if it is a withdrawal of the same client that was applied, under
    /// dispute or not. The limit on the total of a dispute is checked before
    /// the account is computed, so that every sum is exact.
    fn decide_reference(
        &self,
        record: &InputRecord,
        account: &Account,
        reference: Reference,
    ) -> Result<Result<Account, Rejection>, HistoryError> {
        if account.is_locked() {
            return Ok(Err(Rejection::Locked));
        }
        let referenced = self.history.lookup(record.tx)?.filter(|referenced| {
            referenced.client == record.client
                && referenced.kind == Kind::Withdrawal
                && referenced.status != Status::Rejected
        });
        let Some(referenced) = referenced else {
            return Ok(Err(Rejection::NoReferencedTransaction));
        };
        let under_dispute = referenced.status == Status::UnderDispute;
        let rejection = match reference {
            Reference::Dispute if under_dispute => Some(Rejection::AlreadyUnderDispute),
            Reference::Dispute
                if account.total().saturating_add(referenced.amount) > TOTAL_LIMIT =>
            {
                Some(Rejection::TotalLimit)
            }
            Reference::Dispute => None,
            Reference::Resolve | Reference::Chargeback if !under_dispute => {
                Some(Rejection::NotUnderDispute)
            }
            Reference::Resolve | Reference::Chargeback => None,
        };
        Ok(match rejection {
            Some(rejection) => Err(rejection),
            None => Ok(reference.apply(account, referenced.amount)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::atomic::Ordering;

    use rust_decimal::Decimal;

    use super::{AMOUNT_LIMIT, CAPACITY, Engine, Outcome, Rejection, TOTAL_LIMIT};
    use crate::account::Account;
    use crate::history::tests::{FailingBackend, settings, store};
    use crate::history::{HistoryError, HistoryStore, Kind, Record, Status};
    use crate::input::{InputRecord, TransactionType};

    /// The largest amount of a deposit or a withdrawal, and the smallest
    /// amount above it.
    const AMOUNT_AT_LIMIT: &str = "10000000000000";
    const AMOUNT_ABOVE_LIMIT: &str = "10000000000000.0001";

    /// An engine over a history store in memory, with a capacity that the
    /// tests do not reach.
    fn engine() -> Engine {
        Engine::new(store(1_000, 2), 1_000)
    }

    /// The decimal that `text` writes.
    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    /// An input record.
    fn record(kind: TransactionType, client: u16, tx: u32, amount: Option<&str>) -> InputRecord {
        InputRecord {
            kind,
            client,
            tx,
            amount: amount.map(dec),
        }
    }

    /// A deposit of `amount`.
    fn deposit(client: u16, tx: u32, amount: &str) -> InputRecord {
        record(TransactionType::Deposit, client, tx, Some(amount))
    }

    /// A withdrawal of `amount`.
    fn withdrawal(client: u16, tx: u32, amount: &str) -> InputRecord {
        record(TransactionType::Withdrawal, client, tx, Some(amount))
    }

    /// A dispute, with no amount.
    fn dispute(client: u16, tx: u32) -> InputRecord {
        record(TransactionType::Dispute, client, tx, None)
    }

    /// A resolve, with no amount.
    fn resolve(client: u16, tx: u32) -> InputRecord {
        record(TransactionType::Resolve, client, tx, None)
    }

    /// A chargeback, with no amount.
    fn chargeback(client: u16, tx: u32) -> InputRecord {
        record(TransactionType::Chargeback, client, tx, None)
    }

    /// Processes `record`, which the engine applies.
    fn applied(engine: &mut Engine, record: InputRecord) {
        assert_eq!(
            engine.process(&record).unwrap(),
            Outcome::Applied,
            "{record:?}"
        );
    }

    /// Processes `record`, which the engine rejects for `rejection`, and
    /// checks that no account changed.
    fn rejected(engine: &mut Engine, record: InputRecord, rejection: Rejection) {
        let before = engine.accounts.clone();
        assert_eq!(
            engine.process(&record).unwrap(),
            Outcome::Rejected(rejection),
            "{record:?}"
        );
        assert_eq!(engine.accounts, before, "{record:?}");
    }

    /// Processes `record`, which is past the engine's capacity, and checks
    /// that no account changed, and that the store holds no record under its
    /// transaction ID, nor more records than before.
    fn past_capacity(engine: &mut Engine, record: InputRecord) {
        let before = engine.accounts.clone();
        let kept = engine.kept;
        assert_eq!(
            engine.process(&record).unwrap(),
            Outcome::PastCapacity,
            "{record:?}"
        );
        assert_eq!(engine.accounts, before, "{record:?}");
        assert_eq!(engine.kept, kept, "{record:?}");
        assert_eq!(stored(engine, record.tx), None, "{record:?}");
    }

    /// Checks the amounts and the lock of `client`'s account, with the total
    /// computed from them.
    fn assert_account(engine: &Engine, client: u16, available: &str, held: &str, locked: bool) {
        let account = engine.accounts.get(&client).unwrap();
        assert_eq!(account.available(), dec(available), "client {client}");
        assert_eq!(account.held(), dec(held), "client {client}");
        assert_eq!(
            account.total(),
            dec(available) + dec(held),
            "client {client}"
        );
        assert_eq!(account.is_locked(), locked, "client {client}");
    }

    /// Gives `client` an account with `available` funds, none held, as no
    /// input can when they are near the limit on the total.
    fn set_account(engine: &mut Engine, client: u16, available: &str) {
        let account = Account::new(client).deposit(dec(available));
        engine.accounts.insert(client, account);
    }

    /// The record under `tx` in the engine's store.
    fn stored(engine: &Engine, tx: u32) -> Option<Record> {
        engine.history.lookup(tx).unwrap()
    }

    /// A record of the store.
    fn kept(client: u16, amount: &str, kind: Kind, status: Status) -> Option<Record> {
        Some(Record {
            client,
            amount: dec(amount),
            kind,
            status,
        })
    }

    /// Each rule applies its transaction, with its effects on the account
    /// and on the store.
    #[test]
    fn each_rule_applies_its_transaction() {
        let mut engine = engine();

        applied(&mut engine, deposit(1, 1, "10.5"));
        assert_account(&engine, 1, "10.5", "0", false);
        assert_eq!(
            stored(&engine, 1),
            kept(1, "10.5", Kind::Deposit, Status::Applied)
        );

        applied(&mut engine, withdrawal(1, 2, "4.25"));
        assert_account(&engine, 1, "6.25", "0", false);
        assert_eq!(
            stored(&engine, 2),
            kept(1, "4.25", Kind::Withdrawal, Status::Applied)
        );

        applied(&mut engine, dispute(1, 2));
        assert_account(&engine, 1, "6.25", "4.25", false);
        assert_eq!(
            stored(&engine, 2),
            kept(1, "4.25", Kind::Withdrawal, Status::UnderDispute)
        );

        applied(&mut engine, resolve(1, 2));
        assert_account(&engine, 1, "6.25", "0", false);
        assert_eq!(
            stored(&engine, 2),
            kept(1, "4.25", Kind::Withdrawal, Status::Applied)
        );

        // A withdrawal that was resolved can be disputed again.
        applied(&mut engine, dispute(1, 2));
        assert_account(&engine, 1, "6.25", "4.25", false);
        applied(&mut engine, chargeback(1, 2));
        assert_account(&engine, 1, "10.5", "0", true);
        assert_eq!(
            stored(&engine, 2),
            kept(1, "4.25", Kind::Withdrawal, Status::Applied)
        );

        // A withdrawal of exactly the available amount.
        applied(&mut engine, deposit(2, 3, "1.0001"));
        applied(&mut engine, withdrawal(2, 4, "1.0001"));
        assert_account(&engine, 2, "0", "0", false);

        // A dispute's amount, if it has one, plays no part.
        applied(&mut engine, deposit(3, 5, "5"));
        applied(&mut engine, withdrawal(3, 6, "2"));
        applied(
            &mut engine,
            record(TransactionType::Dispute, 3, 6, Some("99")),
        );
        assert_account(&engine, 3, "3", "2", false);

        let mut accounts = engine.into_accounts().unwrap();
        accounts.sort_by_key(Account::client);
        let clients: Vec<_> = accounts.iter().map(Account::client).collect();
        assert_eq!(clients, [1, 2, 3]);
    }

    /// A deposit is rejected for a locked account, no amount, an amount
    /// above the limit, a transaction ID that is not new, and a total that
    /// would pass its limit; each time, the account is unchanged, and the
    /// store keeps a rejected record under a new ID.
    #[test]
    fn deposits_are_rejected_for_each_condition() {
        let mut engine = engine();
        applied(&mut engine, deposit(1, 1, "10"));
        applied(&mut engine, withdrawal(1, 2, "4"));
        applied(&mut engine, dispute(1, 2));
        applied(&mut engine, chargeback(1, 2));

        rejected(&mut engine, deposit(1, 3, "1"), Rejection::Locked);
        assert_eq!(
            stored(&engine, 3),
            kept(1, "0", Kind::Deposit, Status::Rejected)
        );

        rejected(
            &mut engine,
            record(TransactionType::Deposit, 3, 4, None),
            Rejection::NoAmount,
        );
        assert_eq!(
            stored(&engine, 4),
            kept(3, "0", Kind::Deposit, Status::Rejected)
        );
        assert!(!engine.accounts.contains_key(&3));

        rejected(
            &mut engine,
            deposit(3, 5, AMOUNT_ABOVE_LIMIT),
            Rejection::AmountLimit,
        );
        assert_eq!(
            stored(&engine, 5),
            kept(3, "0", Kind::Deposit, Status::Rejected)
        );
        assert!(!engine.accounts.contains_key(&3));

        // The ID of an applied deposit, of another client.
        rejected(&mut engine, deposit(3, 1, "1"), Rejection::IdNotNew);
        assert_eq!(
            stored(&engine, 1),
            kept(1, "10", Kind::Deposit, Status::Applied)
        );
        // The ID of an applied withdrawal.
        rejected(&mut engine, deposit(3, 2, "1"), Rejection::IdNotNew);
        assert_eq!(
            stored(&engine, 2),
            kept(1, "4", Kind::Withdrawal, Status::Applied)
        );
        // The ID of a rejected deposit, which took it.
        rejected(&mut engine, deposit(3, 4, "1"), Rejection::IdNotNew);
        assert_eq!(
            stored(&engine, 4),
            kept(3, "0", Kind::Deposit, Status::Rejected)
        );
        assert!(!engine.accounts.contains_key(&3));

        // A total one below its limit takes a deposit of 1, but not of
        // 1.0001.
        set_account(&mut engine, 2, "999999999999999999999999");
        rejected(&mut engine, deposit(2, 6, "1.0001"), Rejection::TotalLimit);
        assert_eq!(
            stored(&engine, 6),
            kept(2, "0", Kind::Deposit, Status::Rejected)
        );
        applied(&mut engine, deposit(2, 7, "1"));

        assert_account(&engine, 1, "10", "0", true);
        assert_account(&engine, 2, "1000000000000000000000000", "0", false);
    }

    /// A withdrawal is rejected for a locked account, no amount, an amount
    /// above the limit, a transaction ID that is not new, and funds that do
    /// not cover it.
    #[test]
    fn withdrawals_are_rejected_for_each_condition() {
        let mut engine = engine();
        applied(&mut engine, deposit(1, 1, "10"));
        applied(&mut engine, withdrawal(1, 2, "4"));
        applied(&mut engine, dispute(1, 2));
        applied(&mut engine, chargeback(1, 2));

        rejected(&mut engine, withdrawal(1, 3, "1"), Rejection::Locked);
        assert_eq!(
            stored(&engine, 3),
            kept(1, "0", Kind::Withdrawal, Status::Rejected)
        );

        applied(&mut engine, deposit(2, 4, "0.0001"));
        rejected(
            &mut engine,
            record(TransactionType::Withdrawal, 2, 5, None),
            Rejection::NoAmount,
        );
        assert_eq!(
            stored(&engine, 5),
            kept(2, "0", Kind::Withdrawal, Status::Rejected)
        );

        rejected(
            &mut engine,
            withdrawal(2, 6, AMOUNT_ABOVE_LIMIT),
            Rejection::AmountLimit,
        );
        assert_eq!(
            stored(&engine, 6),
            kept(2, "0", Kind::Withdrawal, Status::Rejected)
        );

        rejected(&mut engine, withdrawal(2, 4, "0.0001"), Rejection::IdNotNew);
        assert_eq!(
            stored(&engine, 4),
            kept(2, "0.0001", Kind::Deposit, Status::Applied)
        );

        rejected(
            &mut engine,
            withdrawal(2, 7, "0.0002"),
            Rejection::InsufficientFunds,
        );
        assert_eq!(
            stored(&engine, 7),
            kept(2, "0", Kind::Withdrawal, Status::Rejected)
        );

        // A client with no account has no funds, and gets no account.
        rejected(
            &mut engine,
            withdrawal(3, 8, "1"),
            Rejection::InsufficientFunds,
        );
        assert!(!engine.accounts.contains_key(&3));
        assert_eq!(
            stored(&engine, 8),
            kept(3, "0", Kind::Withdrawal, Status::Rejected)
        );

        assert_account(&engine, 1, "10", "0", true);
        assert_account(&engine, 2, "0.0001", "0", false);
    }

    /// A dispute is rejected for a locked account, no referenced
    /// transaction, a referenced transaction already under dispute, and a
    /// total that would pass its limit; a rejected one leaves the store as
    /// it was.
    #[test]
    fn disputes_are_rejected_for_each_condition() {
        let mut engine = engine();
        applied(&mut engine, deposit(1, 1, "10"));
        applied(&mut engine, withdrawal(1, 2, "4"));
        applied(&mut engine, withdrawal(1, 3, "1"));
        applied(&mut engine, dispute(1, 2));
        applied(&mut engine, chargeback(1, 2));
        rejected(&mut engine, dispute(1, 3), Rejection::Locked);
        assert_eq!(
            stored(&engine, 3),
            kept(1, "1", Kind::Withdrawal, Status::Applied)
        );
        // A withdrawal that was charged back cannot be disputed again.
        rejected(&mut engine, dispute(1, 2), Rejection::Locked);
        assert_eq!(
            stored(&engine, 2),
            kept(1, "4", Kind::Withdrawal, Status::Applied)
        );

        // Nothing under the ID; a deposit; another client's withdrawal; a
        // rejected withdrawal.
        applied(&mut engine, deposit(3, 7, "5"));
        applied(&mut engine, withdrawal(3, 8, "1"));
        rejected(
            &mut engine,
            withdrawal(3, 9, "100"),
            Rejection::InsufficientFunds,
        );
        rejected(
            &mut engine,
            dispute(3, 99),
            Rejection::NoReferencedTransaction,
        );
        assert_eq!(stored(&engine, 99), None);
        rejected(
            &mut engine,
            dispute(3, 7),
            Rejection::NoReferencedTransaction,
        );
        assert_eq!(
            stored(&engine, 7),
            kept(3, "5", Kind::Deposit, Status::Applied)
        );
        rejected(
            &mut engine,
            dispute(4, 8),
            Rejection::NoReferencedTransaction,
        );
        assert_eq!(
            stored(&engine, 8),
            kept(3, "1", Kind::Withdrawal, Status::Applied)
        );
        assert!(!engine.accounts.contains_key(&4));
        rejected(
            &mut engine,
            dispute(3, 9),
            Rejection::NoReferencedTransaction,
        );
        assert_eq!(
            stored(&engine, 9),
            kept(3, "0", Kind::Withdrawal, Status::Rejected)
        );

        applied(&mut engine, dispute(3, 8));
        rejected(&mut engine, dispute(3, 8), Rejection::AlreadyUnderDispute);
        assert_eq!(
            stored(&engine, 8),
            kept(3, "1", Kind::Withdrawal, Status::UnderDispute)
        );

        // A total one below its limit cannot take the 2 of withdrawal 11
        // back.
        applied(&mut engine, deposit(5, 10, "10"));
        applied(&mut engine, withdrawal(5, 11, "2"));
        set_account(&mut engine, 5, "999999999999999999999999");
        rejected(&mut engine, dispute(5, 11), Rejection::TotalLimit);
        assert_eq!(
            stored(&engine, 11),
            kept(5, "2", Kind::Withdrawal, Status::Applied)
        );

        assert_account(&engine, 1, "9", "0", true);
        assert_account(&engine, 3, "4", "1", false);
        assert_account(&engine, 5, "999999999999999999999999", "0", false);
    }

    /// A resolve and a chargeback are each rejected for a locked account, no
    /// referenced transaction, and a referenced transaction not under
    /// dispute; a rejected one leaves the store as it was.
    #[test]
    fn resolves_and_chargebacks_are_rejected_for_each_condition() {
        /// The function that makes a resolve or a chargeback.
        type Ending = fn(u16, u32) -> InputRecord;
        let endings: [(&str, Ending); 2] = [("resolve", resolve), ("chargeback", chargeback)];
        for (name, ending) in endings {
            let mut engine = engine();
            applied(&mut engine, deposit(1, 1, "10"));
            applied(&mut engine, withdrawal(1, 2, "4"));
            applied(&mut engine, withdrawal(1, 3, "1"));
            applied(&mut engine, dispute(1, 2));
            applied(&mut engine, dispute(1, 3));
            applied(&mut engine, chargeback(1, 2));
            rejected(&mut engine, ending(1, 3), Rejection::Locked);
            let under_dispute = kept(1, "1", Kind::Withdrawal, Status::UnderDispute);
            assert_eq!(stored(&engine, 3), under_dispute, "{name}");

            // Nothing under the ID; a deposit; another client's withdrawal; a
            // rejected withdrawal.
            applied(&mut engine, deposit(2, 4, "5"));
            applied(&mut engine, withdrawal(2, 7, "0.0001"));
            applied(&mut engine, dispute(2, 7));
            rejected(
                &mut engine,
                ending(3, 99),
                Rejection::NoReferencedTransaction,
            );
            rejected(
                &mut engine,
                ending(2, 4),
                Rejection::NoReferencedTransaction,
            );
            rejected(
                &mut engine,
                ending(3, 7),
                Rejection::NoReferencedTransaction,
            );
            rejected(
                &mut engine,
                withdrawal(3, 8, "1"),
                Rejection::InsufficientFunds,
            );
            rejected(
                &mut engine,
                ending(3, 8),
                Rejection::NoReferencedTransaction,
            );
            assert!(!engine.accounts.contains_key(&3), "{name}");
            assert_eq!(
                stored(&engine, 7),
                kept(2, "0.0001", Kind::Withdrawal, Status::UnderDispute),
                "{name}"
            );

            // Not under dispute: never disputed, and no longer.
            applied(&mut engine, deposit(5, 10, "3"));
            applied(&mut engine, withdrawal(5, 11, "2"));
            rejected(&mut engine, ending(5, 11), Rejection::NotUnderDispute);
            applied(&mut engine, dispute(5, 11));
            applied(&mut engine, resolve(5, 11));
            rejected(&mut engine, ending(5, 11), Rejection::NotUnderDispute);
            assert_eq!(
                stored(&engine, 11),
                kept(5, "2", Kind::Withdrawal, Status::Applied),
                "{name}"
            );

            assert_account(&engine, 1, "9", "1", true);
            assert_account(&engine, 2, "4.9999", "0.0001", false);
            assert_account(&engine, 5, "1", "0", false);
        }
    }

    /// A transaction that meets several conditions is rejected for the
    /// first, in the order of the variants of `Rejection`.
    #[test]
    fn the_first_of_several_conditions_rejects() {
        let mut engine = engine();
        // Client 1: locked, with deposit 1 and withdrawal 2.
        applied(&mut engine, deposit(1, 1, "10"));
        applied(&mut engine, withdrawal(1, 2, "4"));
        applied(&mut engine, dispute(1, 2));
        applied(&mut engine, chargeback(1, 2));
        // Locked, and no amount, and not a new ID.
        rejected(
            &mut engine,
            record(TransactionType::Deposit, 1, 1, None),
            Rejection::Locked,
        );
        // Locked, and above the limit.
        rejected(
            &mut engine,
            deposit(1, 20, AMOUNT_ABOVE_LIMIT),
            Rejection::Locked,
        );
        // Locked, and not a new ID, and not covered.
        rejected(&mut engine, withdrawal(1, 1, "99"), Rejection::Locked);
        // Locked, and no referenced transaction.
        rejected(&mut engine, dispute(1, 99), Rejection::Locked);
        // Locked, and not under dispute.
        rejected(&mut engine, resolve(1, 2), Rejection::Locked);

        // Client 2: 5 available, with deposit 3.
        applied(&mut engine, deposit(2, 3, "5"));
        // No amount, and not a new ID.
        rejected(
            &mut engine,
            record(TransactionType::Withdrawal, 2, 3, None),
            Rejection::NoAmount,
        );
        // Above the limit, and not a new ID.
        rejected(
            &mut engine,
            deposit(2, 3, AMOUNT_ABOVE_LIMIT),
            Rejection::AmountLimit,
        );
        // Above the limit, and not covered.
        rejected(
            &mut engine,
            withdrawal(2, 4, AMOUNT_ABOVE_LIMIT),
            Rejection::AmountLimit,
        );
        // Not a new ID, and not covered.
        rejected(&mut engine, withdrawal(2, 1, "99"), Rejection::IdNotNew);

        // Client 3: a total one below its limit.
        set_account(&mut engine, 3, "999999999999999999999999");
        // Not a new ID, and past the limit on the total.
        rejected(&mut engine, deposit(3, 3, "2"), Rejection::IdNotNew);
        // Already under dispute, and past the limit on the total.
        applied(&mut engine, withdrawal(3, 5, "2"));
        applied(&mut engine, dispute(3, 5));
        assert_account(&engine, 3, "999999999999999999999997", "2", false);
        rejected(&mut engine, dispute(3, 5), Rejection::AlreadyUnderDispute);
        assert_eq!(
            stored(&engine, 5),
            kept(3, "2", Kind::Withdrawal, Status::UnderDispute)
        );
    }

    /// Amounts of exactly the limit are applied, and of 0.0001 more,
    /// rejected, even when the funds would cover them.
    #[test]
    fn amounts_up_to_their_limit_are_applied() {
        let mut engine = engine();
        applied(&mut engine, deposit(1, 1, AMOUNT_AT_LIMIT));
        applied(&mut engine, deposit(1, 2, "10000000000000.0000"));
        rejected(
            &mut engine,
            deposit(1, 3, AMOUNT_ABOVE_LIMIT),
            Rejection::AmountLimit,
        );
        applied(&mut engine, withdrawal(1, 4, AMOUNT_AT_LIMIT));
        rejected(
            &mut engine,
            withdrawal(1, 5, AMOUNT_ABOVE_LIMIT),
            Rejection::AmountLimit,
        );
        for tx in [3, 5] {
            assert_eq!(stored(&engine, tx).unwrap().status, Status::Rejected);
        }
        // The withdrawal at the limit can be disputed, as its amount is that
        // of an applied withdrawal.
        applied(&mut engine, dispute(1, 4));
        assert_account(&engine, 1, AMOUNT_AT_LIMIT, AMOUNT_AT_LIMIT, false);
    }

    /// The total of an account may reach its limit, but no deposit or
    /// dispute may take it above, by however little; no input reaches the
    /// limit, so the test gives the engine the account and the withdrawals
    /// itself.
    #[test]
    fn the_total_may_reach_its_limit_but_not_pass_it() {
        let mut engine = engine();
        set_account(&mut engine, 1, "999999999999999999999997");
        for (tx, amount) in [(1, "1.0"), (2, "2.0")] {
            let withdrawal = Record {
                client: 1,
                amount: dec(amount),
                kind: Kind::Withdrawal,
                status: Status::Applied,
            };
            assert!(engine.history.insert(tx, withdrawal).unwrap());
            engine.kept += 1;
        }

        applied(&mut engine, deposit(1, 3, "1.0"));
        assert_account(&engine, 1, "999999999999999999999998", "0", false);
        rejected(&mut engine, deposit(1, 4, "2.0001"), Rejection::TotalLimit);
        applied(&mut engine, dispute(1, 2));
        assert_account(&engine, 1, "999999999999999999999998", "2", false);
        rejected(&mut engine, dispute(1, 1), Rejection::TotalLimit);
        rejected(&mut engine, deposit(1, 5, "0.0001"), Rejection::TotalLimit);

        assert_account(&engine, 1, "999999999999999999999998", "2", false);
        let account = engine.accounts.get(&1).unwrap();
        assert_eq!(account.total(), TOTAL_LIMIT);
        assert_eq!(
            stored(&engine, 1),
            kept(1, "1.0", Kind::Withdrawal, Status::Applied)
        );
        assert_eq!(
            stored(&engine, 2),
            kept(1, "2.0", Kind::Withdrawal, Status::UnderDispute)
        );
        for tx in [4, 5] {
            assert_eq!(
                stored(&engine, tx),
                kept(1, "0", Kind::Deposit, Status::Rejected)
            );
        }
    }

    /// An engine that keeps three transaction IDs stops at a deposit or a
    /// withdrawal with a fourth, whatever its account, and inserts nothing;
    /// it decides as before a deposit or a withdrawal whose ID it keeps, and
    /// any dispute, resolve or chargeback.
    #[test]
    fn a_new_id_past_the_capacity_stops_the_engine() {
        let mut engine = Engine::new(store(1_000, 2), 3);
        applied(&mut engine, deposit(1, 1, "10"));
        rejected(
            &mut engine,
            withdrawal(2, 2, "5"),
            Rejection::InsufficientFunds,
        );
        applied(&mut engine, withdrawal(1, 3, "4"));
        assert_eq!(engine.kept, 3);

        past_capacity(&mut engine, deposit(3, 4, "1"));
        past_capacity(&mut engine, withdrawal(1, 5, "1"));
        // Even a withdrawal that no rule would apply.
        past_capacity(&mut engine, withdrawal(2, 6, AMOUNT_ABOVE_LIMIT));
        rejected(&mut engine, deposit(3, 2, "1"), Rejection::IdNotNew);
        rejected(&mut engine, withdrawal(1, 1, "1"), Rejection::IdNotNew);
        assert!(!engine.accounts.contains_key(&3));

        applied(&mut engine, dispute(1, 3));
        rejected(
            &mut engine,
            dispute(2, 2),
            Rejection::NoReferencedTransaction,
        );
        applied(&mut engine, chargeback(1, 3));
        assert_account(&engine, 1, "10", "0", true);

        // A locked account: a new ID is past the capacity before the lock is
        // checked; an ID already kept is rejected for the lock.
        past_capacity(&mut engine, deposit(1, 7, "1"));
        rejected(&mut engine, deposit(1, 1, "1"), Rejection::Locked);
        assert_eq!(engine.kept, 3);
        assert_eq!(
            stored(&engine, 2),
            kept(2, "0", Kind::Withdrawal, Status::Rejected)
        );
    }

    /// The error of a store that fails is returned, the account is
    /// unchanged, and every call after it gives the error of an unusable
    /// store.
    #[test]
    fn a_failing_store_is_returned() {
        let (backend, budget) = FailingBackend::new(u64::MAX);
        let store = HistoryStore::with_backend(backend, settings(1, 1)).unwrap();
        let mut engine = Engine::new(store, CAPACITY);
        budget.store(0, Ordering::SeqCst);
        let result = engine.process(&deposit(1, 1, "1"));
        assert!(matches!(result, Err(HistoryError::Write(_))), "{result:?}");
        assert!(!engine.accounts.contains_key(&1));
        let result = engine.process(&deposit(1, 2, "1"));
        assert!(matches!(result, Err(HistoryError::Unusable)), "{result:?}");
        let result = engine.into_accounts();
        assert!(matches!(result, Err(HistoryError::Unusable)), "{result:?}");
    }

    /// The limits and the capacity have the values that the engine reports.
    #[test]
    fn the_limits_and_the_capacity() {
        assert_eq!(AMOUNT_LIMIT, dec(AMOUNT_AT_LIMIT));
        assert_eq!(AMOUNT_LIMIT.scale(), 0);
        assert_eq!(TOTAL_LIMIT, Decimal::from(10_u128.pow(24)));
        assert_eq!(TOTAL_LIMIT.scale(), 0);
        assert_eq!(CAPACITY, 50_000_000);
    }

    /// The conditions, as the report of a rejected transaction gives them.
    #[test]
    fn rejections_display_as_reported() {
        for (rejection, text) in [
            (Rejection::Locked, "the account is locked"),
            (Rejection::NoAmount, "it has no amount"),
            (
                Rejection::AmountLimit,
                "its amount is greater than 10000000000000",
            ),
            (Rejection::IdNotNew, "its transaction ID is not new"),
            (
                Rejection::InsufficientFunds,
                "the available funds do not cover it",
            ),
            (
                Rejection::NoReferencedTransaction,
                "it references no transaction",
            ),
            (
                Rejection::AlreadyUnderDispute,
                "its referenced transaction is already under dispute",
            ),
            (
                Rejection::NotUnderDispute,
                "its referenced transaction is not under dispute",
            ),
            (
                Rejection::TotalLimit,
                "it would take the total of the account above 1000000000000000000000000",
            ),
        ] {
            assert_eq!(rejection.to_string(), text);
        }
    }
}
