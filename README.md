# sper
SPER

sper is a small payments engine for a credit card transaction processor. It
reads a CSV file of transactions, applies them to the accounts of the
processor's clients, and writes each client's resulting balances to standard
output as CSV. Merchants have no accounts here.

## Malformed rows and rejected transactions

A row is malformed when it cannot be read as a transaction:

- it is blank: empty, or only spaces and tabs, even as the last line of the
  file (a file may end with a line break, but not with an empty line);
- a value starts with a double quote, and no double quote ends it, or more
  than spaces and tabs follow the one that does;
- it has fewer than three fields or more than four (a row with three fields
  has an empty amount);
- its type is not `deposit`, `withdrawal`, `dispute`, `resolve` or
  `chargeback`;
- its client ID is not an integer from 0 to 65,535, or its transaction ID is
  not an integer from 0 to 4,294,967,295, written with the digits 0 to 9
  alone;
- its amount is neither empty nor a decimal number greater than zero, with
  at most four decimal places.

A malformed row stops the run: sper cannot tell what transaction the row
held, so the balances it would write could be wrong. The line it writes to
standard error gives the row's line number and the first thing wrong with
it, in the order of the list above; see
[Errors that stop a run](#errors-that-stop-a-run).

A well-formed transaction is rejected, and the run goes on, when:

- the client's account is locked;
- applying it would give a balance that sper cannot hold exactly: one whose
  digits, without the decimal point and the zeros that end its decimal
  places, make a whole number above
  79,228,162,514,264,337,593,543,950,335;
- it is a deposit or a withdrawal with no amount;
- it is a deposit or a withdrawal whose transaction ID already belongs to an
  earlier deposit or withdrawal, even one that was rejected;
- it is a withdrawal larger than the available funds;
- it is a dispute, and the client has no applied withdrawal with that
  transaction ID, or that withdrawal is already under dispute;
- it is a resolve or a chargeback, and the client has no withdrawal under
  dispute with that transaction ID.

A rejected transaction changes no account. sper writes one line about it to
standard error, giving its line number in the input, its type, client ID and
transaction ID, and the reason, and goes on with the next row. If it cannot
write that line, it stops the run: see
[Errors that stop a run](#errors-that-stop-a-run).

## Errors that stop a run

sper stops a run when it cannot complete it, for example when:

- it is given no argument, or more than one;
- the input does not start with the header row, for example because a
  blank line comes first, or is empty;
- a row is malformed, which includes a blank line;
- it cannot read its input, for example because the file does not exist or
  is a directory;
- it cannot create or write its temporary file;
- it cannot write the report of a rejected transaction to standard error;
- it cannot write to standard output.

A stopped run writes one line to standard error giving the reason, writes
nothing to standard output, and exits with a non-zero status. There are two
exceptions. After a failure to write standard output, the accounts written
before it stay written. And when standard error cannot be written, the line
giving the reason cannot be either, so the non-zero exit status is the only
report. A run that completes exits with
status zero, even if it rejected some transactions.

The shell creates the output file before sper starts, so a script should
check the exit status before it uses the output.

## Large inputs

So that a dispute can name any earlier withdrawal, and a repeated
transaction ID is always caught, sper keeps every deposit and withdrawal,
applied or rejected, until the run ends. It keeps them in a `redb`
database, in an anonymous temporary file in the system's temporary directory
(`TMPDIR` on Unix), which the operating system deletes when the run ends,
even if sper is killed. Memory use is bounded by the database's cache rather
than by the size of the input, but very large inputs need free disk space in
the temporary directory.

## Testing

`cargo test` runs the unit tests and the system tests, apart from three
that need Linux and the release build: see
[Tests on large inputs](#tests-on-large-inputs).

```sh
cargo test
```

### Unit tests

Each module of the library ends with its unit tests, which call its
functions with values held in memory:

| Module | What its tests show |
|---|---|
| `args` | One argument names the input: a dash for standard input, anything else a path, even one that is not valid Unicode. No argument, or more than one, is refused. |
| `input` | The header row is checked, with whitespace and double quotes allowed around its names. Lines end at a line feed, with or without a carriage return before it, and are numbered from 1. Fields are split at commas, with double quotes read as CSV allows. Each condition that makes a row malformed is found, and of several, the first is reported. IDs and amounts are read exactly or refused. A failed read is reported. |
| `account` | The effects of each transaction on an account, with amounts of 0 to 4 decimal places. A result that a decimal number cannot hold exactly, because it would be rounded or is too large, is refused. |
| `history` | The store keeps the deposits and withdrawals, gives them back, and marks a withdrawal under dispute, across its commits. It refuses a corrupt record, and reports a store that cannot be created and a write that fails. |
| `engine` | Each rule applies its transaction, and rejects it for each of its conditions, the first of several deciding. A failure of the store is returned, not hidden. |
| `output` | The header row alone when there is no account, one record per account, and a write that fails. |
| crate root | Whole runs, with the arguments, input, output and history in memory: the accounts and the reports written; each reason that stops a run, which then writes no account; a history, a standard error or a standard output that fails. |

### System tests

The files of `tests` run the `sper` binary that Cargo builds, as a user
would, and check what it writes to standard output and standard error, and
its exit status:

| File | What its tests show |
|---|---|
| `tests/input.rs` | The file that the argument names is read, rather than standard input; standard input gives the same accounts as a file with the same bytes; a file named `-` is read through its path. No argument, more than one, a missing or wrong header, or a malformed row stops the run, with its reason; well-formed variations of the format do not. |
| `tests/transactions.rs` | Rows are processed in input order. Each rule is applied, and rejected in each case. Each rejection is reported with its line number, type, client ID, transaction ID and reason. |
| `tests/output.rs` | The output has the header row and one record per account. A missing input file, and a standard output or standard error that cannot be written, stop the run, which then writes no account. |
| `tests/history.rs` | A deposit and a withdrawal stay known after a million rows that follow them. A temporary directory that does not exist stops the run. |

The tests that write to `/dev/full`, or that limit the size of the files the
engine writes, run on Linux only.

### Test data

`tests/data` holds the input files that the tests read:

- `two_clients.csv`: deposits and withdrawals of two clients, with a
  withdrawal and a dispute that are rejected;
- `crlf_line_breaks.csv`: rows like those, each ending with a carriage
  return and a line feed, apart from the last, which ends with no line
  break;
- `one_deposit_for_client_9.csv`: one deposit, whose account shows that the
  engine read the file rather than its standard input.

`.gitattributes` keeps git from changing their line breaks, so each file
keeps its bytes in every clone. The other tests write their input
themselves. The large inputs are generated while the engine reads them:
deposits of 1.0 for clients 1 to 1,000, with transaction IDs in a scrambled
order.

### Tests on large inputs

Three tests run the engine on millions of rows, which takes minutes. They
need Linux and the release build, are marked as ignored so that
`cargo test` skips them, and fail at once on a debug build. Run them with:

```sh
TMPDIR=/a/directory/with/3/GB/free cargo test --release -- --ignored --nocapture --test-threads=1
```

- `memory_stays_within_the_cache_and_an_allowance` runs 5 and 25 million
  deposits, and checks that the engine's peak resident memory, which it
  reads in `/proc`, stays within the database cache of 256 MiB plus an
  allowance of 128 MiB;
- `no_history_file_outlives_the_run` checks that the temporary file has no
  name in the temporary directory while the engine runs, and that nothing is
  left there after a run, even one that is killed;
- `a_history_that_cannot_grow_stops_the_run_part_way` limits the size of
  the files that the engine writes to 64 MiB, with the shell's `ulimit`, and
  checks that the run stops, with the reason, when the temporary file
  reaches it.

`--nocapture` shows the measurements that the memory test prints, and
`--test-threads=1` runs the tests one at a time, so that their timings do
not disturb each other. The 25 million deposits need about 2.2 GB in the
temporary directory: `TMPDIR` should name a directory on a disk with that
room, rather than a `/tmp` held in memory.

## Development

`cargo clippy --all-targets` checks the code and the tests. `Cargo.toml`
forbids unsafe code, and denies the calls that can panic, such as `unwrap`,
outside the tests.

`cargo fmt` formats the code with its default settings. The `use`
declarations of a file come in up to three groups, with a blank line between
two groups: the standard library, the external crates, and the crate's own
modules; `cargo fmt` sorts each group.

A pre-commit hook, `.githooks/pre-commit`, checks the formatting before each
commit. If some code is not formatted, the hook formats it and stops the
commit, so that the changes can be reviewed and added before committing
again. It checks the files as they are in the working tree, including
changes left out of the commit. Enable it once in each clone with:

```sh
git config core.hooksPath .githooks
```
