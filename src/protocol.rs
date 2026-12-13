use crate::state::{AirPodsState, BatteryInfo};

/// Apple Accessory Protocol (AAP) Constants
pub const HANDSHAKE: &[u8] = &[
    0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Enables Apple-gated features (adaptive transparency, conversational
/// awareness). Sent once after the handshake.
pub const ENABLE_FEATURES: &[u8] = &[
    0x04, 0x00, 0x04, 0x00, 0x4d, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

pub const REQUEST_NOTIF: &[u8] = &[
    0x04, 0x00, 0x04, 0x00, 0x0f, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff,
];

const BATT_PREFIX: &[u8] = &[0x04, 0x00, 0x04, 0x00, 0x04, 0x00];

pub const MODE_OFF: u8 = 0x01;
pub const MODE_ANC: u8 = 0x02;
pub const MODE_TRANSPARENCY: u8 = 0x03;
pub const MODE_ADAPTIVE: u8 = 0x04;

pub fn mode_name(mode: u8) -> Option<&'static str> {
    match mode {
        MODE_OFF => Some("Off"),
        MODE_ANC => Some("Noise Cancellation"),
        MODE_TRANSPARENCY => Some("Transparency"),
        MODE_ADAPTIVE => Some("Adaptive"),
        _ => None,
    }
}

/// `04 00 04 00 09 00 0D [mode] 00 00 00` — 11 bytes, no sequence number.
pub fn build_noise_control(mode: u8) -> Vec<u8> {
    vec![
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0d, mode, 0x00, 0x00, 0x00,
    ]
}

/// `04 00 04 00 09 00 1A [mask] 00 00 00` — which listening modes are
/// allowed at all: Off `01`, ANC `02`, Transparency `04`, Adaptive `08`.
/// A mode outside the mask is refused, so Adaptive needs `0x0F`.
pub fn build_mode_configs(mask: u8) -> Vec<u8> {
    vec![
        0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x1a, mask, 0x00, 0x00, 0x00,
    ]
}

/// `04 00 04 00 09 00 1B [01|02] 00 00 00` — ANC from a single bud. The
/// firmware disables the stem's ANC while only one bud is out unless this is
/// set.
pub fn build_one_bud_anc(enable: bool) -> Vec<u8> {
    vec![
        0x04,
        0x00,
        0x04,
        0x00,
        0x09,
        0x00,
        0x1b,
        if enable { 0x01 } else { 0x02 },
        0x00,
        0x00,
        0x00,
    ]
}

/// `04 00 04 00 09 00 34 [01|02] 00 00 00` — "Allow Off Option for
/// Listening Mode". Recent firmware refuses `0x0D 01` unless Off is allowed.
pub fn build_allow_off(allow: bool) -> Vec<u8> {
    vec![
        0x04,
        0x00,
        0x04,
        0x00,
        0x09,
        0x00,
        0x34,
        if allow { 0x01 } else { 0x02 },
        0x00,
        0x00,
        0x00,
    ]
}

/// Hi-res microphone stream control (AACP message type 0x58). Apple devices
/// get the AirPods microphone this way, as AAC-ELD, while A2DP keeps playing;
/// the byte sequences were worked out by the LibrePods project.
pub const MIC_START: &[u8] = &[
    0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x01, 0x82, 0x00, 0x00, 0x00,
    0x04, 0x96, 0x00,
];
pub const MIC_STOP: &[u8] = &[
    0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01,
];

/// A 0x58 SDU carrying microphone audio (subtype 0x0001), as opposed to the
/// control packets everything else in this module parses.
pub fn is_mic_audio(data: &[u8]) -> bool {
    data.len() >= 8
        && data[0] == 0x04
        && data[2] == 0x04
        && data[4] == 0x58
        && data[5] == 0x00
        && data[6] == 0x01
        && data[7] == 0x00
}

/// `04 00 04 00 09 00 28 [01|02] 00 00 00` — conversation awareness. It
/// ducks playback whenever the wearer talks, which is all the time while the
/// microphone is in use, so it is paused during a capture.
pub fn build_conversation_detect(enable: bool) -> Vec<u8> {
    vec![
        0x04,
        0x00,
        0x04,
        0x00,
        0x09,
        0x00,
        0x28,
        if enable { 0x01 } else { 0x02 },
        0x00,
        0x00,
        0x00,
    ]
}

pub fn send(fd: i32, packet: &[u8]) -> bool {
    let n = unsafe { libc::send(fd, packet.as_ptr() as _, packet.len(), 0) };
    n == packet.len() as isize
}

pub fn parse_data(data: &[u8], s: &mut AirPodsState) -> bool {
    let mut changed = false;

    if let Some(idx) = data
        .windows(BATT_PREFIX.len())
        .position(|w| w == BATT_PREFIX)
    {
        if let Some(sub) = data.get(idx..) {
            if sub.len() >= 7 {
                let count = sub[6];
                let mut pos = 7;
                for _ in 0..count {
                    if pos + 4 >= sub.len() {
                        break;
                    }
                    let (bt, raw, st) = (sub[pos], sub[pos + 2], sub[pos + 3]);

                    let info = BatteryInfo {
                        level: if raw > 100 { None } else { Some(raw) },
                        charging: (st & 0x01) != 0,
                    };

                    match bt {
                        0x01 | 0x04 => {
                            if s.left.level != info.level || s.left.charging != info.charging {
                                s.left = info;
                                changed = true;
                            }
                        }
                        0x02 => {
                            if s.right.level != info.level || s.right.charging != info.charging {
                                s.right = info;
                                changed = true;
                            }
                        }
                        0x08 => {
                            if s.case.level != info.level || s.case.charging != info.charging {
                                s.case = info;
                                changed = true;
                            }
                        }
                        _ => {}
                    }
                    pos += 5;
                }
            }
        }
    }

    // Noise control report: `04 00 04 00 09 00 0D <mode> 00 00 00`.
    // Opcode 0x09 also carries other settings, so the 0x0D sub-command must
    // be checked as well.
    if data.len() >= 11 {
        for i in 0..=data.len() - 11 {
            if data[i..i + 4] != [0x04, 0x00, 0x04, 0x00]
                || data[i + 4] != 0x09
                || (data[i + 6] != 0x0d && data[i + 6] != 0x28)
            {
                continue;
            }
            if data[i + 6] == 0x28 {
                s.conversation_detect = match data[i + 7] {
                    0x01 => Some(true),
                    0x02 => Some(false),
                    _ => s.conversation_detect,
                };
                continue;
            }
            if let Some(name) = mode_name(data[i + 7]) {
                if s.anc_mode.as_deref() != Some(name) {
                    s.anc_mode = Some(name.to_string());
                    changed = true;
                }
            }
        }
    }

    changed
}
