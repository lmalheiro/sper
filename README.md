# sper
SPER

sper is a small payments engine for a credit card transaction processor. It
reads a CSV file of transactions, applies them to the accounts of the
processor's clients, and writes each client's resulting balances to standard
output as CSV. Merchants have no accounts here.

## Malformed rows and rejected transactions

A row is malformed when it cannot be read as a transaction:

- it holds more than 1,024 bytes, not counting its line break; sper reads
  no more of it than the byte past the limit, so even a line that never
  ends takes little memory;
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
- it is a deposit or a withdrawal with no amount;
- it is a deposit or a withdrawal of more than 10,000,000,000,000;
- it is a deposit or a withdrawal whose transaction ID already belongs to an
  earlier deposit or withdrawal, even one that was rejected;
- it is a withdrawal larger than the available funds;
- it is a dispute, a resolve or a chargeback, and the client has no applied
  withdrawal with that transaction ID;
- it is a dispute, and that withdrawal is already under dispute;
- it is a resolve or a chargeback, and that withdrawal is not under
  dispute;
- it is a deposit or a dispute that would take the account's total above
  1,000,000,000,000,000,000,000,000 (ten to the power 24).

When several of these apply, the reason given is the first in this list.
No input can reach the last one: it is there so that every balance, and
every sum that sper takes to change one, stays exact. With at most
50,000,000 deposits in a run (see [Limits](#limits)), each of at most
10,000,000,000,000, no total comes near it.

A rejected transaction changes no account. sper writes one line about it to
standard error, giving its line number in the input, its type, client ID and
transaction ID, and the reason, and goes on with the next row. If it cannot
write that line, it stops the run: see
[Errors that stop a run](#errors-that-stop-a-run).

## Errors that stop a run

sper stops a run when it cannot complete it, for example when:

- it is given no argument, or more than one;
- the input does not start with the header row, for example because a
  blank line comes first, or is empty, or because its first line holds more
  than 1,024 bytes;
- a row is malformed, which includes a blank line and one of more than
  1,024 bytes;
- a deposit or a withdrawal comes with a new transaction ID after the run
  has kept 50,000,000 of them: see [Limits](#limits);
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

## Limits

So that a dispute can name any earlier withdrawal, and a repeated
transaction ID is always caught, sper keeps every deposit and withdrawal,
applied or rejected, until the run ends. It keeps them in a `redb`
database, in an anonymous temporary file in the system's temporary directory
(`TMPDIR` on Unix), which the operating system deletes when the run ends,
even if sper is killed. What a run keeps thus grows with its input, within
these limits:

- **Transactions kept:** a run keeps the transaction IDs of at most
  50,000,000 deposits and withdrawals, applied or rejected. A deposit or a
  withdrawal with a new transaction ID after that stops the run, with its
  line number, even one that would be rejected; one that repeats an ID is
  rejected as before, and disputes, resolves and chargebacks are processed
  as before, as they add nothing that sper keeps. An input with more can be
  split into smaller ones, as described below.
- **Disk:** the temporary file takes at most 1 MiB, for the database's own
  structures, plus 128 bytes for each transaction ID kept: up to about
  6.4 GB at the limit above, and 3.2 GB for 25,000,000 deposits. Where the
  temporary directory is held in memory, as `/tmp` often is, a large input
  needs `TMPDIR` to name a directory on a disk.
- **Memory:** a run is designed to keep its peak resident memory within
  512 MiB, the database's cache of 256 MiB included, whatever its input:
  a line is read no further than its 1,025th byte, and the transactions
  are kept on disk. The tests check it on an input of 75,000,000 rows that
  reaches the limit above, half of its transactions withdrawals under
  dispute at the end, with an account for each of the 65,536 client IDs:
  its peak was 315 MiB on the reference machine.
- **Rate:** a run is designed to process 25,000,000 deposits at more than
  80,000 rows a second on the reference machine: an Intel Core i7-4770HQ
  at 2.2 GHz, with 16 GB of memory, running Debian 13, with `TMPDIR` on its
  SSD. The rate falls as the database outgrows its cache, and with the
  disputes, resolves and chargebacks, which each change a kept withdrawal:
  the tests' input of 75,000,000 rows, a third of them disputes, ran there
  at about 25,000 rows a second.

sper processes the rows of an input one at a time, in order, on one
thread. To process several inputs at the same time, run one sper for each:
each run has its own accounts and its own temporary file, and needs the
memory and disk space above. Give all the rows of a client to the same
input, and each transaction ID to one input only: a run checks the
transaction IDs of its own input, so an ID repeated in another input goes
unseen, and a client whose rows are split between inputs gets an account
from each run, neither of them right. The outputs of the runs together then
hold the accounts of all the clients, and their reports the rejected
transactions, with each input's own line numbers.

## Testing

`cargo test` runs the unit tests and the system tests, apart from those that
need the release build: see [Tests on large inputs](#tests-on-large-inputs).

```sh
cargo test
```

### Unit tests

Each module of the library ends with its unit tests, which call its
functions with values held in memory:

| Module | What its tests show |
|---|---|
| `args` | One argument names the input: a dash for standard input, anything else a path, even one that is not valid Unicode. No argument, or more than one, is refused. |
| `input` | The header row is checked, with whitespace and double quotes allowed around its names. Lines end at a line feed, with or without a carriage return before it, and are numbered from 1. A header or a row of 1,024 bytes is read whole, whatever ends it, and one of 1,025 is too long; a line that never ends is read no further than its 1,025th byte. Fields are split at commas, with double quotes read as CSV allows. Each condition that makes a row malformed is found, and of several, the first is reported. IDs and amounts are read exactly or refused. A failed read is reported. |
| `account` | The effects of each transaction on an account, with amounts of 0 to 4 decimal places. Sums and differences at the limits on an amount and on a total are exact. |
| `history` | The store keeps the deposits and withdrawals, gives them back, and marks a withdrawal under dispute, across its commits. It refuses a corrupt record, and reports a store that cannot be created and a write that fails. |
| `engine` | Each rule applies its transaction, and rejects it for each of its conditions, the first of several deciding. Amounts up to the limit are applied, and above it rejected; a total may reach its limit, but no deposit or dispute may take it above. An engine at its capacity stops at a new transaction ID, and decides every other transaction as before. A failure of the store is returned, not hidden. |
| `output` | The header row alone when there is no account, one record per account, and a write that fails. |
| crate root | Whole runs, with the arguments, input, output and history in memory, and a capacity of two transaction IDs: the accounts and the reports written; each reason that stops a run, which then writes no account; a history, a standard error or a standard output that fails. |

### System tests

The files of `tests` run the `sper` binary that Cargo builds, as a user
would, and check what it writes to standard output and standard error, and
its exit status:

| File | What its tests show |
|---|---|
| `tests/input.rs` | The file that the argument names is read, rather than standard input; standard input gives the same accounts as a file with the same bytes; a file named `-` is read through its path. No argument, more than one, a missing or wrong header, a first line of more than 1,024 bytes, or a malformed row stops the run, with its reason; well-formed variations of the format, and lines of 1,024 bytes, do not. A line of 1 GiB stops the run with little memory. |
| `tests/transactions.rs` | Rows are processed in input order. Each rule is applied, and rejected in each case. Each rejection is reported with its line number, type, client ID, transaction ID and reason. A run stops at the first new transaction ID past 50,000,000. Two runs at the same time on inputs split by client give together the accounts and the reports of one run on all their rows. |
| `tests/output.rs` | The output has the header row and one record per account. A missing input file, a history that cannot grow, and a standard output or standard error that cannot be written, stop the run, which then writes no account. |
| `tests/history.rs` | A deposit and a withdrawal stay known after a million rows that follow them. A temporary directory that does not exist stops the run. At the capacity of a run, memory and disk stay within their limits. No temporary file outlives a run. |
| `tests/limits.rs` | The rate of a run on 25,000,000 deposits, and the disk space of the history on smaller inputs. |

The tests that read `/proc`, write to `/dev/full`, or limit the size of the
files that the engine writes, run on Linux only.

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
themselves, from functions of `tests/common/mod.rs` and
`tests/transactions.rs`, with no script and no file kept in the repository.
The large inputs are generated while the engine reads them: deposits of 1.0
for the clients 1 to 1,000 in turn, with distinct transaction IDs in a
scrambled order; and, to reach the capacity of a run, groups of a deposit
of 2.0, a withdrawal of 1.0 and a dispute of that withdrawal, for the client
IDs 0 to 65,535 in turn. The inputs of the runs on split inputs are drawn
into a temporary directory with a generator of pseudo-random numbers of the
tests' own and a fixed seed, so that every run of the test draws the same.

### Tests on large inputs

Some tests run the engine on millions of rows: on the reference machine, the
longest takes about 50 minutes, and all of them together about 70. They need
the release build, are marked as ignored so that `cargo test` skips them,
and fail at once on a debug build. They run on Linux, one at a time, with
`TMPDIR` naming a directory on a disk with at least 8 GiB free, rather than
a `/tmp` held in memory:

```sh
TMPDIR=/a/directory/on/a/disk cargo test --release -- --ignored --nocapture --test-threads=1
```

| Test | What it shows |
|---|---|
| `memory_and_disk_stay_within_their_limits_at_the_capacity` | On 75,000,000 rows that reach the capacity of a run, with the size of the files that the engine writes limited to 1 MiB plus 128 bytes for each transaction ID, the run completes, with the right accounts, and its peak resident memory, read in `/proc`, stays within 512 MiB. |
| `no_history_file_outlives_the_run` | The temporary file has no name in the temporary directory while the engine runs, and nothing is left there after a run, even one that is killed. |
| `a_history_that_cannot_grow_stops_the_run_part_way` | With the size of the files that the engine writes limited to 64 MiB, the run stops, with the reason, when the temporary file reaches it. |
| `a_new_transaction_id_past_the_capacity_stops_the_run` | 50,000,006 rows: the run stops at the first new transaction ID past 50,000,000, with its line number, and reports the rows before it that add no ID. |
| `separate_runs_on_inputs_split_by_client_give_the_same_results` | 1,000,000 rows of 100 clients, in which each condition that an input can meet rejects some rows, and the two halves of them, by client: the two runs on the halves give together what one run on all of them gives. |
| `twenty_five_million_deposits_run_at_more_than_80_000_rows_a_second` | 25,000,000 deposits run in less than 312.5 s, while the input's generator alone takes less than a tenth of that. |
| `the_history_file_stays_within_its_disk_allowance` | Runs of 1,000, 100,000 and 5,000,000 deposits complete with the size of the files that the engine writes limited to 1 MiB plus 128 bytes for each transaction ID. |

The size limits are set with the shell's `ulimit`, with the signal that a
write past them sends ignored, so that the write fails instead. The rate
test passes only on a machine as fast as the reference machine (see
[Limits](#limits)), with no other work running. `--nocapture` shows the
measurements that the tests print: the peak resident memory and the times.
`--test-threads=1` runs the tests one at a time, so that neither their
measurements nor their temporary files disturb each other.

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
