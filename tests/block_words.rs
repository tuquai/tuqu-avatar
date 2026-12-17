//! Blocked words, kept on the settings page: a viewer message with one gets no reaction, and the
//! model's reply never says one (Python utils/speech_filter.py).

use serde_json::json;
use tempfile::TempDir;

use digital_avatar_rust::data::settings::SettingsStore;
use digital_avatar_rust::services::speech_filter::{blocked_in, clean};

fn store(dir: &TempDir) -> SettingsStore {
    SettingsStore::new(dir.path().join("settings.json"))
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|w| w.to_string()).collect()
}

#[test]
fn the_list_is_saved_trimmed_without_repeats_and_shown() {
    let dir = TempDir::new().unwrap();
    let settings = store(&dir);
    settings.save(&json!({"keys": {"openai": "sk-keep"}})).unwrap();
    settings.save(&json!({"block_words": [" 傻瓜 ", "政治", "傻瓜", ""]})).unwrap();
    assert_eq!(settings.masked()["block_words"], json!(["傻瓜", "政治"]));
    assert_eq!(settings.key("openai", None), "sk-keep", "other settings stay");
    settings.save(&json!({"keys": {"openai": "sk-new"}})).unwrap();
    assert_eq!(settings.masked()["block_words"], json!(["傻瓜", "政治"]), "a save without the list keeps it");
    settings.save(&json!({"block_words": []})).unwrap();
    assert_eq!(settings.masked()["block_words"], json!([]));
}

#[test]
fn a_list_that_is_not_words_is_refused() {
    let dir = TempDir::new().unwrap();
    let settings = store(&dir);
    assert!(settings.save(&json!({"block_words": "傻瓜"})).is_err());
    assert!(settings.save(&json!({"block_words": [3]})).is_err());
    assert!(settings.save(&json!({"block_words": ["字".repeat(31)]})).is_err());
    assert_eq!(settings.masked()["block_words"], json!([]));
}

#[test]
fn a_message_with_a_blocked_word_is_caught_whatever_its_case() {
    let list = words(&["傻瓜", "Spam"]);
    assert_eq!(blocked_in("你真是个傻瓜", &list), Some("傻瓜"));
    assert_eq!(blocked_in("buy SPAM now", &list), Some("Spam"));
    assert_eq!(blocked_in("今天天气不错", &list), None);
    assert_eq!(blocked_in("今天天气不错", &[]), None);
}

#[test]
fn a_reply_says_a_stand_in_for_a_blocked_word() {
    assert_eq!(clean("你这个傻瓜真好笑。", &words(&["傻瓜"])), "你这个那个真好笑。");
}

#[test]
fn the_longest_word_is_replaced_first_and_stand_ins_do_not_repeat() {
    assert_eq!(clean("大傻瓜傻瓜，别闹了。", &words(&["傻瓜", "大傻瓜"])), "那个，别闹了。");
}

#[test]
fn a_reply_with_too_little_left_is_not_said() {
    assert_eq!(clean("傻瓜！", &words(&["傻瓜"])), "");
}

#[test]
fn a_reply_without_blocked_words_is_unchanged() {
    assert_eq!(clean("欢迎来到直播间！", &words(&["傻瓜"])), "欢迎来到直播间！");
}

#[tokio::test]
async fn the_settings_api_saves_and_shows_the_list() {
    use axum::body::Body;
    use axum::http::{Request, header};
    use tower::ServiceExt;
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("LiveTalking/web")).unwrap();
    std::fs::create_dir_all(root.join("LiveTalking/avatars")).unwrap();
    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(root.join("LiveTalking/avatars/moods.json"), json!({"moods": {
        "neutral": {"label": "自然", "kind": "idle", "color": "#888", "describe": "自然", "prompts": ["自然"]}
    }}).to_string()).unwrap();
    let paths = digital_avatar_rust::config::Paths::from_repo_root_isolated(root.to_path_buf());
    let cfg = digital_avatar_rust::config::AppConfig::default_for_tests(&paths);
    let app = digital_avatar_rust::routes::build_router(digital_avatar_rust::state::AppState::new(cfg, paths).unwrap());
    let post = |body: serde_json::Value| Request::builder().method("POST").uri("/api/settings")
        .header(header::CONTENT_TYPE, "application/json").body(Body::from(body.to_string())).unwrap();
    let read = |resp: axum::response::Response| async move {
        serde_json::from_slice::<serde_json::Value>(&axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap()).unwrap()
    };
    let saved = read(app.clone().oneshot(post(json!({"block_words": ["傻瓜", "竞品"]}))).await.unwrap()).await;
    assert_eq!(saved["data"]["block_words"], json!(["傻瓜", "竞品"]), "{saved}");
    let shown = read(app.clone().oneshot(Request::builder().uri("/api/settings").body(Body::empty()).unwrap()).await.unwrap()).await;
    assert_eq!(shown["data"]["block_words"], json!(["傻瓜", "竞品"]));
    let refused = read(app.clone().oneshot(post(json!({"block_words": "傻瓜"}))).await.unwrap()).await;
    assert_ne!(refused["code"], 0);
}
