use serde::Serialize;
use std::sync::{Arc, Mutex};

pub type SharedState = Arc<Mutex<AirPodsState>>;

#[derive(Serialize, Clone, Debug)]
pub struct BatteryInfo {
    pub level: Option<u8>,
    pub charging: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct AirPodsState {
    pub device_name: String,
    pub model_name: String,
    pub anc_mode: Option<String>,
    pub connected: bool,
    pub left: BatteryInfo,
    pub right: BatteryInfo,
    pub case: BatteryInfo,
    #[serde(skip)]
    pub session_fd: Option<i32>,
    /// Bumped for every new L2CAP connection. An older session whose read
    /// loop ends must not clobber the state of the newer one (the AirPods
    /// open a fresh connection when the last bud goes back or comes out).
    #[serde(skip)]
    pub session_id: u64,
    #[serde(skip)]
    pub last_hash: String,
    #[serde(skip)]
    pub debug_mode: bool,
    /// PulseAudio card name of the connected pair (`bluez_card.AA_BB_...`).
    #[serde(skip)]
    pub card: Option<String>,
    /// Conversation awareness as last reported by the AirPods.
    #[serde(skip)]
    pub conversation_detect: Option<bool>,
    /// While a hi-res capture runs, the receive loop hands 0x58 audio SDUs
    /// to the decoder through this.
    #[serde(skip)]
    pub mic_tx: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
    #[serde(skip)]
    pub mic_last_sdu: Option<std::time::Instant>,
    /// Whether the hi-res microphone stream is running.
    #[serde(skip)]
    pub mic_active: bool,
}

impl Default for AirPodsState {
    fn default() -> Self {
        Self {
            device_name: "AirPods".into(),
            model_name: "Unknown".into(),
            anc_mode: None,
            connected: false,
            left: BatteryInfo {
                level: None,
                charging: false,
            },
            right: BatteryInfo {
                level: None,
                charging: false,
            },
            case: BatteryInfo {
                level: None,
                charging: false,
            },
            debug_mode: false,
            session_fd: None,
            session_id: 0,
            last_hash: String::new(),
            card: None,
            conversation_detect: None,
            mic_tx: None,
            mic_last_sdu: None,
            mic_active: false,
        }
    }
}

impl AirPodsState {
    pub fn print_json(&mut self) {
        let current = serde_json::to_string(self).unwrap_or_default();
        if self.last_hash != current {
            println!("{}", current);
            self.last_hash = current;
        }
    }
}
