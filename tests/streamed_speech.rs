//! Speech that arrives in pieces (VoxCPM's chunked WAV stream) plays as it comes, and plays the same
//! as the whole clip would.

use serde_json::json;
use std::fs;
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;

use digital_avatar_rust::config::{AppConfig, Paths};
use digital_avatar_rust::services::playback::{SAMPLES, SpeechSource};
use digital_avatar_rust::services::voxcpm::{StreamResampler, WavPcmDecoder, resample_linear, s16le_to_f32};
use digital_avatar_rust::session::SessionOpt;
use digital_avatar_rust::state::AppState;

fn tone(samples: usize) -> Vec<f32> {
    (0..samples).map(|i| (i as f32 * 0.013).sin() * 0.4).collect()
}

/// `input` cut into pieces of the given sizes, in turn.
fn pieces<T: Clone>(input: &[T], sizes: &[usize]) -> Vec<Vec<T>> {
    let mut out = Vec::new();
    let mut at = 0;
    let mut i = 0;
    while at < input.len() {
        let n = sizes[i % sizes.len()].min(input.len() - at);
        out.push(input[at..at + n].to_vec());
        at += n;
        i += 1;
    }
    out
}

#[test]
fn resampling_in_pieces_equals_resampling_the_whole() {
    let input = tone(48_000);
    let mut resampler = StreamResampler::new(48_000, 16_000);
    let mut out = Vec::new();
    for piece in pieces(&input, &[1, 7, 1000, 4099, 3]) {
        out.extend(resampler.push(&piece));
    }
    out.extend(resampler.finish());
    assert_eq!(out, resample_linear(&input, 48_000, 16_000));
}

#[test]
fn resampling_a_rate_that_does_not_divide_evenly_in_pieces_equals_the_whole() {
    let input = tone(44_100);
    let mut resampler = StreamResampler::new(44_100, 16_000);
    let mut out = Vec::new();
    for piece in pieces(&input, &[333, 1, 5000]) {
        out.extend(resampler.push(&piece));
    }
    out.extend(resampler.finish());
    assert_eq!(out, resample_linear(&input, 44_100, 16_000));
}

#[test]
fn wav_split_inside_the_header_and_inside_samples_decodes_like_the_whole() {
    let samples: Vec<i16> = (0..5000).map(|i| ((i * 37) % 2000 - 1000) as i16).collect();
    let mut wav = vec![0u8; 44];
    wav[..4].copy_from_slice(b"RIFF");
    for s in &samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    let mut decoder = WavPcmDecoder::default();
    let mut out = Vec::new();
    for piece in pieces(&wav, &[3, 50, 1, 999]) {
        out.extend(decoder.push(&piece));
    }
    assert_eq!(out, s16le_to_f32(&wav[44..]));
}

fn repo(root: &Path) {
    let lt = root.join("LiveTalking");
    let avatar = lt.join("data/avatars/test_host");
    fs::create_dir_all(avatar.join("full_imgs")).unwrap();
    fs::create_dir_all(lt.join("web")).unwrap();
    fs::create_dir_all(lt.join("avatars")).unwrap();
    fs::create_dir_all(root.join("data")).unwrap();
    for idx in 0..3u8 {
        image::RgbImage::from_pixel(16, 16, image::Rgb([40 * idx, 80, 120]))
            .save(avatar.join("full_imgs").join(format!("{idx:08}.png"))).unwrap();
    }
    fs::write(lt.join("avatars/moods.json"), json!({"moods": {
        "neutral": {"label": "自然", "kind": "idle", "color": "#888", "describe": "自然", "prompts": ["自然"]}
    }}).to_string()).unwrap();
}

fn state(dir: &TempDir) -> std::sync::Arc<AppState> {
    repo(dir.path());
    let paths = Paths::from_repo_root_isolated(dir.path().to_path_buf());
    let mut cfg = AppConfig::default_for_tests(&paths);
    cfg.avatar_id = Some("test_host".into());
    AppState::new(cfg, paths).unwrap()
}

#[tokio::test]
async fn streamed_speech_starts_playing_before_the_stream_ends() {
    let dir = TempDir::new().unwrap();
    let state = state(&dir);
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let mut frames = session.media.subscribe();
    let (tx, source) = SpeechSource::channel();
    tx.send(tone(16_000 * 2)).unwrap(); // 2 s now, more later
    let player = session.clone();
    let talk = session.talk_generation();
    let play = tokio::spawn(async move {
        player.media.play(&player, source, talk, None, None, None).await;
    });
    let first = tokio::time::timeout(Duration::from_secs(2), frames.recv()).await;
    assert!(first.is_ok(), "no frame while the stream was still open");
    drop(tx);
    play.await.unwrap();
}

#[tokio::test]
async fn streamed_speech_plays_the_same_audio_as_the_whole_clip() {
    let dir = TempDir::new().unwrap();
    let state = state(&dir);
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let mut frames = session.media.subscribe();
    let clip = tone(16_000 + 123); // not a whole number of frames
    let (tx, source) = SpeechSource::channel();
    for piece in pieces(&clip, &[5000, 77, 3001]) {
        tx.send(piece).unwrap();
    }
    drop(tx);
    let collect = tokio::spawn(async move {
        let mut audio = Vec::new();
        while let Ok(Ok(frame)) = tokio::time::timeout(Duration::from_millis(500), frames.recv()).await {
            audio.extend_from_slice(&frame.pcm);
        }
        audio
    });
    session.media.play(&session, source, session.talk_generation(), None, None, None).await;
    let audio = collect.await.unwrap();
    let mut expected = clip.clone();
    expected.resize(clip.len().div_ceil(SAMPLES) * SAMPLES, 0.0);
    let spoken: Vec<f32> = audio.into_iter().skip_while(|s| *s == 0.0).collect();
    assert_eq!(spoken.len(), expected.len() - expected.iter().take_while(|s| **s == 0.0).count());
    assert_eq!(&spoken[..], &expected[expected.len() - spoken.len()..]);
}

#[tokio::test]
async fn observation_falls_back_to_the_audio_track_when_the_channel_is_closed() {
    use digital_avatar_rust::services::playback::ObservationAudio;
    let dir = TempDir::new().unwrap();
    let state = state(&dir);
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    let mut frames = session.media.subscribe();
    let observation = ObservationAudio::new(5, Some("reply"), "测试");
    session
        .media
        .play(
            &session,
            vec![0.25; SAMPLES * 2],
            session.talk_generation(),
            None,
            None,
            Some(observation),
        )
        .await;
    for _ in 0..2 {
        let frame = frames.recv().await.unwrap();
        assert!(frame.rtc_audio);
        assert_eq!(frame.pcm[0], 0.25);
    }
}

#[tokio::test]
async fn observation_longer_than_the_channel_buffer_reaches_the_last_frame() {
    use digital_avatar_rust::services::playback::ObservationAudio;
    use webrtc::api::APIBuilder;
    use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
    use webrtc::data_channel::data_channel_state::RTCDataChannelState;

    let _ = rustls::crypto::ring::default_provider().install_default();
    let api = APIBuilder::new().build();
    let sender = api.new_peer_connection(Default::default()).await.unwrap();
    let receiver = api.new_peer_connection(Default::default()).await.unwrap();
    let options = RTCDataChannelInit {
        negotiated: Some(4),
        ..Default::default()
    };
    let tx = sender
        .create_data_channel("camera-observation", Some(options.clone()))
        .await
        .unwrap();
    let rx = receiver
        .create_data_channel("camera-observation", Some(options))
        .await
        .unwrap();
    let (received, mut packets) = tokio::sync::mpsc::unbounded_channel();
    rx.on_message(Box::new(move |msg| {
        received.send(msg.data).unwrap();
        Box::pin(async {})
    }));

    let offer = sender.create_offer(None).await.unwrap();
    let mut gathered = sender.gathering_complete_promise().await;
    sender.set_local_description(offer).await.unwrap();
    gathered.recv().await;
    receiver
        .set_remote_description(sender.local_description().await.unwrap())
        .await
        .unwrap();
    let answer = receiver.create_answer(None).await.unwrap();
    let mut gathered = receiver.gathering_complete_promise().await;
    receiver.set_local_description(answer).await.unwrap();
    gathered.recv().await;
    sender
        .set_remote_description(receiver.local_description().await.unwrap())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while tx.ready_state() != RTCDataChannelState::Open
            || rx.ready_state() != RTCDataChannelState::Open
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let dir = TempDir::new().unwrap();
    let state = state(&dir);
    let opt = SessionOpt::from_config(&state.config_snapshot(), "", Some("test_host".into()));
    let sid = state.sessions.create_session(opt).unwrap();
    let session = state.sessions.get_session(&sid).unwrap();
    session.set_observation_channel(Some(tx));
    let observation = ObservationAudio::new(5, Some("reply"), "测试");
    let clip = tone(SAMPLES * 30);
    let expected = digital_avatar_rust::services::voxcpm::f32_to_s16le(&clip);
    session
        .media
        .play(
            &session,
            clip,
            session.talk_generation(),
            None,
            None,
            Some(observation),
        )
        .await;

    let mut audio = Vec::new();
    while audio.len() < expected.len() {
        let packet = tokio::time::timeout(Duration::from_secs(2), packets.recv())
            .await
            .unwrap()
            .unwrap();
        let pts = u32::from_le_bytes(packet[8..12].try_into().unwrap());
        let caption_len = u16::from_le_bytes(packet[12..14].try_into().unwrap()) as usize;
        assert_eq!(pts as usize, audio.len() / 2);
        assert_eq!(caption_len > 0, audio.is_empty());
        audio.extend_from_slice(&packet[14 + caption_len..]);
    }
    assert_eq!(audio, expected);
    sender.close().await.unwrap();
    receiver.close().await.unwrap();
}
