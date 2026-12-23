//! What the system tests share: running the binary of the engine, with its
//! input written into a pipe; reading the accounts that it writes; and
//! generating large inputs.
//!
//! Each test crate uses only some of these functions.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::{self, BufWriter, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};

use rust_decimal::Decimal;

/// The header row of the output.
pub const OUTPUT_HEADER: &str = "client,available,held,total,locked";

/// The odd number by which the position of a generated deposit is
/// multiplied, modulo 2^32, to give its transaction ID: as it is odd, no two
/// positions below 2^32 give the same ID.
const SCRAMBLE: u64 = 2_654_435_761;

/// What a run of the engine gave.
#[derive(Debug)]
pub struct Ran {
    /// What it wrote to standard output, if that was piped.
    pub stdout: Vec<u8>,
    /// What it wrote to standard error, if that was piped.
    pub stderr: String,
    /// Its exit status.
    pub status: ExitStatus,
}

/// The amounts and the lock of an account, as the engine wrote them; the
/// amounts are compared as numbers, so that `6` and `6.0000` are equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Balances {
    /// The available amount.
    pub available: Decimal,
    /// The held amount.
    pub held: Decimal,
    /// The total amount.
    pub total: Decimal,
    /// Whether the account is locked.
    pub locked: bool,
}

/// An engine that is running, with the thread that writes its input.
pub struct Running {
    /// The engine's process.
    pub child: Child,
    /// The thread that writes into the engine's standard input.
    feeder: JoinHandle<io::Result<()>>,
}

impl Running {
    /// Waits for the engine to end, reading what it writes, and for the
    /// thread that writes its input.
    pub fn wait(self) -> io::Result<Ran> {
        let output = self.child.wait_with_output()?;
        self.feeder
            .join()
            .map_err(|_| io::Error::other("the thread that writes the input panicked"))??;
        Ok(Ran {
            stdout: output.stdout,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            status: output.status,
        })
    }
}

/// A command that runs the binary of the engine, the one that `cargo run`
/// runs, built with the profile of the tests, with its standard output and
/// error piped.
pub fn engine() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sper"));
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

/// A command that runs the engine through `sh -c`, after the shell commands
/// of `setup`, such as `ulimit` and `trap`, with its standard output and
/// error piped. The arguments added to the command go to the engine.
pub fn engine_after(setup: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(format!("{setup} && exec \"$0\" \"$@\""))
        .arg(env!("CARGO_BIN_EXE_sper"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Starts `command` with its standard input piped, and has `feed` write into
/// that pipe from a thread of its own, so that the engine can write its
/// output meanwhile. The thread ignores a broken pipe, which a run that
/// stops before reading all its input leaves.
pub fn spawn<F>(command: &mut Command, feed: F) -> io::Result<Running>
where
    F: FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static,
{
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("the engine has no standard input"))?;
    let feeder = thread::spawn(move || {
        let mut pipe = BufWriter::new(stdin);
        match feed(&mut pipe).and_then(|()| pipe.flush()) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    });
    Ok(Running { child, feeder })
}

/// Runs `command`, writing `input` into its standard input from a thread
/// of its own, and waits for it to end.
pub fn run(command: &mut Command, input: &[u8]) -> io::Result<Ran> {
    let input = input.to_vec();
    spawn(command, move |pipe| pipe.write_all(&input))?.wait()
}

/// Reads the accounts that the engine wrote to its standard output, and
/// checks the form of the output: the header row, then one record for each
/// account, each line ending with a line feed; amounts in plain decimal
/// form, with at most four places past the decimal point; and `true` or
/// `false` for the lock.
pub fn accounts(stdout: &[u8]) -> Result<BTreeMap<u16, Balances>, String> {
    let text = std::str::from_utf8(stdout).map_err(|error| error.to_string())?;
    let body = text
        .strip_prefix(OUTPUT_HEADER)
        .and_then(|rest| rest.strip_prefix('\n'))
        .ok_or_else(|| format!("the output does not start with the header row: {text:?}"))?;
    let mut accounts = BTreeMap::new();
    if body.is_empty() {
        return Ok(accounts);
    }
    let records = body
        .strip_suffix('\n')
        .ok_or_else(|| format!("the last record does not end with a line feed: {text:?}"))?;
    for line in records.split('\n') {
        let fields: Vec<&str> = line.split(',').collect();
        let [client, available, held, total, locked] = fields.as_slice() else {
            return Err(format!("the record does not have five fields: {line:?}"));
        };
        let client = client
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| client.parse::<u16>().ok())
            .flatten()
            .ok_or_else(|| format!("the client ID is not one: {line:?}"))?;
        let balances = Balances {
            available: amount(available).ok_or_else(|| format!("bad available: {line:?}"))?,
            held: amount(held).ok_or_else(|| format!("bad held: {line:?}"))?,
            total: amount(total).ok_or_else(|| format!("bad total: {line:?}"))?,
            locked: match *locked {
                "true" => true,
                "false" => false,
                _ => return Err(format!("the lock is neither true nor false: {line:?}")),
            },
        };
        if accounts.insert(client, balances).is_some() {
            return Err(format!("client {client} has two records"));
        }
    }
    Ok(accounts)
}

/// The amount that an output field writes: digits, with an optional minus
/// sign and at most one decimal point, followed by one to four digits.
fn amount(field: &str) -> Option<Decimal> {
    let digits = field.strip_prefix('-').unwrap_or(field);
    let (whole, places) = digits.split_once('.').unwrap_or((digits, ""));
    let well_formed = !whole.is_empty()
        && whole.bytes().all(|byte| byte.is_ascii_digit())
        && places.bytes().all(|byte| byte.is_ascii_digit())
        && places.len() <= 4
        && (places.is_empty() == !digits.contains('.'));
    if !well_formed {
        return None;
    }
    Decimal::from_str_exact(field).ok()
}

/// The accounts that a test expects: for each, the client ID, the
/// available, held and total amounts, and the lock.
pub fn expected(
    accounts: &[(u16, &str, &str, &str, bool)],
) -> Result<BTreeMap<u16, Balances>, String> {
    accounts
        .iter()
        .map(|&(client, available, held, total, locked)| {
            let amount = |text: &str| Decimal::from_str_exact(text).map_err(|e| e.to_string());
            let balances = Balances {
                available: amount(available)?,
                held: amount(held)?,
                total: amount(total)?,
                locked,
            };
            Ok((client, balances))
        })
        .collect()
}

/// Writes the header row and then `rows` deposits of 1.0, with client IDs
/// cycling from 1 to 1,000 and distinct transaction IDs in a scrambled
/// order: the ID of the i-th deposit is i times an odd number, modulo 2^32.
pub fn generate<W: Write>(rows: u64, mut out: W) -> io::Result<()> {
    out.write_all(b"type, client, tx, amount\n")?;
    for i in 1..=rows {
        let client = (i - 1) % 1_000 + 1;
        let tx = i.wrapping_mul(SCRAMBLE) & u64::from(u32::MAX);
        writeln!(out, "deposit, {client}, {tx}, 1.0")?;
    }
    out.flush()
}
