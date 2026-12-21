use clap::Args;

#[derive(Args)]
pub struct VoiceCommand {
    /// Agent name. Empty value uses the default agent.
    #[arg(long, default_value = "")]
    pub(super) name: String,
    /// Listen for speech, submit after a pause and allow interruptions during playback.
    #[arg(long)]
    pub(super) continuous: bool,
    /// Fixed recording seconds, or the turn limit in continuous mode (default 120).
    #[arg(long, default_value = "5", default_value_if("continuous", "true", "120"), value_parser = clap::value_parser!(u64).range(1..))]
    pub(super) record_secs: u64,
    /// Do not play returned speech audio artifacts.
    #[arg(long)]
    pub(super) no_playback: bool,
    /// Optional request metadata as a JSON object.
    #[arg(long)]
    pub(super) meta: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Options {
        #[command(flatten)]
        voice: VoiceCommand,
    }

    #[test]
    fn voice_modes_keep_distinct_recording_defaults() {
        let timed = Options::parse_from(["voice"]).voice;
        assert!(!timed.continuous);
        assert_eq!(timed.record_secs, 5);
        let automatic = Options::parse_from(["voice", "--continuous"]).voice;
        assert!(automatic.continuous);
        assert_eq!(automatic.record_secs, 120);
        assert_eq!(
            Options::parse_from(["voice", "--continuous", "--record-secs", "8"])
                .voice
                .record_secs,
            8
        );
    }
}
