//! Reading the input: its header row, then each row after it as an input
//! record.
//!
//! The input is CSV, one row per line. [`Rows`] reads it a line at a time,
//! splits each line into its fields, checks that the first line is the
//! header row `type, client, tx, amount`, and gives each line after it as an
//! [`InputRecord`] with its line number, until the end of the input, a read
//! that fails, or a malformed row. A malformed row is reported with the first
//! [`Condition`] that it meets, in the order in which the conditions are
//! declared.
//!
//! A line may hold at most [`LINE_LIMIT`] bytes, and `Rows` reads no more of
//! a line than the byte past them: a line of any length, even one that never
//! ends, takes no more memory than that.

use std::borrow::Cow;
use std::fmt;
use std::io::{self, BufRead, Read};
use std::str::FromStr;

use rust_decimal::Decimal;

/// The most bytes that a line of the input may hold, the header row's
/// included, not counting the line break that ends it.
pub const LINE_LIMIT: usize = 1024;

/// The most bytes of a line that `Rows` reads at once: one past
/// [`LINE_LIMIT`], the byte that shows a line to be too long.
const READ_LIMIT: u64 = LINE_LIMIT as u64 + 1;

/// The names of the fields of the header row, in their order.
const HEADER: [&str; 4] = ["type", "client", "tx", "amount"];

/// The largest number of places past the decimal point that an amount may
/// have.
const AMOUNT_MAX_SCALE: u32 = 4;

/// The type of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionType {
    /// Money paid into the client's account.
    Deposit,
    /// A payment made with the card, or a cash withdrawal.
    Withdrawal,
    /// The client's claim that a withdrawal was erroneous.
    Dispute,
    /// The end of a dispute without a chargeback.
    Resolve,
    /// The end of a dispute in the client's favour.
    Chargeback,
}

impl fmt::Display for TransactionType {
    /// Writes the type's name in lower case, as the input writes it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TransactionType::Deposit => "deposit",
            TransactionType::Withdrawal => "withdrawal",
            TransactionType::Dispute => "dispute",
            TransactionType::Resolve => "resolve",
            TransactionType::Chargeback => "chargeback",
        })
    }
}

/// One transaction, as a row of the input gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputRecord {
    /// The type of the transaction.
    pub kind: TransactionType,
    /// The client ID.
    pub client: u16,
    /// The transaction ID.
    pub tx: u32,
    /// The amount, or `None` when the field is empty or missing; when it is
    /// given, it is greater than zero, with at most four places past the
    /// decimal point.
    pub amount: Option<Decimal>,
}

/// A row of the input, read into an input record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    /// The row's line number in the input, counting the header row as line 1.
    pub line: u64,
    /// The transaction that the row holds.
    pub record: InputRecord,
}

/// What makes a row malformed, in the order in which a row is checked: a row
/// that meets several conditions is reported with the first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition {
    /// The line holds more than [`LINE_LIMIT`] bytes.
    TooLong,
    /// The line is empty, or holds only spaces and tabs.
    Blank,
    /// A field starts with a double quote, and no double quote ends its
    /// value, or more than spaces and tabs come after the one that does.
    Quote,
    /// The row has fewer than three fields or more than four.
    FieldCount,
    /// The type is not one of the five.
    Type,
    /// The client ID is not an integer from 0 to 65535 written in decimal
    /// digits.
    Client,
    /// The transaction ID is not an integer from 0 to 4294967295 written in
    /// decimal digits.
    Tx,
    /// The amount is neither empty nor a number greater than zero with at
    /// most four places past the decimal point.
    Amount,
}

impl fmt::Display for Condition {
    /// Writes the condition as the reason of a stopped run gives it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Condition::TooLong => write!(
                f,
                "it holds more than {LINE_LIMIT} bytes, the most that a line may hold"
            ),
            Condition::Blank => f.write_str("the line is blank"),
            Condition::Quote => f.write_str(
                "a field that starts with a double quote has no double quote that ends its \
                 value, or more than whitespace after the one that does",
            ),
            Condition::FieldCount => {
                f.write_str("it has fewer than three fields or more than four")
            }
            Condition::Type => {
                f.write_str("its type is not deposit, withdrawal, dispute, resolve or chargeback")
            }
            Condition::Client => f.write_str(
                "its client ID is not an integer from 0 to 65535 written in decimal digits",
            ),
            Condition::Tx => f.write_str(
                "its transaction ID is not an integer from 0 to 4294967295 written in decimal \
                 digits",
            ),
            Condition::Amount => f.write_str(
                "its amount is not a number greater than zero with at most four places past the \
                 decimal point",
            ),
        }
    }
}

/// Why the input cannot be read on.
#[derive(Debug)]
pub enum InputError {
    /// Reading the input failed, with the operating system's reason.
    Read(io::Error),
    /// The first line of the input holds more than [`LINE_LIMIT`] bytes, so
    /// it is not the header row, whatever they are.
    HeaderTooLong,
    /// The input does not start with the header row: its first line is not
    /// the header row, or it has no first line.
    Header,
    /// A row is malformed.
    Malformed {
        /// The row's line number in the input.
        line: u64,
        /// The first condition that the row meets.
        condition: Condition,
    },
}

/// How much of a line [`Rows`] has read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Line {
    /// The whole line, which holds at most [`LINE_LIMIT`] bytes.
    Whole,
    /// The first [`LINE_LIMIT`] bytes of the line and the byte after them,
    /// which make it too long; the rest of the line is not read.
    TooLong,
}

/// The rows of an input, read a line at a time.
///
/// `Rows` is an iterator: it gives each row after the header row, or the
/// error that stops the reading, and then `None`, however often it is called.
#[derive(Debug)]
pub struct Rows<R: BufRead> {
    /// The input.
    input: R,
    /// The line number of the last line read.
    line: u64,
    /// The bytes of the last line read, without its line break, kept to read
    /// the next one into: never more than [`LINE_LIMIT`] plus one.
    buffer: Vec<u8>,
    /// Whether the input has ended, or an error has stopped the reading.
    done: bool,
}

impl<R: BufRead> Rows<R> {
    /// Reads the first line of `input` and checks that it is the header row.
    ///
    /// Whitespace and double quotes around the names of the header row are
    /// accepted, as around any field, and nothing else: no other name, order
    /// or number of names. An empty input has no header row either, nor has
    /// one whose first line holds more than [`LINE_LIMIT`] bytes, which is
    /// reported as such.
    pub fn new(input: R) -> Result<Rows<R>, InputError> {
        let mut rows = Rows {
            input,
            line: 0,
            buffer: Vec::with_capacity(LINE_LIMIT + 1),
            done: false,
        };
        match rows.read_line().map_err(InputError::Read)? {
            None => Err(InputError::Header),
            Some(Line::TooLong) => Err(InputError::HeaderTooLong),
            Some(Line::Whole) => match fields(&rows.text()) {
                Ok(names) if names == HEADER => Ok(rows),
                _ => Err(InputError::Header),
            },
        }
    }

    /// Reads the next line into the buffer, without its line break, and
    /// numbers it: `None` at the end of the input.
    ///
    /// A line runs up to and with the next line feed; the last line of the
    /// input may end with no line feed. The line feed that ends a line is
    /// removed, and a carriage return just before it too; a carriage return
    /// anywhere else stays in the line, and the field that holds it cannot be
    /// read.
    ///
    /// No more than [`READ_LIMIT`] bytes of a line are read, through
    /// `Read::take`: if they hold no line feed, the line is too long, and
    /// the rest of it is left unread. There is one exception: when the last
    /// of them is a carriage return, and the next byte of the input, which
    /// `fill_buf` shows without reading it, is a line feed, the two are the
    /// line break of a line of exactly [`LINE_LIMIT`] bytes, which is whole.
    fn read_line(&mut self) -> io::Result<Option<Line>> {
        self.buffer.clear();
        let read = self
            .input
            .by_ref()
            .take(READ_LIMIT)
            .read_until(b'\n', &mut self.buffer)?;
        if read == 0 {
            return Ok(None);
        }
        self.line = self.line.saturating_add(1);
        if self.buffer.last() == Some(&b'\n') {
            self.buffer.pop();
            if self.buffer.last() == Some(&b'\r') {
                self.buffer.pop();
            }
            return Ok(Some(Line::Whole));
        }
        if self.buffer.len() <= LINE_LIMIT {
            // The input ended before a line feed.
            return Ok(Some(Line::Whole));
        }
        if self.buffer.last() == Some(&b'\r') && self.peek()? == Some(b'\n') {
            self.input.consume(1);
            self.buffer.pop();
            return Ok(Some(Line::Whole));
        }
        Ok(Some(Line::TooLong))
    }

    /// The next byte of the input, which is left unread: `None` at the end of
    /// the input. A read that a signal interrupts is tried again, as
    /// `read_until` does.
    fn peek(&mut self) -> io::Result<Option<u8>> {
        loop {
            match self.input.fill_buf() {
                Ok(bytes) => return Ok(bytes.first().copied()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// The text of the last line read, which holds no line break.
    ///
    /// Each sequence of bytes that is not UTF-8 is replaced with the
    /// character U+FFFD, which no type, ID or amount holds.
    fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.buffer)
    }

    /// Reads the next line into a row: `None` at the end of the input.
    ///
    /// A line that is too long is malformed, and is not split into fields.
    fn next_row(&mut self) -> Result<Option<Row>, InputError> {
        let Some(read) = self.read_line().map_err(InputError::Read)? else {
            return Ok(None);
        };
        let line = self.line;
        let malformed = |condition| InputError::Malformed { line, condition };
        if read == Line::TooLong {
            return Err(malformed(Condition::TooLong));
        }
        let text = self.text();
        if is_blank(&text) {
            return Err(malformed(Condition::Blank));
        }
        let record = fields(&text)
            .and_then(|fields| record(&fields))
            .map_err(malformed)?;
        Ok(Some(Row { line, record }))
    }
}

impl<R: BufRead> Iterator for Rows<R> {
    type Item = Result<Row, InputError>;

    /// Gives the next row, or the error that stops the reading; after the
    /// last row and after an error, `None`.
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let next = self.next_row();
        if !matches!(next, Ok(Some(_))) {
            self.done = true;
        }
        next.transpose()
    }
}

/// Whether a line is blank: empty, or holding only spaces and tabs.
fn is_blank(line: &str) -> bool {
    line.chars().all(is_whitespace)
}

/// Whether `c` is whitespace around a field: a space or a tab.
fn is_whitespace(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Splits a line into the values of its fields.
///
/// The fields are separated by commas. Spaces and tabs around a field are
/// not part of its value. A field whose first character, after them, is a
/// double quote holds the text up to the double quote that ends it: two
/// double quotes in a row stand for one double quote of the value, and a
/// double quote that no other follows ends it; only spaces and tabs may come
/// after it, before the comma or the end of the line. A comma between the
/// double quotes does not end the field. A double quote in a field that does
/// not start with one is part of its value.
fn fields(line: &str) -> Result<Vec<String>, Condition> {
    let mut values = Vec::new();
    let mut rest = line;
    loop {
        rest = rest.trim_start_matches(is_whitespace);
        if let Some(quoted) = rest.strip_prefix('"') {
            let (value, after) = quoted_value(quoted).ok_or(Condition::Quote)?;
            values.push(value);
            let after = after.trim_start_matches(is_whitespace);
            if after.is_empty() {
                return Ok(values);
            }
            rest = after.strip_prefix(',').ok_or(Condition::Quote)?;
        } else {
            match rest.split_once(',') {
                Some((value, after)) => {
                    values.push(value.trim_end_matches(is_whitespace).to_owned());
                    rest = after;
                }
                None => {
                    values.push(rest.trim_end_matches(is_whitespace).to_owned());
                    return Ok(values);
                }
            }
        }
    }
}

/// Reads a value between double quotes from `text`, the text after its
/// opening double quote: gives the value and the text after its closing
/// double quote, or `None` if no double quote ends it.
fn quoted_value(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut rest = text;
    loop {
        let (part, after_quote) = rest.split_once('"')?;
        value.push_str(part);
        match after_quote.strip_prefix('"') {
            Some(after_pair) => {
                value.push('"');
                rest = after_pair;
            }
            None => return Some((value, after_quote)),
        }
    }
}

/// Reads the values of a row's fields into an input record, or gives the
/// first condition that they meet, in the order of the header row.
fn record(fields: &[String]) -> Result<InputRecord, Condition> {
    let (kind_field, client_field, tx_field, amount_field) = match fields {
        [kind, client, tx] => (kind, client, tx, None),
        [kind, client, tx, amount] => (kind, client, tx, Some(amount)),
        _ => return Err(Condition::FieldCount),
    };
    let kind = kind(kind_field).ok_or(Condition::Type)?;
    let client = id::<u16>(client_field).ok_or(Condition::Client)?;
    let tx = id::<u32>(tx_field).ok_or(Condition::Tx)?;
    let amount = match amount_field.filter(|field| !field.is_empty()) {
        Some(field) => Some(amount(field).ok_or(Condition::Amount)?),
        None => None,
    };
    Ok(InputRecord {
        kind,
        client,
        tx,
        amount,
    })
}

/// The type of transaction that `field` names, in lower case.
fn kind(field: &str) -> Option<TransactionType> {
    match field {
        "deposit" => Some(TransactionType::Deposit),
        "withdrawal" => Some(TransactionType::Withdrawal),
        "dispute" => Some(TransactionType::Dispute),
        "resolve" => Some(TransactionType::Resolve),
        "chargeback" => Some(TransactionType::Chargeback),
        _ => None,
    }
}

/// The ID that `field` writes: one or more of the digits 0 to 9 and nothing
/// else, leading zeros included, making a number that `T` holds.
///
/// The digits are checked first because Rust's parser also accepts a leading
/// `+`.
fn id<T: FromStr>(field: &str) -> Option<T> {
    if field.is_empty() || !field.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    field.parse().ok()
}

/// The amount that `field` writes: a number greater than zero with at most
/// four places past the decimal point.
///
/// `Decimal::from_str_exact` reads the field's text, and fails rather than
/// round digits that a `Decimal` cannot hold; it also reads zero, a leading
/// minus sign and any number of places past the decimal point, which are
/// checked after it.
fn amount(field: &str) -> Option<Decimal> {
    let amount = Decimal::from_str_exact(field).ok()?;
    (amount > Decimal::ZERO && amount.scale() <= AMOUNT_MAX_SCALE).then_some(amount)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{self, BufReader, Read};
    use std::str::FromStr;

    use rust_decimal::Decimal;

    use super::{
        Condition, InputError, InputRecord, LINE_LIMIT, Row, Rows, TransactionType, amount, fields,
        id,
    };

    /// The header row, as most tests write it, with its line feed.
    const HEADER: &str = "type, client, tx, amount\n";

    /// `text` followed by as many spaces as make it `len` bytes long.
    fn padded(text: &str, len: usize) -> String {
        format!("{text}{}", " ".repeat(len - text.len()))
    }

    /// An input that gives each of its parts in a read of its own: some
    /// bytes, or an error.
    struct Parts(VecDeque<io::Result<Vec<u8>>>);

    impl Read for Parts {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.pop_front() {
                None => Ok(0),
                Some(Err(error)) => Err(error),
                Some(Ok(bytes)) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
            }
        }
    }

    /// The values `fields` should give, as owned strings.
    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// The rows that `Rows` gives for `input`, ending with the error that
    /// stopped it, if any.
    fn read(input: &[u8]) -> Result<Vec<Row>, InputError> {
        Rows::new(input)?.collect()
    }

    /// The condition and line number of the malformed row in `input`.
    fn malformed(input: &str) -> (u64, Condition) {
        match read(input.as_bytes()) {
            Err(InputError::Malformed { line, condition }) => (line, condition),
            other => panic!("expected a malformed row, got {other:?}"),
        }
    }

    /// The decimal that `text` writes.
    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    /// An input record of a deposit.
    fn deposit(client: u16, tx: u32, amount: &str) -> InputRecord {
        InputRecord {
            kind: TransactionType::Deposit,
            client,
            tx,
            amount: Some(dec(amount)),
        }
    }

    /// Rows are numbered from 1 for the header row, and each gives its
    /// input record.
    #[test]
    fn rows_are_read_with_their_line_numbers() {
        let input = format!(
            "{HEADER}deposit, 1, 1, 1.0\nwithdrawal, 2, 3, 0.5\ndispute, 2, 3,\nresolve, 2, 3\n\
             chargeback,2,3,\n"
        );
        let rows = read(input.as_bytes()).unwrap();
        let kinds: Vec<_> = rows.iter().map(|row| (row.line, row.record.kind)).collect();
        assert_eq!(
            kinds,
            [
                (2, TransactionType::Deposit),
                (3, TransactionType::Withdrawal),
                (4, TransactionType::Dispute),
                (5, TransactionType::Resolve),
                (6, TransactionType::Chargeback),
            ]
        );
        assert_eq!(rows[0].record, deposit(1, 1, "1.0"));
        assert_eq!(rows[1].record.amount, Some(dec("0.5")));
        assert_eq!(rows[2].record.amount, None);
        assert_eq!(rows[3].record.amount, None);
    }

    /// Lines may end with a line feed, with a carriage return and a line
    /// feed, or, for the last, with neither.
    #[test]
    fn lines_end_with_lf_crlf_or_nothing() {
        for input in [
            "type,client,tx,amount\ndeposit,1,1,2\ndeposit,1,2,3\n",
            "type,client,tx,amount\r\ndeposit,1,1,2\r\ndeposit,1,2,3\r\n",
            "type,client,tx,amount\r\ndeposit,1,1,2\ndeposit,1,2,3",
        ] {
            let rows = read(input.as_bytes()).unwrap();
            assert_eq!(
                rows,
                [
                    Row {
                        line: 2,
                        record: deposit(1, 1, "2")
                    },
                    Row {
                        line: 3,
                        record: deposit(1, 2, "3")
                    },
                ],
                "{input:?}"
            );
        }
    }

    /// A carriage return that no line feed follows stays in the line, and
    /// the field that holds it cannot be read.
    #[test]
    fn a_carriage_return_without_a_line_feed_stays_in_the_line() {
        assert_eq!(
            malformed(&format!("{HEADER}deposit, 1, 1, 1.0\r")),
            (2, Condition::Amount)
        );
        assert_eq!(
            malformed(&format!("{HEADER}deposit, 1\r, 1, 1.0\n")),
            (2, Condition::Client)
        );
        assert_eq!(
            malformed(&format!("{HEADER}deposit, 1, 1, 1.0\r\r\n")),
            (2, Condition::Amount)
        );
    }

    /// The header row may have whitespace and double quotes around its
    /// names, and needs no row after it.
    #[test]
    fn the_header_row_allows_whitespace_and_double_quotes() {
        for header in [
            "type,client,tx,amount",
            " type , client , tx , amount ",
            "\ttype\t,\tclient\t,\ttx\t,\tamount\t",
            "\"type\", \"client\", \"tx\", \"amount\"",
            "\"type\",client, \"tx\" ,amount",
        ] {
            let rows = read(format!("{header}\ndeposit, 1, 1, 1.0\n").as_bytes());
            assert_eq!(rows.unwrap().len(), 1, "{header:?}");
            assert!(read(header.as_bytes()).unwrap().is_empty(), "{header:?}");
        }
    }

    /// Any other first line is not the header row, nor is an empty input.
    #[test]
    fn a_wrong_header_is_refused() {
        for input in [
            "",
            "\n",
            " \t\ntype, client, tx, amount\n",
            "deposit, 1, 1, 1.0\n",
            "Type, Client, Tx, Amount\n",
            "client, type, tx, amount\n",
            "type, client, tx\n",
            "type, client, tx, amount, note\n",
            "type, client, tx, \"amount\n",
            "type, client, tx, \"amount\"x\n",
            "type, client, tx, amount,\n",
            "\u{feff}type, client, tx, amount\n",
            "\"type \", client, tx, amount\n",
        ] {
            let result = read(input.as_bytes());
            assert!(
                matches!(result, Err(InputError::Header)),
                "{input:?}: {result:?}"
            );
        }
    }

    /// A blank line is malformed, even as the last line, but a line break
    /// at the end of the input does not start another line.
    #[test]
    fn a_blank_line_is_malformed() {
        assert_eq!(
            malformed(&format!("{HEADER}deposit, 1, 1, 1.0\n\n")),
            (3, Condition::Blank)
        );
        assert_eq!(
            malformed(&format!(
                "{HEADER}deposit, 1, 1, 1.0\n \t\ndeposit, 1, 2, 1.0\n"
            )),
            (3, Condition::Blank)
        );
        assert_eq!(
            read(format!("{HEADER}deposit, 1, 1, 1.0\n").as_bytes())
                .unwrap()
                .len(),
            1
        );
    }

    /// Each condition makes a row malformed, and a row that meets several
    /// gives the first, in the order of the conditions.
    #[test]
    fn each_condition_and_the_first_of_several() {
        for (row, condition) in [
            ("deposit, 1, 3, \"1.0", Condition::Quote),
            ("deposit, 1, 3, \"1.0\"5", Condition::Quote),
            ("deposit, 1", Condition::FieldCount),
            ("deposit, \"1, 3\"", Condition::FieldCount),
            ("deposit, 1, 3, 1.0, 5", Condition::FieldCount),
            ("deposit", Condition::FieldCount),
            (",,,,", Condition::FieldCount),
            ("transfer, 1, 3, 1.0", Condition::Type),
            ("\"dep\"\"osit\", 1, 3, 1.0", Condition::Type),
            ("Deposit, 1, 3, 1.0", Condition::Type),
            (", 1, 3, 1.0", Condition::Type),
            ("deposit, x, 3, 1.0", Condition::Client),
            ("deposit, \" 1\", 3, 1.0", Condition::Client),
            ("deposit, , 3, 1.0", Condition::Client),
            ("deposit, 65536, 3, 1.0", Condition::Client),
            ("deposit, 1, -3, 1.0", Condition::Tx),
            ("deposit, 1, 4294967296, 1.0", Condition::Tx),
            ("deposit, 1, 3, ten", Condition::Amount),
            ("deposit, 1, 3, 1.\"0\"", Condition::Amount),
            ("dispute, 1, 1, -5", Condition::Amount),
            // Several conditions: the first in the order above.
            ("transfer, x, -3, ten, 5", Condition::FieldCount),
            ("transfer, x, -3, ten", Condition::Type),
            ("deposit, x, -3, ten", Condition::Client),
            ("deposit, 1, -3, ten", Condition::Tx),
            ("transfer, x, -3, \"ten, 5", Condition::Quote),
            ("", Condition::Blank),
            (" \t", Condition::Blank),
            (&padded("deposit, 1, 3, 1.0", 1_025), Condition::TooLong),
            (&" ".repeat(1_025), Condition::TooLong),
            (&padded("transfer, \"x", 1_025), Condition::TooLong),
        ] {
            assert_eq!(
                malformed(&format!(
                    "{HEADER}deposit, 1, 1, 1.0\n{row}\ndeposit, 1, 2, 1.0\n"
                )),
                (3, condition),
                "{row:?}"
            );
        }
    }

    /// A header and a row of `LINE_LIMIT` bytes are read whole, whatever
    /// ends them: a line feed, a carriage return and a line feed, or the
    /// end of the input.
    #[test]
    fn lines_of_the_limit_are_read_whole() {
        let header = padded("type, client, tx, amount", LINE_LIMIT);
        let row = padded("deposit, 1, 1, 1.0", LINE_LIMIT);
        for ending in ["\n", "\r\n"] {
            let input = format!("{header}{ending}{row}{ending}deposit, 1, 2, 1.0{ending}");
            let rows = read(input.as_bytes()).unwrap();
            assert_eq!(
                rows,
                [
                    Row {
                        line: 2,
                        record: deposit(1, 1, "1.0")
                    },
                    Row {
                        line: 3,
                        record: deposit(1, 2, "1.0")
                    },
                ],
                "{ending:?}"
            );
        }
        assert!(read(header.as_bytes()).unwrap().is_empty());
        let rows = read(format!("{HEADER}{row}").as_bytes()).unwrap();
        assert_eq!(
            rows,
            [Row {
                line: 2,
                record: deposit(1, 1, "1.0")
            }]
        );
        // A carriage return before the line break is part of the line.
        let row = padded("deposit, 1, 1, 1.0", LINE_LIMIT - 1);
        assert_eq!(
            malformed(&format!("{HEADER}{row}\r\r\n")),
            (2, Condition::Amount)
        );
    }

    /// A header and a row of one byte more are too long, whatever ends them,
    /// and so is a line whose byte past the limit is a carriage return that
    /// no line feed follows.
    #[test]
    fn lines_past_the_limit_are_too_long() {
        let header = padded("type, client, tx, amount", LINE_LIMIT + 1);
        let row = padded("deposit, 1, 1, 1.0", LINE_LIMIT + 1);
        for ending in ["\n", "\r\n", ""] {
            let input = format!("{header}{ending}deposit, 1, 1, 1.0\n");
            let result = read(input.as_bytes());
            assert!(
                matches!(result, Err(InputError::HeaderTooLong)),
                "{ending:?}: {result:?}"
            );
            let input = format!("{HEADER}{row}{ending}deposit, 1, 2, 1.0\n");
            assert_eq!(malformed(&input), (2, Condition::TooLong), "{ending:?}");
        }
        let row = padded("deposit, 1, 1, 1.0", LINE_LIMIT);
        for after in ["\r", "\rx\n", "\r\r\n", "\r \n"] {
            let input = format!("{HEADER}{row}{after}");
            assert_eq!(malformed(&input), (2, Condition::TooLong), "{after:?}");
        }
    }

    /// A line that never ends is too long, and `Rows` reads no further than
    /// the byte past the limit, of the line or of the input.
    #[test]
    fn a_line_is_read_no_further_than_the_byte_past_the_limit() {
        let endless = BufReader::new(io::repeat(b' '));
        assert!(matches!(Rows::new(endless), Err(InputError::HeaderTooLong)));

        let endless = BufReader::new(HEADER.as_bytes().chain(io::repeat(b'a')));
        let mut rows = Rows::new(endless).unwrap();
        assert!(matches!(
            rows.next(),
            Some(Err(InputError::Malformed {
                line: 2,
                condition: Condition::TooLong
            }))
        ));
        assert_eq!(rows.buffer.len(), LINE_LIMIT + 1);
        assert!(rows.next().is_none());

        let input = format!("{HEADER}{}\ndeposit, 1, 1, 1.0\n", "a".repeat(5_000));
        let mut unread = input.as_bytes();
        let mut rows = Rows::new(&mut unread).unwrap();
        assert!(matches!(rows.next(), Some(Err(_))));
        assert!(rows.next().is_none());
        assert_eq!(unread.len(), input.len() - HEADER.len() - (LINE_LIMIT + 1));
    }

    /// The next byte after a carriage return at the limit is looked at
    /// again when a signal interrupts the read, and a read that fails there
    /// is reported.
    #[test]
    fn the_byte_after_a_carriage_return_at_the_limit_is_read_with_care() {
        let row = padded("deposit, 1, 1, 1.0", LINE_LIMIT) + "\r";
        let parts = |third: io::Error| {
            BufReader::new(Parts(VecDeque::from([
                Ok(HEADER.as_bytes().to_vec()),
                Ok(row.as_bytes().to_vec()),
                Err(third),
                Ok(b"\ndeposit, 1, 2, 1.0\n".to_vec()),
            ])))
        };
        let interrupted = io::Error::from(io::ErrorKind::Interrupted);
        let rows: Vec<Row> = Rows::new(parts(interrupted))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].line, 3);

        let mut rows = Rows::new(parts(io::Error::other("the disk is on fire"))).unwrap();
        assert!(matches!(rows.next(), Some(Err(InputError::Read(_)))));
        assert!(rows.next().is_none());
    }

    /// After a malformed row, and after the last row, `Rows` gives `None`,
    /// however often it is called.
    #[test]
    fn rows_end_after_an_error_or_the_last_row() {
        let input = format!("{HEADER}deposit, 1, 1, 1.0\nbad\ndeposit, 1, 2, 1.0\n");
        let mut rows = Rows::new(input.as_bytes()).unwrap();
        assert!(matches!(rows.next(), Some(Ok(_))));
        assert!(matches!(
            rows.next(),
            Some(Err(InputError::Malformed { line: 3, .. }))
        ));
        for _ in 0..3 {
            assert!(rows.next().is_none());
        }

        let input = format!("{HEADER}deposit, 1, 1, 1.0\n");
        let mut rows = Rows::new(input.as_bytes()).unwrap();
        assert!(matches!(rows.next(), Some(Ok(_))));
        for _ in 0..3 {
            assert!(rows.next().is_none());
        }
    }

    /// Bytes that are not UTF-8 make the field that holds them unreadable.
    #[test]
    fn bytes_that_are_not_utf8_are_malformed() {
        let mut input = HEADER.as_bytes().to_vec();
        input.extend_from_slice(b"deposit, 1, 1, 1.0\ndeposit, 1, 2, 1.\xff0\n");
        assert!(matches!(
            read(&input),
            Err(InputError::Malformed {
                line: 3,
                condition: Condition::Amount
            })
        ));
        let mut input = b"type, client, tx, amou\xc3nt\n".to_vec();
        input.extend_from_slice(b"deposit, 1, 1, 1.0\n");
        assert!(matches!(read(&input), Err(InputError::Header)));
    }

    /// A read that fails is reported, at the header row and after it.
    #[test]
    fn a_failed_read_is_reported() {
        /// An input that gives `good` and then fails every read.
        struct Failing<'a> {
            good: &'a [u8],
        }
        impl Read for Failing<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.good.is_empty() {
                    return Err(io::Error::other("the disk is on fire"));
                }
                self.good.read(buf)
            }
        }
        let failing = |good: &'static [u8]| io::BufReader::with_capacity(4, Failing { good });
        assert!(matches!(
            Rows::new(failing(b"type")),
            Err(InputError::Read(_))
        ));
        let mut rows = Rows::new(failing(HEADER.as_bytes())).unwrap();
        match rows.next() {
            Some(Err(InputError::Read(error))) => {
                assert_eq!(error.to_string(), "the disk is on fire");
            }
            other => panic!("expected a failed read, got {other:?}"),
        }
        assert!(rows.next().is_none());
        // An input with nothing to read has no header row.
        assert!(matches!(Rows::new(io::empty()), Err(InputError::Header)));
    }

    /// `fields` removes whitespace and double quotes around values, and reads
    /// double quotes within them.
    #[test]
    fn fields_are_split_as_csv_allows() {
        for (line, values) in [
            ("a,b,c", vec!["a", "b", "c"]),
            (" a , b\t,\tc ", vec!["a", "b", "c"]),
            ("a,,c,", vec!["a", "", "c", ""]),
            ("\"a\",\"b\"", vec!["a", "b"]),
            (" \"a, b\" ,c", vec!["a, b", "c"]),
            ("\"a\"\"b\"", vec!["a\"b"]),
            ("\"\"", vec![""]),
            ("\"\"\"\"", vec!["\""]),
            ("\" a \"", vec![" a "]),
            ("a\"b,c", vec!["a\"b", "c"]),
            ("1.\"0\"", vec!["1.\"0\""]),
            ("a b,c", vec!["a b", "c"]),
            (",", vec!["", ""]),
        ] {
            assert_eq!(fields(line), Ok(strings(&values)), "{line:?}");
        }
        for line in ["\"a", "\"a\"b", "\"a\" b", "a,\"b", "\"a\"\"", "\"a\"\"b"] {
            assert_eq!(fields(line), Err(Condition::Quote), "{line:?}");
        }
    }

    /// `id` reads one or more decimal digits, with leading zeros, in range.
    #[test]
    fn ids_are_decimal_digits_in_range() {
        assert_eq!(id::<u16>("7"), Some(7));
        assert_eq!(id::<u16>("007"), Some(7));
        assert_eq!(id::<u16>("0"), Some(0));
        assert_eq!(id::<u16>("65535"), Some(65535));
        assert_eq!(id::<u16>("000000000065535"), Some(65535));
        assert_eq!(id::<u32>("4294967295"), Some(4294967295));
        for field in [
            "", "+7", "-7", "0x7", "7.0", "1 000", "1_000", " 7", "7 ", "seven", "65536", "٣",
        ] {
            assert_eq!(id::<u16>(field), None, "{field:?}");
        }
        assert_eq!(id::<u32>("4294967296"), None);
    }

    /// `amount` reads every example of the amount format, and refuses every
    /// counterexample.
    #[test]
    fn amounts_follow_the_amount_format() {
        for (field, value) in [
            ("10", "10"),
            ("2.5", "2.5"),
            ("+1.0", "1.0"),
            ("0.0001", "0.0001"),
            (".5", "0.5"),
            ("5.", "5"),
            ("1_000.25", "1000.25"),
            ("+1_000.0001", "1000.0001"),
            (
                "79228162514264337593543950335",
                "79228162514264337593543950335",
            ),
            (
                "7922816251426433759354395.0335",
                "7922816251426433759354395.0335",
            ),
            ("007.5", "7.5"),
        ] {
            let read = amount(field).unwrap_or_else(|| panic!("{field:?} is an amount"));
            assert_eq!(read, dec(value), "{field:?}");
        }
        assert_eq!(amount("2.50").unwrap().scale(), 2);
        for field in [
            "-1.0",
            "0",
            "0.0000",
            "-0",
            "1e3",
            "1E3",
            "1.00000",
            "1.00001",
            "1 000",
            "ten",
            "",
            "+",
            ".",
            "--1",
            " 1",
            "1 ",
            "79228162514264337593543950336",
            "7922816251426433759354395.03351",
            "0x10",
            "inf",
            "NaN",
        ] {
            assert_eq!(amount(field), None, "{field:?}");
        }
    }

    /// The messages of the conditions and the names of the types.
    #[test]
    fn conditions_and_types_display_as_reported() {
        assert_eq!(
            Condition::TooLong.to_string(),
            "it holds more than 1024 bytes, the most that a line may hold"
        );
        assert_eq!(Condition::Blank.to_string(), "the line is blank");
        assert_eq!(
            Condition::Quote.to_string(),
            "a field that starts with a double quote has no double quote that ends its value, \
             or more than whitespace after the one that does"
        );
        assert_eq!(
            Condition::Amount.to_string(),
            "its amount is not a number greater than zero with at most four places past the \
             decimal point"
        );
        assert_eq!(TransactionType::Chargeback.to_string(), "chargeback");
        assert_eq!(TransactionType::Withdrawal.to_string(), "withdrawal");
    }
}
