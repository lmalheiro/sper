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
- applying it would take a balance beyond the largest amount sper can
  represent;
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
