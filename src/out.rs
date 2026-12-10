//! Where `println!` and its kin write (lib.rs): stdout or stderr, a failed write let go instead of a panic.

use std::io::Write;

/// Writes `args` whole to stderr (`err`) or stdout; a closed pipe, a console gone or a full disk is not an error
/// of the program, so nothing is said of it (there is nowhere to say it).
pub fn write(err: bool, args: std::fmt::Arguments) {
    let _ = if err {
        std::io::stderr().lock().write_fmt(args)
    } else {
        std::io::stdout().lock().write_fmt(args)
    };
}
