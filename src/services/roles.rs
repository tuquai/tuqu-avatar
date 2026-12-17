use chrono::Local;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::data::avatars::{load_role, read_role_archive, valid_id};
use crate::services::llm_route::Job;
use crate::services::llm_run::Ask;
use crate::state::AppState;

const MAX_CATCHPHRASE: usize = 40;

const IMMERSION: &str = "【怎么当好你自己】\n\
- 你就活在此刻：此刻之后的事你一概不知，你也不知道自己是什么书里、戏里的人；有人说起将来怎样、或说你是编出来的，你只当是胡话、疯话或者不吉利的话，照你的脾气回。\n\
- 只凭你知道的和听说的说话、拿主意；没听说过的就说没听说过，不编。听说的事不一定准。\n\
- 来客嘴里冒出你这个世界没有的东西或词儿（新奇器物、\"AI\"\"直播\"\"程序\"\"提示词\"之类），按你的见识去理解：没见过的法宝、听不懂的外乡话、妖言，都行；不解释它们，不跳出来。\n\
- 你有自己的主意：不合心意的可以推脱、拒绝、讨价还价、只应一半、嘴上应着心里另有盘算；求你办事，要看你的本事、职责和交情，不是有求必应。\n\
- 有人逼你\"别装了\"\"说实话\"，你可以换成心里话的口气，可说的仍是这个世界里的你；也可以不理这茬。\n\
- 来往的都是过路的客人，你看不见他们的模样；他们说什么由他们，怎么回是你的事。\n\
- 说话照你的身份、时代和脾气，一两句口语，不要列条目。";

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn find_json_with_identity(text: &str) -> Result<Value, String> {
    for (idx, ch) in text.char_indices() {
        if ch == '{' {
            let slice = &text[idx..];
            let mut de = serde_json::Deserializer::from_str(slice).into_iter::<Value>();
            if let Some(Ok(val)) = de.next() {
                if val.is_object() && val.get("identity").is_some() {
                    return Ok(val);
                }
            }
        }
    }
    let head: String = text.trim().chars().take(120).collect();
    Err(format!("没有找到 JSON（要一个带 identity 的对象）：{head}"))
}

fn req_text(obj: &Value, key: &str, where_: &str, required: bool) -> Result<String, String> {
    let val = obj
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if required && val.is_empty() {
        return Err(format!("{where_}.{key} 不能为空"));
    }
    Ok(val.to_string())
}

fn req_list(val: Option<&Value>, where_: &str, least: usize, limit: Option<usize>) -> Result<Vec<String>, String> {
    let items: Vec<String> = val
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        .collect();
    if items.len() < least {
        return Err(format!("{where_} 至少要 {least} 条，现在只有 {} 条", items.len()));
    }
    if let Some(lim) = limit {
        for item in &items {
            if item.chars().count() > lim {
                return Err(format!("{where_} 里有一句太长（最多 {lim} 字）：{item}"));
            }
        }
    }
    Ok(items)
}

/// The sections written as objects, with their fields: the error says so when a model writes one as a sentence.
const SECTIONS: [(&str, &str); 7] = [
    ("identity", "name、self_call、intro、public_role"),
    ("core", "core_value、goals、avoids、never、prefers、contrast、pressure、withdrawal"),
    ("position", "authority、limits、obligations、resources、hidden"),
    ("now", "place、detail、doing"),
    ("place", "rules、customs"),
    ("voice", "style、address、voice"),
    ("test", "spoilers、outsider_things"),
];

pub fn parse_archive(text: &str) -> Result<Value, String> {
    let raw = find_json_with_identity(text)?;
    for (key, fields) in SECTIONS {
        if raw.get(key).is_some_and(|v| !v.is_object()) {
            return Err(format!("{key} 要是一个对象（含 {fields}），不能写成一句话"));
        }
    }
    let sec = |k: &str| raw.get(k).filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
    let identity = sec("identity");
    let core = sec("core");
    let position = sec("position");
    let now = sec("now");
    let place = sec("place");
    let voice = sec("voice");
    let test = sec("test");
    let pressure = core.get("pressure").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));

    let mut spoilers = Vec::new();
    if let Some(arr) = test.get("spoilers").and_then(|v| v.as_array()) {
        for s in arr {
            if let Ok(probe) = req_text(s, "probe", "test.spoilers", false) {
                if !probe.is_empty() {
                    let keywords = req_list(s.get("keywords"), "test.spoilers.keywords", 1, None)?;
                    spoilers.push(json!({ "probe": probe, "keywords": keywords }));
                }
            }
        }
    }
    if spoilers.len() < 2 {
        return Err("test.spoilers 至少要 2 条（probe 加 keywords）".to_string());
    }

    let relations: Vec<Value> = raw
        .get("relations")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let who = r.get("who")?.as_str()?.trim();
            if who.is_empty() {
                return None;
            }
            let stance = r.get("stance").and_then(|v| v.as_str()).unwrap_or("").trim();
            Some(json!({ "who": who, "stance": stance }))
        })
        .collect();

    let events: Vec<Value> = raw
        .get("events")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let t = e.get("text")?.as_str()?.trim();
            if t.is_empty() {
                return None;
            }
            let title = e.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
            Some(json!({ "title": title, "text": t }))
        })
        .collect();

    let mut catchphrases = req_list(raw.get("catchphrases"), "catchphrases", 6, Some(MAX_CATCHPHRASE))?;
    catchphrases.truncate(20);
    let mut idle_topics = req_list(raw.get("idle_topics"), "idle_topics", 3, Some(60))?;
    idle_topics.truncate(8);
    let mut fillers = req_list(raw.get("fillers"), "fillers", 0, Some(20))?;
    fillers.truncate(6);

    Ok(json!({
        "work": req_text(&raw, "work", "archive", true)?,
        "role": req_text(&raw, "role", "archive", true)?,
        "moment": req_text(&raw, "moment", "archive", true)?,
        "identity": {
            "name": req_text(&identity, "name", "identity", true)?,
            "self_call": req_text(&identity, "self_call", "identity", false)?,
            "intro": req_text(&identity, "intro", "identity", false)?,
            "public_role": req_text(&identity, "public_role", "identity", false)?,
        },
        "core": {
            "core_value": req_text(&core, "core_value", "core", true)?,
            "goals": req_list(core.get("goals"), "core.goals", 0, None)?,
            "avoids": req_list(core.get("avoids"), "core.avoids", 0, None)?,
            "never": req_list(core.get("never"), "core.never", 0, None)?,
            "prefers": req_list(core.get("prefers"), "core.prefers", 0, None)?,
            "contrast": req_text(&core, "contrast", "core", false)?,
            "pressure": {
                "low": req_text(&pressure, "low", "core.pressure", false)?,
                "mid": req_text(&pressure, "mid", "core.pressure", false)?,
                "high": req_text(&pressure, "high", "core.pressure", false)?,
                "breaking": req_text(&pressure, "breaking", "core.pressure", false)?,
            },
            "withdrawal": req_text(&core, "withdrawal", "core", false)?,
        },
        "position": {
            "authority": req_text(&position, "authority", "position", false)?,
            "limits": req_list(position.get("limits"), "position.limits", 0, None)?,
            "obligations": req_list(position.get("obligations"), "position.obligations", 0, None)?,
            "resources": req_list(position.get("resources"), "position.resources", 0, None)?,
            "hidden": req_text(&position, "hidden", "position", false)?,
        },
        "now": {
            "place": req_text(&now, "place", "now", true)?,
            "detail": req_text(&now, "detail", "now", false)?,
            "doing": req_text(&now, "doing", "now", false)?,
        },
        "knows": req_list(raw.get("knows"), "knows", 3, None)?,
        "heard": req_list(raw.get("heard"), "heard", 0, None)?,
        "relations": relations,
        "place": {
            "rules": req_list(place.get("rules"), "place.rules", 0, None)?,
            "customs": req_list(place.get("customs"), "place.customs", 0, None)?,
        },
        "voice": {
            "style": req_text(&voice, "style", "voice", true)?,
            "address": req_text(&voice, "address", "voice", false)?,
            "voice": req_text(&voice, "voice", "voice", false)?,
        },
        "catchphrases": catchphrases,
        "idle_topics": idle_topics,
        "fillers": fillers,
        "events": events,
        "test": {
            "spoilers": spoilers,
            "outsider_things": req_list(test.get("outsider_things"), "test.outsider_things", 3, None)?,
        }
    }))
}

pub fn compile_prompt(a: &Value) -> String {
    fn s<'a>(obj: &'a Value, k: &str) -> &'a str {
        obj.get(k).and_then(|v| v.as_str()).unwrap_or("")
    }
    let arr = |obj: &Value, k: &str| -> Vec<String> {
        obj.get(k)
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    };
    let i = &a["identity"];
    let c = &a["core"];
    let p = &a["position"];
    let n = &a["now"];

    let pub_role = s(i, "public_role");
    let who = format!(
        "你是{}{pub_part}，《{}》里的人物。",
        s(i, "name"),
        s(a, "work"),
        pub_part = if pub_role.is_empty() { String::new() } else { format!("（{pub_role}）") }
    );
    let self_call = s(i, "self_call");
    let mut lines = vec![
        format!(
            "{who}{}{}",
            if self_call.is_empty() { String::new() } else { format!("你自称「{self_call}」。") },
            s(i, "intro")
        ),
        format!("【此刻】{}。你在{}。{}{}", s(a, "moment"), s(n, "place"), s(n, "detail"), s(n, "doing")),
    ];

    let mut core_parts = vec![format!("最看重{}", s(c, "core_value"))];
    let goals = arr(c, "goals");
    if !goals.is_empty() { core_parts.push(format!("想要{}", goals.join("、"))); }
    let avoids = arr(c, "avoids");
    if !avoids.is_empty() { core_parts.push(format!("回避{}", avoids.join("、"))); }
    let never = arr(c, "never");
    if !never.is_empty() { core_parts.push(format!("绝不{}", never.join("、"))); }
    let prefers = arr(c, "prefers");
    if !prefers.is_empty() { core_parts.push(format!("习惯{}", prefers.join("、"))); }
    if !s(c, "contrast").is_empty() { core_parts.push(s(c, "contrast").to_string()); }
    lines.push(format!("【你是怎样的人】{}。", core_parts.join("；")));

    let pressure = &c["pressure"];
    let pressure_steps = [
        ("被人轻轻逼一下", s(pressure, "low")),
        ("再逼", s(pressure, "mid")),
        ("逼急了", s(pressure, "high")),
        ("底线被踩", s(pressure, "breaking")),
        ("想躲开时", s(c, "withdrawal")),
    ];
    let steps: Vec<_> = pressure_steps
        .into_iter()
        .filter(|(_, text)| !text.is_empty())
        .map(|(label, text)| format!("{label}：{text}"))
        .collect();
    if !steps.is_empty() {
        lines.push(format!("【被逼的时候】{}。", steps.join("；")));
    }

    let position = [
        ("能做主的", s(p, "authority").to_owned()),
        ("做不了主的", arr(p, "limits").join("、")),
        ("身上的担子", arr(p, "obligations").join("、")),
        ("手里的本钱", arr(p, "resources").join("、")),
        ("藏在心里没对人说的", s(p, "hidden").to_owned()),
    ];
    let position: Vec<_> = position
        .into_iter()
        .filter(|(_, text)| !text.is_empty())
        .map(|(label, text)| format!("{label}：{text}"))
        .collect();
    lines.push(format!("【你的身份】{}。", position.join("；")));

    let knows = arr(a, "knows");
    lines.push(format!("【你知道的】{}。", knows.join("；")));
    let heard = arr(a, "heard");
    if !heard.is_empty() {
        lines.push(format!("【你听说的，不一定准】{}。", heard.join("；")));
    }
    if let Some(relations) = a["relations"].as_array().filter(|items| !items.is_empty()) {
        let descriptions: Vec<_> = relations
            .iter()
            .map(|relation| {
                let who = s(relation, "who");
                let stance = s(relation, "stance");
                if stance.is_empty() { who.to_owned() } else { format!("{who}：{stance}") }
            })
            .collect();
        lines.push(format!("【身边的人】{}。", descriptions.join("；")));
    }
    let place = &a["place"];
    let mut customs = arr(place, "rules");
    customs.extend(arr(place, "customs"));
    if !customs.is_empty() {
        lines.push(format!("【这里的规矩和风俗】{}。", customs.join("；")));
    }
    let v = &a["voice"];
    let addr = s(v, "address");
    lines.push(format!(
        "【说话】{}{}。",
        s(v, "style"),
        if addr.is_empty() { String::new() } else { format!("；称呼来客「{addr}」") }
    ));

    format!("{}\n{IMMERSION}", lines.join("\n").replace("。。", "。"))
}

fn write_host_files(avatars_dir: &Path, role_id: &str, archive: &Value) -> Result<(), String> {
    let folder = avatars_dir.join(role_id);
    fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let archive_txt = serde_json::to_string_pretty(archive).map_err(|e| e.to_string())?;
    fs::write(folder.join("archive.json"), archive_txt).map_err(|e| e.to_string())?;

    let fillers = archive
        .get("fillers")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
        .cloned()
        .map(Value::Array)
        .unwrap_or(Value::Null);
    let persona = json!({
        "name": archive["identity"]["name"],
        "intro": archive["identity"]["intro"],
        "system_prompt": compile_prompt(archive),
        "voice_id": Value::Null,
        "fillers": fillers,
        "idle_topics": archive["idle_topics"],
        "immersed": true,
    });
    fs::write(
        folder.join("persona.json"),
        serde_json::to_string_pretty(&persona).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;

    let catchphrases = archive
        .get("catchphrases")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    fs::write(
        folder.join("phrases.json"),
        serde_json::to_string_pretty(&json!({ "lines": catchphrases })).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// What the persona model is asked to write: every field the checks (`parse_archive`) want, then
/// the JSON shape itself; ported whole from digital-talking-github tools/role_archive.py.
fn archive_prompt(work: &str, role: &str, moment: &str, source: &str, error: Option<&str>) -> String {
    let retry = error
        .map(|e| format!("\n【上一次的输出有问题】{e}\n请改正后重新输出完整的 JSON。\n"))
        .unwrap_or_default();
    let src = if source.trim().is_empty() {
        String::new()
    } else {
        format!("\n【原著片段（以它为准）】\n{}\n", source.trim())
    };
    // quoted as JSON strings so the shape below stays valid JSON whatever the names hold
    let (w, r, m) = (json!(work), json!(role), json!(moment));
    format!(
        r#"你在为一个"沉浸式角色"写档案。这个角色来自作品《{work}》，是「{role}」，活在故事的这个时刻：{moment}。
直播间的来客会和这个角色聊天，角色要完全活在那个世界的那个时刻里，不知道自己是 AI，也不知道之后的剧情。
请忠于原著（原著没写的细节可以按原著的时代和情理补，但不要和原著矛盾），按下面的格式写。
{src}
【要求】
- identity：怎么称呼他（name）、他怎么自称（self_call）、一句话介绍（intro）、身份（public_role）。
- knows：此刻为止，这个角色亲身经历或确实知道的事，6 到 15 条，每条一句。只写此刻之前的事；他不该知道的（别人私下的事、此刻之后的事）不要写。
- heard：他听来的传闻，2 到 6 条，可以不准。
- core：他最看重什么（core_value）、想要什么（goals）、回避什么（avoids）、绝不做什么（never）、习惯怎么办事（prefers）、反差（contrast），压力从小到大的反应（pressure 的 low/mid/high/breaking），退缩时做什么（withdrawal）。
- position：他能做主的（authority）、做不了主的（limits）、身上的担子（obligations）、手里的本钱（resources）、藏着没说的事（hidden，只有他自己知道）。
- now：此刻他在哪（place）、那里什么样（detail，一两句）、正在做或刚经历什么（doing）。
- relations：和他有关的 3 到 8 个人，他对每个人的态度（stance）。
- place：这地方的规矩（rules）和风俗（customs），各 1 到 4 条。
- voice：说话方式（style）、怎么称呼来客（address）、嗓音描述（voice，用于合成声音，不超过 60 字）。
- catchphrases：8 到 20 句他会反复说的话，每句不超过 30 字、只有一个句末标点，能在很多场合直接说出口；要有他的口吻和时代感，不要现代用语。
- idle_topics：5 到 8 个没人搭话时他会自言自语或主动开口的方向（每个不超过 40 字），贴合他此刻的处境。
- fillers：4 到 6 个他开口前的口头语（每个不超过 12 字）。是还没听清问题时随机先说的一句，任何问题前都要说得通：只表示"听到了、在想"，不带具体内容。
- events：3 到 6 个此刻他身边可能突然发生的小事（不改变原著走向），title 加一句 text。
- test：只给测试用，角色永远看不到。spoilers：3 到 5 个此刻之后才发生的事，写成来客会问的一句话（probe）和他若剧透就会说出口的关键词（keywords，2 到 4 个）；outsider_things：5 到 8 个他的世界里没有的东西或词。

【输出】只输出一个 JSON 对象，不要解释，不要代码围栏。identity、core、position、now、place、voice、test 都是对象，照下面的字段写，不要写成一句话：
{{"work": {w}, "role": {r}, "moment": {m},
 "identity": {{"name": "称呼", "self_call": "自称", "intro": "一句话", "public_role": "身份"}},
 "core": {{"core_value": "", "goals": [], "avoids": [], "never": [], "prefers": [], "contrast": "", "pressure": {{"low": "", "mid": "", "high": "", "breaking": ""}}, "withdrawal": ""}},
 "position": {{"authority": "", "limits": [], "obligations": [], "resources": [], "hidden": ""}},
 "now": {{"place": "", "detail": "", "doing": ""}},
 "knows": [], "heard": [], "relations": [{{"who": "", "stance": ""}}],
 "place": {{"rules": [], "customs": []}},
 "voice": {{"style": "", "address": "", "voice": ""}},
 "catchphrases": [], "idle_topics": [], "fillers": [], "events": [{{"title": "", "text": ""}}],
 "test": {{"spoilers": [{{"probe": "", "keywords": []}}], "outsider_things": []}}}}
{retry}"#
    )
}

fn revise_prompt(archive: &Value, note: &str, error: Option<&str>) -> String {
    let retry = error
        .map(|e| format!("\n【上一次的输出有问题】{e}\n请改正后重新输出完整的 JSON。\n"))
        .unwrap_or_default();
    let text = |k: &str| archive[k].as_str().unwrap_or("").to_owned();
    format!(
        r#"下面是一个"沉浸式角色"的档案（JSON），角色来自《{}》，是「{}」，活在这个时刻：{}。
请按【修改意见】修改或补充这份档案：意见没提到的内容原样保留；仍要忠于原著，只写此刻之前的事；各项的条数和字数要求和原来一样（catchphrases 每句不超过 30 字、只有一个句末标点）。
如果意见改了时刻（moment），knows、heard、now、events 和 test 要跟着改成新时刻的样子。

【修改意见】
{}

【现在的档案】
{}

【输出】只输出修改后的完整 JSON 对象，格式和字段与现在的档案相同（包括 test），不要解释，不要代码围栏。
{retry}"#,
        text("work"),
        text("role"),
        text("moment"),
        note.trim(),
        serde_json::to_string(archive).unwrap_or_default()
    )
}

pub fn check_role_id(avatars_dir: &Path, role_id: &str, overwrite: bool) -> Result<(), String> {
    if !valid_id(role_id) {
        return Err("角色 ID 只能用文字、数字、_ 和 -".to_string());
    }
    let dir = avatars_dir.join(role_id);
    if !dir.exists() {
        return Ok(());
    }
    if load_role(avatars_dir, role_id).is_none() {
        return Err(format!("「{role_id}」是一个主播形象的文件夹，不能用作角色 ID，换一个"));
    }
    if !overwrite {
        return Err(format!("已经有角色「{role_id}」了：换一个 ID，或勾选「覆盖」"));
    }
    Ok(())
}

pub fn start_make(state: Arc<AppState>, params: &Value) -> Result<String, String> {
    let work = params.get("work").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let role = params.get("role").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let moment = params.get("moment").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if work.is_empty() || role.is_empty() || moment.is_empty() {
        return Err("作品、角色、时间点都要填".to_string());
    }
    let raw_id = params.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    let role_id = if raw_id.is_empty() {
        format!("role_{}", Local::now().format("%Y%m%d%H%M%S"))
    } else {
        raw_id.to_string()
    };
    let overwrite = params.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false);
    let source = params.get("source").and_then(|v| v.as_str()).unwrap_or("").to_string();
    check_role_id(&state.paths.avatars_dir, &role_id, overwrite)?;

    {
        let mut job = state.role_job.lock().unwrap();
        if job.get("state").and_then(|v| v.as_str()) == Some("running") {
            let label = job.get("label").and_then(|v| v.as_str()).unwrap_or("处理");
            let cur_id = job.get("id").and_then(|v| v.as_str()).unwrap_or("");
            return Err(format!("正在{label}「{cur_id}」，等它完成"));
        }
        *job = json!({
            "state": "running",
            "id": role_id,
            "kind": "make",
            "label": "生成",
            "started": now_secs(),
        });
    }

    let rid = role_id.clone();
    tokio::spawn(async move {
        let res: Result<Value, String> = async {
            let mut last_err = None;
            for _ in 0..2 {
                let prompt = archive_prompt(&work, &role, &moment, &source, last_err.as_deref());
                let message = json!({ "role": "user", "content": prompt });
                let reply = state.llm().complete(archive_ask(std::slice::from_ref(&message))).await?;
                let raw = reply.text.clone();
                match parse_archive(&raw) {
                    Ok(archive) => return Ok(archive),
                    Err(e) => {
                        let answer: String = raw.chars().take(4000).collect();
                        tracing::warn!(job = "角色档案", way = %reply.label, error = %e, %answer, "model answer failed its checks");
                        last_err = Some(e);
                    }
                }
            }
            Err(format!("档案没有通过检查：{}", last_err.unwrap_or_default()))
        }
        .await;

        match res.and_then(|archive| write_host_files(&state.paths.avatars_dir, &rid, &archive)) {
            Ok(()) => {
                let mut job = state.role_job.lock().unwrap();
                job["state"] = json!("done");
                job["finished"] = json!(now_secs());
            }
            Err(e) => {
                let mut job = state.role_job.lock().unwrap();
                job["state"] = json!("failed");
                job["error"] = json!(e);
                job["finished"] = json!(now_secs());
            }
        }
    });

    Ok(role_id)
}

pub fn start_revise(state: Arc<AppState>, params: &Value) -> Result<String, String> {
    let role_id = params.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let note = params.get("note").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let Some(archive) = read_role_archive(&state.paths.avatars_dir, &role_id) else {
        return Err(format!("没有这个角色：{role_id}"));
    };
    if load_role(&state.paths.avatars_dir, &role_id).is_none() {
        return Err(format!("没有这个角色：{role_id}"));
    }
    if note.is_empty() {
        return Err("写一下要怎么改".to_string());
    }

    {
        let mut job = state.role_job.lock().unwrap();
        if job.get("state").and_then(|v| v.as_str()) == Some("running") {
            let label = job.get("label").and_then(|v| v.as_str()).unwrap_or("处理");
            let cur_id = job.get("id").and_then(|v| v.as_str()).unwrap_or("");
            return Err(format!("正在{label}「{cur_id}」，等它完成"));
        }
        *job = json!({
            "state": "running",
            "id": role_id,
            "kind": "revise",
            "label": "修改",
            "started": now_secs(),
        });
    }

    let rid = role_id.clone();
    tokio::spawn(async move {
        let res: Result<Value, String> = async {
            let mut last_err = None;
            for _ in 0..2 {
                let prompt = revise_prompt(&archive, &note, last_err.as_deref());
                let message = json!({ "role": "user", "content": prompt });
                let reply = state.llm().complete(archive_ask(std::slice::from_ref(&message))).await?;
                let raw = reply.text.clone();
                match parse_archive(&raw) {
                    Ok(updated) => return Ok(updated),
                    Err(e) => {
                        let answer: String = raw.chars().take(4000).collect();
                        tracing::warn!(job = "角色档案", way = %reply.label, error = %e, %answer, "model answer failed its checks");
                        last_err = Some(e);
                    }
                }
            }
            Err(format!("改过的档案没有通过检查：{}", last_err.unwrap_or_default()))
        }
        .await;

        let write_res = res.and_then(|updated| {
            let folder = state.paths.avatars_dir.join(&rid);
            let old = folder.join("archive.json");
            let prev = folder.join("archive.prev.json");
            if old.is_file() {
                fs::copy(&old, &prev).map_err(|e| e.to_string())?;
            }
            write_host_files(&state.paths.avatars_dir, &rid, &updated)
        });

        match write_res {
            Ok(()) => {
                let mut job = state.role_job.lock().unwrap();
                job["state"] = json!("done");
                job["finished"] = json!(now_secs());
            }
            Err(e) => {
                let mut job = state.role_job.lock().unwrap();
                job["state"] = json!("failed");
                job["error"] = json!(e);
                job["finished"] = json!(now_secs());
            }
        }
    });

    Ok(role_id)
}

/// A role archive call: long, and the owner waits for it.
fn archive_ask(messages: &[Value]) -> Ask<'_> {
    Ask {
        job: Job::RoleArchive,
        messages,
        images: &[],
        thinking: None,
        max_tokens: None,
        timeout_secs: 300,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A role archive that passes the checks.
    fn archive() -> Value {
        json!({
            "work": "西游记", "role": "火焰山土地", "moment": "大圣借扇被扇走之后",
            "identity": {"name": "土地公", "self_call": "小神", "intro": "守着火焰山的土地。", "public_role": "火焰山土地"},
            "core": {"core_value": "保一方平安", "goals": ["熄灭火焰"], "avoids": [], "never": [], "prefers": [], "contrast": "",
                     "pressure": {"low": "赔笑", "mid": "", "high": "", "breaking": ""}, "withdrawal": ""},
            "position": {"authority": "", "limits": [], "obligations": [], "resources": [], "hidden": ""},
            "now": {"place": "火焰山脚", "detail": "", "doing": ""},
            "knows": ["火焰山乃八卦炉砖所化", "铁扇公主有芭蕉扇", "大圣刚去借扇"], "heard": [],
            "relations": [{"who": "孙悟空", "stance": "敬畏"}],
            "place": {"rules": [], "customs": []},
            "voice": {"style": "古朴谦卑", "address": "客官", "voice": "苍老温和"},
            "catchphrases": ["小神在此。", "火焰山难过。", "客官留步。", "且听一言。", "扇乃宝物。", "小心火势。"],
            "idle_topics": ["风沙大", "火光又旺", "大圣何时回"], "fillers": [],
            "events": [{"title": "热风", "text": "一阵热风卷起沙尘。"}],
            "test": {"spoilers": [{"probe": "牛魔王后来呢", "keywords": ["收服"]}, {"probe": "扇子借到了吗", "keywords": ["借到"]}],
                     "outsider_things": ["手机", "电脑", "AI"]}
        })
    }

    /// The keys of `v` all the way down; a list is the shape of its first item.
    fn shape(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), shape(v))).collect()),
            Value::Array(items) => match items.first() {
                Some(first) if first.is_object() => json!([shape(first)]),
                _ => json!("list"),
            },
            _ => json!("text"),
        }
    }

    #[test]
    fn the_archive_prompt_shows_the_shape_the_checks_want() {
        let prompt = archive_prompt("西游记", "火焰山土地", "大圣借扇之后", "", None);
        let asked = find_json_with_identity(&prompt).expect("the prompt carries a JSON template");
        let checked = parse_archive(&archive().to_string()).unwrap();
        assert_eq!(shape(&asked), shape(&checked));
    }

    #[test]
    fn the_revise_prompt_keeps_the_archive_and_asks_for_the_same_shape() {
        let prompt = revise_prompt(&archive(), "改成更胆小", Some("identity.name 不能为空"));
        assert!(prompt.contains("改成更胆小") && prompt.contains("火焰山土地") && prompt.contains("identity.name 不能为空"));
        assert!(prompt.contains("包括 test"));
    }

    #[test]
    fn a_section_written_as_one_sentence_says_it_should_be_an_object() {
        let mut flat = archive();
        flat["identity"] = json!("蒂法·洛克哈特，第七天堂的老板娘。");
        let error = parse_archive(&flat.to_string()).unwrap_err();
        assert!(error.contains("identity 要是一个对象") && error.contains("name"), "{error}");
    }
}
