//! System tests of the input: the argument that names it, a file or
//! standard input, its header row, and the rows that stop a run as
//! malformed.

mod common;

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use common::{OUTPUT_HEADER, Ran, accounts, engine, expected, run};
use tempfile::TempDir;

/// The path of a file of the test data.
fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

/// A directory that holds only a file named `-`, with a single deposit for
/// client 9: a run in it that opened that file, rather than reading its
/// standard input, would show an account for client 9.
fn dash_directory() -> io::Result<TempDir> {
    let dir = tempfile::tempdir()?;
    fs::copy(data("one_deposit_for_client_9.csv"), dir.path().join("-"))?;
    Ok(dir)
}

/// The message of a run started without exactly one argument.
const ARGUMENTS: &str =
    "sper takes one argument: the path of the input file, or a dash (-) to read standard input\n";

/// The message of a run whose input does not start with the header row.
const HEADER: &str = "the input does not start with the header row type, client, tx, amount\n";

/// Checks that a run stopped: nothing on standard output, `stderr` on
/// standard error, and a non-zero exit status.
fn assert_stopped(ran: &Ran, stderr: &str) {
    assert_eq!(ran.stdout, b"", "{ran:?}");
    assert_eq!(ran.stderr, stderr, "{ran:?}");
    assert!(!ran.status.success(), "{ran:?}");
}

/// The file with lines that end with a carriage return and a line feed,
/// but for the last, is read as the argument names it, and standard input
/// is not read; a directory cannot be read, and stops the run.
#[test]
fn a_file_argument_reads_that_file_and_not_standard_input() {
    let crlf = data("crlf_line_breaks.csv");
    let bytes = fs::read(&crlf).unwrap();
    let line_feeds: Vec<usize> = (0..bytes.len()).filter(|&i| bytes[i] == b'\n').collect();
    assert_eq!(line_feeds.len(), 7);
    assert!(line_feeds.iter().all(|&i| i > 0 && bytes[i - 1] == b'\r'));
    assert_eq!(bytes.last(), Some(&b'5'));

    let out = tempfile::tempdir().unwrap();
    let output = out.path().join("accounts.csv");
    let result = engine()
        .arg(&crlf)
        .stdin(File::open(data("one_deposit_for_client_9.csv")).unwrap())
        .stdout(File::create(&output).unwrap())
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        accounts(&fs::read(&output).unwrap()).unwrap(),
        expected(&[(1, "6", "0", "6", false), (2, "6.5", "0", "6.5", false)]).unwrap()
    );
    assert_eq!(
        String::from_utf8(result.stderr).unwrap(),
        "line 5: rejected withdrawal, client 2, tx 4: the available funds do not cover it\n"
    );

    let result = engine()
        .arg(out.path())
        .stdin(File::open(data("one_deposit_for_client_9.csv")).unwrap())
        .stdout(File::create(&output).unwrap())
        .output()
        .unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert_eq!(fs::read(&output).unwrap(), b"");
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(
        stderr.starts_with("cannot read the input: ") && stderr.ends_with(")\n"),
        "{stderr}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
}

/// A dash reads standard input, through a pipe, as a file with the same
/// content: the same accounts, the same reports and the same exit status;
/// and not the file named `-` in the working directory.
#[test]
fn standard_input_is_read_as_a_file_with_the_same_content() {
    let dir = dash_directory().unwrap();
    let file = data("two_clients.csv");
    let from_file = run(engine().arg(&file).current_dir(dir.path()), b"").unwrap();
    let from_pipe = run(
        engine().arg("-").current_dir(dir.path()),
        &fs::read(&file).unwrap(),
    )
    .unwrap();
    for ran in [&from_file, &from_pipe] {
        assert!(ran.status.success(), "{ran:?}");
        assert_eq!(
            accounts(&ran.stdout).unwrap(),
            expected(&[(1, "6", "0", "6", false), (2, "5", "0", "5", false)]).unwrap()
        );
        assert_eq!(
            ran.stderr,
            "line 5: rejected withdrawal, client 2, tx 4: the available funds do not cover it\n\
             line 6: rejected dispute, client 1, tx 99: it references no transaction\n"
        );
    }
    let mut from_file_lines: Vec<_> = from_file.stdout.split(|&byte| byte == b'\n').collect();
    let mut from_pipe_lines: Vec<_> = from_pipe.stdout.split(|&byte| byte == b'\n').collect();
    from_file_lines.sort_unstable();
    from_pipe_lines.sort_unstable();
    assert_eq!(from_file_lines, from_pipe_lines);
    assert_eq!(from_file.status.code(), from_pipe.status.code());
}

/// Only a bare dash means standard input: a file named `-` is read as
/// `./-`.
#[test]
fn a_file_named_dash_is_read_through_its_path() {
    let dir = dash_directory().unwrap();
    let ran = engine()
        .arg("./-")
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        accounts(&ran.stdout).unwrap(),
        expected(&[(9, "1", "0", "1", false)]).unwrap()
    );
}

/// No argument, or more than one, stops the run before any input is read.
#[test]
fn no_argument_or_more_than_one_stops_the_run() {
    let deposit = data("one_deposit_for_client_9.csv");
    let out = tempfile::tempdir().unwrap();
    let output = out.path().join("accounts.csv");
    let dash = PathBuf::from("-");
    for args in [vec![], vec![&deposit, &deposit], vec![&dash, &deposit]] {
        let result = engine()
            .args(&args)
            .stdin(File::open(&deposit).unwrap())
            .stdout(File::create(&output).unwrap())
            .output()
            .unwrap();
        assert!(!result.status.success(), "{args:?}");
        assert_eq!(fs::read(&output).unwrap(), b"", "{args:?}");
        assert_eq!(
            String::from_utf8(result.stderr).unwrap(),
            ARGUMENTS,
            "{args:?}"
        );
    }
}

/// An input that does not start with the header row stops the run.
#[test]
fn a_missing_or_wrong_header_stops_the_run() {
    let deposit = "deposit, 1, 1, 1.0\n";
    for input in [
        deposit.to_owned(),
        format!("Type, Client, Tx, Amount\n{deposit}"),
        "client, type, tx, amount\n1, deposit, 1, 1.0\n".to_owned(),
        format!("type, client, tx\n{deposit}"),
        format!("type, client, tx, amount, note\n{deposit}"),
        format!("type, client, tx, \"amount\n{deposit}"),
        format!("\ntype, client, tx, amount\n{deposit}"),
    ] {
        let ran = run(engine().arg("-"), input.as_bytes()).unwrap();
        assert_stopped(&ran, HEADER);
    }
    let ran = engine().arg("-").stdin(Stdio::null()).output().unwrap();
    assert!(!ran.status.success());
    assert_eq!(ran.stdout, b"");
    assert_eq!(String::from_utf8(ran.stderr).unwrap(), HEADER);
}

/// A header with whitespace or double quotes around its names is the
/// header row, and so is one with no row after it.
#[test]
fn a_header_with_whitespace_or_double_quotes_is_accepted() {
    for header in [
        " type , client , tx , amount ",
        "\ttype\t,\tclient\t,\ttx\t,\tamount\t",
        "\"type\", \"client\", \"tx\", \"amount\"",
    ] {
        let input = format!("{header}\ndeposit, 1, 1, 1.0\n");
        let ran = run(engine().arg("-"), input.as_bytes()).unwrap();
        assert!(ran.status.success(), "{header:?}: {ran:?}");
        assert_eq!(
            accounts(&ran.stdout).unwrap(),
            expected(&[(1, "1", "0", "1", false)]).unwrap(),
            "{header:?}"
        );
    }
    let ran = run(engine().arg("-"), b"type, client, tx, amount\n").unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(ran.stdout, format!("{OUTPUT_HEADER}\n").as_bytes());
}

/// Each malformed row stops the run, at its line, with the first
/// condition that it meets.
#[test]
fn a_malformed_row_stops_the_run_with_its_first_condition() {
    const BLANK: &str = "the line is blank";
    const QUOTE: &str = "a field that starts with a double quote has no double quote that \
                         ends its value, or more than whitespace after the one that does";
    const COUNT: &str = "it has fewer than three fields or more than four";
    const TYPE: &str = "its type is not deposit, withdrawal, dispute, resolve or chargeback";
    const CLIENT: &str =
        "its client ID is not an integer from 0 to 65535 written in decimal digits";
    const TX: &str =
        "its transaction ID is not an integer from 0 to 4294967295 written in decimal digits";
    const AMOUNT: &str = "its amount is not a number greater than zero with at most four \
                          places past the decimal point";
    for (row, condition) in [
        ("", BLANK),
        (" \t", BLANK),
        ("deposit, 1, 3, \"1.0", QUOTE),
        ("deposit, 1, 3, \"1.0\"5", QUOTE),
        ("deposit, 1", COUNT),
        ("deposit, \"1, 3\"", COUNT),
        ("deposit, 1, 3, 1.0, 5", COUNT),
        ("transfer, 1, 3, 1.0", TYPE),
        ("\"dep\"\"osit\", 1, 3, 1.0", TYPE),
        ("transfer, x, -3, ten, 5", COUNT),
        ("transfer, x, -3, ten", TYPE),
        ("deposit, x, 3, 1.0", CLIENT),
        ("deposit, \" 1\", 3, 1.0", CLIENT),
        ("deposit, +1, 3, 1.0", CLIENT),
        ("deposit, 0x1, 3, 1.0", CLIENT),
        ("deposit, 65536, 3, 1.0", CLIENT),
        ("deposit, 1, -3, 1.0", TX),
        ("deposit, 1, +3, 1.0", TX),
        ("deposit, 1, 0x3, 1.0", TX),
        ("deposit, 1, 4294967296, 1.0", TX),
        ("deposit, 1, 3, ten", AMOUNT),
        ("deposit, 1, 3, -1.0", AMOUNT),
        ("deposit, 1, 3, 0", AMOUNT),
        ("dispute, 1, 1, -5", AMOUNT),
        ("deposit, 1, 3, 1.00001", AMOUNT),
        ("deposit, 1, 3, 1.00000", AMOUNT),
        ("deposit, 1, 3, 1e3", AMOUNT),
        ("deposit, 1, 3, 1 000", AMOUNT),
        ("deposit, 1, 3, 1.\"0\"", AMOUNT),
        ("deposit, 1, 3, 79228162514264337593543950336", AMOUNT),
    ] {
        let input = format!(
            "type, client, tx, amount\ndeposit, 1, 1, 10.0\n{row}\nwithdrawal, 1, 2, 50.0\n"
        );
        let ran = run(engine().arg("-"), input.as_bytes()).unwrap();
        assert_stopped(&ran, &format!("line 3 is malformed: {condition}\n"));
    }
}

/// Whitespace and double quotes around fields, three fields, an empty
/// amount, leading zeros in IDs and each form of amount that the format
/// allows do not make a row malformed.
#[test]
fn well_formed_variations_do_not_stop_the_run() {
    let input = "type, client, tx, amount\n \
                 \tdeposit \t, \t1 \t, \t1 \t, \t10.0 \t\n\
                 withdrawal, 1, 2, 4.0\n\
                 dispute, 1, 2\n\
                 resolve, 1, 2,\n\
                 deposit, 1, 3,\n\
                 deposit, 2, 4, .5\n\
                 deposit, 2, 5, 5.\n\
                 deposit, 2, 6, +1_000.0001\n\
                 \"deposit\",\"2\",\"7\",\"1.5\"\n\
                 \"deposit\", 2, \"8\" , \"2.5\"\n\
                 \"withdrawal\",\"2\",\"9\",\"0.5\"\n\
                 \"dispute\",\"2\",\"9\",\"\"\n\
                 \"resolve\", \"2\", \"9\"\n\
                 deposit, 002, 010, 1.0\n";
    let ran = run(engine().arg("-"), input.as_bytes()).unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        ran.stderr,
        "line 6: rejected deposit, client 1, tx 3: it has no amount\n"
    );
    assert_eq!(
        accounts(&ran.stdout).unwrap(),
        expected(&[
            (1, "6", "0", "6", false),
            (2, "1010.0001", "0", "1010.0001", false)
        ])
        .unwrap()
    );
}

/// An empty last line is blank, and stops the run, but a line break at the
/// end of the input does not start another line.
#[test]
fn a_blank_last_line_is_malformed_but_a_final_line_break_is_not() {
    let input = "type, client, tx, amount\ndeposit, 1, 1, 10.0\n";
    let ran = run(engine().arg("-"), format!("{input}\n").as_bytes()).unwrap();
    assert_stopped(&ran, "line 3 is malformed: the line is blank\n");
    let ran = run(engine().arg("-"), input.as_bytes()).unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        accounts(&ran.stdout).unwrap(),
        expected(&[(1, "10", "0", "10", false)]).unwrap()
    );
}
