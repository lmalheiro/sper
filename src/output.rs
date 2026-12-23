//! Writing the accounts: the header row, then one output record for each
//! account, as CSV.
//!
//! Each amount is written in plain decimal form, with as many places past
//! the decimal point as its scale, and never with an exponent; the locked
//! state is written `true` or `false`.

use std::io::{self, Write};

use rust_decimal::Decimal;
use serde::Serialize;

use crate::account::Account;

/// The names of the fields of the header row, in their order.
const HEADER: [&str; 5] = ["client", "available", "held", "total", "locked"];

/// One account, as a record of the output writes it: its fields are declared
/// in the order of the header row, which is the order in which `serde`
/// writes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct OutputRecord {
    /// The client ID.
    client: u16,
    /// The funds the client can spend.
    available: Decimal,
    /// The funds held for open disputes.
    held: Decimal,
    /// The available amount plus the held amount.
    total: Decimal,
    /// Whether a chargeback has locked the account.
    locked: bool,
}

impl From<&Account> for OutputRecord {
    /// The output record of `account`.
    fn from(account: &Account) -> OutputRecord {
        OutputRecord {
            client: account.client(),
            available: account.available(),
            held: account.held(),
            total: account.total(),
            locked: account.is_locked(),
        }
    }
}

/// Writes the header row, then the output record of each account of
/// `accounts`, in their order, to `out`, and flushes it.
///
/// The header row is written even when there is no account. The writer of
/// `csv` keeps what it writes in its buffer until the buffer is full or
/// flushed; dropping it flushes it too, but ignores an error, so this
/// function flushes it itself, and returns the error of a write that fails,
/// the last ones included.
pub fn write<W: Write, I: IntoIterator<Item = Account>>(out: W, accounts: I) -> io::Result<()> {
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .from_writer(out);
    writer.write_record(HEADER)?;
    for account in accounts {
        writer.serialize(OutputRecord::from(&account))?;
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::str::FromStr;

    use rust_decimal::Decimal;

    use super::write;
    use crate::account::Account;

    /// The decimal that `text` writes.
    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    /// What `write` writes for `accounts`.
    fn written(accounts: Vec<Account>) -> String {
        let mut out = Vec::new();
        write(&mut out, accounts).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// No account: the header row alone.
    #[test]
    fn no_account_gives_the_header_row_alone() {
        assert_eq!(written(Vec::new()), "client,available,held,total,locked\n");
    }

    /// Each account gives a record, in the order given, with its amounts in
    /// plain decimal form, each with its own scale.
    #[test]
    fn each_account_gives_a_record() {
        let deposited = |client, amount| Account::new(client).deposit(dec(amount)).unwrap();
        let held = deposited(5, "2.5")
            .withdraw(dec("1.25"))
            .unwrap()
            .dispute(dec("1.25"))
            .unwrap();
        let locked = held.charge_back(dec("1.25")).unwrap();
        let accounts = vec![
            deposited(1, "10"),
            deposited(2, "0.5"),
            deposited(3, "0.25"),
            deposited(4, "0.125"),
            deposited(6, "0.0001"),
            Account::new(7),
            deposited(65535, "79228162514264337593543950335"),
            deposited(0, "10000000000000000.0"),
            held,
            locked,
        ];
        assert_eq!(
            written(accounts),
            "client,available,held,total,locked\n\
             1,10,0,10,false\n\
             2,0.5,0,0.5,false\n\
             3,0.25,0,0.25,false\n\
             4,0.125,0,0.125,false\n\
             6,0.0001,0,0.0001,false\n\
             7,0,0,0,false\n\
             65535,79228162514264337593543950335,0,79228162514264337593543950335,false\n\
             0,10000000000000000.0,0,10000000000000000.0,false\n\
             5,1.25,1.25,2.50,false\n\
             5,2.50,0.00,2.50,true\n"
        );
    }

    /// An output that accepts `budget` bytes, then fails every write; and
    /// whose flush fails if `flush_fails`.
    struct Failing {
        /// The bytes written.
        written: Vec<u8>,
        /// The bytes it still accepts.
        budget: usize,
        /// Whether its flush fails.
        flush_fails: bool,
    }

    impl Write for Failing {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.budget == 0 {
                return Err(io::Error::other("the output is full"));
            }
            let len = buf.len().min(self.budget);
            self.written.extend_from_slice(&buf[..len]);
            self.budget -= len;
            Ok(len)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.flush_fails {
                return Err(io::Error::other("the output cannot be flushed"));
            }
            Ok(())
        }
    }

    /// A write that fails, the first one or a later one, and a flush that
    /// fails, are returned as errors.
    #[test]
    fn a_failing_output_gives_an_error() {
        let accounts =
            || (1..=1_000).map(|client| Account::new(client).deposit(dec("1.5")).unwrap());
        for (budget, flush_fails, reason) in [
            (0, false, "the output is full"),
            (10, false, "the output is full"),
            (15_000, false, "the output is full"),
            (usize::MAX, true, "the output cannot be flushed"),
        ] {
            let mut out = Failing {
                written: Vec::new(),
                budget,
                flush_fails,
            };
            let error = write(&mut out, accounts()).unwrap_err();
            assert_eq!(error.to_string(), reason, "{budget}");
            assert!(out.written.len() <= budget);
        }
    }
}
