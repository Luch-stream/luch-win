//! This PC's sound on the TV, as luchd and the Mac app send it: WASAPI loopback of the default output (audio.rs),
//! Opus in 5 ms frames, restricted low delay, constant bitrate, or the same 5 ms as raw 16-bit PCM (a receiver
//! without Opus, or the person's choice: sound_format.rs), each frame stamped on the same QPC clock and from the
//! same start as the picture, sealed with the session's key like it. The local speakers keep playing.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use audiopus_sys as opus;
use luch_proto::session::{AUDIO_BPS, AUDIO_FRAME_MS};
use luch_proto::wire::{self, F_CONFIG, KIND_AUDIO};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use super::audio::{self, CHANNELS, RATE};
use crate::sound_format::{to_s16le, PCM};
use crate::tx::{open_udp, Datagram, Tx};

const APPLICATION_RESTRICTED_LOWDELAY: i32 = 2051;
const SET_BITRATE: i32 = 4002;
const SET_VBR: i32 = 4006;
const GET_LOOKAHEAD: i32 = 4027;

/// Samples per channel in one frame.
const FRAME: usize = (RATE as usize) * (AUDIO_FRAME_MS as usize) / 1000;
/// A pause in what plays longer than this starts the frames' times afresh rather than run late.
const GAP_US: u64 = 20_000;

struct Encoder(*mut opus::OpusEncoder);

// SAFETY: the encoder is used by one thread at a time (the sound thread owns it).
unsafe impl Send for Encoder {}

impl Encoder {
    fn new() -> Result<(Self, u16), String> {
        let mut err = 0;
        // SAFETY: plain FFI; the encoder is destroyed in Drop.
        unsafe {
            let e = opus::opus_encoder_create(
                RATE as i32,
                CHANNELS as i32,
                APPLICATION_RESTRICTED_LOWDELAY,
                &mut err,
            );
            if e.is_null() || err != 0 {
                return Err(format!("opus_encoder_create: {err}"));
            }
            opus::opus_encoder_ctl(e, SET_BITRATE, AUDIO_BPS as i32);
            opus::opus_encoder_ctl(e, SET_VBR, 0i32);
            let mut lookahead = 0i32;
            opus::opus_encoder_ctl(e, GET_LOOKAHEAD, &mut lookahead as *mut i32);
            Ok((Encoder(e), lookahead.max(0) as u16))
        }
    }

    fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> Option<usize> {
        // SAFETY: `pcm` holds FRAME interleaved stereo samples, `out` its length in bytes.
        let n = unsafe {
            opus::opus_encode_float(
                self.0,
                pcm.as_ptr(),
                FRAME as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        (n > 0).then_some(n as usize)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: made by opus_encoder_create, used no more.
        unsafe { opus::opus_encoder_destroy(self.0) }
    }
}

/// The OpusHead (RFC 7845) with this encoder's own pre-skip: the codec-config packet the receiver starts from.
fn head(pre_skip: u16) -> [u8; 19] {
    let mut h = wire::opus_head();
    h[10..12].copy_from_slice(&pre_skip.to_le_bytes());
    h
}

/// Every receiver the sound goes to, each with its own socket, key and D: one, or the members of a group (who may
/// leave while it plays), by receiver id.
/// A browser's websocket (web/) is one too.
pub type Sinks<D = UdpSocket> = Arc<Mutex<Vec<(String, Tx<D>)>>>;

/// Sends the sound to `to` in `codec` (sound_format::OPUS or PCM) until `stop`, on a thread of its own; frame times
/// count from `base_us` on the QPC clock (the picture's). Fails at once if the encoder cannot be made; later failures
/// end the sound only.
pub fn send(
    codec: &'static str,
    local: Option<Ipv4Addr>,
    to: SocketAddrV4,
    key: Option<Vec<u8>>,
    base_us: u64,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    let sock = open_udp(local, to).map_err(|e| format!("udp audio: {e}"))?;
    let qos = super::sys::Qos::new();
    if let Some(q) = &qos {
        q.add(&sock, true);
    }
    let tx = Tx::new(sock, KIND_AUDIO).sealed(key.as_deref());
    send_many(
        codec,
        Arc::new(Mutex::new(vec![(String::new(), tx)])),
        qos,
        base_us,
        None,
        stop,
    )
}

/// `send` to every receiver in `sinks`: one capture and one encoder, each frame to all of them. With `here`, the
/// apps' sound is taken by process loopback instead and this PC's speakers play it in step (speakers.rs).
pub fn send_many<D: Datagram + Send + 'static>(
    codec: &'static str,
    sinks: Sinks<D>,
    qos: Option<super::sys::Qos>,
    base_us: u64,
    here: Option<Arc<super::speakers::Here>>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    // PCM goes as it is: no encoder, and no codec-config packet (PROTOCOL.md 4).
    let mut enc = match codec {
        PCM => None,
        _ => Some(Encoder::new()?),
    };
    Ok(std::thread::spawn(move || {
        let _qos = qos;
        // SAFETY: once on this thread, before WASAPI.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if let Some((_, pre_skip)) = &enc {
            for (_, tx) in sinks.lock().unwrap().iter_mut() {
                tx.send_frame(&head(*pre_skip), F_CONFIG, 0, 0);
            }
        }
        let mut raw = Vec::new();
        let step = CHANNELS as usize * FRAME;
        let mut pending: Vec<f32> = Vec::with_capacity(step * 4);
        let mut start_us = 0u64;
        let mut out = [0u8; 1500];
        let mut each = |pcm: &[f32], qpc_100ns: u64| {
            let at = qpc_100ns / 10;
            let expected =
                start_us + (pending.len() / CHANNELS as usize) as u64 * 1_000_000 / RATE as u64;
            if pending.is_empty() || at > expected + GAP_US {
                pending.clear();
                start_us = at;
            }
            pending.extend_from_slice(pcm);
            while pending.len() >= step {
                let frame = match &mut enc {
                    Some((e, _)) => e.encode(&pending[..step], &mut out).map(|n| &out[..n]),
                    None => {
                        to_s16le(&pending[..step], &mut raw);
                        Some(&raw[..])
                    }
                };
                if let Some(frame) = frame {
                    let pts = start_us.saturating_sub(base_us);
                    for (_, tx) in sinks.lock().unwrap().iter_mut() {
                        tx.send_frame(frame, 0, pts, (AUDIO_FRAME_MS * 10) as u16);
                    }
                }
                pending.drain(..step);
                start_us += AUDIO_FRAME_MS as u64 * 1000;
            }
        };
        let r = match &here {
            Some(h) => super::speakers::capture(h, &stop, &mut each),
            None => audio::loopback(&stop, &mut each).map_err(|e| e.to_string()),
        };
        if let Err(e) = r {
            eprintln!("[luch-win] sound: {e}");
        }
    }))
}
