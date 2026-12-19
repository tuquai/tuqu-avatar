use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

use crate::claw::client::PiHarness;
use crate::claw::pi_auth::PiAuthManager;
use crate::config::{AppConfig, Paths};
use crate::data::attachments::AttachmentStore;
use crate::data::integrations::IntegrationsRegistry;
use crate::data::live_hosts::LiveHostsStore;
use crate::data::moods::MoodCatalog;
use crate::data::phrases::PhraseStore;
use crate::data::settings::SettingsStore;
use crate::data::vision::FrameStore;
use crate::services::media::{SceneCache, VisionCooldown};
use crate::services::rtc::RtcManager;
use crate::services::tuqu::{PhotoDesk, WorkDesk};
use crate::session::SessionManager;

pub struct AppState {
    pub config: Mutex<AppConfig>,
    pub paths: Paths,
    pub sessions: Arc<SessionManager>,
    pub settings: Arc<SettingsStore>,
    pub pi_auth: Arc<PiAuthManager>,
    pub pi_harness: Arc<PiHarness>,
    /// what failed on Pi and the API lately (services::llm_run)
    pub llm_health: Arc<Mutex<crate::services::llm_run::Health>>,
    /// jobs waiting for the owner to say whether to use the API
    pub llm_asks: Arc<crate::services::llm_run::AskDesk>,
    pub moods: MoodCatalog,
    pub phrases: PhraseStore,
    pub live_hosts: LiveHostsStore,
    pub attachments: AttachmentStore,
    pub integrations: IntegrationsRegistry,
    pub vision: FrameStore,
    pub role_job: Mutex<Value>,
    pub http_client: reqwest::Client,
    pub rtc: Arc<RtcManager>,
    pub photo_desk: Arc<PhotoDesk>,
    pub work_desk: Arc<WorkDesk>,
    pub scene_cache: Arc<SceneCache>,
    pub vision_cooldown: Arc<VisionCooldown>,
    pub fillers: Arc<crate::services::filler::FillerBank>,
    pub ice: Arc<crate::services::turn::IceConfig>,
    /// comments and gifts posted to /api/live/events, for the console (routes::live_chat)
    pub live_events: tokio::sync::broadcast::Sender<Value>,
    /// 自助公网直播: the rehearsal room on the owner's domain (services::public_live)
    pub public_live: Arc<crate::services::public_live::PublicLive>,
}

impl AppState {
    /// What a model call needs, to take into a spawned task (services::llm_run).
    pub fn llm(&self) -> crate::services::llm_run::Llm {
        crate::services::llm_run::Llm {
            settings: self.settings.clone(),
            pi_auth: self.pi_auth.clone(),
            pi: self.pi_harness.clone(),
            health: self.llm_health.clone(),
            asks: self.llm_asks.clone(),
        }
    }

    pub fn new(config: AppConfig, paths: Paths) -> Result<Arc<Self>, String> {
        let transitions = crate::services::transition::Transitions::new(
            crate::services::transition::Mode::parse(&config.motion_transition),
            config.motion_transition_frames.max(0) as usize,
            Some(crate::services::transition::WorkerCommand::rife(&paths.code_root)),
        );
        let sessions = Arc::new(SessionManager::new(
            config.max_session,
            paths.code_root.clone(),
            paths.avatars_dir.clone(),
            transitions,
        ));
        let settings = Arc::new(SettingsStore::new(paths.settings_file.clone()));
        let pi_auth = Arc::new(PiAuthManager::new(
            paths.pi_agent_dir.clone(),
            settings.clone(),
        ));
        let pi_harness = Arc::new(PiHarness::try_from_env_with_settings_and_auth(
            &paths.repo_root,
            settings.clone(),
            pi_auth.clone(),
        )?);
        let moods = MoodCatalog::new(paths.moods_json.clone(), paths.custom_moods_file.clone())?;
        match moods.give_console_actions_to_hosts(&paths.motion_dir) {
            Ok(dropped) if !dropped.is_empty() => {
                tracing::warn!(
                    "控制台加的这些动作没有主播在用，已删除：{}",
                    dropped.join("、")
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("控制台加的动作没能分给主播：{e}"),
        }
        let phrases = PhraseStore::new(
            paths.avatars_dir.clone(),
            paths.phrases_dir.clone(),
            paths.fillers_dir.clone(),
            paths.motion_dir.clone(),
        );
        let live_hosts = LiveHostsStore::new(paths.live_hosts_file.clone(), paths.avatars_dir.clone());
        let attachments = AttachmentStore::new(paths.attachments_dir.clone());
        let integrations = IntegrationsRegistry::new(paths.integrations_file.clone());
        let vision = FrameStore::new();
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .map_err(|e| format!("failed to build http client: {e}"))?;
        let rtc = Arc::new(RtcManager::new());
        let photo_desk = Arc::new(PhotoDesk::new(paths.motion_dir.clone(), paths.livetalking_dir.join("data/cache/tuqu_effects.json")));
        let work_desk = Arc::new(WorkDesk::new());
        let scene_cache = Arc::new(SceneCache::new());
        let vision_cooldown = Arc::new(VisionCooldown::new());
        let fillers = crate::services::filler::FillerBank::new(paths.fillers_dir.clone());
        let ice = Arc::new(crate::services::turn::IceConfig::new(
            crate::services::turn::IceSource::from_env(|name| std::env::var(name).ok()),
            config.stun.clone(),
        ));

        let public_live = Arc::new(crate::services::public_live::PublicLive::new(
            paths.repo_root.join("data/tunnel.json"),
        ));
        Ok(Arc::new(Self {
            config: Mutex::new(config),
            paths,
            sessions,
            settings,
            pi_auth,
            pi_harness,
            llm_health: Arc::default(),
            llm_asks: Arc::default(),
            moods,
            phrases,
            live_hosts,
            attachments,
            integrations,
            vision,
            role_job: Mutex::new(json!({})),
            http_client,
            rtc,
            photo_desk,
            work_desk,
            scene_cache,
            vision_cooldown,
            fillers,
            ice,
            live_events: tokio::sync::broadcast::channel(64).0,
            public_live,
        }))
    }

    pub fn config_snapshot(&self) -> AppConfig {
        self.config.lock().unwrap().clone()
    }
}
