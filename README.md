# CamillaTap

Menu bar app for [CamillaDSP](https://github.com/HEnquist/camilladsp) v5: system-wide parametric EQ on macOS 14.2+ through a Core Audio Process Tap. No BlackHole or other loopback driver needed.

System audio → process tap (`CamillaTap Input`) → camilladsp (AsyncSinc resampler, preamp + 8-band PEQ, peak limiter) → your DAC/speakers.

## Setup
1. Install `camilladsp` v5.0.0-beta.3 into the app's data folder (Apple silicon; on Intel use `camilladsp-macos-amd64.tar.gz`). A `camilladsp` elsewhere in PATH isn't used.
   ```sh
   dir="$HOME/Library/Application Support/camilla-tap"; mkdir -p "$dir"
   curl -L https://github.com/HEnquist/camilladsp/releases/download/v5.0.0-beta.3/camilladsp-macos-aarch64.tar.gz | tar xz -C "$dir" camilladsp
   ```
2. `./bundle.sh` and open `dist/CamillaTap.app`.
3. Click **Grant Audio Capture…** and allow it. Start stays disabled until it's granted. If you denied it, turn on CamillaTap in System Settings › Privacy & Security › Screen & System Audio Recording › System Audio Recording Only and click **Recheck**.
4. Pick the output device (it also becomes the macOS output), press **Start**.

`bundle.sh` signs with a code-signing certificate named `Camilla Easy Local` when there is exactly one (or `CODESIGN_IDENTITY`), so the permission survives rebuilds. Without it the app is signed ad hoc and macOS may ask again after each build.

## How it works
- Start creates a public global tap that mutes tapped audio at the source while it's read, plus a tap-only aggregate device `CamillaTap Input` (UID `dev.local.camillatap.tap`) that camilladsp captures from.
- The tap is created with camilladsp's own process already excluded, so it never hears itself. If that fails, processing doesn't start and shows an error.
- **Built-in engine (experimental)** in Settings runs the EQ inside the app instead of in camilladsp, about 9 ms faster. It only processes what plays to the chosen output. On outputs with four channels (e.g. Apogee BOOM) camilladsp mode plays 6 dB too quiet, because macOS halves the level when it mixes the tap to stereo; the built-in engine doesn't.
- **Low latency** (built-in engine only) adds about 12 ms at a buffer of 128 instead of 54. It needs CamillaTap.driver, a virtual output that macOS plays into and the app reads directly, without the tap: `driver/build.sh`, then `driver/install.sh` (administrator password; restarts the Mac's audio for a moment; `-u` removes it) and the Microphone permission. macOS then shows `CamillaTap` as the output; its volume and mute are those of the real one. The device exists only while the app plays, so quitting or a crash gives the real output back. Call apps go through the EQ too, and an app set to a particular output (often a DAW) skips it. Without the driver the app uses the tap
- **Stop** and **Quit** destroy the tap at once, so audio plays straight to the output again.
- Call apps (FaceTime, Zoom, Discord, Teams, Slack, WhatsApp, Telegram, KakaoTalk and their helper processes) are excluded by default, so calls and anything else those apps play skip the EQ. One opened while the EQ runs is picked up within about 2 s.
- **Undo** and **Redo** (Cmd+Z, Shift+Cmd+Z) cover EQ and preamp edits and preset loads, up to 100 steps until you quit. **More › Copy as EqAPO** puts the EQ on the clipboard as Equalizer APO text, which **Import** reads back.
- The **Limiter** checkbox under Preamp (default on) turns peaks down before they clip; off, anything above 0 dB distorts.
- **Analyzer** draws the live spectrum behind the response curve in the full window: the filled area is the sound before the EQ (read from a second, non-muting tap, only while camilladsp runs and the window shows), the line is that plus the EQ and preamp. It is tilted 4.5 dB/octave so music reads flat, on its own 90 dB scale.
- With **Follow macOS default output** (default on) the output and sample rate track the macOS default output every 2 s.

## Menu bar
The app lives in the menu bar only (`LSUIElement`). Three small bars next to the icon show the whole Mac's CPU and memory use and camilladsp's DSP load (red from about 90%); the tooltip and the native menu have the numbers, and the menu also lists what CamillaTap and its camilladsp use themselves. The icon is amber while the EQ runs, grey when bypassed, and gets a red dot when Audio Capture isn't granted, processing is stopped, or the engine reports an error.
Left-click opens a popover (status, EQ on/Bypassed and Mute, presets, mini EQ curve, meters, CPU/RAM/DSP gauges, output picker, Start/Stop, Full EQ, Troubleshooting, Quit). Right-click opens the native menu. Closing the window, Cmd+W and Cmd+Q only hide it. If the notch hides the icon, Cmd-drag it to the right. Start silently with `--background` or "Start hidden in menu bar".

## Engine
Spawns `camilladsp -w -p <port>` on a free loopback port, a new one each time it starts, and drives it over the v5 websocket protocol. If it dies or stops answering, it's restarted. v5 is needed for low latency: it sizes the CoreAudio IO buffers from the Buffer setting, where v4 always runs with 512 frames. `CAMILLA_TAP_LOG` sets the log level (error/warn/info/debug/trace, default warn). An engine left behind by a crash is killed on the next launch.

Only one CamillaTap runs at a time: a second one says so and exits. Quit the first from the menu bar to switch to another copy.

Files live in `~/Library/Application Support/camilla-tap/`: the `camilladsp` binary, `settings.json`, `camilladsp.log` (previous run: `camilladsp.prev.log`), `camilladsp.pid`, `tap.lock` (locked by the running CamillaTap, so a second one can't start), and `camillatap.yml` from More › Export config.

## Tests
`cargo test` runs the unit tests. `cargo test -- --ignored camilladsp_accepts_generated_config` checks generated configs with `camilladsp -c`, and `engine_comes_back_on_a_new_port` kills and freezes a real, idle engine; neither touches audio. The other ignored tests read real CoreAudio devices or create a live tap; run them by hand only. Quit CamillaTap before running `smoke_silent_engine` or `coreaudio_config_runs`: they replace its live tap, and they need Audio Capture permission for the terminal that runs them.
