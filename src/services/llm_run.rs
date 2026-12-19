//! The one way model calls outside the host's talk are made: to Pi or the API in the order
//! llm_route plans, asking the owner before a job they wait for moves from Pi to the paid API
//! (docs/plan-llm-routing.md, stage 3).

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::{
    claw::{client::PiHarness, pi_auth::PiAuthManager, pi_client::PiImage},
    data::settings::{HostMode, SettingsStore, pi_provider_spec, provider_spec},
    services::{
        llm,
        llm_route::{self, Failure, Fault, Job, PiCooldown, Via, Way},
    },
};

/// How long a job waits for the owner to say whether to use the API before giving up.
pub const ASK_WAIT: Duration = Duration::from_secs(600);

/// What is known about the ways since the settings were last saved.
#[derive(Debug, Default)]
pub struct Health {
    pub pi: PiCooldown,
    /// API providers whose key failed (invalid, no balance): not tried until the settings change
    api: HashMap<String, Fault>,
    /// the Pi login the cooldown was for: a new login ends it
    pi_login: u64,
    /// the last time a live job went on without Pi, and why
    pub last_fallback: Option<(f64, String)>,
}

impl Health {
    /// The settings were saved: try every way again.
    pub fn clear(&mut self) {
        let pi_login = self.pi_login;
        *self = Self {
            pi_login,
            ..Self::default()
        };
    }
}

/// A job waiting for the owner to say whether to go on with the API.
struct Pending {
    job: Job,
    reason: String,
    since: f64,
    answer: oneshot::Sender<bool>,
}

/// The owner's yes or no before a job they started moves from Pi to the API.
#[derive(Default)]
pub struct AskDesk {
    next: AtomicU64,
    pending: Mutex<HashMap<u64, Pending>>,
}

impl AskDesk {
    /// Waits for the owner's answer; no answer within `wait` is a no.
    pub async fn ask(&self, job: Job, reason: String, wait: Duration) -> bool {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let (answer, answered) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            id,
            Pending {
                job,
                reason,
                since: now_secs(),
                answer,
            },
        );
        let yes = matches!(tokio::time::timeout(wait, answered).await, Ok(Ok(true)));
        self.pending.lock().unwrap().remove(&id);
        yes
    }

    /// The questions waiting: [{id, job, reason, since}].
    pub fn list(&self) -> Value {
        let pending = self.pending.lock().unwrap();
        let mut list: Vec<_> = pending
            .iter()
            .map(|(id, p)| json!({"id": id, "job": p.job.label(), "reason": p.reason, "since": p.since}))
            .collect();
        list.sort_by_key(|item| item["id"].as_u64());
        Value::Array(list)
    }

    /// False when nothing waits under `id` any more.
    pub fn answer(&self, id: u64, use_api: bool) -> bool {
        match self.pending.lock().unwrap().remove(&id) {
            Some(pending) => pending.answer.send(use_api).is_ok(),
            None => false,
        }
    }
}

/// One model call.
pub struct Ask<'a> {
    pub job: Job,
    /// Chat Completions messages; on Pi their text becomes the prompt and their data: pictures go along
    pub messages: &'a [Value],
    /// pictures for the last message, sent only on a way that can see them
    pub images: &'a [PiImage],
    pub thinking: Option<&'a str>,
    pub max_tokens: Option<u32>,
    pub timeout_secs: u64,
}

/// A model's answer and the way it came.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub text: String,
    pub via: Via,
    pub label: String,
}

impl Reply {
    /// What the owner is told when this answer failed a caller's checks (`why`).
    pub fn bad_answer(&self, job: Job, why: &str) -> String {
        llm_route::explain(
            job,
            &[Failure {
                via: self.via,
                label: self.label.clone(),
                fault: Fault::BadAnswer,
                detail: why.into(),
            }],
        )
    }
}

/// What a model call needs: cheap to clone into a spawned task.
#[derive(Clone)]
pub struct Llm {
    pub settings: Arc<SettingsStore>,
    pub pi_auth: Arc<PiAuthManager>,
    pub pi: Arc<PiHarness>,
    pub health: Arc<Mutex<Health>>,
    pub asks: Arc<AskDesk>,
}

impl Llm {
    /// Extra instructions used alongside Pi's SYSTEM.md when Pi takes over.
    pub(crate) fn instruction(&self, group: &str, field: &str, default: &str) -> String {
        if self.settings.host_mode(None) == HostMode::Pi {
            self.pi.prompts.text(group, field, default)
        } else {
            default.to_owned()
        }
    }

    /// The ways `job` could go as set up now: Pi only when it takes over.
    pub fn ways(&self, job: Job) -> Vec<Way> {
        let settings = self.settings.load();
        let mut ways = Vec::new();
        if settings.host_mode == HostMode::Pi {
            let pi = &settings.pi;
            let spec = pi_provider_spec(&pi.provider);
            let name = spec.map_or(pi.provider.as_str(), |spec| spec.name);
            let ready = self
                .pi_auth
                .ensure_provider_ready(&pi.provider)
                .map_err(|_| Fault::NotLoggedIn)
                .and_then(|()| self.pi_ready())
                // Pi searches with its web_search tool, which the owner can turn off.
                .and_then(|()| match job {
                    Job::Search if !pi.tools.web_search => Err(Fault::NoWebSearch),
                    _ => Ok(()),
                });
            ways.push(Way {
                via: Via::Pi,
                label: format!("Pi（{name} · {}）", pi.model),
                vision: spec.is_some_and(|spec| self.pi_auth.model_has_vision(spec, &pi.model)),
                ready,
            });
        }
        let role = self.settings.role(job.role(), Some(&settings));
        let spec = provider_spec(&role.provider);
        let ready = if self
            .settings
            .key(&role.provider, Some(&settings))
            .is_empty()
        {
            Err(Fault::NotSet)
        } else {
            match self.health.lock().unwrap().api.get(&role.provider) {
                Some(fault) => Err(*fault),
                None => Ok(()),
            }
        };
        ways.push(Way {
            via: Via::Api,
            label: format!(
                "API（{} · {}）",
                spec.map_or(role.provider.as_str(), |s| s.name),
                role.model
            ),
            vision: spec.is_some_and(|spec| spec.vision),
            ready,
        });
        ways
    }

    /// Which way each job goes now, for the pages: {job key: route}, see `route`.
    pub fn routes(&self) -> Value {
        Value::Object(
            Job::ALL
                .iter()
                .map(|&job| (job.key().to_owned(), self.route(job)))
                .collect(),
        )
    }

    /// {label, ready, via, way, vision, backup, asks, problem}: the way tried first (and whether it
    /// sees pictures) and the one after it, whether the owner is asked before the second, and what
    /// to set up when there is none.
    pub fn route(&self, job: Job) -> Value {
        let plan = llm_route::plan(job, self.ways(job));
        let first = plan.ways.first();
        let via = first.map(|way| match way.via {
            Via::Pi => "pi",
            Via::Api => "api",
        });
        json!({
            "label": job.label(),
            "ready": first.is_some(),
            "via": via,
            "way": first.map(|way| &way.label),
            "vision": first.is_some_and(|way| way.vision),
            "backup": plan.ways.get(1).map(|way| &way.label),
            "asks": plan.asks(job),
            "problem": first.is_none().then(|| llm_route::unavailable(job, &plan.left_out)),
        })
    }

    /// Why the host's talk should skip Pi this turn: Pi is being left alone after failing (out of
    /// quota, logged out) and the API works. None when Pi is to be tried. Only the cooldown counts
    /// here: a login check fails at once, so trying Pi costs the turn nothing.
    pub fn host_pi_paused(&self) -> Option<String> {
        let fault = self.pi_ready().err()?;
        let ways = self.ways(Job::HostChat);
        let pi = ways.iter().find(|way| way.via == Via::Pi)?;
        let api = ways
            .iter()
            .find(|way| way.via == Via::Api && way.ready.is_ok())?;
        let failure = Failure {
            via: Via::Pi,
            label: pi.label.clone(),
            fault,
            detail: String::new(),
        };
        Some(format!(
            "{}\n这一轮先用 {} 回复。",
            llm_route::explain(Job::HostChat, &[failure]),
            api.label
        ))
    }

    /// A host turn on Pi failed with `detail`: Pi may be left alone for a while.
    pub fn pi_failed(&self, detail: &str) {
        let fault = llm_route::pi_fault(detail);
        self.health.lock().unwrap().pi.failed(fault, Instant::now());
    }

    pub fn pi_succeeded(&self) {
        self.health.lock().unwrap().pi.succeeded();
    }

    /// Pi may be tried now: not cooling down, or logged in again since it began.
    fn pi_ready(&self) -> Result<(), Fault> {
        let login = self.pi_auth.auth_generation();
        let mut health = self.health.lock().unwrap();
        if health.pi_login != login {
            health.pi_login = login;
            health.pi = PiCooldown::default();
        }
        health.pi.ready(Instant::now())
    }

    /// Runs `ask` on the first way that works. Err is what to tell the owner (llm_route::explain).
    pub async fn complete(&self, ask: Ask<'_>) -> Result<Reply, String> {
        let job = ask.job;
        let plan = llm_route::plan(job, self.ways(job));
        if plan.ways.is_empty() {
            return Err(llm_route::unavailable(job, &plan.left_out));
        }
        let mut failures = plan.left_out.clone();
        for (index, way) in plan.ways.iter().enumerate() {
            if plan.ask_before(job, index) {
                let reason = llm_route::pi_unusable(job, &failures);
                if !self.asks.ask(job, reason.clone(), ASK_WAIT).await {
                    return Err(format!("{reason}\n没有改用 API。"));
                }
            } else if index > 0 && job.live() {
                let note = format!(
                    "{}：{} 不可用，改用 {}",
                    job.label(),
                    plan.ways[index - 1].label,
                    way.label
                );
                tracing::warn!(job = job.label(), "{note}");
                self.health.lock().unwrap().last_fallback = Some((now_secs(), note));
            }
            match self.try_way(way, &ask).await {
                Ok(text) => {
                    return Ok(Reply {
                        text,
                        via: way.via,
                        label: way.label.clone(),
                    });
                }
                Err(detail) => {
                    let fault = self.failed(way.via, job, &detail);
                    tracing::warn!(job = job.label(), way = %way.label, ?fault, %detail, "model call failed");
                    failures.push(Failure {
                        via: way.via,
                        label: way.label.clone(),
                        fault,
                        detail,
                    });
                }
            }
        }
        Err(llm_route::explain(job, &failures))
    }

    async fn try_way(&self, way: &Way, ask: &Ask<'_>) -> Result<String, String> {
        let timeout = Duration::from_secs(ask.timeout_secs);
        let result = match way.via {
            Via::Pi => {
                let (prompt, mut images) = pi_prompt(ask.messages);
                if way.vision {
                    images.extend_from_slice(ask.images);
                }
                self.pi
                    .complete_task(ask.job.role(), &prompt, &images, timeout)
                    .await
            }
            Via::Api if ask.job == Job::Search => {
                // the provider's own web search (Gemini google_search, OpenAI web_search ...)
                llm::chat_with_tools(
                    &self.settings,
                    ask.job.role(),
                    ask.messages,
                    ask.thinking,
                    ask.max_tokens,
                    None,
                    true,
                    ask.timeout_secs,
                )
                .await
                .and_then(|reply| {
                    if reply.text.trim().is_empty() {
                        Err("搜索返回了空回答".to_string())
                    } else {
                        Ok(reply.text)
                    }
                })
            }
            Via::Api => {
                let messages = with_images(ask.messages, if way.vision { ask.images } else { &[] });
                llm::complete(
                    &self.settings,
                    ask.job.role(),
                    &messages,
                    ask.thinking,
                    ask.max_tokens,
                    ask.timeout_secs,
                )
                .await
            }
        };
        if result.is_ok() {
            let mut health = self.health.lock().unwrap();
            match way.via {
                Via::Pi => health.pi.succeeded(),
                Via::Api => {
                    let provider = self.settings.role(ask.job.role(), None).provider;
                    health.api.remove(&provider);
                }
            }
        }
        result
    }

    /// Notes what went wrong on `via`, so the next call can go around it.
    fn failed(&self, via: Via, job: Job, detail: &str) -> Fault {
        let mut health = self.health.lock().unwrap();
        match via {
            Via::Pi => {
                let fault = llm_route::pi_fault(detail);
                health.pi.failed(fault, Instant::now());
                fault
            }
            Via::Api => {
                let fault = llm_route::api_fault(detail);
                if matches!(fault, Fault::KeyInvalid | Fault::NoBalance) {
                    let provider = self.settings.role(job.role(), None).provider;
                    health.api.insert(provider, fault);
                }
                fault
            }
        }
    }
}

/// `messages` with `images` added to the last one (Chat Completions `image_url` parts).
fn with_images(messages: &[Value], images: &[PiImage]) -> Vec<Value> {
    let mut messages = messages.to_vec();
    let Some(last) = messages.last_mut().filter(|_| !images.is_empty()) else {
        return messages;
    };
    let mut parts = match last["content"].take() {
        Value::String(text) => vec![json!({"type": "text", "text": text})],
        Value::Array(parts) => parts,
        _ => Vec::new(),
    };
    for image in images {
        let url = format!("data:{};base64,{}", image.mime, image.data);
        parts.push(json!({"type": "image_url", "image_url": {"url": url, "detail": "high"}}));
    }
    last["content"] = Value::Array(parts);
    messages
}

/// A Chat Completions conversation as one prompt for Pi: the texts in order, the data: pictures
/// sent along, a picture only at a web address named in the text.
pub fn pi_prompt(messages: &[Value]) -> (String, Vec<PiImage>) {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for message in messages {
        match &message["content"] {
            Value::String(text) => texts.push(text.clone()),
            Value::Array(parts) => {
                for part in parts {
                    if let Some(text) = part["text"].as_str() {
                        texts.push(text.to_owned());
                    }
                    let Some(url) = part["image_url"]["url"].as_str() else {
                        continue;
                    };
                    match url
                        .strip_prefix("data:")
                        .and_then(|rest| rest.split_once(";base64,"))
                    {
                        Some((mime, data)) => images.push(PiImage {
                            mime: mime.into(),
                            data: data.into(),
                        }),
                        None => texts.push(format!("（图片：{url}）")),
                    }
                }
            }
            _ => {}
        }
    }
    (texts.join("\n\n"), images)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversation_becomes_one_prompt_with_its_pictures() {
        let messages = [
            json!({"role": "system", "content": "只输出 JSON"}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "设计人设"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
                {"type": "image_url", "image_url": {"url": "https://example.com/a.jpg"}},
            ]}),
        ];
        let (prompt, images) = pi_prompt(&messages);
        assert_eq!(
            prompt,
            "只输出 JSON\n\n设计人设\n\n（图片：https://example.com/a.jpg）"
        );
        assert_eq!(
            images,
            [PiImage {
                mime: "image/png".into(),
                data: "QUJD".into()
            }]
        );
    }

    #[test]
    fn pictures_go_on_the_last_message() {
        let image = PiImage {
            mime: "image/jpeg".into(),
            data: "QUJD".into(),
        };
        let messages = with_images(&[json!({"role": "user", "content": "看图"})], &[image]);
        assert_eq!(
            messages[0]["content"],
            json!([
                {"type": "text", "text": "看图"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QUJD", "detail": "high"}},
            ])
        );
        let plain = with_images(&[json!({"role": "user", "content": "看图"})], &[]);
        assert_eq!(plain[0]["content"], "看图");
    }

    #[tokio::test]
    async fn an_unanswered_question_is_a_no() {
        let desk = AskDesk::default();
        assert!(
            !desk
                .ask(Job::ReadScript, "Pi 失败".into(), Duration::from_millis(20))
                .await
        );
        assert!(desk.list().as_array().unwrap().is_empty());
    }

    #[test]
    fn saving_the_settings_forgets_what_failed() {
        let mut health = Health::default();
        health.pi.failed(Fault::Quota, Instant::now());
        health.api.insert("openai".into(), Fault::KeyInvalid);
        health.clear();
        assert_eq!(health.pi.ready(Instant::now()), Ok(()));
        assert!(health.api.is_empty());
    }
}
