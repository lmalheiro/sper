//! The account of a client, and the arithmetic that gives an account its new
//! amounts.
//!
//! An [`Account`] never changes in place: each of its transaction methods
//! gives the account that the transaction leaves. The engine can therefore
//! check every condition of a transaction, the limits on its amounts
//! included, before it applies any of its effects.

use rust_decimal::Decimal;

/// The account of one client: the funds the client can spend, the funds held
/// for open disputes, and whether a chargeback has locked it.
///
/// The total is not stored: [`Account::total`] computes it from the available
/// and held amounts, so it always equals their sum.
///
/// The methods add with `Decimal::saturating_add` and subtract with
/// `Decimal::saturating_sub`, which never panic, as the operators `+` and `-`
/// do on an overflow. Within the limits that the engine checks first, every
/// amount of an account at most ten to the power 24, and every amount added
/// to it or taken from it at most ten to the power 13, each with at most four
/// places past the decimal point, no sum or difference saturates or is
/// rounded: a `Decimal` holds each of them exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    /// The client ID of the client that the account belongs to.
    client: u16,
    /// The funds the client can spend.
    available: Decimal,
    /// The funds held for open disputes.
    held: Decimal,
    /// Whether a chargeback has locked the account.
    locked: bool,
}

impl Account {
    /// The account of a client with no transaction applied yet: zero
    /// amounts, and not locked.
    pub fn new(client: u16) -> Account {
        Account {
            client,
            available: Decimal::ZERO,
            held: Decimal::ZERO,
            locked: false,
        }
    }

    /// The client ID of the client that the account belongs to.
    pub fn client(&self) -> u16 {
        self.client
    }

    /// The funds the client can spend.
    pub fn available(&self) -> Decimal {
        self.available
    }

    /// The funds held for open disputes.
    pub fn held(&self) -> Decimal {
        self.held
    }

    /// The available amount plus the held amount.
    pub fn total(&self) -> Decimal {
        self.available.saturating_add(self.held)
    }

    /// Whether a chargeback has locked the account.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// The account after a deposit of `amount`: the available amount goes up
    /// by it.
    ///
    /// Whether the total may take it is for the engine to decide.
    pub fn deposit(&self, amount: Decimal) -> Account {
        Account {
            available: self.available.saturating_add(amount),
            ..*self
        }
    }

    /// The account after a withdrawal of `amount`: the available amount goes
    /// down by it.
    ///
    /// The available amount may become negative here: whether it covers the
    /// withdrawal is for the engine to decide.
    pub fn withdraw(&self, amount: Decimal) -> Account {
        Account {
            available: self.available.saturating_sub(amount),
            ..*self
        }
    }

    /// The account after a dispute of a withdrawal of `amount`: the held
    /// amount goes up by it, as a provisional credit.
    pub fn dispute(&self, amount: Decimal) -> Account {
        Account {
            held: self.held.saturating_add(amount),
            ..*self
        }
    }

    /// The account after a resolve of a disputed withdrawal of `amount`: the
    /// held amount goes down by it, as the provisional credit is taken back.
    pub fn resolve(&self, amount: Decimal) -> Account {
        Account {
            held: self.held.saturating_sub(amount),
            ..*self
        }
    }

    /// The account after a chargeback of a disputed withdrawal of `amount`:
    /// the held amount goes down by it, the available amount goes up by it,
    /// and the account is locked.
    pub fn charge_back(&self, amount: Decimal) -> Account {
        Account {
            available: self.available.saturating_add(amount),
            held: self.held.saturating_sub(amount),
            locked: true,
            ..*self
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rust_decimal::Decimal;

    use super::Account;

    /// The decimal that `text` writes; the tests write only valid ones.
    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    /// An account of client 7 with the given amounts, built through deposits,
    /// a withdrawal and a dispute, as the engine would build it.
    fn account(available: &str, held: &str) -> Account {
        Account::new(7)
            .deposit(dec(available))
            .deposit(dec(held))
            .withdraw(dec(held))
            .dispute(dec(held))
    }

    /// Checks the client, amounts and lock of `account`, with the amounts
    /// compared as numbers and by scale.
    fn assert_account(account: Account, available: &str, held: &str, total: &str, locked: bool) {
        assert_eq!(account.client(), 7);
        for (got, want) in [
            (account.available(), available),
            (account.held(), held),
            (account.total(), total),
        ] {
            assert_eq!(got, dec(want));
            assert_eq!(
                got.scale(),
                dec(want).scale(),
                "{got} has the scale of {want}"
            );
        }
        assert_eq!(account.is_locked(), locked);
    }

    /// A new account has zero amounts and is not locked.
    #[test]
    fn a_new_account_is_empty_and_open() {
        let account = Account::new(7);
        assert_account(account, "0", "0", "0", false);
    }

    /// Each method has the effects of its transaction, at each scale from 0
    /// to 4, and keeps the larger scale of the amounts it adds or subtracts.
    #[test]
    fn each_method_has_the_effects_of_its_transaction() {
        // Ten plus the amount, ten less the amount, and ten, each with the
        // amount's scale.
        for (amount, plus, minus, ten) in [
            ("3", "13", "7", "10"),
            ("0.5", "10.5", "9.5", "10.0"),
            ("0.25", "10.25", "9.75", "10.00"),
            ("0.125", "10.125", "9.875", "10.000"),
            ("0.0001", "10.0001", "9.9999", "10.0000"),
        ] {
            let start = account("10", "0");
            assert_account(start.deposit(dec(amount)), plus, "0", plus, false);
            assert_account(start.withdraw(dec(amount)), minus, "0", minus, false);

            let start = account("0", "10");
            assert_account(start.dispute(dec(amount)), "0", plus, plus, false);
            assert_account(start.resolve(dec(amount)), "0", minus, minus, false);
            assert_account(start.charge_back(dec(amount)), amount, minus, ten, true);
        }

        let start = account("6", "0");
        let disputed = start.dispute(dec("4.0"));
        assert_account(disputed, "6", "4.0", "10.0", false);
        // The held amount is zero, so the total is the available amount, as
        // it is, with its own scale.
        let resolved = disputed.resolve(dec("4.0"));
        assert_account(resolved, "6", "0.0", "6", false);
        let charged_back = disputed.charge_back(dec("4.0"));
        assert_account(charged_back, "10.0", "0.0", "10.0", true);
    }

    /// The sums and differences at the limits that the engine checks are
    /// exact: ten to the power 24, the largest total, less or plus the
    /// largest amount, ten to the power 13, or the smallest, 0.0001.
    #[test]
    fn sums_and_differences_at_the_limits_are_exact() {
        let limit = dec("1000000000000000000000000");
        for amount in ["10000000000000", "0.0001", "9999999999999.9999"] {
            let amount = dec(amount);
            let below = limit - amount;
            assert_eq!(
                Account::new(7).deposit(below).deposit(amount).total(),
                limit
            );
            assert_eq!(
                Account::new(7).deposit(below).dispute(amount).total(),
                limit
            );
            assert_eq!(
                Account::new(7).dispute(below).deposit(amount).total(),
                limit
            );
            let at_limit = Account::new(7).deposit(limit);
            assert_eq!(at_limit.withdraw(amount).available(), below);
            assert_eq!(at_limit.withdraw(amount).deposit(amount).available(), limit);
            let held = Account::new(7).dispute(limit);
            assert_eq!(held.resolve(amount).held(), below);
            assert_eq!(held.charge_back(amount).held(), below);
            assert_eq!(held.charge_back(amount).available(), amount);
            assert_eq!(held.charge_back(amount).total(), limit);
        }
        assert_eq!(
            Account::new(7)
                .deposit(dec("999999999999999999999999.9999"))
                .deposit(dec("0.0001"))
                .available(),
            limit
        );
    }

    /// A method gives a new account and leaves the one it is called on as
    /// it was.
    #[test]
    fn a_method_leaves_its_account_unchanged() {
        let start = account("10", "2");
        let copy = start;
        let _ = start.deposit(dec("1"));
        let _ = start.withdraw(dec("1"));
        let _ = start.dispute(dec("1"));
        let _ = start.resolve(dec("1"));
        let _ = start.charge_back(dec("1"));
        assert_eq!(start, copy);
        assert_account(start, "10", "2", "12", false);
    }

    /// No method checks the conditions of its transaction: a withdrawal may
    /// take the available amount below zero, and a resolve the held one.
    #[test]
    fn methods_do_not_check_the_conditions_of_a_transaction() {
        let start = account("1", "0");
        assert_account(start.withdraw(dec("5")), "-4", "0", "-4", false);
        assert_account(start.resolve(dec("5")), "1", "-5", "-4", false);
    }

    /// Far beyond the limits that the engine checks, which no account
    /// reaches, an amount saturates at the largest or the smallest `Decimal`
    /// rather than panic.
    #[test]
    fn amounts_saturate_rather_than_panic() {
        let full = Account::new(7).deposit(Decimal::MAX);
        assert_eq!(full.deposit(dec("1")).available(), Decimal::MAX);
        assert_eq!(full.dispute(Decimal::MAX).total(), Decimal::MAX);
        let empty = Account::new(7).withdraw(Decimal::MAX);
        assert_eq!(empty.withdraw(dec("1")).available(), Decimal::MIN);
        assert_eq!(empty.resolve(Decimal::MAX).total(), Decimal::MIN);
    }
}
