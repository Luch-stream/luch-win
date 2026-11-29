//! luch-win: the Luch sender for Windows, built the way luchd's fastest mode (luch-kms) is: one thread takes the
//! newest picture from the GPU, converts it to NV12 on the GPU, hands it to the hardware encoder and sends each
//! access unit the moment it is out. docs/windows.md says why each part is the way it is.
//!
//! The parts that are not Windows (the pipeline loop, pacing, the UDP sender, the control channel, the encoder
//! settings, casting files and what Explorer's menu is made of) build and are tested on Linux too; `win` holds the
//! Windows API calls.

pub mod browser;
pub mod browser_way;
pub mod calibrate;
pub mod cast;
pub mod cli;
pub mod codec;
pub mod control;
pub mod crash;
pub mod find;
pub mod gather;
pub mod input;
pub mod latency;
pub mod link;
pub mod logs;
pub mod mdns;
pub mod nowplaying;
pub mod pace;
pub mod pair;
pub mod pipeline;
pub mod present;
pub mod quality;
pub mod receiver;
pub mod relay;
pub mod reports;
pub mod settings;
pub mod shell;
pub mod speakers;
pub mod sync;
pub mod tx;
pub mod update;
pub mod wake;
pub mod web;

#[cfg(windows)]
pub mod win;
