//! Finding the input in the arguments that the engine was started with.
//!
//! The engine takes exactly one argument: the path of the input file, or a
//! dash, `-`, to read standard input. [`source`] gives the input that the
//! argument names, as a [`Source`], or [`WrongArguments`] when there is not
//! exactly one argument. It opens nothing.

use std::ffi::OsString;
use std::path::PathBuf;

/// The input to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// Standard input.
    Stdin,
    /// The file at a path, absolute or relative to the working directory.
    File(PathBuf),
}

/// The engine was started with no argument, or with more than one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrongArguments;

/// Finds the input in `args`, the arguments that the engine was started with,
/// without the program's path.
///
/// With exactly one argument, it gives [`Source::Stdin`] when the argument
/// is a bare dash, and otherwise [`Source::File`], with the argument as the
/// path: `./-` names a file called `-`. The argument is compared with the
/// dash as an `OsStr`, so an argument that is not valid Unicode is still a
/// path. Whether the path names a file that can be read is found when the
/// file is opened. With no argument, or more than one, it gives
/// [`WrongArguments`].
pub fn source<A: IntoIterator<Item = OsString>>(args: A) -> Result<Source, WrongArguments> {
    let mut args = args.into_iter();
    match (args.next(), args.next()) {
        (Some(arg), None) if arg == "-" => Ok(Source::Stdin),
        (Some(arg), None) => Ok(Source::File(PathBuf::from(arg))),
        _ => Err(WrongArguments),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::{Source, WrongArguments, source};

    /// The source that the given arguments name.
    fn source_of(args: &[&str]) -> Result<Source, WrongArguments> {
        source(args.iter().map(OsString::from))
    }

    /// One argument: a dash, or any path.
    #[test]
    fn one_argument_names_the_input() {
        assert_eq!(source_of(&["-"]), Ok(Source::Stdin));
        for path in ["transactions.csv", "/tmp/in.csv", "./-", "--", "- ", ""] {
            assert_eq!(
                source_of(&[path]),
                Ok(Source::File(PathBuf::from(path))),
                "{path:?}"
            );
        }
    }

    /// An argument that is not valid Unicode is a path.
    #[cfg(unix)]
    #[test]
    fn an_argument_that_is_not_unicode_is_a_path() {
        use std::os::unix::ffi::OsStringExt;

        let arg = OsString::from_vec(b"in\xff.csv".to_vec());
        assert_eq!(source([arg.clone()]), Ok(Source::File(PathBuf::from(arg))));
    }

    /// No argument, or more than one, with or without a dash among them.
    #[test]
    fn any_other_number_of_arguments_is_wrong() {
        for args in [
            &[][..],
            &["in.csv", "in.csv"],
            &["-", "in.csv"],
            &["in.csv", "-"],
            &["-", "-"],
            &["a.csv", "b.csv", "c.csv"],
            &["-", "b.csv", "-"],
        ] {
            assert_eq!(source_of(args), Err(WrongArguments), "{args:?}");
        }
    }
}
