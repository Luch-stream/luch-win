//! LUCH-49, LUCH-4B: `luch-win tvs` and `luch-win other` panicked with "failed printing to stdout: The pipe is being
//! closed. (os error 232)" when what read their output had ended. This program runs itself again with stdout and
//! stderr both pipes whose reading end is already closed, and the copy prints as luch-win does: it must end as if
//! nothing happened. Its own main, as the test harness would print into the closed pipe itself.

use std::process::Command;

const CHILD: &str = "LUCH_CLOSED_PIPE_CHILD";

fn main() {
    if std::env::var_os(CHILD).is_some() {
        child();
        return;
    }
    let (out_r, out_w) = std::io::pipe().expect("a pipe");
    let (err_r, err_w) = std::io::pipe().expect("a pipe");
    // Nobody reads: every write fails (ERROR_NO_DATA, os error 232, on Windows; EPIPE elsewhere).
    drop(out_r);
    drop(err_r);
    let status = Command::new(std::env::current_exe().unwrap())
        .env(CHILD, "1")
        .stdout(out_w)
        .stderr(err_w)
        .status()
        .expect("the child runs");
    assert!(
        status.success(),
        "printing into a closed pipe ended the program: {status}"
    );
    println!("closed_pipe: ok");
}

/// Prints the ways luch-win does: its own macros, and a part of the library printing inside.
fn child() {
    use luch_win::control::PairUi;
    for i in 0..1000 {
        luch_win::println!("{i}\tLiving room TV\t192.168.1.20:8009\tChromecast");
        luch_win::print!("{i} ");
        luch_win::eprintln!("asking from: 192.168.1.10");
        luch_win::eprint!(".");
    }
    luch_win::println!();
    luch_win::control::ConsoleUi.paired("Living room TV");
}
