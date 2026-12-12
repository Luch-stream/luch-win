//! Where `println!` and its kin write (lib.rs): stdout or stderr, a failed write let go instead of a panic. The last
//! lines written to stderr are kept too (`last`): what the log said, for a test or a parity driver to read (an AirPlay
//! pairing's warning at M6, its steps).

use std::{collections::VecDeque, io::Write, sync::Mutex};

/// How many stderr lines `last` keeps.
const KEPT: usize = 200;

static LAST: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// Writes `args` whole to stderr (`err`) or stdout; a closed pipe, a console gone or a full disk is not an error
/// of the program, so nothing is said of it (there is nowhere to say it).
pub fn write(err: bool, args: std::fmt::Arguments) {
    let _ = if err {
        let text = args.to_string();
        if let Ok(mut last) = LAST.lock() {
            for l in text.lines().filter(|l| !l.is_empty()) {
                if last.len() == KEPT {
                    last.pop_front();
                }
                last.push_back(l.to_string());
            }
        }
        std::io::stderr().lock().write_all(text.as_bytes())
    } else {
        std::io::stdout().lock().write_fmt(args)
    };
}

/// The last lines written to stderr, oldest first.
pub fn last() -> Vec<String> {
    LAST.lock()
        .map(|l| l.iter().cloned().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_last_stderr_lines_are_kept() {
        crate::eprintln!("out test: one\nout test: two");
        let last = super::last();
        assert!(last.iter().any(|l| l == "out test: one"));
        assert!(last.iter().any(|l| l == "out test: two"));
    }
}
