//! What the system tests share: running the binary of the engine, with its
//! input written into a pipe; watching its memory while it runs; reading the
//! accounts that it writes; and generating large inputs.
//!
//! Each test crate uses only some of these functions.
#![allow(dead_code)]

use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::ops::RangeInclusive;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
#[cfg(target_os = "linux")]
use std::time::Duration;

use rust_decimal::Decimal;

/// The header row of the input.
pub const INPUT_HEADER: &str = "type, client, tx, amount";

/// The header row of the output.
pub const OUTPUT_HEADER: &str = "client,available,held,total,locked";

/// The odd number by which the position of a generated deposit or
/// withdrawal is multiplied, modulo 2^32, to give its transaction ID: as it
/// is odd, no two positions below 2^32 give the same ID.
const SCRAMBLE: u64 = 2_654_435_761;

/// The number of groups of three rows of the stress input: 25,000,000.
pub const STRESS_GROUPS: u64 = 25_000_000;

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

/// An engine that is running, with the thread that writes its input and
/// those that read its standard output and error, if they are piped.
///
/// The output is read while the engine runs, so that the engine never waits
/// for room in a pipe, however much it writes, even while a test watches it.
pub struct Running {
    /// The engine's process.
    pub child: Child,
    /// The thread that writes into the engine's standard input.
    feeder: JoinHandle<io::Result<()>>,
    /// The thread that reads the engine's standard output.
    stdout: Option<JoinHandle<io::Result<Vec<u8>>>>,
    /// The thread that reads the engine's standard error.
    stderr: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

impl Running {
    /// Waits for the engine to end, and for the threads that write its
    /// input and read its output, and gives what it wrote.
    pub fn wait(mut self) -> io::Result<Ran> {
        let status = self.child.wait()?;
        let stdout = output_of(self.stdout)?;
        let stderr = output_of(self.stderr)?;
        join(self.feeder)?;
        Ok(Ran {
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            status,
        })
    }

    /// Waits for the engine to end as [`Running::wait`] does, reading its
    /// peak resident set size every 10 ms while it runs; gives also the
    /// largest peak read, in bytes, or `None` if the engine ended before
    /// one could be read.
    ///
    /// Linux keeps the peak of each process; only a growth in the last
    /// 10 ms of a run can go unseen.
    #[cfg(target_os = "linux")]
    pub fn watch(mut self) -> io::Result<(Ran, Option<u64>)> {
        let pid = self.child.id();
        let mut peak = None;
        while self.child.try_wait()?.is_none() {
            peak = peak.max(peak_resident_bytes(pid));
            thread::sleep(Duration::from_millis(10));
        }
        Ok((self.wait()?, peak))
    }
}

/// What the thread `handle` gives, or an error if it panicked.
fn join<T>(handle: JoinHandle<io::Result<T>>) -> io::Result<T> {
    handle
        .join()
        .map_err(|_| io::Error::other("a thread of the test panicked"))?
}

/// What the thread that read an output gives, or nothing if the output was
/// not piped.
fn output_of(reader: Option<JoinHandle<io::Result<Vec<u8>>>>) -> io::Result<Vec<u8>> {
    reader.map_or_else(|| Ok(Vec::new()), join)
}

/// Starts a thread that reads `output` to its end.
fn read_in_thread<R: Read + Send + 'static>(
    mut output: R,
) -> io::Result<JoinHandle<io::Result<Vec<u8>>>> {
    thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

/// The peak resident set size of the process `pid`, in bytes, as `/proc`
/// gives it while the process runs: `VmHWM`, the most physical memory that
/// the process has held so far.
#[cfg(target_os = "linux")]
pub fn peak_resident_bytes(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    let kib: u64 = line
        .trim_start_matches("VmHWM:")
        .trim()
        .strip_suffix(" kB")?
        .parse()
        .ok()?;
    kib.checked_mul(1024)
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

/// The shell commands that limit the size of the files that the engine
/// writes to `bytes`, which must be a whole number of the blocks of 512
/// bytes that `ulimit -f` counts, and make a write past the limit fail
/// instead of ending the process.
pub fn file_size_limit(bytes: u64) -> io::Result<String> {
    if !bytes.is_multiple_of(512) {
        return Err(io::Error::other(format!(
            "{bytes} bytes are not a whole number of blocks"
        )));
    }
    Ok(format!("ulimit -f {} && trap '' XFSZ", bytes / 512))
}

/// Starts `command` with its standard input piped, and has `feed` write into
/// that pipe from a thread of its own, so that the engine can write its
/// output meanwhile; and reads its standard output and error, if they are
/// piped, each from a thread of its own. The thread that writes ignores a
/// broken pipe, which a run that stops before reading all its input leaves.
pub fn spawn<F>(command: &mut Command, feed: F) -> io::Result<Running>
where
    F: FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static,
{
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("the engine has no standard input"))?;
    let feeder = thread::Builder::new().spawn(move || {
        let mut pipe = BufWriter::new(stdin);
        match feed(&mut pipe).and_then(|()| pipe.flush()) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }
    })?;
    let stdout = child.stdout.take().map(read_in_thread).transpose()?;
    let stderr = child.stderr.take().map(read_in_thread).transpose()?;
    Ok(Running {
        child,
        feeder,
        stdout,
        stderr,
    })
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

/// The transaction ID of the generated deposit or withdrawal at `position`:
/// the position times an odd number, modulo 2^32.
pub fn scrambled(position: u64) -> u64 {
    position.wrapping_mul(SCRAMBLE) & u64::from(u32::MAX)
}

/// Writes the deposits of 1.0 at `positions`, counted from 1: the deposit at
/// position i has as its client ID 1 plus the remainder of i - 1 divided by
/// 1,000, and as its transaction ID the scrambled position. As the inverse
/// of the odd number modulo 2^32 is 244,002,641, no position from 1 to
/// 244,002,640 gives the transaction IDs 0 to 3.
pub fn deposits<W: Write + ?Sized>(positions: RangeInclusive<u64>, out: &mut W) -> io::Result<()> {
    for position in positions {
        let client = (position - 1) % 1_000 + 1;
        writeln!(out, "deposit, {client}, {}, 1.0", scrambled(position))?;
    }
    Ok(())
}

/// Writes the header row and then `rows` deposits of 1.0, those at the
/// positions 1 to `rows`: with client IDs cycling from 1 to 1,000 and
/// distinct transaction IDs in a scrambled order.
pub fn generate<W: Write>(rows: u64, mut out: W) -> io::Result<()> {
    writeln!(out, "{INPUT_HEADER}")?;
    deposits(1..=rows, &mut out)?;
    out.flush()
}

/// Writes the stress input: the header row, and then `STRESS_GROUPS` groups
/// of three rows, for the client IDs 0 to 65,535 in turn: a deposit of 2.0,
/// a withdrawal of 1.0 and a dispute of that withdrawal, never resolved. The
/// deposits and withdrawals, in the order of the rows, take the transaction
/// IDs of the positions 1 to 50,000,000, scrambled as `deposits` scrambles
/// them.
pub fn stress<W: Write>(mut out: W) -> io::Result<()> {
    writeln!(out, "{INPUT_HEADER}")?;
    for group in 0..STRESS_GROUPS {
        let client = group % 65_536;
        let deposit = scrambled(2 * group + 1);
        let withdrawal = scrambled(2 * group + 2);
        write!(
            out,
            "deposit, {client}, {deposit}, 2.0\n\
             withdrawal, {client}, {withdrawal}, 1.0\n\
             dispute, {client}, {withdrawal},\n"
        )?;
    }
    out.flush()
}
