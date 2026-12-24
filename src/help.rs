//! In-app quick-fix guide. Plain ASCII only: the embedded fonts have no CJK or emoji glyphs.

/// (heading, bullets); a bullet wrapped in backticks is a command or path, shown in monospace.
pub const SECTIONS: &[(&str, &[&str])] = &[
    (
        "Need sound right now",
        &[
            "Click Stop (or Quit CamillaTap). The process tap is removed at once and macOS plays straight to your output again.",
        ],
    ),
    (
        "Audio Capture permission",
        &[
            "CamillaTap hears system audio through a Core Audio Process Tap (macOS 14.2+); no BlackHole or loopback driver is needed.",
            "Start stays disabled until the permission is granted. Click 'Grant Audio Capture...' and allow it in the prompt.",
            "Denied earlier: turn on CamillaTap in System Settings > Privacy & Security > Screen & System Audio Recording > System Audio Recording Only, then click Recheck.",
        ],
    ),
    (
        "No sound / Mac is silent",
        &[
            "Check Mute in the menu bar (M key).",
            "Pick your speakers or DAC as Output. CamillaTap also makes it the macOS default output.",
            "An amber hint about a virtual output (e.g. BlackHole 2ch) means macOS plays into a device nobody hears: pick a real output.",
            "Red error 'Couldn't exclude camilladsp from process tap': processing stopped so it can't feed back into itself. Click Stop, then Start.",
        ],
    ),
    (
        "Calls (FaceTime, Zoom, Discord, Teams, Slack, WhatsApp, Telegram, KakaoTalk)",
        &[
            "With 'Exclude call apps' on (Settings), call audio skips the EQ and plays directly, so echo cancellation keeps working.",
            "A call app opened while the EQ runs is picked up within about 2 s. Everything else that app plays skips the EQ too.",
        ],
    ),
    (
        "Sample rate / changing the DAC",
        &[
            "With 'Follow macOS default output' on, Output and Sample rate track the macOS default output within 2 s.",
            "After 'Device sample rate changed', set the rate you want in Audio MIDI Setup, click Stop, then Start.",
        ],
    ),
    (
        "Clicks, dropouts, rising underruns or drifting Hz",
        &[
            "Under heavy load, raise Settings > Buffer (chunksize) from 128 to 256 or 512.",
            "Check the engine log (previous run: camilladsp.prev.log):",
            "`~/Library/Application Support/camilla-tap/camilladsp.log`",
        ],
    ),
    (
        "USB DAC unplugged / Mac woke from sleep",
        &[
            "After you press Start, auto-recovery retries every 2 s.",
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
            "`~/Library/Application Support/camilla-tap/`",
        ],
    ),
    (
        "Volume and quitting",
        &[
            "The engine stays at 0 dB; set loudness with the DAC knob or the macOS volume of your output.",
            "Closing the window (X, Cmd+W, Cmd+Q) only hides it to the menu bar.",
            "To really exit use 'Quit CamillaTap' in the menu bar. It removes the tap, so system audio plays directly again.",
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
