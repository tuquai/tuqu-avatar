//! Motion transitions: a clip cut before its end returns to the neutral pose through in-between
//! frames (RIFE, or a crossfade), as Python's ClipScheduler does.

use std::path::PathBuf;
use std::sync::Arc;
use tempfile::TempDir;

use digital_avatar_rust::services::motion::{MotionClip, MotionCursor, Shot};
use digital_avatar_rust::services::transition::{LEAD, Mode, Transitions, WorkerCommand, crossfade};

#[test]
fn crossfade_matches_python() {
    // rife_transition.crossfade_frames: t = i/(n+1), a*(1-t) + b*t, + 0.5, truncated
    let frames = crossfade(&[0, 100, 255], &[255, 0, 0], 3);
    assert_eq!(frames, vec![vec![64, 75, 191], vec![128, 50, 128], vec![191, 25, 64]]);
}

/// A stand-in RIFE worker: says it is ready, then answers each request with frames whose every byte
/// is the step number plus 1; notes each start in `starts`.
fn stand_in(dir: &TempDir) -> (WorkerCommand, PathBuf) {
    let starts = dir.path().join("starts");
    let script = dir.path().join("worker.py");
    std::fs::write(&script, format!(r#"
import struct, sys
open({starts:?}, "a").write("x")
out, inp = sys.stdout.buffer, sys.stdin.buffer
out.write(b"RFRY"); out.flush()
while True:
    head = inp.read(16)
    if len(head) < 16: break
    w, h, n = struct.unpack("<III", head[4:])
    inp.read(w * h * 3 * 2)
    out.write(b"RFRE" + struct.pack("<I", n))
    for i in range(n): out.write(bytes([i + 1]) * (w * h * 3))
    out.flush()
"#, starts = starts.display().to_string())).unwrap();
    (WorkerCommand { program: "python3".into(), args: vec![script.display().to_string()] }, starts)
}

#[tokio::test]
async fn rife_frames_come_from_the_worker_which_stays_up() {
    let dir = TempDir::new().unwrap();
    let (command, starts) = stand_in(&dir);
    let transitions = Transitions::new(Mode::Rife, 3, Some(command));
    let a = vec![0u8; 2 * 2 * 3];
    let b = vec![255u8; 2 * 2 * 3];
    for _ in 0..2 {
        let frames = transitions.interpolate(&a, &b, (2, 2), 3).await;
        let firsts: Vec<u8> = frames.iter().map(|f| f[0]).collect();
        assert_eq!(firsts, vec![1, 2, 3]);
        assert!(frames.iter().all(|f| f.len() == 12));
    }
    assert_eq!(std::fs::read_to_string(starts).unwrap(), "x", "one worker for both");
}

#[tokio::test]
async fn a_worker_that_fails_falls_back_to_a_crossfade() {
    let transitions = Transitions::new(
        Mode::Rife,
        3,
        Some(WorkerCommand { program: "false".into(), args: Vec::new() }),
    );
    let (a, b) = (vec![0u8, 100, 255], vec![255u8, 0, 0]);
    let frames = transitions.interpolate(&a, &b, (1, 1), 3).await;
    let frames: Vec<Vec<u8>> = frames.iter().map(|f| f.to_vec()).collect();
    assert_eq!(frames, crossfade(&a, &b, 3));
}

#[test]
fn off_has_no_in_between_frames() {
    assert_eq!(Transitions::new(Mode::Off, 7, None).steps(), 0);
    assert_eq!(Transitions::new(Mode::Crossfade, 0, None).steps(), 0);
    assert_eq!(Transitions::new(Mode::Crossfade, 7, None).steps(), 7);
    assert_eq!(Mode::parse("rife"), Mode::Rife);
    assert_eq!(Mode::parse("crossfade"), Mode::Crossfade);
    assert_eq!(Mode::parse("return"), Mode::Off);
}

/// neutral 0..100 (the idle loop), wave 100..130
fn cursor(steps: usize) -> MotionCursor {
    MotionCursor::new(
        vec![
            MotionClip { emotion: "neutral".into(), start: 0, end: 100, lip_sync: true },
            MotionClip { emotion: "wave".into(), start: 100, end: 130, lip_sync: true },
        ],
        130,
        steps,
    )
}

fn indexes(cursor: &mut MotionCursor, n: usize) -> Vec<usize> {
    (0..n).map(|_| cursor.advance().index()).collect()
}

#[test]
fn an_action_mid_clip_returns_to_neutral_through_the_in_between_frames() {
    let mut cursor = cursor(3);
    assert_eq!(indexes(&mut cursor, 40), (0..40).collect::<Vec<_>>());
    let cut = cursor.act("wave").expect("a cut mid-clip asks for in-between frames");
    let last = 40 + LEAD - 1;
    assert_eq!((cut.from, cut.to, cut.steps), (last, 0, 3));
    cut.frames.set(vec![Arc::from(vec![1u8]), Arc::from(vec![2u8]), Arc::from(vec![3u8])]).unwrap();

    assert_eq!(indexes(&mut cursor, LEAD), (40..=last).collect::<Vec<_>>(), "the idle loop plays on during the lead");
    let between: Vec<(usize, u8)> = (0..3)
        .map(|_| match cursor.advance() {
            Shot::Between {
                index,
                image: Some(image),
                ..
            } => (index, image[0]),
            other => panic!("expected an in-between frame, got {:?}", other.index()),
        })
        .collect();
    // the mouth follows the from frame for the first half, the neutral frame after (Python)
    assert_eq!(between, vec![(last, 1), (0, 2), (0, 3)]);
    assert_eq!(indexes(&mut cursor, 30), (100..130).collect::<Vec<_>>(), "then the action from its first frame");
    assert_eq!(indexes(&mut cursor, 2), vec![0, 1], "and the idle loop again from the neutral start");
}

#[test]
fn an_action_near_the_end_of_the_clip_waits_for_it_without_in_between_frames() {
    let mut cursor = cursor(3);
    indexes(&mut cursor, 95);
    assert!(cursor.act("wave").is_none());
    assert_eq!(indexes(&mut cursor, 7), vec![95, 96, 97, 98, 99, 100, 101]);
}

#[test]
fn an_action_at_a_clip_start_plays_at_once() {
    let mut cursor = cursor(3);
    assert!(cursor.act("wave").is_none());
    assert_eq!(indexes(&mut cursor, 2), vec![100, 101]);
}

#[test]
fn without_transitions_an_action_cuts_at_once() {
    let mut cursor = cursor(0);
    indexes(&mut cursor, 40);
    assert!(cursor.act("wave").is_none());
    assert_eq!(indexes(&mut cursor, 2), vec![100, 101]);
}

/// (from, to, t, whether RIFE's image is there) of the next in-between shot
fn between(cursor: &mut MotionCursor) -> (usize, usize, f32, bool) {
    match cursor.advance() {
        Shot::Between {
            from, to, t, image, ..
        } => (from, to, t, image.is_some()),
        other => panic!("expected an in-between frame, got {:?}", other.index()),
    }
}

#[test]
fn in_between_frames_not_made_in_time_blend_the_two_frames_instead_of_jumping() {
    let mut cursor = cursor(3);
    indexes(&mut cursor, 40);
    let _cut = cursor.act("wave").unwrap();
    indexes(&mut cursor, LEAD);
    let last = 40 + LEAD - 1;
    let blends: Vec<_> = (0..3).map(|_| between(&mut cursor)).collect();
    assert_eq!(
        blends,
        vec![
            (last, 0, 0.25, false),
            (last, 0, 0.5, false),
            (last, 0, 0.75, false)
        ]
    );
    assert_eq!(indexes(&mut cursor, 2), vec![100, 101]);
}

#[test]
fn in_between_frames_made_part_way_through_the_cut_play_from_then_on() {
    let mut cursor = cursor(3);
    indexes(&mut cursor, 40);
    let cut = cursor.act("wave").unwrap();
    indexes(&mut cursor, LEAD);
    let first = between(&mut cursor);
    cut.frames.set(vec![Arc::from(vec![1u8]); 3]).unwrap();
    let rest: Vec<_> = (0..2).map(|_| between(&mut cursor).3).collect();
    assert_eq!((first.3, rest), (false, vec![true, true]));
}

#[test]
fn a_second_action_during_the_cut_takes_its_place() {
    let mut cursor = MotionCursor::new(
        vec![
            MotionClip { emotion: "neutral".into(), start: 0, end: 100, lip_sync: true },
            MotionClip { emotion: "wave".into(), start: 100, end: 130, lip_sync: true },
            MotionClip { emotion: "nod".into(), start: 130, end: 150, lip_sync: true },
        ],
        150,
        3,
    );
    indexes(&mut cursor, 40);
    let cut = cursor.act("wave").unwrap();
    cut.frames.set(vec![Arc::from(vec![0u8]); 3]).unwrap();
    assert!(cursor.act("nod").is_none(), "the cut already under way is reused");
    indexes(&mut cursor, LEAD + 3);
    assert_eq!(cursor.advance().index(), 130);
}

#[test]
fn an_unknown_action_changes_nothing() {
    let mut cursor = cursor(3);
    indexes(&mut cursor, 40);
    assert!(cursor.act("dance").is_none());
    assert_eq!(indexes(&mut cursor, 2), vec![40, 41]);
}

/// neutral 0..100, wave 100..130 (an action), happy 130..160 (a mood)
fn mood_cursor(steps: usize) -> MotionCursor {
    MotionCursor::new(
        vec![
            MotionClip { emotion: "neutral".into(), start: 0, end: 100, lip_sync: true },
            MotionClip { emotion: "wave".into(), start: 100, end: 130, lip_sync: true },
            MotionClip { emotion: "happy".into(), start: 130, end: 160, lip_sync: true },
        ],
        160,
        steps,
    )
}

#[test]
fn a_mood_at_the_loop_start_loops_its_clip_instead_of_neutral() {
    let mut cursor = mood_cursor(3);
    assert!(cursor.set_mood(Some("happy")).is_none(), "at the neutral pose the mood starts at once");
    let mut expected: Vec<usize> = (130..160).collect();
    expected.extend(130..135);
    assert_eq!(indexes(&mut cursor, 35), expected, "the mood's clip plays and comes round again");
}

#[test]
fn a_mood_mid_clip_returns_to_neutral_through_the_in_between_frames_then_loops() {
    let mut cursor = mood_cursor(3);
    indexes(&mut cursor, 40);
    let cut = cursor.set_mood(Some("happy")).expect("a mood mid-clip asks for in-between frames");
    assert_eq!((cut.from, cut.to), (40 + LEAD - 1, 0));
    cut.frames.set(vec![Arc::from(vec![0u8]); 3]).unwrap();
    indexes(&mut cursor, LEAD + 3);
    let mut expected: Vec<usize> = (130..160).collect();
    expected.extend(130..132);
    assert_eq!(indexes(&mut cursor, 32), expected);
}

#[test]
fn back_to_neutral_the_mood_clip_finishes_its_way_back_through_the_in_between_frames() {
    let mut cursor = mood_cursor(3);
    cursor.set_mood(Some("happy"));
    indexes(&mut cursor, 10);
    let cut = cursor.set_mood(None).expect("mid-way back to neutral");
    assert_eq!((cut.from, cut.to), (130 + 10 + LEAD - 1, 130));
    cut.frames.set(vec![Arc::from(vec![0u8]); 3]).unwrap();
    indexes(&mut cursor, LEAD + 3);
    assert_eq!(indexes(&mut cursor, 2), vec![0, 1]);
}

#[test]
fn an_action_in_a_mood_returns_to_the_mood_loop() {
    let mut cursor = mood_cursor(0);
    cursor.set_mood(Some("happy"));
    indexes(&mut cursor, 30);
    assert!(cursor.act("wave").is_none());
    assert_eq!(indexes(&mut cursor, 32), (100..130).chain(130..132).collect::<Vec<_>>());
}

#[test]
fn a_mood_set_during_an_action_starts_when_the_action_ends() {
    let mut cursor = mood_cursor(3);
    cursor.act("wave");
    indexes(&mut cursor, 5);
    assert!(cursor.set_mood(Some("happy")).is_none(), "the action is not cut");
    assert_eq!(indexes(&mut cursor, 27), (105..130).chain(130..132).collect::<Vec<_>>());
}

#[test]
fn a_mood_the_avatar_has_no_clip_for_changes_nothing() {
    let mut cursor = mood_cursor(3);
    indexes(&mut cursor, 40);
    assert!(cursor.set_mood(Some("sad")).is_none());
    assert_eq!(indexes(&mut cursor, 2), vec![40, 41]);
}

#[test]
fn the_same_mood_again_changes_nothing() {
    let mut cursor = mood_cursor(3);
    cursor.set_mood(Some("happy"));
    indexes(&mut cursor, 10);
    assert!(cursor.set_mood(Some("happy")).is_none());
    assert_eq!(indexes(&mut cursor, 2), vec![140, 141]);
}

/// neutral 0..100, an effect (not lip-synced) 100..130
fn effect_cursor() -> MotionCursor {
    MotionCursor::new(
        vec![
            MotionClip { emotion: "neutral".into(), start: 0, end: 100, lip_sync: true },
            MotionClip { emotion: "fx_abcdef".into(), start: 100, end: 130, lip_sync: false },
        ],
        130,
        0,
    )
}

#[test]
fn an_effect_is_without_lips_from_its_start_to_its_last_frame() {
    let mut cursor = effect_cursor();
    assert!(!cursor.without_lips());
    cursor.act("fx_abcdef");
    let mut during = Vec::new();
    for _ in 0..30 {
        during.push(cursor.without_lips());
        cursor.advance();
    }
    assert!(during.iter().all(|&b| b), "{during:?}");
    assert!(!cursor.without_lips(), "after its last frame the loop is lip-synced again");
}

#[test]
fn a_cut_heading_into_an_effect_is_without_lips_already() {
    let mut cursor = MotionCursor::new(
        vec![
            MotionClip { emotion: "neutral".into(), start: 0, end: 100, lip_sync: true },
            MotionClip { emotion: "fx_abcdef".into(), start: 100, end: 130, lip_sync: false },
        ],
        130,
        3,
    );
    indexes(&mut cursor, 20); // mid-way through neutral: the effect waits for a cut
    cursor.act("fx_abcdef");
    assert!(cursor.without_lips());
}

#[test]
fn an_action_with_lips_is_not_without_lips() {
    let mut cursor = cursor(0);
    cursor.act("wave");
    cursor.advance();
    assert!(!cursor.without_lips());
}

#[test]
fn whether_a_clip_is_lip_synced_is_known_by_its_emotion() {
    let cursor = effect_cursor();
    assert_eq!(
        (cursor.lip_sync("neutral"), cursor.lip_sync("fx_abcdef"), cursor.lip_sync("wave")),
        (Some(true), Some(false), None)
    );
}

/// Two takes of neutral, of a mood and of an action (each 10 frames long).
fn takes_cursor() -> MotionCursor {
    MotionCursor::new(
        vec![
            MotionClip { emotion: "neutral".into(), start: 0, end: 10, lip_sync: true },
            MotionClip { emotion: "neutral".into(), start: 10, end: 20, lip_sync: true },
            MotionClip { emotion: "happy".into(), start: 20, end: 30, lip_sync: true },
            MotionClip { emotion: "happy".into(), start: 30, end: 40, lip_sync: true },
            MotionClip { emotion: "wave".into(), start: 40, end: 50, lip_sync: true },
            MotionClip { emotion: "wave".into(), start: 50, end: 60, lip_sync: true },
        ],
        60,
        0,
    )
}

/// The first frame of each round of 10 frames.
fn round_starts(cursor: &mut MotionCursor, rounds: usize) -> Vec<usize> {
    indexes(cursor, rounds * 10).into_iter().step_by(10).collect()
}

#[test]
fn the_loop_plays_the_takes_of_neutral_in_turn() {
    let mut cursor = takes_cursor();
    assert_eq!(round_starts(&mut cursor, 4), vec![0, 10, 0, 10]);
}

#[test]
fn a_mood_loop_plays_its_takes_in_turn() {
    let mut cursor = takes_cursor();
    assert!(cursor.set_mood(Some("happy")).is_none(), "set at the loop start, no cut");
    assert_eq!(round_starts(&mut cursor, 3), vec![20, 30, 20]);
}

#[test]
fn an_action_asked_for_again_plays_its_next_take() {
    let mut cursor = takes_cursor();
    let mut firsts = Vec::new();
    for _ in 0..3 {
        cursor.act("wave");
        firsts.push(indexes(&mut cursor, 10)[0]);
    }
    assert_eq!(firsts, vec![40, 50, 40]);
}
