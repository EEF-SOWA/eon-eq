# EON EQ

Menu bar app for system-wide parametric EQ on macOS 14.2+ through a Core Audio Process Tap. No BlackHole or other loopback driver needed. An optional driver of its own lowers the latency.

System audio → process tap or EON EQ.driver → preamp + 8-band PEQ + lookahead peak limiter (in the app's own audio callback) → your DAC/speakers.

The DSP was checked against [CamillaDSP](https://github.com/HEnquist/camilladsp) v5 (sample-accurate, difference below -150 dB with the limiter idle).

## Setup
1. `./bundle.sh` and open `dist/EON EQ.app`.
2. Click **Grant Audio Capture…** and allow it. Start stays disabled until it's granted. If you denied it, turn on EON EQ in System Settings › Privacy & Security › Screen & System Audio Recording › System Audio Recording Only and click **Recheck**.
3. Optional, for low latency: `driver/build.sh`, then `driver/install.sh` (administrator password; restarts the Mac's audio for a moment; `-u` removes it) and allow the Microphone permission.
4. Pick the output device (it also becomes the macOS output), press **Start**.

`bundle.sh` signs with a code-signing certificate named `Camilla Easy Local` when there is exactly one (or `CODESIGN_IDENTITY`), so the permission survives rebuilds. Without it the app is signed ad hoc and macOS may ask again after each build.
`driver/build.sh` signs with `Camilla Easy Local` too (or `CODESIGN_IDENTITY`).

## How it works
There are two ways for the sound to get in.
- **Process tap** (works out of the box): adds about 54 ms at a buffer of 128. Start creates a tap on the chosen output that mutes what plays there at the source while it's read. It processes the output's first stream; channels 3 and up pass without EQ.
- **Low latency** (in Settings, default on): adds about 12 ms at 128. It needs EON EQ.driver, a virtual output that macOS plays into and the app reads directly, without the tap. macOS then shows `EON EQ` as the output; its volume and mute are those of the real one. The device exists only while the app plays, so quitting or a crash gives the real output back. An app set to a particular output (often a DAW) skips the EQ. While a call app uses the microphone, the app switches to the tap to exclude call apps (see below), and back about 6 s after the call. The loopback input (`dev.local.eoneq.loopback`) is hidden from device pickers, but CoreAudio shares a single HAL input buffer across clients (and does not enforce Hog Mode on input streams), so while low latency is active another local app with Microphone permission that targets its UID directly can read system audio without System Audio Recording permission. If the driver isn't there or fails, the app uses the tap and tries the driver again later.

- **Stop** and **Quit** let go of the tap or the driver's devices, so audio plays straight to the output again.
- Call apps (FaceTime, Zoom, Discord, Teams, Slack, WhatsApp, Telegram, KakaoTalk and their helper processes) are excluded by default with the process tap, so calls and anything else those apps play skip the EQ. With low latency on, that takes effect while one of them uses the microphone: the app then switches to the tap, which needs the System Audio Recording permission. Outside calls, or without that permission, they go through the EQ. One opened while the EQ runs is picked up within about 2 s.
- **Undo** and **Redo** (Cmd+Z, Shift+Cmd+Z) cover EQ and preamp edits and preset loads, up to 100 steps until you quit. **More › Copy as EqAPO** puts the EQ on the clipboard as Equalizer APO text, which **Import** reads back.
- The **Limiter** checkbox under Preamp (default on) turns peaks down before they clip; off, anything above 0 dB distorts.
- **Analyzer** draws the live spectrum behind the response curve in the full window: the filled area is the sound before the EQ (fed by the engine itself), the line is that plus the EQ and preamp. It is tilted 4.5 dB/octave so music reads flat, on its own 90 dB scale.
- With **Follow macOS default output** (default on) the output and sample rate track the macOS default output every 2 s.
- A sample rate change of the output is followed automatically.

## Menu bar
The app lives in the menu bar only (`LSUIElement`). Three small bars next to the icon show the whole Mac's CPU and memory use and the EQ's DSP load (red from about 90%); the tooltip and the native menu have the numbers, and the menu also lists what EON EQ uses itself. The icon is amber while the EQ runs, grey when bypassed, and gets a red dot when Audio Capture isn't granted, processing is stopped, or the engine reports an error.
Left-click opens a popover (status, EQ on/Bypassed and Mute, presets, mini EQ curve, meters, CPU/RAM/DSP gauges, output picker, Start/Stop, Full EQ, Troubleshooting, Quit). Right-click opens the native menu. Closing the window, Cmd+W and Cmd+Q only hide it. If the notch hides the icon, Cmd-drag it to the right. Start silently with `--background` or "Start hidden in menu bar".

## Files
Only one EON EQ runs at a time: a second one says so and exits. Quit the first from the menu bar to switch to another copy.

Files live in `~/Library/Application Support/eon-eq/`: `settings.json` and `tap.lock` (locked by the running EON EQ, so a second one can't start). `camilladsp`, `camilladsp*.log`, `camilladsp.pid` and `camillatap.yml` left by an old install can be deleted.

## Tests
`cargo test` runs the app's unit tests. `cargo test` in `driver/` runs the driver's, and `driver/build.sh` runs them too. The ignored tests touch real CoreAudio devices; run them by hand only, with EON EQ quit. Some need Audio Capture permission for the terminal that runs them.
