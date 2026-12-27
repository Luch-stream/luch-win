//! This PC's sound on the TV, as luchd and the Mac app send it: WASAPI loopback of the default output (audio.rs),
//! Opus in 5 ms frames, restricted low delay, constant bitrate, or the same 5 ms as raw 16-bit PCM (a receiver
//! without Opus, or the person's choice: sound_format.rs), each frame stamped on the same QPC clock and from the
//! same start as the picture, sealed with the session's key like it. The local speakers keep playing.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use luch_proto::session::{AUDIO_BPS, AUDIO_FRAME_MS};
use luch_proto::wire::{F_CONFIG, KIND_AUDIO};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use super::audio::{self, CHANNELS};
use crate::frames::Framer;
use crate::opus::Encoder;
use crate::sound_format::{to_s16le, PCM};
use crate::tx::{open_udp, Datagram, Tx};

/// Every receiver the sound goes to, each with its own socket, key and D: one, or the members of a group (who may
/// leave while it plays), by receiver id.
/// A browser's websocket (web/) is one too.
pub type Sinks<D = UdpSocket> = Arc<Mutex<Vec<(String, Tx<D>)>>>;

/// Sends the sound to `to` in `codec` (sound_format::OPUS or PCM) until `stop`, on a thread of its own; frame times
/// count from `base_us` on the QPC clock (the picture's), with copies of earlier frames when `red` (the receiver reads
/// them: sound_format::redundant). Fails at once if the encoder cannot be made; later failures end the sound only.
pub fn send(
    codec: &'static str,
    red: bool,
    local: Option<SocketAddr>,
    to: SocketAddr,
    key: Option<Vec<u8>>,
    base_us: u64,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    let sock = open_udp(local, to).map_err(|e| format!("udp audio: {e}"))?;
    let qos = super::sys::Qos::new();
    if let Some(q) = &qos {
        q.add(&sock, true);
    }
    let tx = Tx::new(sock, KIND_AUDIO)
        .sealed(key.as_deref())
        .redundant(red, AUDIO_FRAME_MS);
    send_many(
        codec,
        Arc::new(Mutex::new(vec![(String::new(), tx)])),
        qos,
        base_us,
        None,
        None,
        stop,
    )
}

/// The group's sound as it is captured, for members that take it unencoded (AirPlay speakers): each block of 48 kHz
/// float stereo with its moment on the QPC clock (µs).
pub type Tap = Arc<dyn Fn(&[f32], u64) + Send + Sync>;

/// `send` to every receiver in `sinks`: one capture and one encoder, each frame to all of them. With `here`, the
/// apps' sound is taken by process loopback instead and this PC's speakers play it in step (speakers.rs). With
/// `tap`, every block goes there too before it is encoded.
pub fn send_many<D: Datagram + Send + 'static>(
    codec: &'static str,
    sinks: Sinks<D>,
    qos: Option<super::sys::Qos>,
    base_us: u64,
    here: Option<Arc<super::speakers::Here>>,
    tap: Option<Tap>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    // PCM goes as it is: no encoder, and no codec-config packet (PROTOCOL.md 4).
    let mut enc = match codec {
        PCM => None,
        _ => Some(Encoder::new(CHANNELS, AUDIO_BPS)?),
    };
    Ok(std::thread::spawn(move || {
        let _qos = qos;
        // SAFETY: once on this thread, before WASAPI.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if let Some(e) = &enc {
            for (_, tx) in sinks.lock().unwrap().iter_mut() {
                tx.send_frame(&e.head(), F_CONFIG, 0, 0);
            }
        }
        let mut raw = Vec::new();
        let mut out = [0u8; 1500];
        let mut framer = Framer::new(CHANNELS as usize, AUDIO_FRAME_MS);
        let mut send = |frame: &[f32], at_us: u64| {
            if let Some(t) = &tap {
                t(frame, at_us);
            }
            let frame = match &mut enc {
                Some(e) => e.encode(frame, &mut out).map(|n| &out[..n]),
                None => {
                    to_s16le(frame, &mut raw);
                    Some(&raw[..])
                }
            };
            if let Some(frame) = frame {
                let pts = at_us.saturating_sub(base_us);
                for (_, tx) in sinks.lock().unwrap().iter_mut() {
                    tx.send_frame(frame, 0, pts, (AUDIO_FRAME_MS * 10) as u16);
                }
            }
        };
        let mut each = |pcm: &[f32], qpc_100ns: u64, lost: bool| {
            framer.push(pcm, qpc_100ns / 10, lost, &mut send);
        };
        let r = match &here {
            Some(h) => super::speakers::capture(h, &stop, |pcm, qpc| each(pcm, qpc, false)),
            None => {
                audio::loopback_lasting(&stop, &mut each, |e| {
                    super::tray::sound_lost(&e.to_string());
                    true
                });
                Ok(())
            }
        };
        if let Err(e) = r {
            eprintln!("[luch-win] sound: {e}");
        }
        if framer.mended != Default::default() {
            eprintln!("[luch-win] sound: mended {:?}", framer.mended);
        }
    }))
}
