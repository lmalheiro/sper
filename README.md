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
- it cannot create or write one of its temporary files;
- it cannot start one of its threads;
- one of its threads panics, which only a fault in a library that sper
  uses could make it do;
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

So that a dispute can name any earlier withdrawal of its client, sper keeps
every applied withdrawal until the run ends; and so that a repeated
transaction ID is always caught, it keeps the transaction ID of every
deposit and withdrawal, applied or rejected. It keeps the withdrawals in
`redb` databases, one for each of its 32 shards (see below), each in an
anonymous temporary file in the system's temporary directory (`TMPDIR` on
Unix), which the operating system deletes when the run ends, even if sper
is killed. It keeps the transaction IDs in memory, in a compressed set of
the `roaring` crate. What a run keeps thus grows with its input, within
these limits:

- **Transactions kept:** a run keeps the transaction IDs of at most
  50,000,000 deposits and withdrawals, applied or rejected. A deposit or a
  withdrawal with a new transaction ID after that stops the run, with its
  line number, even one that would be rejected; one that repeats an ID is
  rejected as before, and disputes, resolves and chargebacks are processed
  as before, as they add no transaction ID.
- **Disk:** the temporary files take at most 2.5 MiB in all, for the
  databases' own structures, plus 128 bytes for each transaction ID kept,
  though only the withdrawals are written there: up to about 6.4 GB at the
  limit above, and 1.6 GB for the 25,000,000 rows of the rate below. Where
  the temporary directory is held in memory, as `/tmp` often is, a large
  input needs `TMPDIR` to name a directory on a disk.
- **Memory:** a run is designed to keep its peak resident memory within
  512 MiB, whatever its input: the databases' caches take at most 8 MiB
  each, 256 MiB in all; the set of transaction IDs takes from 2 to 4 bytes
  for each, about 131 MiB at the limit above; a line is read no further
  than its 1,025th byte; and the withdrawals are kept on disk. The tests
  check it on an input of 75,000,000 rows that reaches the limit above,
  half of its transactions withdrawals under dispute at the end, with an
  account for each of the 65,536 client IDs.
- **Rate:** a run is designed to process 25,000,000 rows at more than
  80,000 rows a second on the reference machine: an Intel Core i7-4770HQ
  at 2.2 GHz, with 16 GB of memory, running Debian 13, with `TMPDIR` on its
  SSD. The rows come in groups of four, for the clients 1 to 1,000 in turn:
  a deposit of 2.0, a withdrawal of 1.0, and a dispute and a resolve of
  that withdrawal. On the reference machine, a run of these rows took
  85.0 s: 294,177 rows a second.

sper reads the rows on one thread, and processes them on 32 more, one for
each shard. A hash of the client ID chooses the client's shard, so all the
rows of a client go to the same one, whose thread processes them in input
order, with the accounts of its clients and its own database. The thread
that reads decides, in input order, whether the transaction ID of each
deposit and withdrawal is new, and takes back the outcome of each row in
input order: each row gets the outcome that processing the rows one at a
time, in input order, would give it, and the rejected transactions are
reported in input order.

## Testing

`cargo test` runs the unit tests and the system tests, apart from the tests
on large inputs: see [Tests on large inputs](#tests-on-large-inputs).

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
| `ids` | A transaction ID is new the first time only, whether the IDs near it are few or many. Once the set holds as many IDs as its capacity, a new ID is past the capacity, and a repeated one is still not new; a repeated ID does not count toward the capacity. |
| `history` | The store keeps the withdrawals, gives them back, and marks one under dispute or not, across its commits. It refuses a second record under a transaction ID, a flag for a missing one, and a corrupt record, changing nothing; it reports a store that cannot be created and a write that fails. A store can move to another thread. |
| `engine` | Each rule applies its transaction, and rejects it for each of its conditions, the first of several deciding. Only the applied withdrawals are kept, and a dispute, resolve or chargeback of another client's withdrawal references none. Amounts up to the limit are applied, and above it rejected; a total may reach its limit, but no deposit or dispute may take it above. A failure of the store is returned, not hidden. |
| `shards` | Each client ID has a shard, and the client IDs spread evenly over the shards. The outcomes of the rows of a hundred clients, handed to five shards, come back in input order, as one engine processing the rows one at a time gives them. A store that fails at a row fails that row, after the rows before it, and its worker processes no row after it. After a stop, the workers end and give back their engines; a row whose worker is gone is lost. |
| `output` | The header row alone when there is no account, one record per account, and a write that fails. |
| crate root | Whole runs, with the arguments, input, output and history stores in memory, one shard and three, and a capacity of two transaction IDs: the accounts and the reports written; each reason that stops a run, which then writes no account; a history store that cannot be created or that fails, and a standard error or a standard output that fails. On 50,000 rows of a hundred clients drawn at random, which each condition that an input can meet rejects some of, one shard, five and 32 give the same accounts, the same reports in the same order, and the same stop, also with a malformed row, and with a capacity of 20,000 transaction IDs. |

### System tests

The files of `tests` run the `sper` binary that Cargo builds, as a user
would, and check what it writes to standard output and standard error, and
its exit status:

| File | What its tests show |
|---|---|
| `tests/input.rs` | The file that the argument names is read, rather than standard input; standard input gives the same accounts as a file with the same bytes; a file named `-` is read through its path. No argument, more than one, a missing or wrong header, a first line of more than 1,024 bytes, or a malformed row stops the run, with its reason; well-formed variations of the format, and lines of 1,024 bytes, do not. A line of 1 GiB stops the run with little memory. |
| `tests/transactions.rs` | Rows are processed in input order. Each rule is applied, and rejected in each case. Each rejection is reported with its line number, type, client ID, transaction ID and reason. |
| `tests/output.rs` | The output has the header row and one record per account. A missing input file, and a standard output or standard error that cannot be written, stop the run, which then writes no account. A limit of 1 MiB on the size of each file that the engine writes leaves room for the history stores. |
| `tests/history.rs` | A deposit and a withdrawal stay known after a million withdrawals that follow them. A temporary directory that does not exist stops the run. |
| `tests/stress.rs` | The tests on large inputs: see below. |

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
themselves, with no script and no file kept in the repository. The large
inputs come from functions of `tests/common/mod.rs`, and are generated
while the engine reads them: groups of a deposit of 2.0, a withdrawal of
1.0, and a dispute and a resolve of that withdrawal, for the clients 1 to
1,000 in turn; deposits of 1.0 for the same clients, to reach the capacity
of a run; and, to reach the limits on memory and disk, groups of a deposit
of 2.0, a withdrawal of 1.0 and a dispute of that withdrawal, for the client
IDs 0 to 65,535 in turn. Their deposits and withdrawals have distinct
transaction IDs, in a scrambled order. The rows of the crate root's test of
the number of shards are drawn in memory with a generator of pseudo-random
numbers of the tests' own and a fixed seed, so that every run of the test
draws the same.

### Tests on large inputs

The tests of `tests/stress.rs` run the engine on millions of rows, and take
minutes. They need the release build, and fail at once on a debug build.
Cargo builds them only with the feature `stress`, which changes nothing in
the engine, so `cargo test` neither builds nor runs them. They run on
Linux, one at a time, with `TMPDIR` naming a directory on a disk with at
least 8 GiB free, rather than a `/tmp` held in memory:

```sh
TMPDIR=/a/directory/on/a/disk cargo test --release --features stress --test stress -- --nocapture --test-threads=1
```

| Test | What it shows |
|---|---|
| `a_new_transaction_id_past_the_capacity_stops_the_run` | 50,000,006 rows: the run stops at the first new transaction ID past 50,000,000, with its line number, and reports the rows before it that add no ID. |
| `memory_and_disk_stay_within_their_limits_at_the_volume_limit` | On 75,000,000 rows that reach the capacity of a run, the run completes, with the right accounts; its peak resident memory, read in `/proc`, stays within 512 MiB, and the files of its history stores within 2.5 MiB plus 128 bytes for each transaction ID. |
| `the_files_of_the_stores_stay_within_their_disk_allowance` | Runs of 1,000, 100,000 and 2,500,000 groups of four rows complete, with the right accounts, and the files of their history stores stay within 2.5 MiB plus 128 bytes for each transaction ID. |
| `no_history_file_outlives_the_run` | The 32 history stores are files with no name in the temporary directory, which grow while the engine runs, and nothing is left there after a run, even one that is killed. |
| `twenty_five_million_rows_run_at_more_than_80_000_rows_a_second` | 25,000,000 rows in groups of four run in less than 312.5 s, while the input's generator alone takes less than a tenth of that. |
| `a_history_that_cannot_grow_stops_the_run_part_way` | With the size of each file that the engine writes limited to 1 MiB, the run stops, with the reason, when a history store reaches it. |

The tests of the disk space read the total size of the history stores'
files through the links of `/proc/PID/fd`, every 10 ms; once they have
written their rows, they keep the engine's standard input open until that
total has not changed for a second, so that they read it after the engine
has processed every row. The size limit is set with the shell's `ulimit`,
with the signal that a write past it sends ignored, so that the write
fails instead. The rate test passes only on a machine as fast as the
reference machine (see [Limits](#limits)), with no other work running: the
tests cannot check either, nor the free space of `TMPDIR`. `--nocapture`
shows the measurements that the tests print: the peaks of memory and disk,
and the times. `--test-threads=1` runs the tests one at a time, so that
neither their measurements nor their temporary files disturb each other.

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
