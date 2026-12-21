# CamillaDSP2

Menu bar app for [CamillaDSP](https://github.com/HEnquist/camilladsp) v4: system-wide EQ through a loopback device.

System audio → BlackHole 2ch → camilladsp (preamp + PEQ) → your DAC/speakers.

## Setup
1. Install BlackHole 2ch and `camilladsp` v4.x (found in PATH, `~/.local/bin`, `/opt/homebrew/bin` or `/usr/local/bin`).
2. macOS Sound output → **BlackHole 2ch**. In Audio MIDI Setup give BlackHole and the DAC the same rate as the app (48000 default).
3. `./bundle.sh` and open `dist/CamillaDSP2.app` (or `cargo run --release`). If input meters stay at -inf, allow microphone access for the app in System Settings › Privacy › Microphone — without it capture is silent with no error.
4. Pick the output device, press **Start**.

To preserve Microphone permission across rebuilds, set `CODESIGN_IDENTITY` to a stable code-signing identity or create a code-signing certificate named `Camilla Easy Local` in Keychain Access (automatically selected).

## Menu bar
The bundled app lives in the menu bar only (`LSUIElement`, no Dock icon). The icon is amber while the EQ runs, grey when bypassed, and gets a red dot when processing is stopped, the engine reports an error, or the macOS output isn't the capture device.
Left-click opens a popover under the icon: status, a one-click switch when macOS plays to another device, a mini EQ curve, IN/OUT meters, preset pills, EQ IN/BYPASSED and MUTE (B/M keys), Start/Stop, **Full EQ ↗**, **?** (Troubleshooting) and Quit. Esc or clicking elsewhere closes it; a left-click while the full window is open turns it into the popover.
Right-click opens the native quick menu: engine status and IN/OUT peak levels, the output switch, presets, EQ Active, Mute, Start/Stop, Open EQ Window, Troubleshooting and Quit.
Closing the window, Cmd+W and Cmd+Q only hide it. **Quit** (popover or menu) saves, switches macOS output back from the loopback to the output device, fades out and stops the engine.
Start silently with `--background` or "Start hidden in menu bar" in Audio setup.

## Features
- Spawns `camilladsp -w -p 1234` and drives it over the websocket; on quit it fades out (mute ramp) and kills it.
  If an engine is already on port 1234 it attaches read-only until you press Start (Start replaces that engine's config).
  `CAMILLA_EASY_PORT=1240` uses another port. An engine left behind by a crash/SIGTERM is killed on the next launch (pidfile); one that another running CamillaDSP2 still owns is left alone and attached to.
- Device pickers, sample rate, chunksize, mute, in/out dBFS meters (RMS bar, peak segment, 2 s peak hold, numeric P/R), clip counter (click to reset; also reset whenever a config is applied), underrun counter in the header (counted from the engine log).
- No volume control: the engine stays at 0 dB and the DAC sets the level. No resampler: rate adjust handles clock drift.
- Fixed 8-band parametric EQ: low cut, low shelf, five bells, high shelf by default; each band has on/off, type (peak / shelf / HP / LP), frequency, gain and Q. Bands that are off are not sent to the engine.
- Live response curve; edits apply live (throttled to 10/s). Older settings, presets and imports are fitted into the 8 slots (extra filters are dropped).
- Edit on the graph: drag a dot (frequency/gain, turns the band on), scroll to change the selected band's Q.
- **EQ ON / BYPASSED** button (B key) for A/B; bypass keeps the preamp so loudness stays matched. M toggles mute.
- Named presets (save / overwrite / delete; `*` marks unsaved changes).
- Output device is picked automatically on first run; "Start processing when the app opens" in Audio setup (skipped when attached to someone else's engine).
- Auto preamp = minus the curve's largest boost. Filters also shift phase, so loud tracks can still clip slightly; the clip counter shows it.
- Under **Tools**: import REW "Export filter settings as text" / Equalizer APO (`Filter N: ON PK Fc … Gain … Q …`, `BW Oct`, `Preamp:`), reset, and export config → `~/Library/Application Support/camilla-easy/camilla-easy.yml`, runnable with `camilladsp <file>`.

Settings persist in `~/Library/Application Support/camilla-easy/settings.json` (written atomically); a file that fails to parse is kept as `settings.json.bad` and the app starts with defaults. If it can't be read or moved aside, the app starts with defaults and doesn't save over it. The engine log is next to it (`camilladsp.log`, the previous engine's in `camilladsp.prev.log`; `camilladsp-<port>.log` for a non-default `CAMILLA_EASY_PORT`).

Stereo only; no mixer or convolution UI — use the official [CamillaGUI](https://github.com/HEnquist/camillagui-backend) for those.

## Look
Dark only (warm graphite, amber accent), tuned for a dim room; it does not follow macOS light mode. Fonts are embedded from `assets/fonts` (Mona Sans, Mona Sans Condensed, Geist Mono; SIL OFL, licenses alongside). The app icon is drawn by `assets/icon.swift`; `assets/make-icon.sh` rebuilds `assets/AppIcon.icns`, which `bundle.sh` copies into the app.

## Tests
`cargo test` (unit) · `cargo test -- --include-ignored` (also `camilladsp -c` on a generated config, a silent SignalGenerator engine on port 12398, the real CoreAudio path BlackHole 2ch → BlackHole 16ch on 12399, and reading the macOS default output name).
