//! The account of a client, and the exact arithmetic that gives an account
//! its new amounts.
//!
//! An [`Account`] never changes in place: each of its transaction methods
//! gives the account that the transaction would leave, or `None` when an
//! amount of that account would not be exact. The engine can therefore check
//! every condition of a transaction before it applies any of its effects.

use rust_decimal::Decimal;

/// The account of one client: the funds the client can spend, the funds held
/// for open disputes, and whether a chargeback has locked it.
///
/// The total is not stored: [`Account::total`] computes it from the available
/// and held amounts, so it always equals their sum.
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
    ///
    /// Every account that [`Account::new`] and the transaction methods give
    /// has an exact total, as the methods check it, so this sum is exact too;
    /// `saturating_add` only keeps it from panicking.
    pub fn total(&self) -> Decimal {
        self.available.saturating_add(self.held)
    }

    /// Whether a chargeback has locked the account.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// The account after a deposit of `amount`: the available amount goes up
    /// by it.
    pub fn deposit(&self, amount: Decimal) -> Option<Account> {
        self.with(add(self.available, amount)?, self.held, self.locked)
    }

    /// The account after a withdrawal of `amount`: the available amount goes
    /// down by it.
    ///
    /// The available amount may become negative here: whether it covers the
    /// withdrawal is for the engine to decide.
    pub fn withdraw(&self, amount: Decimal) -> Option<Account> {
        self.with(sub(self.available, amount)?, self.held, self.locked)
    }

    /// The account after a dispute of a withdrawal of `amount`: the held
    /// amount goes up by it, as a provisional credit.
    pub fn dispute(&self, amount: Decimal) -> Option<Account> {
        self.with(self.available, add(self.held, amount)?, self.locked)
    }

    /// The account after a resolve of a disputed withdrawal of `amount`: the
    /// held amount goes down by it, as the provisional credit is taken back.
    pub fn resolve(&self, amount: Decimal) -> Option<Account> {
        self.with(self.available, sub(self.held, amount)?, self.locked)
    }

    /// The account after a chargeback of a disputed withdrawal of `amount`:
    /// the held amount goes down by it, the available amount goes up by it,
    /// and the account is locked.
    pub fn charge_back(&self, amount: Decimal) -> Option<Account> {
        let held = sub(self.held, amount)?;
        let available = add(self.available, amount)?;
        self.with(available, held, true)
    }

    /// This client's account with the given values, if its total is exact.
    fn with(&self, available: Decimal, held: Decimal, locked: bool) -> Option<Account> {
        add(available, held)?;
        Some(Account {
            client: self.client,
            available,
            held,
            locked,
        })
    }
}

/// `a` plus `b`, or `None` if a `Decimal` cannot hold the sum exactly.
///
/// `Decimal::checked_add` gives `None` on an overflow, but rounds a sum whose
/// digits the 96 bits of its mantissa cannot hold to fewer places past the
/// decimal point: `Decimal::MAX` plus 0.0001 gives `Decimal::MAX`. The sum
/// it gives is therefore kept only if [`exact`] finds it equal to the exact
/// one.
fn add(a: Decimal, b: Decimal) -> Option<Decimal> {
    exact(a.checked_add(b)?, a, b, i128::checked_add)
}

/// `a` minus `b`, or `None` if a `Decimal` cannot hold the difference
/// exactly, as for [`add`].
fn sub(a: Decimal, b: Decimal) -> Option<Decimal> {
    exact(a.checked_sub(b)?, a, b, i128::checked_sub)
}

/// `result`, if it equals `operation` applied to `a` and `b` exactly.
///
/// The three amounts are counted as whole numbers of units of the last place
/// of whichever of `a` and `b` has more places past the decimal point: in
/// hundredths, for 1.5 and 0.25. `operation` is exact on whole numbers, so a
/// rounded result differs from the count it gives, and an exact result equals
/// it, even with fewer places: 0.5 plus the largest amount with one place,
/// 7,922,816,251,426,433,759,354,395,033.5, gives an exact sum with none.
///
/// Every amount of an account has at most four places, as the amounts of the
/// input have, so no count overflows an `i128`: a mantissa of 96 bits, times
/// ten to the power four, is far below the largest `i128`.
fn exact(
    result: Decimal,
    a: Decimal,
    b: Decimal,
    operation: fn(i128, i128) -> Option<i128>,
) -> Option<Decimal> {
    let scale = a.scale().max(b.scale());
    let expected = operation(units(a, scale)?, units(b, scale)?)?;
    (units(result, scale)? == expected).then_some(result)
}

/// `amount` as a whole number of units of the place `scale` past the decimal
/// point, or `None` if `amount` has more places than `scale`, or if the
/// number does not fit an `i128`.
fn units(amount: Decimal, scale: u32) -> Option<i128> {
    let factor = 10_i128.checked_pow(scale.checked_sub(amount.scale())?)?;
    amount.mantissa().checked_mul(factor)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rust_decimal::Decimal;

    use super::{Account, add, sub};

    /// The decimal that `text` writes; the tests write only valid ones.
    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    /// An account of client 7 with the given amounts, built through deposits
    /// and disputes as the engine would build it.
    fn account(available: &str, held: &str) -> Account {
        let account = Account::new(7)
            .deposit(dec(available))
            .unwrap()
            .deposit(dec(held))
            .unwrap();
        account
            .withdraw(dec(held))
            .unwrap()
            .dispute(dec(held))
            .unwrap()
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
        for (amount, after_deposit, after_withdrawal) in [
            ("3", "13", "7"),
            ("0.5", "10.5", "9.5"),
            ("0.25", "10.25", "9.75"),
            ("0.125", "10.125", "9.875"),
            ("0.0001", "10.0001", "9.9999"),
        ] {
            let start = account("10", "0");
            let deposited = start.deposit(dec(amount)).unwrap();
            assert_account(deposited, after_deposit, "0", after_deposit, false);
            let withdrawn = start.withdraw(dec(amount)).unwrap();
            assert_account(withdrawn, after_withdrawal, "0", after_withdrawal, false);
        }

        let start = account("6", "0");
        let disputed = start.dispute(dec("4.0")).unwrap();
        assert_account(disputed, "6", "4.0", "10.0", false);
        // The held amount is zero, so the total is the available amount, as
        // it is, with its own scale.
        let resolved = disputed.resolve(dec("4.0")).unwrap();
        assert_account(resolved, "6", "0.0", "6", false);
        let charged_back = disputed.charge_back(dec("4.0")).unwrap();
        assert_account(charged_back, "10.0", "0.0", "10.0", true);
    }

    /// A method gives a new account and leaves the one it is called on as
    /// it was.
    #[test]
    fn a_method_leaves_its_account_unchanged() {
        let start = account("10", "2");
        let copy = start;
        start.deposit(dec("1")).unwrap();
        start.withdraw(dec("1")).unwrap();
        start.dispute(dec("1")).unwrap();
        start.resolve(dec("1")).unwrap();
        start.charge_back(dec("1")).unwrap();
        assert_eq!(start, copy);
        assert_account(start, "10", "2", "12", false);
    }

    /// No method checks the conditions of its transaction: a withdrawal may
    /// take the available amount below zero, and a resolve the held one.
    #[test]
    fn methods_do_not_check_the_conditions_of_a_transaction() {
        let start = account("1", "0");
        assert_account(start.withdraw(dec("5")).unwrap(), "-4", "0", "-4", false);
        assert_account(start.resolve(dec("5")).unwrap(), "1", "-5", "-4", false);
    }

    /// `add` and `sub` give `None` for a result that `checked_add` and
    /// `checked_sub` round or overflow.
    #[test]
    fn rounded_and_overflowing_results_are_refused() {
        // Rounded: the result that `checked_add` gives is not the exact one.
        assert_eq!(Decimal::MAX.checked_add(dec("0.0001")), Some(Decimal::MAX));
        assert_eq!(add(Decimal::MAX, dec("0.0001")), None);
        let big = dec("7922816251426433759354395.0335");
        assert_eq!(
            big.checked_add(dec("0.0001")),
            Some(dec("7922816251426433759354395.034"))
        );
        assert_eq!(add(big, dec("0.0001")), None);
        assert_eq!(sub(Decimal::MIN, dec("0.0001")), None);
        assert_eq!(sub(-big, dec("0.0001")), None);
        // Overflowing.
        assert_eq!(add(Decimal::MAX, dec("1")), None);
        assert_eq!(sub(Decimal::MIN, dec("1")), None);
        // Exact, at the edge.
        assert_eq!(add(Decimal::MAX - dec("1"), dec("1")), Some(Decimal::MAX));
        assert_eq!(sub(Decimal::MAX, Decimal::MAX), Some(Decimal::ZERO));
        assert_eq!(add(big, dec("0.0000")), Some(big));
    }

    /// When either amount is zero, `add` and `sub` give the other, or its
    /// negation, as it is, with its own scale: the result is exact. Two
    /// equal amounts that are not zero give a zero with their scale.
    #[test]
    fn a_zero_amount_gives_the_other_as_it_is() {
        for (a, b, sum) in [
            ("6", "0.0", "6"),
            ("0.0", "6", "6"),
            ("0", "1.50", "1.50"),
            ("0.0000", "0", "0"),
        ] {
            let got = add(dec(a), dec(b)).unwrap();
            assert_eq!(got, dec(sum), "{a} + {b}");
            assert_eq!(got.scale(), dec(sum).scale(), "{a} + {b}");
        }
        for (a, b, difference) in [
            ("6", "0.0", "6"),
            ("0.00", "2.5", "-2.5"),
            ("2.5", "2.5", "0.0"),
            ("0.0001", "0.0001", "0.0000"),
        ] {
            let got = sub(dec(a), dec(b)).unwrap();
            assert_eq!(got, dec(difference), "{a} - {b}");
            assert_eq!(got.scale(), dec(difference).scale(), "{a} - {b}");
        }
        assert_eq!(add(Decimal::MAX, Decimal::ZERO), Some(Decimal::MAX));
        assert_eq!(sub(Decimal::ZERO, Decimal::MAX), Some(Decimal::MIN));
    }

    /// A result that the mantissa cannot hold at the larger scale of its
    /// amounts, but that it holds exactly with fewer places, is kept; its
    /// neighbours, which it cannot hold exactly, are refused.
    #[test]
    fn an_exact_result_with_fewer_places_is_kept() {
        let largest_with_one_place = dec("7922816251426433759354395033.5");
        assert_eq!(largest_with_one_place.mantissa(), (1_i128 << 96) - 1);
        let sum = add(largest_with_one_place, dec("0.5")).unwrap();
        assert_eq!(sum, dec("7922816251426433759354395034"));
        assert_eq!(sum.scale(), 0);
        assert_eq!(add(largest_with_one_place, dec("0.6")), None);
        assert_eq!(add(largest_with_one_place, dec("0.4")), None);

        let round = dec("7922816251426433759354395030");
        let difference = sub(round, dec("0.10")).unwrap();
        assert_eq!(difference, dec("7922816251426433759354395029.9"));
        assert_eq!(difference.scale(), 1);
        assert_eq!(sub(round, dec("0.11")), None);
        assert_eq!(sub(round, dec("0.09")), None);
    }

    /// An amount whose places do not fit the count of [`super::exact`] is
    /// refused rather than miscounted.
    #[test]
    fn units_are_counted_only_when_they_fit() {
        assert_eq!(super::units(dec("1.5"), 4), Some(15_000));
        assert_eq!(super::units(dec("-0.0001"), 4), Some(-1));
        assert_eq!(super::units(dec("1.25"), 1), None);
        assert_eq!(
            super::units(Decimal::MAX, 9),
            Some(Decimal::MAX.mantissa() * 1_000_000_000)
        );
        assert_eq!(super::units(Decimal::MAX, 10), None);
    }

    /// Each method gives `None` when an amount of the account it would leave
    /// is not exact.
    #[test]
    fn a_method_gives_none_beyond_the_range_of_amounts() {
        let full = Account::new(7).deposit(Decimal::MAX).unwrap();
        assert_eq!(full.deposit(dec("1")), None);
        assert_eq!(full.deposit(dec("0.0001")), None);
        assert_eq!(full.withdraw(dec("0.0001")), None);
        assert_eq!(full.dispute(Decimal::MAX), None);
        let negative = Account::new(7).withdraw(Decimal::MAX).unwrap();
        assert_eq!(negative.withdraw(dec("1")), None);
        assert_eq!(negative.resolve(Decimal::MAX), None);
        assert_eq!(full.charge_back(dec("1")), None);
    }

    /// An account whose total would not be exact is refused, though its
    /// available and held amounts would each be.
    #[test]
    fn an_account_whose_total_is_not_exact_is_refused() {
        let held = Account::new(7).dispute(Decimal::MAX).unwrap();
        assert_eq!(held.total(), Decimal::MAX);
        assert_eq!(held.deposit(dec("1")), None);
        assert_eq!(held.deposit(dec("0.0001")), None);
        let available = Account::new(7).deposit(Decimal::MAX).unwrap();
        assert_eq!(available.dispute(dec("1")), None);
    }
}
