# airpods-bridge

A lightweight Rust utility that streams AirPods battery levels and ANC status as JSON. Primarily built for custom status bars or local automation scripts.

it only test on airpods pro 2 (lightning)

## Features
* **Automatic Discovery**: Automatically scans for paired AirPods if no MAC address is provided.
* **JSON Output**: Provides real-time status including Left/Right/Case battery levels and the current Noise Control mode.

## ANC / Transparency Control
* **Noise Control**: A Unix Socket listener at `/tmp/airpods.sock` switches modes externally using the AAP packet `04 00 04 00 09 00 0D <mode> 00 00 00`.

## Support
* **Operating System**: Linux only (Arch, Ubuntu, Fedora, etc.)
* **Bluetooth Stack**: BlueZ 5.x

## Usage

Build and run the binary:
```bash
cargo build --release
./target/release/airpods-bridge
```

To target with MAC address 
```bash
./target/release/airpods-bridge AA:BB:CC:DD:EE:FF
```

To target with raw
```bash
./target/release/airpods-bridge --debug
```

## Running as a user service

`systemd/airpods-bridge.service` runs the bridge for the current graphical
session and restarts it if it dies:

```bash
cargo build --release
install -Dm755 target/release/airpods-bridge ~/.local/bin/airpods-bridge
mkdir -p ~/.config/systemd/user
cp systemd/airpods-bridge.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now airpods-bridge.service
```

Logs and the raw packet trace (`--debug`) are available with
`journalctl --user -u airpods-bridge -f`. Only one process may own the AAP
profile at a time, so stop any other AirPods tool before starting the unit.

JSON Format
```json
{
  "device_name": "AirPods Pro",
  "model_name": "AirPods Pro (Gen 2)",
  "anc_mode": "Noise Cancellation",
  "connected": true,
  "left": { "level": 90, "charging": false },
  "right": { "level": 90, "charging": false },
  "case": { "level": 100, "charging": true }
}
```

## VFS Interface (Sys-like)

In addition to JSON streaming, `airpods-bridge` creates a structured directory at `/tmp/airpods_bridge/` for easy access via standard shell commands:

```bash
# Get left earbud battery
cat /tmp/airpods_bridge/left_capacity

# Check current ANC mode
cat /tmp/airpods_bridge/anc_mode
```

Available nodes: `connected`, `device_name`, `model_name`, `anc_mode`,
`left_capacity`, `left_status`, `right_capacity`, `right_status`,
`case_capacity`.

Files are only rewritten when a value actually changes, and each write is
atomic (temp file + rename), so polling readers never see a half-written node.
The AirPods push state changes on their own schedule (and the bridge re-asks
every 3 s), so expect battery levels to trail reality by a second or so; a bar
that polls the files adds its own interval on top.

## Switching Noise Control Modes

Once the bridge is running, send a command to the socket using nc:

```bash
# Cycle Noise Cancellation -> Transparency -> Off -> Noise Cancellation
echo "cycle" | nc -U /tmp/airpods.sock

# Flip between Noise Cancellation and Transparency
echo "toggle" | nc -U /tmp/airpods.sock

# Explicit modes
echo "anc"          | nc -U /tmp/airpods.sock   # Noise Cancellation
echo "transparency" | nc -U /tmp/airpods.sock
echo "off"          | nc -U /tmp/airpods.sock
echo "adaptive"     | nc -U /tmp/airpods.sock
```

`off` requires the AirPods' "Allow Off Option for Listening Mode" setting; the bridge sends that prerequisite packet automatically right before the mode command. Mode changes require an active AAP control link, which the bridge brings up on its own and retries with backoff if the AirPods are asleep or out of range.


## Hi-res microphone (experimental)

Over standard Bluetooth the AirPods microphone is only reachable through HFP,
which drops playback to call quality. Apple devices instead receive the
microphone as AAC-ELD over the AAP link (message `0x58`) while A2DP keeps
playing. The bridge does the same and exposes it as a PipeWire input named
**AirPods_HiRes_Mic** (64 kHz mono). Protocol details come from the
[LibrePods](https://github.com/librepods-org/librepods/pull/655) project.

* Select `AirPods_HiRes_Mic` as the microphone in your app; the stream only
  runs while something records from it (`/tmp/airpods_bridge/hires_mic`
  reads `active`).
* Do **not** select the AirPods themselves as an input anywhere: that switches
  the card to HFP, and the AirPods then send no hi-res audio.
* Needs `libavcodec` (FFmpeg) and `pactl`; building needs `clang` for the
  FFmpeg bindings.
* Flags: `--no-hires-mic`, `--no-agc` (raw level, no gain control),
  `--no-a2dp-reset` (skip the card profile off/on bounce done when the stream
  starts and stops; playing MPRIS players are resumed after the bounce).
