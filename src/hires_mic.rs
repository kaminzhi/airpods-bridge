//! Hi-res microphone: the AirPods' own AAC-ELD uplink (AACP message 0x58),
//! the path Apple devices use so that A2DP keeps playing while the microphone
//! is open. Over Bluetooth's standard profiles the only way to the microphone
//! is HFP, which drops playback to call quality.
//!
//! A PipeWire `module-pipe-source` named `AirPods_HiRes_Mic` stays loaded for
//! as long as the bridge runs. The 0x58 stream is only started while an
//! application is actually recording from that source, and stopped when it
//! no longer is.

use crate::protocol;
use crate::state::SharedState;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const SOURCE_NAME: &str = "AirPodsHiRes";
const SAMPLE_RATE: u32 = 64000;
const FRAME_SAMPLES: usize = 480;

const POLL_INTERVAL: Duration = Duration::from_millis(400);
/// No audio for this long while capturing means the stream stalled.
const STALL_TIMEOUT: Duration = Duration::from_secs(2);
/// The A2DP transport is bounced this long after START (see `reset_a2dp`).
const A2DP_RESET_DELAY: Duration = Duration::from_millis(800);
const QUEUE_DEPTH: usize = 256;

#[derive(Clone, Copy)]
pub struct Options {
    pub agc: bool,
    pub a2dp_reset: bool,
}

fn fifo_path() -> String {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    format!("{dir}/airpods-bridge-hires.fifo")
}

// ---------------------------------------------------------------------------
// AAC-ELD decoding (system libavcodec)

mod eld {
    use ffmpeg_sys_next as ff;
    use std::os::raw::c_int;
    use std::ptr;

    /// AudioSpecificConfig of the uplink: AOT 39 (ER AAC ELD), mono,
    /// 480-sample frames. Also from LibrePods.
    const ASC: [u8; 4] = [0xF8, 0xE6, 0x30, 0x00];
    const PAD: usize = ff::AV_INPUT_BUFFER_PADDING_SIZE as usize;
    const MAX_AU: usize = 512;

    pub struct Decoder {
        ctx: *mut ff::AVCodecContext,
        pkt: *mut ff::AVPacket,
        frame: *mut ff::AVFrame,
        buf: Vec<u8>,
    }

    // The raw pointers are owned by this struct and used from one thread.
    unsafe impl Send for Decoder {}

    impl Decoder {
        pub fn new() -> Option<Self> {
            unsafe {
                ff::av_log_set_level(ff::AV_LOG_FATAL);
                let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_AAC);
                if codec.is_null() {
                    return None;
                }
                let d = Decoder {
                    ctx: ff::avcodec_alloc_context3(codec),
                    pkt: ff::av_packet_alloc(),
                    frame: ff::av_frame_alloc(),
                    buf: vec![0; MAX_AU + PAD],
                };
                if d.ctx.is_null() || d.pkt.is_null() || d.frame.is_null() {
                    return None;
                }
                // libavcodec frees extradata with the context, so it must
                // come from its allocator.
                let extra = ff::av_mallocz(ASC.len() + PAD) as *mut u8;
                if extra.is_null() {
                    return None;
                }
                ptr::copy_nonoverlapping(ASC.as_ptr(), extra, ASC.len());
                (*d.ctx).extradata = extra;
                (*d.ctx).extradata_size = ASC.len() as c_int;
                (*d.ctx).sample_rate = 48000;
                ff::av_channel_layout_default(&mut (*d.ctx).ch_layout, 1);
                if ff::avcodec_open2(d.ctx, codec, ptr::null_mut()) < 0 {
                    return None;
                }
                Some(d)
            }
        }

        /// Decode one access unit and append its mono samples to `out`.
        pub fn decode(&mut self, au: &[u8], out: &mut Vec<i16>) -> bool {
            if au.is_empty() || au.len() > MAX_AU {
                return false;
            }
            unsafe {
                self.buf[..au.len()].copy_from_slice(au);
                self.buf[au.len()..au.len() + PAD].fill(0);
                (*self.pkt).data = self.buf.as_mut_ptr();
                (*self.pkt).size = au.len() as c_int;
                if ff::avcodec_send_packet(self.ctx, self.pkt) < 0
                    || ff::avcodec_receive_frame(self.ctx, self.frame) < 0
                {
                    return false;
                }
                let f = &*self.frame;
                let n = f.nb_samples.max(0) as usize;
                // Only the first channel is used: the uplink is mono.
                let fmt = f.format;
                if fmt == ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP as c_int
                    || fmt == ff::AVSampleFormat::AV_SAMPLE_FMT_FLT as c_int
                {
                    let p = f.data[0] as *const f32;
                    let step = if fmt == ff::AVSampleFormat::AV_SAMPLE_FMT_FLT as c_int {
                        f.ch_layout.nb_channels.max(1) as usize
                    } else {
                        1
                    };
                    for i in 0..n {
                        let v = *p.add(i * step);
                        out.push((v.clamp(-1.0, 1.0) * 32767.0) as i16);
                    }
                } else if fmt == ff::AVSampleFormat::AV_SAMPLE_FMT_S16P as c_int
                    || fmt == ff::AVSampleFormat::AV_SAMPLE_FMT_S16 as c_int
                {
                    let p = f.data[0] as *const i16;
                    let step = if fmt == ff::AVSampleFormat::AV_SAMPLE_FMT_S16 as c_int {
                        f.ch_layout.nb_channels.max(1) as usize
                    } else {
                        1
                    };
                    for i in 0..n {
                        out.push(*p.add(i * step));
                    }
                } else {
                    return false;
                }
                true
            }
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            unsafe {
                if !self.frame.is_null() {
                    ff::av_frame_free(&mut self.frame);
                }
                if !self.pkt.is_null() {
                    // the data pointer is ours, not a refcounted buffer
                    (*self.pkt).data = ptr::null_mut();
                    (*self.pkt).size = 0;
                    ff::av_packet_free(&mut self.pkt);
                }
                if !self.ctx.is_null() {
                    ff::avcodec_free_context(&mut self.ctx);
                }
            }
        }
    }
}

/// A 0x58 audio SDU: a 22-byte header, then sub-frames of
/// `[timestamp: u32 LE][len: u8][AAC-ELD access unit]`.
fn for_each_au(sdu: &[u8], mut f: impl FnMut(&[u8])) {
    let mut off = 22;
    while off + 5 <= sdu.len() {
        let len = sdu[off + 4] as usize;
        let start = off + 5;
        let Some(au) = sdu.get(start..start + len) else {
            break;
        };
        f(au);
        off = start + len;
    }
}

/// Slow automatic gain control with a soft limiter: the raw uplink is quiet.
struct Agc {
    envelope: f32,
    gain: f32,
}

impl Agc {
    fn process(&mut self, pcm: &mut [i16]) {
        for s in pcm {
            let x = *s as f32 / 32768.0;
            let level = x.abs();
            let k = if level > self.envelope { 0.02 } else { 0.001 };
            self.envelope += (level - self.envelope) * k;
            let desired = (0.25 / self.envelope.max(1e-4)).min(8.0);
            self.gain += (desired - self.gain) * 0.01;
            *s = ((x * self.gain).tanh() * 32767.0) as i16;
        }
    }
}

// ---------------------------------------------------------------------------
// PipeWire side, through pactl (pipewire-pulse)

fn pactl(args: &[&str]) -> Option<String> {
    let out = Command::new("pactl").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Indices of modules whose arguments mention our source: ours, or one a
/// previous run left behind when it was killed.
fn our_modules() -> Vec<String> {
    pactl(&["list", "modules", "short"])
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&format!("source_name={SOURCE_NAME}")))
        .filter_map(|l| l.split('\t').next().map(str::to_string))
        .collect()
}

pub fn unload_virtual_mic() {
    for idx in our_modules() {
        let _ = pactl(&["unload-module", &idx]);
    }
    let _ = std::fs::remove_file(fifo_path());
}

fn load_virtual_mic() -> bool {
    unload_virtual_mic();
    let fifo = fifo_path();
    pactl(&[
        "load-module",
        "module-pipe-source",
        &format!("source_name={SOURCE_NAME}"),
        &format!("file={fifo}"),
        "format=s16le",
        &format!("rate={SAMPLE_RATE}"),
        "channels=1",
        "channel_map=mono",
        "source_properties=\"device.description='AirPods Hi-Res Mic (bridge)' node.driver=false priority.driver=0\"",
    ])
    .is_some()
}

/// Whether some application is recording from the virtual source.
fn is_recorded() -> bool {
    let Some(sources) = pactl(&["list", "sources", "short"]) else {
        return false;
    };
    let Some(index) = sources
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .find(|c| c.get(1) == Some(&SOURCE_NAME))
        .and_then(|c| c.first().map(|s| s.to_string()))
    else {
        return false;
    };
    pactl(&["list", "source-outputs", "short"])
        .unwrap_or_default()
        .lines()
        .any(|l| l.split('\t').nth(1) == Some(index.as_str()))
}

fn active_profile(card: &str) -> Option<String> {
    let json = pactl(&["-f", "json", "list", "cards"])?;
    let cards: serde_json::Value = serde_json::from_str(&json).ok()?;
    cards
        .as_array()?
        .iter()
        .find(|c| c["name"] == card)?
        .get("active_profile")?
        .as_str()
        .map(str::to_string)
}

/// Starting or stopping the 0x58 stream can leave the AirPods' A2DP
/// transport in a broken state (silence or garbage); bouncing the card
/// profile off and back recovers it. Turning the card off pauses MPRIS
/// players, so the ones that were playing are resumed afterwards.
async fn reset_a2dp(card: &str) {
    let card = card.to_string();
    let Some(profile) = tokio::task::spawn_blocking({
        let card = card.clone();
        move || active_profile(&card)
    })
    .await
    .ok()
    .flatten() else {
        return;
    };
    if profile == "off" {
        return;
    }
    let players = playing_players().await;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = pactl(&["set-card-profile", &card, "off"]);
        let _ = pactl(&["set-card-profile", &card, &profile]);
    })
    .await;
    resume_players(&players).await;
}

async fn playing_players() -> Vec<String> {
    let Ok(conn) = zbus::Connection::session().await else {
        return Vec::new();
    };
    let Ok(dbus) = zbus::fdo::DBusProxy::new(&conn).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in dbus.list_names().await.unwrap_or_default() {
        let name = name.to_string();
        if !name.starts_with("org.mpris.MediaPlayer2.") {
            continue;
        }
        let Ok(p) = zbus::Proxy::new(
            &conn,
            name.clone(),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        )
        .await
        else {
            continue;
        };
        if p.get_property::<String>("PlaybackStatus")
            .await
            .ok()
            .as_deref()
            == Some("Playing")
        {
            out.push(name);
        }
    }
    out
}

async fn resume_players(names: &[String]) {
    if names.is_empty() {
        return;
    }
    let Ok(conn) = zbus::Connection::session().await else {
        return;
    };
    for name in names {
        if let Ok(p) = zbus::Proxy::new(
            &conn,
            name.clone(),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        )
        .await
        {
            let _: zbus::Result<()> = p.call("Play", &()).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Capture lifecycle

struct Capture {
    session_id: u64,
    decoder: Option<JoinHandle<()>>,
    /// Conversation awareness was on and has been turned off for the capture.
    restore_convo: bool,
}

fn spawn_decoder(rx: mpsc::Receiver<Vec<u8>>, mut fifo: File, agc: bool) -> Option<JoinHandle<()>> {
    let mut decoder = eld::Decoder::new()?;
    std::thread::Builder::new()
        .name("hires-decode".into())
        .spawn(move || {
            let mut agc = agc.then_some(Agc {
                envelope: 0.0,
                gain: 1.0,
            });
            let mut pcm: Vec<i16> = Vec::with_capacity(4096);
            // The receive loop drops its sender when the capture ends.
            while let Ok(sdu) = rx.recv() {
                pcm.clear();
                for_each_au(&sdu, |au| {
                    if !decoder.decode(au, &mut pcm) {
                        // keep the timing: a lost frame becomes silence
                        pcm.resize(pcm.len() + FRAME_SAMPLES, 0);
                    }
                });
                if let Some(agc) = &mut agc {
                    agc.process(&mut pcm);
                }
                let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                // Non-blocking: if PipeWire is not draining the pipe, drop
                // audio instead of wedging this thread.
                let _ = fifo.write_all(&bytes);
            }
        })
        .ok()
}

async fn start(state: &SharedState, opts: Options) -> Option<Capture> {
    // O_RDWR keeps opening a FIFO from blocking, O_NONBLOCK keeps writing
    // to a full one from blocking.
    let fifo = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo_path())
        .map_err(|e| eprintln!("[HiRes] cannot open {}: {e}", fifo_path()))
        .ok()?;
    let (tx, rx) = mpsc::sync_channel(QUEUE_DEPTH);
    let Some(decoder) = spawn_decoder(rx, fifo, opts.agc) else {
        eprintln!("[HiRes] AAC-ELD decoder unavailable (libavcodec)");
        return None;
    };

    let (fd, session_id, convo, card) = {
        let mut s = state.lock().unwrap();
        s.mic_tx = Some(tx);
        // grace period for the stall watchdog
        s.mic_last_sdu = Some(Instant::now());
        (
            s.session_fd,
            s.session_id,
            s.conversation_detect,
            s.card.clone(),
        )
    };
    let mut capture = Capture {
        session_id,
        decoder: Some(decoder),
        restore_convo: false,
    };
    let Some(fd) = fd else {
        stop(state, capture, opts).await;
        return None;
    };

    if convo == Some(true) {
        protocol::send(fd, &protocol::build_conversation_detect(false));
        capture.restore_convo = true;
    }
    if !protocol::send(fd, protocol::MIC_START) {
        eprintln!("[HiRes] could not send the 0x58 START");
        stop(state, capture, opts).await;
        return None;
    }
    eprintln!("[HiRes] microphone stream started");

    if opts.a2dp_reset {
        if let Some(card) = card {
            tokio::spawn(async move {
                tokio::time::sleep(A2DP_RESET_DELAY).await;
                reset_a2dp(&card).await;
            });
        }
    }
    Some(capture)
}

async fn stop(state: &SharedState, mut capture: Capture, opts: Options) {
    let (fd, card) = {
        let mut s = state.lock().unwrap();
        // Dropping the sender ends the decode thread once it drains.
        s.mic_tx = None;
        s.mic_last_sdu = None;
        // A newer session never saw the START; the old socket is gone.
        let fd = s
            .session_fd
            .filter(|_| s.session_id == capture.session_id && s.connected);
        (fd, s.card.clone())
    };
    if let Some(fd) = fd {
        protocol::send(fd, protocol::MIC_STOP);
        if capture.restore_convo {
            protocol::send(fd, &protocol::build_conversation_detect(true));
        }
    }
    if let Some(h) = capture.decoder.take() {
        let _ = tokio::task::spawn_blocking(move || h.join()).await;
    }
    eprintln!("[HiRes] microphone stream stopped");
    if opts.a2dp_reset && fd.is_some() {
        if let Some(card) = card {
            reset_a2dp(&card).await;
        }
    }
}

fn set_active(state: &SharedState, active: bool) {
    let mut s = state.lock().unwrap();
    if s.mic_active != active {
        s.mic_active = active;
        let _ = crate::update_sysfs(&s);
    }
}

pub async fn run(state: SharedState, opts: Options) {
    let loaded = tokio::task::spawn_blocking(load_virtual_mic)
        .await
        .unwrap_or(false);
    if !loaded {
        eprintln!("[HiRes] could not load module-pipe-source; hi-res microphone disabled");
        return;
    }

    let mut capture: Option<Capture> = None;
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;

        let recorded = tokio::task::spawn_blocking(is_recorded)
            .await
            .unwrap_or(false);
        let (link, session_id, last_sdu) = {
            let s = state.lock().unwrap();
            (
                s.connected && s.session_fd.is_some(),
                s.session_id,
                s.mic_last_sdu,
            )
        };

        if let Some(c) = &capture {
            let stalled = last_sdu.is_some_and(|t| t.elapsed() > STALL_TIMEOUT);
            if !recorded || !link || c.session_id != session_id || stalled {
                if stalled && recorded && link {
                    eprintln!("[HiRes] no audio for {STALL_TIMEOUT:?}, restarting");
                }
                stop(&state, capture.take().unwrap(), opts).await;
            }
        }
        if capture.is_none() && recorded && link {
            capture = start(&state, opts).await;
        }
        set_active(&state, capture.is_some());
    }
}
