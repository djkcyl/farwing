//! Remote desktop SDP layout. Voice calls and relay uplinks have their own layouts.

pub const SHARED_FPS: u32 = 60;
pub const AUDIO: &str = "audio_0";
pub const MICROPHONE: &str = "audio_1";
pub const VIDEO: [&str; 5] = ["video_0", "video_1", "video_2", "video_3", "video_4"];

pub fn answer_streams() -> String {
    format!("{AUDIO} {MICROPHONE} {}", VIDEO.join(" "))
}

#[cfg(test)]
mod tests {
    #[test]
    fn desktop_answer_preserves_stream_order() {
        assert_eq!(
            super::answer_streams(),
            "audio_0 audio_1 video_0 video_1 video_2 video_3 video_4"
        );
    }
}
