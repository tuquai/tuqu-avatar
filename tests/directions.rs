//! Stage directions such as （抬头，烛火映在脸上）: a role-playing model writes them, and the TTS would
//! read them out (Python utils/stage_directions.py).

use digital_avatar_rust::services::directions::DirectionFilter;

fn through(pieces: &[&str]) -> (String, usize) {
    let mut filter = DirectionFilter::default();
    let mut said: String = pieces.iter().map(|p| filter.feed(p)).collect();
    said.push_str(&filter.flush());
    (said, filter.dropped)
}

#[test]
fn a_direction_is_taken_out() {
    assert_eq!(through(&["（抬头，烛火映在脸上）你来啦。"]), ("你来啦。".into(), 1));
}

#[test]
fn a_direction_cut_across_pieces_is_taken_out() {
    assert_eq!(through(&["好呀(笑", "着点头", ")我们走吧。"]), ("好呀我们走吧。".into(), 1));
}

#[test]
fn what_comes_before_the_bracket_is_not_held_back() {
    let mut filter = DirectionFilter::default();
    assert_eq!(filter.feed("今天天气不错。（望向"), "今天天气不错。");
}

#[test]
fn a_bracket_open_past_sixty_characters_is_said_without_it() {
    let aside = "其实".repeat(31);
    assert_eq!(through(&["（", &aside]), (aside.clone(), 0));
}

#[test]
fn a_bracket_never_closed_is_dropped_at_the_end() {
    assert_eq!(through(&["好的。（轻轻叹气"]), ("好的。".into(), 1));
}

#[test]
fn text_without_brackets_passes_unchanged() {
    assert_eq!(through(&["你好，", "欢迎来到直播间！"]), ("你好，欢迎来到直播间！".into(), 0));
}
