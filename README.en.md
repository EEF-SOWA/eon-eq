# EON EQ

[한국어](README.md) | **English**

<p align="center"><img src="assets/screenshots/editor.png" width="860" alt="EON EQ editor: response curve over the live spectrum, eight band columns and input/output meters"></p>

## Download

**[Get the latest release](https://github.com/EEF-SOWA/eon-eq/releases/latest)**

- **macOS 14.2 or later** (Apple silicon only): download `EON-EQ-macOS.zip` and move `EON EQ.app` to `/Applications/`. There is no Windows version.
- For the one-line Terminal install and the optional low-latency driver, see [Install](#install).

The app isn't notarized by Apple, so macOS blocks the first launch: allow it in **System Settings › Privacy & Security › Open Anyway**.

A lightweight macOS 14.2+ menu bar app for system-wide 8-band parametric EQ, written in Rust. Works out of the box through macOS Core Audio Process Tap—no BlackHole or third-party loopback driver required—with an optional built-in Core Audio HAL driver (`EON EQ.driver`) for low-latency playback.

```text
System audio → Core Audio Process Tap or EON EQ.driver
             → Preamp + 8-band PEQ + 0.5 ms S-curve lookahead peak limiter
             → Your DAC / speakers
```

The DSP signal path runs directly inside the audio callback with zero heap allocations, locks, or syscalls, and is verified against [CamillaDSP](https://github.com/HEnquist/camilladsp) v5 (sample-accurate, difference below −150 dB with the limiter idle).

## Features

- **8-band parametric EQ**: Peak, Low shelf, High shelf, Low pass, and High pass filters (`10 Hz`–Nyquist, `−24` to `+12 dB`, `Q 0.1–20.0`).
- **Auto preamp & level-matched A/B bypass**: Auto preamp compensates for positive EQ gain; Bypass turns off the EQ bands while keeping the preamp active so loudness stays matched.
- **0.5 ms S-curve peak limiter**: Smooth lookahead limiting (`−0.1 dBFS` ceiling) that toggles live without dropping the audio route or leaking muted audio; when turned off, lookahead drops to 0 frames (anything above `0 dBFS` clips).
- **Real-time spectrum analyzer**: Pre-EQ (filled) and post-EQ (line) spectrum behind the response curve, tilted `4.5 dB/octave` on a `90 dB` scale.
- **Presets, EqAPO & Undo/Redo**: Save/load presets, import and copy Equalizer APO text (`More › Copy as EqAPO` / `Import`), and undo/redo up to 100 edits (`Cmd+Z`, `Shift+Cmd+Z`).
- **Automatic device & sample rate tracking**: Follows macOS default output changes (checked every 2 s), adapts automatically to hardware sample rate changes, and auto-recovers after USB DAC unplugging or sleep/wake.
- **Call app exclusion**: Automatically excludes FaceTime, Zoom, Discord, Teams, Slack, WhatsApp, Telegram, KakaoTalk, and their helper processes so echo cancellation keeps working.

## A Look Around

*Screenshots are rendered by the app's own UI code with sample settings and levels.*

### Editor

- **Header**: engine state, output sample rate, latency (low-latency mode), system CPU and RAM, and DSP load, next to **Settings**, **EQ on / Bypassed** and **Start / Stop**.
- **Graph**: drag a numbered dot to set frequency and gain; scroll over the graph to change the selected band's Q. The amber line is the EQ curve, the dashed line is the same curve with the preamp, and the thin coloured line is the selected band alone.
- **Analyzer**: the filled area is the sound before the EQ, the thin light line after it.
- **Band strip**: click a number to switch the band on or off and the small curve to pick its filter type. Drag frequency, gain or Q, or double-click to type.
- **Output section**: peak and RMS meters with a 2 s peak hold, preamp (manual or **Auto**), limiter and **Mute**. A red counter appears when samples clip.

### Menu bar graph and settings

Left-click the menu bar icon for the EQ graph under one row of controls: EQ, Mute, preset, output and **Full EQ**. Drag a dot to set frequency and gain, scroll to change Q. Right-click it for Start/Stop, Troubleshooting and Quit.

<img src="assets/screenshots/settings.png" alt="Settings window: output, sample rate, buffer, routing and startup options">

Output, sample rate and buffer size, following the macOS default output, call app exclusion, low latency and startup.

## Capture Modes & Latency

| Mode | Driver needed | Typical added latency | Notes |
|---|---|---|---|
| **Low latency** (default when installed) | `EON EQ.driver` | **~4–6 ms** at 48 kHz / 64-frame buffer, depending on the output device (the limiter adds 0.5 ms; configurable `16–4096` frames). The header shows the current value. | Virtual output with bidirectional volume/mute sync, ring headroom probing, and safe read-advance with automatic underrun fallback. |
| **Process Tap** (out of the box) | None | **~54 ms** at 128-frame buffer | Native macOS 14.2+ Core Audio Process Tap. Mutes source playback while reading stream 1 (channels 3+ pass through without EQ). |

- In **Low latency** mode, `EON EQ` appears as the macOS output device only while processing is active. Stopping, quitting, or a crash immediately restores the physical output. Apps pinned to a specific hardware output (such as a DAW) bypass the EQ.
- While a call app uses the microphone, low-latency mode switches to the Process Tap (requiring System Audio Recording permission) so call audio bypasses the EQ, and switches back about 6 s after the call ends. Call apps opened while running are picked up within ~2 s.
- If `EON EQ.driver` is not installed or fails to open, EON EQ falls back to the Process Tap automatically and retries the driver later.
- **Security note (HAL loopback)**: The driver's loopback input (`dev.local.eoneq.loopback`) is hidden from device pickers, but Core Audio shares a single HAL input buffer across clients and does not enforce Hog Mode on input streams. While low-latency mode is active, another local app with Microphone permission that targets its UID directly can read system audio without System Audio Recording permission.

## Install

Needs macOS 14.2 or later on Apple silicon (on an Intel Mac, build from source). In Terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/EEF-SOWA/eon-eq/main/install.sh | sh
```

This puts the latest release in `/Applications` and opens it. To add the low-latency driver at the same time:

```sh
curl -fsSL https://raw.githubusercontent.com/EEF-SOWA/eon-eq/main/install.sh | sh -s -- --driver
```

The driver needs an administrator password and restarts `coreaudiod`, so sound stops for 1–2 seconds in every app.

- **Update**: quit EON EQ and run the same command again.
- **Uninstall**: quit EON EQ and use `--uninstall` in place of `--driver`. It removes the app and the driver; your settings stay.
- **By hand**: download `EON-EQ-macOS.zip` from [Releases](https://github.com/EEF-SOWA/eon-eq/releases/latest) and move the app to `/Applications`. The app isn't notarized by Apple, so macOS blocks the first launch: allow it in **System Settings › Privacy & Security › Open Anyway**.

### First start

1. Click **Grant Audio Capture…** and allow it. **Start** stays disabled until then.
   - If you denied it before, enable **EON EQ** in **System Settings › Privacy & Security › Screen & System Audio Recording › System Audio Recording Only**, then click **Recheck**.
2. Choose your output device (this also sets the macOS output) and click **Start**.
3. With the driver, also allow **Microphone**. EON EQ uses it only to read its own loopback driver and never records a microphone.

### Build from source

Needs the Rust toolchain and Xcode Command Line Tools.

```sh
./bundle.sh && open "dist/EON EQ.app"
./driver/build.sh && ./driver/install.sh   # optional; ./driver/install.sh -u removes it
```

Builds are signed ad hoc, so macOS may ask for the permissions again after each rebuild. To avoid that, create a code-signing certificate in Keychain Access and name it in `CODESIGN_IDENTITY` or with `git config eoneq.codesignIdentity "<name>"`. `./release.sh` packs the release zip.

## Menu Bar & Controls

EON EQ runs as a menu bar app only (`LSUIElement`).

- **Icon state**: Amber while running, grey when bypassed, red dot when Audio Capture permission is missing, processing is stopped, or the engine reports an error.
- **Micro gauges**: Three bars next to the icon show system CPU, system memory, and EQ DSP load (turns red around 90%). Hover for numbers or right-click for EON EQ's own resource usage.
- **Left-click**: EQ/Bypass, Mute, preset, output and Full EQ over the editable EQ graph, with CPU, RAM and DSP load below. `B` toggles bypass, `M` mutes, `Esc` closes it.
- **Right-click**: Native menu with status, presets, EQ, Mute, Start/Stop, Open EQ Window, Troubleshooting and Quit.
- **Idle**: After 5 minutes without any app playing, EON EQ closes its audio devices so the Mac can go to sleep. The next sound opens them again; its first moment plays without EQ. While muted it stays open.
- **Window behavior**: Closing the window, `Cmd+W`, and `Cmd+Q` hide it to the menu bar (releasing GPU drawables). Use **Quit EON EQ** in the menu bar to exit and restore direct output.
- **Skins**: Settings › **Skin** recolours the window: Graphite (default), Slate, Pine, Plum or Mono.
- **Hidden launch**: Start silently with `--background` or enable **Start hidden in menu bar** in Settings. If the MacBook notch hides the icon, `Cmd`-drag it to the right.

## Files & Single Instance

Only one instance of EON EQ runs at a time; launching a second copy notifies you and exits.

Configuration and lock files live in:

```text
~/Library/Application Support/eon-eq/
├── settings.json   # EQ bands, presets, buffer size, and options
├── muted-outputs   # Outputs muted for the app while no route is open
└── tap.lock        # Single-instance lock file
```

If `settings.json` becomes unreadable or corrupt, it is backed up to `settings.json.bad` so presets are never silently overwritten.

## Testing

```sh
# App unit tests
cargo test

# Driver unit tests (also executed by driver/build.sh)
(cd driver && cargo test)
```

Ignored tests in the root crate touch real Core Audio devices—run them manually only while EON EQ is quit (some require Audio Capture permission for your terminal).

## License

[MIT](LICENSE)
