//! Which way a model call goes, Pi or the API, and what to tell the owner when none works
//! (docs/plan-llm-routing.md, decided with the user on 2026-12-09).
//!
//! - With Pi taking over, every job goes to Pi first, looking at a picture and web searches too
//!   (the user's choice on 2026-12-09, after measuring Pi as fast as the API for them).
//! - Only Pi set up: everything goes to Pi.
//! - A job the owner started and waits for asks before it falls back to the API (paid by the call);
//!   one that happens by itself while live falls back at once, with a notice.
//! - Pi not logged in or out of quota is left alone for a while, so a call does not first wait for
//!   Pi to fail again.

use std::time::{Duration, Instant};

/// Where a model call goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Pi,
    Api,
}

/// Why a way did not work, in the words the owner is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    NotSet,
    NotLoggedIn,
    KeyInvalid,
    NoBalance,
    Quota,
    Timeout,
    NoVision,
    /// Pi's web_search tool is turned off in the settings
    NoWebSearch,
    /// the model answered, but the answer failed our checks: nothing on the settings page fixes it
    BadAnswer,
    Other,
}

/// A job a model is called for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    HostChat,
    ReadScript,
    Work,
    RoleArchive,
    Vision,
    Search,
}

/// Does the job need to see a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picture {
    No,
    /// it works without one, worse
    Helps,
    Needs,
}

impl Job {
    pub const ALL: [Job; 6] = [
        Job::HostChat,
        Job::ReadScript,
        Job::Work,
        Job::RoleArchive,
        Job::Vision,
        Job::Search,
    ];

    /// Its name in the pages' JSON.
    pub fn key(self) -> &'static str {
        match self {
            Job::HostChat => "host_chat",
            Job::ReadScript => "read_script",
            Job::Work => "work",
            Job::RoleArchive => "role_archive",
            Job::Vision => "vision",
            Job::Search => "search",
        }
    }

    /// The settings role whose provider and model the API way uses.
    pub fn role(self) -> &'static str {
        match self {
            Job::HostChat => "chat",
            Job::ReadScript => "read",
            Job::Work => "work",
            Job::RoleArchive => "persona",
            Job::Vision => "vision",
            Job::Search => "search",
        }
    }

    /// What the owner calls it.
    pub fn label(self) -> &'static str {
        match self {
            Job::HostChat => "主播回复",
            Job::ReadScript => "照稿编排",
            Job::Work => "文件处理",
            Job::RoleArchive => "角色档案",
            Job::Vision => "看画面",
            Job::Search => "联网搜索",
        }
    }

    /// Happens by itself while live, with nobody to ask: falls back at once.
    pub fn live(self) -> bool {
        matches!(self, Job::HostChat | Job::Work | Job::Vision | Job::Search)
    }

    pub fn picture(self) -> Picture {
        match self {
            Job::Vision => Picture::Needs,
            Job::Work => Picture::Helps,
            Job::HostChat | Job::ReadScript | Job::RoleArchive | Job::Search => Picture::No,
        }
    }
}

/// One way the job could go, as set up now.
#[derive(Debug, Clone, PartialEq)]
pub struct Way {
    pub via: Via,
    /// "Pi（OpenAI 订阅 · gpt-6.1-terra）", "API（OpenAI · gpt-6.1-terra）"
    pub label: String,
    pub vision: bool,
    pub ready: Result<(), Fault>,
}

/// A way that was not tried or did not work.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub via: Via,
    pub label: String,
    pub fault: Fault,
    /// the error as it came, for the log and for Fault::Other
    pub detail: String,
}

/// The ways to try in order, and the ones left out with why.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub ways: Vec<Way>,
    pub left_out: Vec<Failure>,
}

impl Plan {
    /// Should the owner be asked before `ways[index]` runs: a job they started and wait for, about
    /// to go to the API, which is paid by the call, because Pi took over and has just failed or
    /// cannot be used now (logged out, out of quota).
    pub fn ask_before(&self, job: Job, index: usize) -> bool {
        let Some(way) = self.ways.get(index) else {
            return false;
        };
        let pi_out = match index {
            0 => self.left_out.iter().any(|failure| failure.via == Via::Pi),
            _ => self.ways[index - 1].via == Via::Pi,
        };
        !job.live() && way.via == Via::Api && pi_out
    }

    /// Will the owner be asked before the API is used.
    pub fn asks(&self, job: Job) -> bool {
        (0..self.ways.len()).any(|index| self.ask_before(job, index))
    }
}

/// The order to try `ways` in for `job`. `ways` holds Pi only when Pi takes over.
pub fn plan(job: Job, ways: Vec<Way>) -> Plan {
    let mut usable = Vec::new();
    let mut left_out = Vec::new();
    for way in ways {
        let fault = match way.ready {
            Err(fault) => Some(fault),
            Ok(()) if job.picture() == Picture::Needs && !way.vision => Some(Fault::NoVision),
            Ok(()) => None,
        };
        match fault {
            Some(fault) => left_out.push(Failure {
                via: way.via,
                label: way.label,
                fault,
                detail: String::new(),
            }),
            None => usable.push(way),
        }
    }
    usable.sort_by_key(|way| way.via != Via::Pi); // stable: the rest keep their order
    if job.picture() == Picture::Helps {
        usable.sort_by_key(|way| !way.vision);
    }
    Plan {
        ways: usable,
        left_out,
    }
}

/// What an API error from llm.rs ("{name} HTTP 401: ...", "没有 X 的 API key ...") means.
pub fn api_fault(error: &str) -> Fault {
    let lower = error.to_lowercase();
    if error.starts_with("没有") && error.contains("API key") {
        return Fault::NotSet;
    }
    let status = lower
        .split("http ")
        .nth(1)
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse::<u16>().ok());
    let out_of_money = ["insufficient_quota", "insufficient balance", "余额"]
        .iter()
        .any(|word| lower.contains(word));
    match status {
        Some(401 | 403) => Fault::KeyInvalid,
        Some(402) => Fault::NoBalance,
        Some(429) if out_of_money => Fault::NoBalance,
        Some(429) => Fault::Quota,
        _ if lower.contains("timed out") || error.contains("超时") => Fault::Timeout,
        _ => Fault::Other,
    }
}

/// What a Pi error means: Pi's own words for the ChatGPT usage limit, our readiness check's
/// ("OpenAI 订阅未登录…", "…登录已过期…", "DeepSeek 未认证…") and a timed-out turn.
pub fn pi_fault(error: &str) -> Fault {
    let lower = error.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    if has(&[
        "usage limit",
        "insufficient_quota",
        "quota exceeded",
        "rate limit",
    ]) {
        Fault::Quota
    } else if has(&["未登录", "未认证", "已过期", "not logged in"]) {
        Fault::NotLoggedIn
    } else if has(&["timed out", "超时"]) {
        Fault::Timeout
    } else {
        Fault::Other
    }
}

/// Pi left alone after failing in a way that will not mend by itself soon.
#[derive(Debug, Default)]
pub struct PiCooldown {
    until: Option<(Instant, Fault)>,
    timeouts: u32,
}

/// Not logged in, a bad key, no balance or no quota: try Pi again after this.
pub const COOL_LONG: Duration = Duration::from_secs(600);
/// Two timeouts in a row: try Pi again after this.
pub const COOL_SHORT: Duration = Duration::from_secs(300);

impl PiCooldown {
    /// Ok when Pi may be tried now, else why it is being left alone.
    pub fn ready(&self, now: Instant) -> Result<(), Fault> {
        match self.until {
            Some((until, fault)) if now < until => Err(fault),
            _ => Ok(()),
        }
    }

    pub fn failed(&mut self, fault: Fault, now: Instant) {
        match fault {
            Fault::NotSet
            | Fault::NotLoggedIn
            | Fault::KeyInvalid
            | Fault::NoBalance
            | Fault::Quota => {
                self.until = Some((now + COOL_LONG, fault));
                self.timeouts = 0;
            }
            Fault::Timeout => {
                self.timeouts += 1;
                if self.timeouts >= 2 {
                    self.until = Some((now + COOL_SHORT, fault));
                    self.timeouts = 0;
                }
            }
            // the next call may well go through
            Fault::NoVision | Fault::NoWebSearch | Fault::BadAnswer | Fault::Other => {}
        }
    }

    pub fn succeeded(&mut self) {
        *self = Self::default();
    }

    /// Logged in again, or the settings were saved.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// What the owner is told when the job could not be done: each way tried or left out and why,
/// and what to do.
pub fn explain(job: Job, failures: &[Failure]) -> String {
    tell(job, "没做成", failures)
}

/// What the owner is told when `job` has no way to go before it is tried (Plan::left_out).
pub fn unavailable(job: Job, left_out: &[Failure]) -> String {
    tell(job, "用不了", left_out)
}

/// Why `job` cannot be done on Pi, for the owner deciding whether to pay for the API instead.
pub fn pi_unusable(job: Job, failures: &[Failure]) -> String {
    tell(job, "用 Pi 做不了", failures)
}

fn tell(job: Job, outcome: &str, failures: &[Failure]) -> String {
    if failures
        .iter()
        .all(|failure| failure.fault == Fault::NotSet)
    {
        return format!(
            "{}用不了：还没有设置大模型。请在设置页选择 Pi 接管，或者填写 API key：{PI_SETTINGS}、{KEY_SETTINGS}",
            job.label()
        );
    }
    let mut text = format!("{}{outcome}：", job.label());
    let mut links = Vec::new();
    for failure in failures {
        let (why, link) = fault_words(failure);
        text.push_str(&format!("\n- {}：{why}", failure.label));
        if let Some(link) = link.filter(|link| !links.contains(link)) {
            links.push(link);
        }
    }
    if !links.is_empty() {
        text.push_str(&format!("\n去设置：{}", links.join("、")));
    }
    text
}

const PI_SETTINGS: &str = "/settings.html#h-host-mode";
const KEY_SETTINGS: &str = "/settings.html#h-keys";
const ROLE_SETTINGS: &str = "/settings.html#h-roles";

/// Why a way failed and what to do, and the part of the settings page that fixes it.
fn fault_words(failure: &Failure) -> (String, Option<&'static str>) {
    let own = match failure.via {
        Via::Pi => PI_SETTINGS,
        Via::Api => KEY_SETTINGS,
    };
    match failure.fault {
        Fault::NotSet if failure.via == Via::Api => ("没有填 key。".into(), Some(own)),
        Fault::NotSet => ("没有开启。".into(), Some(own)),
        Fault::NotLoggedIn => ("没有登录，或者登录过期了，请重新登录。".into(), Some(own)),
        Fault::KeyInvalid => ("key 无效或者没有权限，请换一个 key。".into(), Some(own)),
        Fault::NoBalance => ("余额不足，请充值或者换一个服务商。".into(), Some(own)),
        Fault::Quota => (
            "额度用完了，或者请求太频繁，请等一会儿再试。".into(),
            Some(own),
        ),
        Fault::Timeout => ("超时没有回应，请稍后重试。".into(), None),
        Fault::NoVision => (
            "这个模型看不了图，请换一个能看图的模型。".into(),
            Some(if failure.via == Via::Pi {
                PI_SETTINGS
            } else {
                ROLE_SETTINGS
            }),
        ),
        Fault::NoWebSearch => (
            "Pi 的「网络搜索」权限没有打开，请在 Pi 设置里打开。".into(),
            Some(PI_SETTINGS),
        ),
        Fault::BadAnswer => (
            format!(
                "模型的回答没通过检查（{}）。请重试一次，或者换个模型。",
                failure.detail
            ),
            None,
        ),
        Fault::Other => (format!("出错了：{}", failure.detail), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pi(ready: Result<(), Fault>) -> Way {
        Way {
            via: Via::Pi,
            label: "Pi（OpenAI 订阅 · gpt-6.1-terra）".into(),
            vision: true,
            ready,
        }
    }

    fn api(ready: Result<(), Fault>) -> Way {
        Way {
            via: Via::Api,
            label: "API（OpenAI · gpt-6.1-terra）".into(),
            vision: true,
            ready,
        }
    }

    fn order(plan: &Plan) -> Vec<Via> {
        plan.ways.iter().map(|way| way.via).collect()
    }

    #[test]
    fn with_both_ways_heavy_jobs_go_to_pi_first() {
        for job in [
            Job::HostChat,
            Job::ReadScript,
            Job::Work,
            Job::RoleArchive,
        ] {
            assert_eq!(
                order(&plan(job, vec![pi(Ok(())), api(Ok(()))])),
                [Via::Pi, Via::Api],
                "{job:?}"
            );
        }
    }

    #[test]
    fn with_both_ways_looking_and_searching_go_to_pi_first_too() {
        for job in [Job::Vision, Job::Search] {
            assert_eq!(
                order(&plan(job, vec![pi(Ok(())), api(Ok(()))])),
                [Via::Pi, Via::Api],
                "{job:?}"
            );
        }
    }

    #[test]
    fn with_only_pi_every_job_goes_to_pi() {
        let missing = Err(Fault::NotSet);
        for job in [Job::HostChat, Job::ReadScript, Job::Vision, Job::Search] {
            let plan = plan(job, vec![pi(Ok(())), api(missing)]);
            assert_eq!(order(&plan), [Via::Pi], "{job:?}");
            assert_eq!(plan.left_out[0].fault, Fault::NotSet);
        }
    }

    #[test]
    fn without_pi_taking_over_every_job_goes_to_the_api() {
        assert_eq!(order(&plan(Job::ReadScript, vec![api(Ok(()))])), [Via::Api]);
    }

    #[test]
    fn with_neither_way_the_plan_is_empty_and_says_why() {
        let plan = plan(
            Job::ReadScript,
            vec![pi(Err(Fault::NotLoggedIn)), api(Err(Fault::NotSet))],
        );
        assert!(plan.ways.is_empty());
        let faults: Vec<_> = plan.left_out.iter().map(|f| (f.via, f.fault)).collect();
        assert_eq!(
            faults,
            [(Via::Pi, Fault::NotLoggedIn), (Via::Api, Fault::NotSet)]
        );
    }

    #[test]
    fn a_job_that_needs_a_picture_leaves_out_a_way_that_cannot_see() {
        let blind_pi = Way {
            vision: false,
            ..pi(Ok(()))
        };
        let plan = plan(Job::Vision, vec![blind_pi, api(Err(Fault::NotSet))]);
        assert!(plan.ways.is_empty());
        assert_eq!(plan.left_out[0].fault, Fault::NoVision);
    }

    #[test]
    fn a_job_a_picture_helps_tries_a_way_that_sees_first() {
        let blind_pi = Way {
            vision: false,
            ..pi(Ok(()))
        };
        assert_eq!(
            order(&plan(Job::Work, vec![blind_pi.clone(), api(Ok(()))])),
            [Via::Api, Via::Pi]
        );
        assert_eq!(
            order(&plan(Job::Work, vec![blind_pi, api(Err(Fault::NotSet))])),
            [Via::Pi]
        );
    }

    #[test]
    fn the_owner_is_asked_before_their_job_falls_back_to_the_api() {
        let both = plan(Job::ReadScript, vec![pi(Ok(())), api(Ok(()))]);
        assert!(!both.ask_before(Job::ReadScript, 0) && both.ask_before(Job::ReadScript, 1));
        let live = plan(Job::HostChat, vec![pi(Ok(())), api(Ok(()))]);
        assert!(!live.asks(Job::HostChat));
        let small = plan(Job::Vision, vec![pi(Ok(())), api(Ok(()))]);
        assert!(!small.asks(Job::Vision), "a live job falls back at once");
        let one = plan(Job::ReadScript, vec![pi(Ok(()))]);
        assert!(!one.asks(Job::ReadScript));
        let api_only = plan(Job::ReadScript, vec![api(Ok(()))]);
        assert!(!api_only.asks(Job::ReadScript), "the owner chose the API");
    }

    #[test]
    fn api_errors_are_told_apart() {
        assert_eq!(
            api_fault("没有 OpenAI 的 API key：请在设置页（/settings.html）填写"),
            Fault::NotSet
        );
        assert_eq!(
            api_fault("OpenAI HTTP 401: invalid api key"),
            Fault::KeyInvalid
        );
        assert_eq!(api_fault("OpenAI HTTP 403: forbidden"), Fault::KeyInvalid);
        assert_eq!(
            api_fault("DeepSeek HTTP 402: Insufficient Balance"),
            Fault::NoBalance
        );
        assert_eq!(
            api_fault("OpenAI HTTP 429: {\"code\":\"insufficient_quota\"}"),
            Fault::NoBalance
        );
        assert_eq!(
            api_fault("OpenAI HTTP 429: Rate limit reached"),
            Fault::Quota
        );
        assert_eq!(
            api_fault("OpenAI 请求失败：operation timed out"),
            Fault::Timeout
        );
        assert_eq!(api_fault("OpenAI HTTP 500: oops"), Fault::Other);
    }

    #[test]
    fn pi_errors_are_told_apart() {
        assert_eq!(
            pi_fault("You have hit your ChatGPT usage limit (plus). Try again in ~2 hours."),
            Fault::Quota
        );
        assert_eq!(
            pi_fault("OpenAI 订阅未登录：请先在设置中通过 Pi 订阅登录完成授权。"),
            Fault::NotLoggedIn
        );
        assert_eq!(
            pi_fault("OpenAI 订阅登录已过期，请在设置中重新完成 Pi 订阅登录。"),
            Fault::NotLoggedIn
        );
        assert_eq!(
            pi_fault("DeepSeek 未认证：请先在设置中填写 DeepSeek API Key"),
            Fault::NotLoggedIn
        );
        assert_eq!(
            pi_fault("pi role 'task-persona' timed out during prompt after 180000 ms"),
            Fault::Timeout
        );
        assert_eq!(pi_fault("Pi returned an empty answer"), Fault::Other);
    }

    #[test]
    fn pi_out_of_quota_is_left_alone_for_a_while() {
        let now = Instant::now();
        let mut cool = PiCooldown::default();
        cool.failed(Fault::Quota, now);
        assert_eq!(cool.ready(now + Duration::from_secs(60)), Err(Fault::Quota));
        assert_eq!(cool.ready(now + COOL_LONG), Ok(()));
    }

    #[test]
    fn one_timeout_is_forgiven_and_two_in_a_row_are_not() {
        let now = Instant::now();
        let mut cool = PiCooldown::default();
        cool.failed(Fault::Timeout, now);
        assert_eq!(cool.ready(now), Ok(()));
        cool.succeeded();
        cool.failed(Fault::Timeout, now);
        assert_eq!(
            cool.ready(now),
            Ok(()),
            "a success in between starts the count again"
        );
        cool.failed(Fault::Timeout, now);
        assert_eq!(cool.ready(now), Err(Fault::Timeout));
        assert_eq!(cool.ready(now + COOL_SHORT), Ok(()));
    }

    #[test]
    fn logging_in_again_ends_the_wait() {
        let now = Instant::now();
        let mut cool = PiCooldown::default();
        cool.failed(Fault::NotLoggedIn, now);
        cool.clear();
        assert_eq!(cool.ready(now), Ok(()));
    }

    #[test]
    fn an_answer_that_failed_its_checks_does_not_stop_pi() {
        let now = Instant::now();
        let mut cool = PiCooldown::default();
        cool.failed(Fault::BadAnswer, now);
        cool.failed(Fault::Other, now);
        assert_eq!(cool.ready(now), Ok(()));
    }

    fn failure(via: Via, fault: Fault, detail: &str) -> Failure {
        let label = match via {
            Via::Pi => "Pi（OpenAI 订阅 · gpt-6.1-terra）",
            Via::Api => "API（OpenAI · gpt-6.1-terra）",
        };
        Failure {
            via,
            label: label.into(),
            fault,
            detail: detail.into(),
        }
    }

    #[test]
    fn the_explanation_names_each_way_why_and_what_to_do() {
        let text = explain(
            Job::ReadScript,
            &[
                failure(
                    Via::Pi,
                    Fault::Quota,
                    "You have hit your ChatGPT usage limit",
                ),
                failure(Via::Api, Fault::NotSet, "没有 OpenAI 的 API key"),
            ],
        );
        assert!(text.starts_with("照稿编排没做成"), "{text}");
        assert!(
            text.contains("Pi（OpenAI 订阅 · gpt-6.1-terra）：额度用完了"),
            "{text}"
        );
        assert!(
            text.contains("API（OpenAI · gpt-6.1-terra）：没有填 key"),
            "{text}"
        );
        assert!(text.contains("/settings.html#h-keys"), "{text}");
    }

    #[test]
    fn an_answer_that_failed_its_checks_is_not_sent_to_the_settings() {
        let text = explain(
            Job::ReadScript,
            &[failure(
                Via::Pi,
                Fault::BadAnswer,
                "neutral 第 1 段的第 3 个动作……",
            )],
        );
        assert!(
            text.contains("重试") && text.contains("neutral 第 1 段"),
            "{text}"
        );
        assert!(!text.contains("/settings.html"), "{text}");
    }

    #[test]
    fn an_unknown_error_is_shown_as_it_came() {
        let text = explain(
            Job::Vision,
            &[failure(Via::Api, Fault::Other, "OpenAI HTTP 500: oops")],
        );
        assert!(text.contains("OpenAI HTTP 500: oops"), "{text}");
    }

    #[test]
    fn nothing_set_up_at_all_says_where_to_set_it_up() {
        let text = explain(Job::HostChat, &[]);
        assert!(
            text.contains("还没有设置大模型") && text.contains("/settings.html"),
            "{text}"
        );
    }

    #[test]
    fn with_only_unset_ways_the_owner_is_told_to_set_one_up() {
        let failure = Failure {
            via: Via::Api,
            label: "API（OpenAI · gpt-test）".into(),
            fault: Fault::NotSet,
            detail: String::new(),
        };
        let text = unavailable(Job::ReadScript, &[failure]);
        assert!(
            text.starts_with("照稿编排用不了：还没有设置大模型"),
            "{text}"
        );
        assert!(
            text.contains("/settings.html#h-host-mode") && text.contains("/settings.html#h-keys"),
            "{text}"
        );
    }

    #[test]
    fn a_job_that_cannot_go_says_so_before_it_is_tried() {
        let text = unavailable(Job::Vision, &[failure(Via::Pi, Fault::NoVision, "")]);
        assert!(text.starts_with("看画面用不了：\n- "), "{text}");
    }

    #[test]
    fn every_job_has_its_own_key() {
        let keys: std::collections::HashSet<_> = Job::ALL.iter().map(|job| job.key()).collect();
        assert_eq!(keys.len(), 6);
        assert_eq!(Job::ReadScript.key(), "read_script");
    }

    #[test]
    fn the_owner_is_asked_before_their_job_goes_to_the_api_while_pi_cannot_be_used() {
        let logged_out = plan(Job::ReadScript, vec![pi(Err(Fault::NotLoggedIn)), api(Ok(()))]);
        assert!(logged_out.ask_before(Job::ReadScript, 0));
        let live = plan(Job::Work, vec![pi(Err(Fault::Quota)), api(Ok(()))]);
        assert!(!live.asks(Job::Work));
    }

    #[test]
    fn the_question_before_the_api_says_why_pi_cannot_do_it() {
        let text = pi_unusable(Job::ReadScript, &[failure(Via::Pi, Fault::NotLoggedIn, "")]);
        assert!(text.starts_with("照稿编排用 Pi 做不了：\n- Pi（"), "{text}");
        assert!(text.contains("/settings.html#h-host-mode"), "{text}");
    }
}
