//! luch-win: the Luch sender for Windows, built the way luchd's fastest mode (luch-kms) is: one thread takes the
//! newest picture from the GPU, converts it to NV12 on the GPU, hands it to the hardware encoder and sends each
//! access unit the moment it is out. docs/windows.md says why each part is the way it is.
//!
//! The parts that are not Windows (the pipeline loop, pacing, the UDP sender, the control channel, the encoder
//! settings, casting files and what Explorer's menu is made of) build and are tested on Linux too; `win` holds the
//! Windows API calls.

// Every thread_local here has a const initializer already; clippy 1.96 checking x86_64-pc-windows-gnu still asks
// for one on each of them (it does not on Linux or macOS).
#![cfg_attr(windows, allow(clippy::missing_const_for_thread_local))]

// `println!`, `print!`, `eprintln!` and `eprint!` that never panic: std's panic when the pipe they write to is
// closed ("failed printing to stdout: The pipe is being closed. (os error 232)", LUCH-49, LUCH-4B: `luch-win tvs`
// piped into a program that ended, a browser that let go of the extension's host). Defined before the modules, so
// they stand for std's in every one of them; main.rs takes them with `use luch_win::{...}`. What cannot be written is
// let go: the output had nobody to read it.
#[macro_export]
macro_rules! println {
    () => { $crate::out::write(false, ::std::format_args!("\n")) };
    ($($arg:tt)*) => { $crate::out::write(false, ::std::format_args!("{}\n", ::std::format_args!($($arg)*))) };
}
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::out::write(false, ::std::format_args!($($arg)*)) };
}
#[macro_export]
macro_rules! eprintln {
    () => { $crate::out::write(true, ::std::format_args!("\n")) };
    ($($arg:tt)*) => { $crate::out::write(true, ::std::format_args!("{}\n", ::std::format_args!($($arg)*))) };
}
#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => { $crate::out::write(true, ::std::format_args!($($arg)*)) };
}

pub mod out;

pub mod addr;
pub mod ask;
pub mod ask_for;
pub mod browser;
pub mod browser_way;
pub mod calibrate;
pub mod cast;
pub mod cli;
pub mod codec;
pub mod color;
pub mod control;
pub mod crash;
pub mod find;
pub mod frames;
pub mod gather;
pub mod gpu_class;
pub mod h264;
pub mod handover;
pub mod hang;
pub mod i18n;
pub mod icons;
pub mod input;
pub mod ladder;
pub mod lang;
pub mod latency;
pub mod levels;
pub mod link;
pub mod logs;
pub mod mdns;
pub mod mft;
pub mod monitor;
pub mod nowplaying;
pub mod nv12;
#[cfg(any(windows, test))]
pub mod opus;
pub mod pace;
pub mod pair;
pub mod pipeline;
pub mod present;
pub mod quality;
pub mod receiver;
pub mod red;
pub mod relay;
pub mod report;
pub mod report_words;
pub mod reports;
pub mod settings;
pub mod shell;
pub mod show;
pub mod sound_again;
pub mod sound_format;
pub mod speakers;
pub mod sync;
pub mod tvs;
pub mod tx;
pub mod update;
pub mod wake;
pub mod ways;
pub mod web;
pub mod words;

#[cfg(windows)]
pub mod win;
