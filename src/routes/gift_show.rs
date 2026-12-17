use std::{fs, path::{Path, PathBuf}, sync::Arc};

use crate::{
    data::avatars::{avatar_clip_choices_and_actions, valid_id},
    response::{json_error, json_ok},
    services::effects,
    state::AppState,
};
use axum::{
    Json,
    extract::{Query, State},
    response::Response,
};
use rand::{Rng, seq::SliceRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("{}.part", uuid::Uuid::new_v4().simple()));
    let result = fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("{}：{e}", path.display()))
}

pub(crate) fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    write_atomic(path, &serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?)
}


#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Off,
    Random,
    Ordered,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Show {
    mode: Mode,
    items: Vec<String>,
    min: usize,
    max: usize,
}

impl Show {
    fn playlist(&self) -> Vec<String> {
        if self.mode == Mode::Off || self.items.is_empty() {
            return vec![];
        }
        let mut list = self.items.clone();
        if self.mode == Mode::Random {
            let mut rng = rand::rng();
            list.shuffle(&mut rng);
            let max = self.max.clamp(1, list.len());
            list.truncate(rng.random_range(self.min.clamp(1, max)..=max));
        }
        list
    }
}

#[derive(Deserialize)]
pub(super) struct Host {
    avatar: String,
}

#[derive(Serialize)]
struct Choice {
    key: String,
    label: String,
    kind: &'static str,
}

fn catalog(state: &AppState, id: &str) -> Option<Vec<Choice>> {
    if !valid_id(id) || !state.paths.avatars_dir.join(id).is_dir() {
        return None;
    }
    let moods = state.moods.for_avatar(id);
    let (expressions, actions) =
        avatar_clip_choices_and_actions(&state.paths.avatars_dir, id, &moods);
    // The regular mood menu synthesizes a neutral fallback even for a pack without it.
    let clips: Vec<serde_json::Value> =
        std::fs::read(state.paths.avatars_dir.join(id).join("clips.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
    let mut choices = Vec::new();
    for (kind, keys) in [("动作", actions), ("表情", expressions)] {
        for key in keys {
            if let Some(spec) = moods.get(&key)
                && clips.iter().any(|clip| clip["emotion"] == key)
            {
                choices.push(Choice {
                    key,
                    label: spec.label.clone(),
                    kind,
                });
            }
        }
    }
    for (key, label) in
        effects::built_effects(&state.paths.avatars_dir, &state.paths.motion_dir, id)
    {
        choices.push(Choice {
            key,
            label,
            kind: "动效",
        });
    }
    Some(choices)
}

fn path(state: &AppState, id: &str) -> PathBuf {
    state
        .paths
        .repo_root
        .join("data/gift-shows")
        .join(format!("{id}.json"))
}

fn load(state: &AppState, id: &str) -> Option<Show> {
    if !valid_id(id) {
        return None;
    }
    let data = std::fs::read(path(state, id)).ok()?;
    serde_json::from_slice(&data).ok()
}

pub(super) fn playlist(state: &AppState, id: &str) -> Vec<String> {
    load(state, id).map(|s| s.playlist()).unwrap_or_default()
}

pub(super) async fn get_show(
    State(state): State<Arc<AppState>>,
    Query(host): Query<Host>,
) -> Response {
    let id = &host.avatar;
    let Some(choices) = catalog(&state, id) else {
        return json_error("主播不存在");
    };
    json_ok(json!({"choices":choices,"show":load(&state,id)}))
}

pub(super) async fn save_show(
    State(state): State<Arc<AppState>>,
    Query(host): Query<Host>,
    Json(show): Json<Show>,
) -> Response {
    let id = &host.avatar;
    let Some(choices) = catalog(&state, id) else {
        return json_error("主播不存在");
    };
    if show.items.len() > 100
        || show
            .items
            .iter()
            .any(|k| !choices.iter().any(|c| &c.key == k))
    {
        return json_error("请使用当前主播已有的素材，最多 100 项");
    }
    if show.mode != Mode::Off && show.items.is_empty() {
        return json_error("请先添加表演素材");
    }
    if show.mode == Mode::Random
        && (show.min == 0
            || show.min > show.max
            || show.max > show.items.len()
            || show
                .items
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != show.items.len())
    {
        return json_error("随机数量超出范围或素材重复");
    }
    let file = path(&state, id);
    if std::fs::create_dir_all(file.parent().unwrap()).is_err()
        || write_json(&file, &json!(show)).is_err()
    {
        return json_error("谢礼表演保存失败");
    }
    json_ok(json!({"saved":true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_is_bounded_without_replacement_and_ordered_keeps_repeats() {
        let mut show = Show {
            mode: Mode::Random,
            items: vec!["wave".into(), "happy".into(), "fx_demo".into()],
            min: 2,
            max: 3,
        };
        for _ in 0..32 {
            let list = show.playlist();
            assert!((2..=3).contains(&list.len()));
            assert_eq!(
                list.iter().collect::<std::collections::HashSet<_>>().len(),
                list.len()
            );
        }
        show.mode = Mode::Ordered;
        show.items.push("wave".into());
        assert_eq!(show.playlist(), show.items);
        show.mode = Mode::Off;
        assert!(show.playlist().is_empty());
    }
}
