mod bluetooth;
mod hires_mic;
mod protocol;
mod socket;
mod state;

use crate::bluetooth::*;
use crate::state::AirPodsState;
use anyhow::{Result, anyhow};
use clap::Parser;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::time::{self, Duration};
use zbus::connection::Builder;
use zbus::zvariant::{ObjectPath, Value};

const PROFILE_DBUS_PATH: &str = "/com/airpods/profile";
const SYSFS_BASE_PATH: &str = "/tmp/airpods_bridge";
const CONNECT_RETRY_MIN: Duration = Duration::from_secs(2);
const CONNECT_RETRY_MAX: Duration = Duration::from_secs(30);

pub(crate) fn update_sysfs(s: &AirPodsState) -> std::io::Result<()> {
    let base = Path::new(SYSFS_BASE_PATH);
    if !base.exists() {
        fs::create_dir_all(base)?;
    }

    let metrics = vec![
        ("connected", s.connected.to_string()),
        ("model_name", s.model_name.clone()),
        ("device_name", s.device_name.clone()),
        (
            "anc_mode",
            s.anc_mode.clone().unwrap_or_else(|| "N/A".to_string()),
        ),
        (
            "left_capacity",
            s.left
                .level
                .map(|l| l.to_string())
                .unwrap_or_else(|| "0".to_string()),
        ),
        (
            "left_status",
            if s.left.charging {
                "Charging"
            } else {
                "Discharging"
            }
            .to_string(),
        ),
        (
            "right_capacity",
            s.right
                .level
                .map(|l| l.to_string())
                .unwrap_or_else(|| "0".to_string()),
        ),
        (
            "right_status",
            if s.right.charging {
                "Charging"
            } else {
                "Discharging"
            }
            .to_string(),
        ),
        (
            "hires_mic",
            if s.mic_active { "active" } else { "idle" }.to_string(),
        ),
        (
            "case_capacity",
            s.case
                .level
                .map(|l| l.to_string())
                .unwrap_or_else(|| "0".to_string()),
        ),
    ];

    for (name, content) in metrics {
        let path = base.join(name);
        // Only touch a file when its value actually changed: consumers watch
        // these paths, and rewriting identical bytes every tick wakes them
        // for nothing.
        if fs::read_to_string(&path).ok().as_deref() == Some(content.as_str()) {
            continue;
        }
        // Write next to the target and rename over it: a reader that polls
        // these paths would otherwise be able to catch the file between
        // truncate and write and see it empty.
        let tmp = base.join(format!(".{name}.tmp"));
        fs::write(&tmp, content.as_bytes())?;
        fs::rename(&tmp, &path)?;
    }
    Ok(())
}

fn identify_model(alias: &str, modalias: &str) -> String {
    if modalias.contains("v004Cp") {
        if modalias.contains("p200E") {
            return "AirPods Pro (Gen 1)".into();
        }
        if modalias.contains("p2014") {
            return "AirPods Pro (Gen 2)".into();
        }
        if modalias.contains("p200F") {
            return "AirPods Max".into();
        }
        if modalias.contains("p2013") {
            return "AirPods (Gen 3)".into();
        }
    }
    alias.into()
}

async fn find_airpods(conn: &zbus::Connection) -> Result<(String, String, String)> {
    let om = ObjectManagerProxy::new(conn).await?;
    let objects = om.get_managed_objects().await?;
    for (path, interfaces) in objects {
        if interfaces.contains_key("org.bluez.Device1") {
            let dev = DeviceProxy::builder(conn)
                .path(path.clone())?
                .build()
                .await?;
            let mut alias = dev.alias().await.unwrap_or_default();
            if alias == "AirPods" && dev.connected().await.unwrap_or(false) {
                time::sleep(Duration::from_millis(500)).await;
                alias = dev.alias().await.unwrap_or(alias);
            }
            if alias.to_lowercase().contains("airpods") {
                let mod_str = dev.modalias().await.unwrap_or_default();
                let model = identify_model(&alias, &mod_str);
                return Ok((path.to_string(), alias, model));
            }
        }
    }
    Err(anyhow!("No AirPods found"))
}

#[derive(Parser, Debug)]
#[command(author, version, about = "AirPods Bridge for Linux")]
struct Args {
    #[arg(short, long)]
    debug: bool,
    /// Do not offer the AirPods_HiRes_Mic virtual microphone.
    #[arg(long)]
    no_hires_mic: bool,
    /// Pass the hi-res microphone through without automatic gain control.
    #[arg(long)]
    no_agc: bool,
    /// Do not bounce the A2DP card profile when the microphone starts/stops.
    #[arg(long)]
    no_a2dp_reset: bool,
    device_mac: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let conn = Builder::system()?.build().await?;
    let rt_handle = tokio::runtime::Handle::current();

    let state = Arc::new(Mutex::new(AirPodsState {
        debug_mode: args.debug,
        ..AirPodsState::default()
    }));

    conn.object_server()
        .at(
            PROFILE_DBUS_PATH,
            Profile {
                state: state.clone(),
                rt_handle,
            },
        )
        .await?;

    let pm = ProfileManagerProxy::new(&conn).await?;
    let mut opts = HashMap::new();
    opts.insert("Role", Value::from("client"));
    opts.insert("PSM", Value::from(25u16));

    let _ = pm
        .unregister_profile(ObjectPath::try_from(PROFILE_DBUS_PATH)?)
        .await;
    pm.register_profile(ObjectPath::try_from(PROFILE_DBUS_PATH)?, AIRPODS_UUID, opts)
        .await
        .map_err(|e| {
            anyhow!(
                "Could not register the AirPods AAP profile: {e}. \
                 BlueZ allows only one owner per UUID, so another instance of \
                 airpods-bridge (or another AirPods tool such as LibrePods) is \
                 probably still running. Stop it and try again."
            )
        })?;

    // Bind the control socket only once the profile is ours: a second
    // instance that loses the registration above must exit without touching
    // the socket of the instance that is actually running.
    let listener = socket::bind()?;
    let s_socket = state.clone();
    tokio::spawn(async move { socket::start_listener(listener, s_socket).await });

    if !args.no_hires_mic {
        let opts = hires_mic::Options {
            agc: !args.no_agc,
            a2dp_reset: !args.no_a2dp_reset,
        };
        tokio::spawn(hires_mic::run(state.clone(), opts));
    }

    // Leave no dead virtual microphone behind when stopped.
    tokio::spawn(async {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        let _ = tokio::task::spawn_blocking(hires_mic::unload_virtual_mic).await;
        let _ = std::fs::remove_file(socket::SOCKET_PATH);
        std::process::exit(0);
    });

    // The AirPods only come up when something asks BlueZ to connect them.
    // Without this the bridge sits idle until some other tool does it, and a
    // pair woken out of the case never reaches the bar. A failed attempt backs
    // off so a pair that is asleep or out of range is not hammered on DBus.
    let mut retry = CONNECT_RETRY_MIN;
    let mut next_connect = time::Instant::now();

    loop {
        {
            let s = state.lock().unwrap();
            let _ = update_sysfs(&s);
            if args.debug {
                println!("Sysfs updated: {}", s.device_name);
            }
        }

        let is_connected = { state.lock().unwrap().connected };
        if is_connected {
            retry = CONNECT_RETRY_MIN;
            next_connect = time::Instant::now();
        } else if time::Instant::now() >= next_connect {
            if let Ok((path, alias, model)) = find_airpods(&conn).await {
                if let Ok(dev) = DeviceProxy::builder(&conn)
                    .path(ObjectPath::try_from(path)?)?
                    .build()
                    .await
                {
                    {
                        let mut s = state.lock().unwrap();
                        s.device_name = alias;
                        s.model_name = model;
                    }
                    if dev.connected().await.unwrap_or(false) {
                        // the link is up but the AAP profile is not: ask again
                        let _ = dev.connect_profile(AIRPODS_UUID).await;
                    } else if let Err(e) = dev.connect().await {
                        if args.debug {
                            eprintln!("Could not connect the AirPods: {e}");
                        }
                        // BlueZ answers InProgress while its own page attempt
                        // is still running (about ten seconds), so wait it out
                        // instead of stacking attempts on top of it
                        retry = (retry * 2)
                            .max(Duration::from_secs(10))
                            .min(CONNECT_RETRY_MAX);
                    }
                }
            }
            next_connect = time::Instant::now() + retry;
        }
        // while the link is up the loop only mirrors state into the files;
        // poll it quickly so the bar stays live. Reconnecting is DBus-heavy,
        // so back off while nothing is connected.
        time::sleep(if is_connected {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        })
        .await;
    }
}
