use digital_avatar_rust::services::filler::{FillerBank, too_long, trim};
use tempfile::TempDir;

const RATE: usize = 16000;

/// `quiet` s of silence, `voiced` s of a tone, `quiet` s of silence.
fn word(quiet: f32, voiced: f32) -> Vec<f32> {
    let q = (quiet * RATE as f32) as usize;
    let v = (voiced * RATE as f32) as usize;
    let mut audio = vec![0.0; q];
    audio.extend((0..v).map(|i| (i as f32 * 0.1).sin() * 0.5));
    audio.extend(vec![0.0; q]);
    audio
}

#[test]
fn trim_drops_the_silence_around_a_word() {
    let trimmed = trim(&word(0.7, 0.5)).unwrap();
    let seconds = trimmed.len() as f32 / RATE as f32;
    assert!((0.5..0.65).contains(&seconds), "{seconds} s");
}

#[test]
fn trim_refuses_a_silent_take() {
    assert!(trim(&vec![0.0; RATE]).is_err());
}

#[test]
fn trim_refuses_a_take_too_short_to_be_a_word() {
    assert!(trim(&word(0.2, 0.1)).is_err());
}

#[test]
fn a_take_far_longer_than_its_text_is_too_long() {
    assert!(too_long("嗯。", &vec![0.1; 3 * RATE]));
}

#[test]
fn a_take_that_fits_its_text_is_not_too_long() {
    assert!(!too_long("嗯，让我想想。", &vec![0.1; RATE]));
}

#[test]
fn pick_finds_nothing_before_any_filler_is_made() {
    let dir = TempDir::new().unwrap();
    let bank = FillerBank::new(dir.path().to_path_buf());
    assert!(bank.pick("v1", &["嗯。".to_string()]).is_none());
}

#[test]
fn pick_plays_a_stored_filler() {
    let dir = TempDir::new().unwrap();
    let bank = FillerBank::new(dir.path().to_path_buf());
    bank.store("v1", "嗯。", &word(0.0, 0.4)).unwrap();
    let (text, _) = bank.pick("v1", &["嗯。".to_string()]).unwrap();
    assert_eq!(text, "嗯。");
}

#[test]
fn pick_reads_fillers_saved_by_an_earlier_run() {
    let dir = TempDir::new().unwrap();
    FillerBank::new(dir.path().to_path_buf()).store("v1", "嗯。", &word(0.0, 0.4)).unwrap();
    let bank = FillerBank::new(dir.path().to_path_buf());
    assert!(bank.pick("v1", &["嗯。".to_string()]).is_some());
}

#[test]
fn pick_does_not_repeat_the_last_filler() {
    let dir = TempDir::new().unwrap();
    let bank = FillerBank::new(dir.path().to_path_buf());
    let texts = ["嗯。".to_string(), "稍等。".to_string()];
    for text in &texts {
        bank.store("v1", text, &word(0.0, 0.4)).unwrap();
    }
    let first = bank.pick("v1", &texts).unwrap().0;
    let second = bank.pick("v1", &texts).unwrap().0;
    assert_ne!(first, second);
}

#[test]
fn missing_lists_the_words_not_yet_made() {
    let dir = TempDir::new().unwrap();
    let bank = FillerBank::new(dir.path().to_path_buf());
    bank.store("v1", "嗯。", &word(0.0, 0.4)).unwrap();
    let missing = bank.missing("v1", &["嗯。".to_string(), "稍等。".to_string()]);
    assert_eq!(missing, vec!["稍等。".to_string()]);
}
