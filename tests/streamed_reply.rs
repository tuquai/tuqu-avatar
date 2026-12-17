//! The chat model's reply as it is written: sentences come out of the stream one by one, and the
//! streamed reply adds up to the same text, tool calls and sources as the whole one.

use axum::{Json, Router, body::Body, http::header, response::Response, routing::post};
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;

use digital_avatar_rust::config::{AppConfig, Paths};
use digital_avatar_rust::data::phrases::{SentenceSplitter, split_sentences};
use digital_avatar_rust::services::llm::stream_chat_with_tools;
use digital_avatar_rust::state::AppState;

#[test]
fn sentences_split_as_they_are_written_match_the_whole_reply() {
    let reply = "好呀！今天我们先聊聊天气吧。外面下着小雨，你带伞了吗？嗯。记得早点回家哦，路上小心。";
    let mut splitter = SentenceSplitter::default();
    let mut streamed = Vec::new();
    for ch in reply.chars() {
        streamed.extend(splitter.feed(&ch.to_string()));
    }
    streamed.extend(splitter.flush());
    assert_eq!(streamed, split_sentences(reply));
}

#[test]
fn a_sentence_comes_out_before_the_rest_is_written() {
    let mut splitter = SentenceSplitter::default();
    assert_eq!(splitter.feed("今天天气真不错呀。外面"), vec!["今天天气真不错呀。".to_string()]);
}

#[test]
fn short_pieces_wait_for_the_next_one() {
    let mut splitter = SentenceSplitter::default();
    assert!(splitter.feed("嗯。").is_empty());
    assert_eq!(splitter.feed("我想想看哦。"), vec!["嗯。我想想看哦。".to_string()]);
}

#[test]
fn a_short_last_sentence_is_said_on_its_own() {
    let mut splitter = SentenceSplitter::default();
    assert_eq!(splitter.feed("今天天气真不错呀。好"), vec!["今天天气真不错呀。".to_string()]);
    assert_eq!(splitter.flush(), Some("好".to_string()));
}

fn sse(events: Vec<Value>, gap: Duration) -> Response {
    let body = futures_util::stream::unfold(events.into_iter(), move |mut events| async move {
        let event = events.next()?;
        tokio::time::sleep(gap).await;
        Some((Ok::<_, std::io::Error>(format!("data: {event}\n\n")), events))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(body))
        .unwrap()
}

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

fn state(dir: &TempDir, provider: &str, url: &str) -> std::sync::Arc<AppState> {
    std::fs::create_dir_all(dir.path().join("LiveTalking/web")).unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    std::fs::create_dir_all(dir.path().join("LiveTalking/avatars")).unwrap();
    std::fs::write(dir.path().join("LiveTalking/avatars/moods.json"), json!({"moods": {
        "neutral": {"label": "自然", "kind": "idle", "color": "#888", "describe": "自然", "prompts": ["自然"]}
    }}).to_string()).unwrap();
    let paths = Paths::from_repo_root_isolated(dir.path().to_path_buf());
    let state = AppState::new(AppConfig::default_for_tests(&paths), paths).unwrap();
    state.settings.save(&json!({
        "keys": {provider: "key-test"},
        "base_urls": {provider: url},
        "roles": {"chat": {"provider": provider, "model": "chat-model", "thinking": "off"}}
    })).unwrap();
    state
}

#[tokio::test]
async fn chat_completions_stream_sends_text_as_it_comes_and_assembles_tool_calls() {
    let url = serve(Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        assert_eq!(body["stream"], true);
        sse(vec![
            json!({"choices": [{"delta": {"role": "assistant", "content": ""}}]}),
            json!({"choices": [{"delta": {"content": "好的，"}}]}),
            json!({"choices": [{"delta": {"content": "我查一下。"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1",
                "function": {"name": "uno_status", "arguments": "{\"ta"}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0,
                "function": {"arguments": "sk\": 7}"}}]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        ], Duration::from_millis(5))
    }))).await;
    let dir = TempDir::new().unwrap();
    let state = state(&dir, "openai", &format!("{url}/v1"));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let reply = stream_chat_with_tools(
        &state.settings, "chat", &[json!({"role": "user", "content": "嗨"})],
        None, None, None, false, 5, &tx,
    ).await.unwrap();
    drop(tx);
    let mut pieces = Vec::new();
    while let Some(piece) = rx.recv().await {
        pieces.push(piece);
    }
    assert_eq!(pieces, vec!["好的，", "我查一下。"]);
    assert_eq!(reply.text, "好的，我查一下。");
    assert_eq!(reply.tool_calls.len(), 1);
    assert_eq!(reply.tool_calls[0].id, "call_1");
    assert_eq!(reply.tool_calls[0].name, "uno_status");
    assert_eq!(reply.tool_calls[0].arguments, json!({"task": 7}));
}

#[tokio::test]
async fn gemini_stream_sends_text_as_it_comes_and_keeps_its_sources() {
    let url = serve(Router::new().route(
        "/v1beta/models/{call}",
        post(|axum::extract::Path(call): axum::extract::Path<String>| async move {
            assert_eq!(call, "chat-model:streamGenerateContent");
            sse(vec![
                json!({"candidates": [{"content": {"parts": [{"text": "想一想", "thought": true}]}}]}),
                json!({"candidates": [{"content": {"parts": [{"text": "今天晴，"}]}}]}),
                json!({"candidates": [{"content": {"parts": [{"text": "适合出门。"}]},
                    "groundingMetadata": {"groundingChunks": [{"web": {"uri": "https://w.example", "title": "天气"}}]}}]}),
            ], Duration::from_millis(5))
        }),
    )).await;
    let dir = TempDir::new().unwrap();
    let state = state(&dir, "gemini", &format!("{url}/v1beta"));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let reply = stream_chat_with_tools(
        &state.settings, "chat", &[json!({"role": "user", "content": "天气"})],
        None, None, None, false, 5, &tx,
    ).await.unwrap();
    drop(tx);
    let mut pieces = Vec::new();
    while let Some(piece) = rx.recv().await {
        pieces.push(piece);
    }
    assert_eq!(pieces, vec!["今天晴，", "适合出门。"]);
    assert_eq!(reply.text, "今天晴，适合出门。");
    assert_eq!(reply.sources.len(), 1);
    assert_eq!(reply.sources[0].url, "https://w.example");
}
