//! In-app quick-fix guide. Plain ASCII only: the embedded fonts have no CJK or emoji glyphs.

/// (heading, bullets); a bullet wrapped in backticks is a command or path, shown in monospace.
pub const SECTIONS: &[(&str, &[&str])] = &[
    (
        "Need sound right now",
        &[
            "Switch macOS Sound output directly to your DAC (BOOM). This bypasses the EQ immediately.",
        ],
    ),
    (
        "No sound / Mac is silent",
        &[
            "Red dot on the menu bar icon: click 'Switch macOS output to BlackHole 2ch'.",
            "Check Mute in the menu bar (M key).",
            "Keep macOS volume on BlackHole 2ch at 100% and control loudness with the DAC knob. Lower the DAC knob before raising macOS volume.",
            "IN meter stuck at -inf while Running: allow Microphone access in System Settings > Privacy & Security > Microphone, or run this and reopen the app:",
            "`tccutil reset Microphone dev.local.camilladsp2`",
        ],
    ),
    (
        "Ableton Live has no sound or skips the EQ",
        &[
            "Settings > Audio: Input/Output = Ableton BOOM + BlackHole, Sample Rate = 48000, Buffer Size = 128.",
            "Output Config: disable 1/2, enable 5/6 only.",
            "On older projects, route Main Out and Cue Out to 5/6.",
        ],
    ),
    (
        "Sample rate mismatch / 'Device sample rate changed'",
        &[
            "Open Audio MIDI Setup and set BOOM, BlackHole 2ch and Ableton BOOM + BlackHole all to 48.0 kHz.",
            "Then click START.",
        ],
    ),
    (
        "Clicks, dropouts, rising underruns or drifting Hz",
        &[
            "Make sure the Ableton Buffer Size is 128 (not 512).",
            "Under heavy DAW load, raise Audio setup > Buffer (chunksize) from 128 to 256.",
            "Check the engine log (previous run: camilladsp.prev.log):",
            "`~/Library/Application Support/camilla-easy/camilladsp.log`",
        ],
    ),
    (
        "USB DAC unplugged / Mac woke from sleep",
        &[
            "After you press START, auto-recovery retries every 2 s.",
            "Still silent after 5 s: click Stop Processing, then Start Processing in the menu bar.",
        ],
    ),
    (
        "Clipped samples (red counter)",
        &[
            "Turn off Auto preamp and lower the manual preamp by 1-2 dB.",
            "Click the red clip counter to reset it.",
        ],
    ),
    (
        "Settings file error ('Not saving: ...')",
        &[
            "A corrupt settings.json is backed up to settings.json.bad (then .bad.1, .bad.2, ...).",
            "Fix the permissions or the JSON in this folder, then relaunch:",
            "`~/Library/Application Support/camilla-easy/`",
        ],
    ),
    (
        "Volume and quitting",
        &[
            "Keep macOS BlackHole 2ch at 100% and set volume with the DAC knob. F11/F12 also scale BlackHole 2ch, including Ableton.",
            "Closing the window (X, Cmd+W, Cmd+Q) only hides it to the menu bar.",
            "To really exit use 'Quit CamillaDSP2' in the menu bar. It switches macOS output back to your DAC.",
        ],
    ),
];

/// The command or path inside a backtick-wrapped bullet.
pub fn code(line: &str) -> Option<&str> {
    line.strip_prefix('`')?.strip_suffix('`')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_are_complete_and_ascii() {
        for (title, lines) in SECTIONS {
            assert!(!title.is_empty() && !lines.is_empty(), "{title}");
            // ASCII rules out Hangul/CJK and emoji, which would render as tofu boxes
            assert!(title.is_ascii(), "{title}");
            for line in *lines {
                assert!(!line.is_empty() && line.is_ascii(), "{line}");
            }
        }
        assert_eq!(code("`a b`"), Some("a b"));
        assert_eq!(code("plain"), None);
    }
}
