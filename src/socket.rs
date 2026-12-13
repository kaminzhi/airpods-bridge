pub const SOCKET_PATH: &str = "/tmp/airpods.sock";

use crate::protocol::{self, MODE_ADAPTIVE, MODE_ANC, MODE_OFF, MODE_TRANSPARENCY};
use crate::state::SharedState;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixListener;

/// Bind the control socket, replacing a stale one left by a dead process but
/// never one that another live instance is still listening on.
pub fn bind() -> anyhow::Result<UnixListener> {
    if std::os::unix::net::UnixStream::connect(SOCKET_PATH).is_ok() {
        anyhow::bail!("{SOCKET_PATH} is already served by another running airpods-bridge");
    }
    let _ = std::fs::remove_file(SOCKET_PATH);
    Ok(UnixListener::bind(SOCKET_PATH)?)
}

pub async fn start_listener(listener: UnixListener, state: SharedState) {
    loop {
        if let Ok((mut stream, _)) = listener.accept().await {
            let st = state.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                if let Ok(_) = reader.read_line(&mut line).await {
                    handle_command(line.trim(), st).await;
                }
            });
        }
    }
}

fn send(fd: i32, packet: &[u8]) {
    protocol::send(fd, packet);
}

async fn handle_command(cmd: &str, state: SharedState) {
    let (fd, current, both_ears) = {
        let s = state.lock().unwrap();
        (
            s.session_fd,
            s.anc_mode.clone(),
            s.left.level.is_some() && s.right.level.is_some(),
        )
    };

    let Some(fd) = fd else {
        eprintln!("[Info] No active AAP session; is the AirPods control link up?");
        return;
    };

    let target = match cmd {
        "anc" | "noise" | "noise-cancellation" => MODE_ANC,
        "transparency" | "transparent" => MODE_TRANSPARENCY,
        "adaptive" => MODE_ADAPTIVE,
        "off" => MODE_OFF,
        // Flip between the two modes most people bind to a key.
        "toggle" => match current.as_deref() {
            Some("Transparency") => MODE_ANC,
            _ => MODE_TRANSPARENCY,
        },
        "cycle" => match current.as_deref() {
            Some("Noise Cancellation") => MODE_TRANSPARENCY,
            Some("Transparency") => MODE_OFF,
            _ => MODE_ANC,
        },
        other => {
            eprintln!("[Info] Unknown command: {other}");
            return;
        }
    };

    // Firmware refuses Off unless it has been allowed for the listening-mode
    // cycle, and it refuses Adaptive unless the mode mask includes it.
    if target == MODE_OFF {
        send(fd, &protocol::build_allow_off(true));
    }
    if target == MODE_ADAPTIVE {
        send(fd, &protocol::build_mode_configs(0x0f));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // A single bud has ANC disabled until the firmware is told otherwise.
    if target == MODE_ANC && !both_ears {
        send(fd, &protocol::build_one_bud_anc(true));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    send(fd, &protocol::build_noise_control(target));

    // The AirPods only send a generic settings-changed ACK, so update the
    // local state optimistically; a later 0x0D report confirms it. The files
    // are written here instead of waiting for the main loop so the bar does
    // not lag behind a click.
    if let Some(name) = protocol::mode_name(target) {
        let mut s = state.lock().unwrap();
        s.anc_mode = Some(name.to_string());
        let _ = crate::update_sysfs(&s);
        s.print_json();
    }
}
