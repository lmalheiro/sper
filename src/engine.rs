//! Deciding and applying transactions.
//!
//! [`Engine`] owns the accounts of the clients and the transaction history.
//! For each transaction, it takes the client's account, and the withdrawal
//! that the transaction references, if any; checks the conditions that
//! reject a transaction, in a fixed order; and either applies the
//! transaction, or gives the first condition that it meets, as a
//! [`Rejection`].

use std::collections::HashMap;
use std::fmt;

use rust_decimal::Decimal;

use crate::account::Account;
use crate::history::{HistoryError, HistoryStore, Kind, Record, Status};
use crate::input::{InputRecord, TransactionType};

/// What became of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The transaction was applied.
    Applied,
    /// The transaction was rejected, for the condition given, and changed no
    /// account.
    Rejected(Rejection),
}

/// A condition that rejects a transaction, in the order in which the
/// conditions are checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    /// The client's account is locked.
    Locked,
    /// An amount of the account that the transaction would leave would not
    /// be exact: it would be beyond the range of amounts that a `Decimal`
    /// holds.
    OutOfRange,
    /// A deposit or withdrawal has no amount.
    NoAmount,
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
}

impl fmt::Display for Rejection {
    /// Writes the condition as the report of a rejected transaction gives
    /// it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Rejection::Locked => "the account is locked",
            Rejection::OutOfRange => {
                "it would take the account beyond the range of amounts the engine can represent"
            }
            Rejection::NoAmount => "it has no amount",
            Rejection::IdNotNew => "its transaction ID is not new",
            Rejection::InsufficientFunds => "the available funds do not cover it",
            Rejection::NoReferencedTransaction => "it references no transaction",
            Rejection::AlreadyUnderDispute => "its referenced transaction is already under dispute",
            Rejection::NotUnderDispute => "its referenced transaction is not under dispute",
        })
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
    /// The account that the transaction would leave, from the amount of the
    /// withdrawal that it references, if its amounts are exact.
    fn apply(self, account: &Account, amount: Decimal) -> Option<Account> {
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
    /// The available funds do not cover the withdrawal: it is rejected for
    /// that if its transaction ID is new, and for the ID otherwise.
    Uncovered,
    /// The transaction is applied if its transaction ID is new: its amount,
    /// and the account that it leaves.
    Applied(Decimal, Account),
}

/// Checks the conditions of a deposit or a withdrawal, as `kind` says, in
/// order, but for its transaction ID, which the history tells.
fn decide_new(record: &InputRecord, account: &Account, kind: Kind) -> Pending {
    if account.is_locked() {
        return Pending::Rejected(Rejection::Locked);
    }
    let Some(amount) = record.amount else {
        return Pending::Rejected(Rejection::NoAmount);
    };
    let after = match kind {
        Kind::Deposit => account.deposit(amount),
        Kind::Withdrawal => account.withdraw(amount),
    };
    let Some(after) = after else {
        return Pending::Rejected(Rejection::OutOfRange);
    };
    if kind == Kind::Withdrawal && account.available() < amount {
        return Pending::Uncovered;
    }
    Pending::Applied(amount, after)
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
}

impl Engine {
    /// An engine with no account yet, which keeps its transaction history in
    /// `history`.
    pub fn new(history: HistoryStore) -> Engine {
        Engine {
            accounts: HashMap::new(),
            history,
        }
    }

    /// Decides one transaction, applies it if no condition rejects it, and
    /// gives its outcome; or returns the error of the history store, if the
    /// store fails.
    ///
    /// The conditions are checked in the order of the variants of
    /// [`Rejection`], each where it applies to the transaction's type, and
    /// the first one met rejects the transaction. A transaction without an
    /// amount, or whose referenced transaction does not exist, leaves no
    /// account to compute, and so cannot be out of range.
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
    /// The engine finds out by inserting a record under the ID, which the
    /// history does only if the ID is new, keeping a record already there:
    /// the applied record, with the transaction's amount, if no other
    /// condition rejects the transaction, and otherwise a rejected record,
    /// with the amount zero. A rejected deposit or withdrawal thus takes its
    /// transaction ID as an applied one does.
    fn process_new(
        &mut self,
        record: &InputRecord,
        account: Account,
        kind: Kind,
    ) -> Result<Outcome, HistoryError> {
        let pending = decide_new(record, &account, kind);
        let (amount, status) = match pending {
            Pending::Applied(amount, _) => (amount, Status::Applied),
            Pending::Rejected(_) | Pending::Uncovered => (Decimal::ZERO, Status::Rejected),
        };
        let kept = Record {
            client: record.client,
            amount,
            kind,
            status,
        };
        let id_is_new = self.history.insert(record.tx, kept)?;
        Ok(match (pending, id_is_new) {
            (Pending::Rejected(rejection), _) => Outcome::Rejected(rejection),
            (Pending::Uncovered | Pending::Applied(..), false) => {
                Outcome::Rejected(Rejection::IdNotNew)
            }
            (Pending::Uncovered, true) => Outcome::Rejected(Rejection::InsufficientFunds),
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
    /// dispute or not.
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
        let Some(after) = reference.apply(account, referenced.amount) else {
            return Ok(Err(Rejection::OutOfRange));
        };
        let under_dispute = referenced.status == Status::UnderDispute;
        let rejection = match reference {
            Reference::Dispute => under_dispute.then_some(Rejection::AlreadyUnderDispute),
            Reference::Resolve | Reference::Chargeback => {
                (!under_dispute).then_some(Rejection::NotUnderDispute)
            }
        };
        Ok(rejection.map_or(Ok(after), Err))
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::atomic::Ordering;

    use rust_decimal::Decimal;

    use super::{Engine, Outcome, Rejection};
    use crate::account::Account;
    use crate::history::tests::{FailingBackend, settings, store};
    use crate::history::{HistoryError, HistoryStore, Kind, Record, Status};
    use crate::input::{InputRecord, TransactionType};

    /// An engine over a history store in memory.
    fn engine() -> Engine {
        Engine::new(store(1_000, 2))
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

    /// A deposit is rejected for a locked account, an amount out of range,
    /// no amount, and a transaction ID that is not new; each time, the
    /// account is unchanged, and the store keeps a rejected record under a
    /// new ID.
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

        applied(&mut engine, deposit(2, 4, "79228162514264337593543950335"));
        rejected(&mut engine, deposit(2, 5, "0.0001"), Rejection::OutOfRange);
        assert_eq!(
            stored(&engine, 5),
            kept(2, "0", Kind::Deposit, Status::Rejected)
        );

        rejected(
            &mut engine,
            record(TransactionType::Deposit, 3, 6, None),
            Rejection::NoAmount,
        );
        assert_eq!(
            stored(&engine, 6),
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
        rejected(&mut engine, deposit(3, 6, "1"), Rejection::IdNotNew);
        assert_eq!(
            stored(&engine, 6),
            kept(3, "0", Kind::Deposit, Status::Rejected)
        );
        assert!(!engine.accounts.contains_key(&3));

        assert_account(&engine, 1, "10", "0", true);
        assert_account(&engine, 2, "79228162514264337593543950335", "0", false);
    }

    /// A withdrawal is rejected for a locked account, an amount out of
    /// range, no amount, a transaction ID that is not new, and funds that do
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

        // 0.0001 minus the largest amount needs more digits than a Decimal
        // holds.
        applied(&mut engine, deposit(2, 4, "0.0001"));
        rejected(
            &mut engine,
            withdrawal(2, 5, "79228162514264337593543950335"),
            Rejection::OutOfRange,
        );
        assert_eq!(
            stored(&engine, 5),
            kept(2, "0", Kind::Withdrawal, Status::Rejected)
        );

        rejected(
            &mut engine,
            record(TransactionType::Withdrawal, 2, 6, None),
            Rejection::NoAmount,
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

    /// A dispute is rejected for a locked account, an amount out of range,
    /// no referenced transaction, and a referenced transaction already under
    /// dispute; a rejected one leaves the store as it was.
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

        // The dispute would make the total pass the largest amount.
        applied(&mut engine, deposit(2, 4, "79228162514264337593543950335"));
        applied(&mut engine, withdrawal(2, 5, "1"));
        applied(&mut engine, deposit(2, 6, "1"));
        rejected(&mut engine, dispute(2, 5), Rejection::OutOfRange);
        assert_eq!(
            stored(&engine, 5),
            kept(2, "1", Kind::Withdrawal, Status::Applied)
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

        assert_account(&engine, 1, "9", "0", true);
        assert_account(&engine, 2, "79228162514264337593543950335", "0", false);
        assert_account(&engine, 3, "4", "1", false);
    }

    /// A resolve and a chargeback are each rejected for a locked account,
    /// an amount out of range, no referenced transaction, and a referenced
    /// transaction not under dispute; a rejected one leaves the store as it
    /// was.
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

            // Withdrawal 5 is not under dispute: taking its amount from the
            // held 0.0001 needs more digits than a Decimal holds.
            applied(&mut engine, deposit(2, 4, "79228162514264337593543950335"));
            applied(
                &mut engine,
                withdrawal(2, 5, "79228162514264337593543950335"),
            );
            applied(&mut engine, deposit(2, 6, "0.0002"));
            applied(&mut engine, withdrawal(2, 7, "0.0001"));
            applied(&mut engine, dispute(2, 7));
            rejected(&mut engine, ending(2, 5), Rejection::OutOfRange);
            let not_disputed = kept(
                2,
                "79228162514264337593543950335",
                Kind::Withdrawal,
                Status::Applied,
            );
            assert_eq!(stored(&engine, 5), not_disputed, "{name}");

            // Nothing under the ID; a deposit; another client's withdrawal; a
            // rejected withdrawal.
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
                kept(2, "0.0001", Kind::Withdrawal, Status::UnderDispute)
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
            assert_account(&engine, 2, "0.0001", "0.0001", false);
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
        // Locked, and not a new ID, and not covered.
        rejected(&mut engine, withdrawal(1, 1, "99"), Rejection::Locked);
        // Locked, and no referenced transaction.
        rejected(&mut engine, dispute(1, 99), Rejection::Locked);
        // Locked, and not under dispute.
        rejected(&mut engine, resolve(1, 2), Rejection::Locked);

        // Client 2: the largest amount available.
        applied(&mut engine, deposit(2, 3, "79228162514264337593543950335"));
        // Out of range, and not a new ID.
        rejected(&mut engine, deposit(2, 3, "1"), Rejection::OutOfRange);
        // No amount, and not a new ID.
        rejected(
            &mut engine,
            record(TransactionType::Withdrawal, 2, 3, None),
            Rejection::NoAmount,
        );
        // Not a new ID, and not covered.
        applied(&mut engine, deposit(4, 9, "1"));
        rejected(&mut engine, withdrawal(4, 1, "2"), Rejection::IdNotNew);
        applied(&mut engine, withdrawal(2, 4, "1"));
        applied(&mut engine, deposit(2, 5, "1"));
        // Out of range, and not under dispute.
        rejected(&mut engine, chargeback(2, 4), Rejection::OutOfRange);

        // Client 3: withdrawal 7 under dispute, with the largest total.
        applied(&mut engine, deposit(3, 6, "79228162514264337593543950334"));
        applied(&mut engine, withdrawal(3, 7, "1"));
        applied(&mut engine, dispute(3, 7));
        applied(&mut engine, deposit(3, 8, "1"));
        assert_account(&engine, 3, "79228162514264337593543950334", "1", false);
        // Out of range, and already under dispute.
        rejected(&mut engine, dispute(3, 7), Rejection::OutOfRange);
        assert_eq!(
            stored(&engine, 7),
            kept(3, "1", Kind::Withdrawal, Status::UnderDispute)
        );
    }

    /// The error of a store that fails is returned, the account is
    /// unchanged, and every call after it gives the error of an unusable
    /// store.
    #[test]
    fn a_failing_store_is_returned() {
        let (backend, budget) = FailingBackend::new(u64::MAX);
        let store = HistoryStore::with_backend(backend, settings(1, 1)).unwrap();
        let mut engine = Engine::new(store);
        budget.store(0, Ordering::SeqCst);
        let result = engine.process(&deposit(1, 1, "1"));
        assert!(matches!(result, Err(HistoryError::Write(_))), "{result:?}");
        assert!(!engine.accounts.contains_key(&1));
        let result = engine.process(&deposit(1, 2, "1"));
        assert!(matches!(result, Err(HistoryError::Unusable)), "{result:?}");
        let result = engine.into_accounts();
        assert!(matches!(result, Err(HistoryError::Unusable)), "{result:?}");
    }

    /// The conditions, as the report of a rejected transaction gives them.
    #[test]
    fn rejections_display_as_reported() {
        for (rejection, text) in [
            (Rejection::Locked, "the account is locked"),
            (
                Rejection::OutOfRange,
                "it would take the account beyond the range of amounts the engine can represent",
            ),
            (Rejection::NoAmount, "it has no amount"),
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
        ] {
            assert_eq!(rejection.to_string(), text);
        }
    }
}
