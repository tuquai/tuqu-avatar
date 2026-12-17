use digital_avatar_rust::config::{AppConfig, Paths};
use digital_avatar_rust::services::rtc::{VideoEncoding, video_encoder_args};
use digital_avatar_rust::session::SessionOpt;

fn encoding() -> VideoEncoding {
    VideoEncoding {
        kbps: 4000,
        max_kbps: 6000,
        preset: "veryfast".into(),
    }
}

fn value_after(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

#[test]
fn vp8_stream_uses_configured_bitrate() {
    let args = video_encoder_args(false, &encoding());
    assert_eq!(value_after(&args, "-b:v").as_deref(), Some("4000k"));
}

#[test]
fn vp8_stream_caps_at_configured_max_bitrate() {
    let args = video_encoder_args(false, &encoding());
    assert_eq!(value_after(&args, "-maxrate").as_deref(), Some("6000k"));
}

#[test]
fn h264_stream_uses_configured_preset() {
    let args = video_encoder_args(true, &encoding());
    assert_eq!(value_after(&args, "-preset").as_deref(), Some("veryfast"));
}

#[test]
fn h264_stream_uses_configured_bitrate() {
    let args = video_encoder_args(true, &encoding());
    assert_eq!(value_after(&args, "-b:v").as_deref(), Some("4000k"));
}

#[test]
fn session_carries_video_settings_from_config() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::from_repo_root_isolated(dir.path().to_path_buf());
    let mut cfg = AppConfig::default_for_tests(&paths);
    cfg.video_kbps = 3000;
    cfg.video_kbps_max = 5000;
    cfg.video_preset = "fast".into();
    let opt = SessionOpt::from_config(&cfg, "sid", None);
    assert_eq!(
        (
            opt.video.kbps,
            opt.video.max_kbps,
            opt.video.preset.as_str()
        ),
        (3000, 5000, "fast")
    );
}

#[test]
fn portrait_and_landscape_outputs_use_exact_even_pixels() {
    use digital_avatar_rust::services::media::OutputFrame;

    for (aspect, expected) in [
        ("9:21", (720, 1680)),
        ("9:16", (720, 1280)),
        ("3:4", (720, 960)),
        ("1:1", (720, 720)),
        ("4:3", (960, 720)),
        ("16:9", (1280, 720)),
        ("21:9", (1680, 720)),
    ] {
        let frame = OutputFrame::parse(aspect, "contain").unwrap();
        assert_eq!(frame.size, Some(expected));
        assert!(frame.filter().contains("pad="));
    }
    assert!(
        OutputFrame::parse("9:21", "cover")
            .unwrap()
            .filter()
            .contains("crop=")
    );
    assert_eq!(
        OutputFrame::parse("original", "contain").unwrap().filter(),
        "null"
    );
    assert!(OutputFrame::parse("9:0", "cover").is_err());
    assert!(OutputFrame::parse("9:16", "stretch").is_err());
}

#[test]
fn a_recording_uses_the_requested_output_without_changing_source_frames() {
    use digital_avatar_rust::services::media::{OutputFrame, SessionRecorder};
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    for (ratio, fit, expected) in [
        ("9:21", "cover", "720x1680"),
        ("16:9", "contain", "1280x720"),
        ("original", "contain", "96x128"),
    ] {
        let target = OutputFrame::parse(ratio, fit).unwrap();
        let mut recorder = SessionRecorder::start(dir.path(), "screen", (96, 128), target).unwrap();
        recorder.pad(&vec![128; 96 * 128 * 3], 3);
        let (path, _) = recorder.stop(false).unwrap();
        let check = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height",
                "-of",
                "csv=s=x:p=0",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&check.stdout).trim(), expected);
    }
}
