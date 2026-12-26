use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Local};
use serde_json::{Map, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Mutex;

use crate::application::present::{
    meeting_from_url, present, tick_from_with, PresentInput, Snapshot, TickDto,
};
use crate::application::sync::{merge_today, pull_calendars};
use crate::domain::{
    assistant_prompt, create_note, event_link, local_summary, open_message, open_target, should_prepare_summary,
    AppError, CalendarEvent, DayContext, FocusInterval, MeetingLink, Note, PhaseEnd, PomodoroMode,
    PomodoroState, PrefEffect, Preferences, RemoteCalendar, SecretPort, TaskItem, TaskPort, WorkLog,
};
use crate::domain::{apply_pref_patch, set_calendar_visible};
use crate::infrastructure::clock::SystemClock;
use crate::infrastructure::google::{GeminiAssistant, GoogleApi};
use crate::infrastructure::links;
use crate::infrastructure::oauth::{self, fetch_profile, refresh_access, OAuthConfig};
use crate::infrastructure::persist::{self, Persisted};
use crate::infrastructure::secrets::{self, KeyringSecrets};
use crate::infrastructure::site;
use crate::domain::{AssistantPort, Clock};

#[cfg(target_os = "macos")]
fn open_notification_settings() {
    let _ = open::that("x-apple.systempreferences:com.apple.Notifications-Settings.extension");
}

#[cfg(target_os = "macos")]
fn ensure_notification_permission(app: &AppHandle) -> Result<(), String> {
    use mac_usernotifications::{AuthorizationStatus, NotificationSettingStatus};

    let settings = mac_usernotifications::blocking::get_notification_settings()
        .map_err(|_| "No se pudo leer el permiso de avisos.".to_string())?;
    match settings.authorization_status {
        AuthorizationStatus::Authorized | AuthorizationStatus::Provisional | AuthorizationStatus::Ephemeral => {
            if settings.alert_enabled == NotificationSettingStatus::Disabled {
                open_notification_settings();
                return Err("Los avisos de Ritmo están apagados. Los acabo de abrir en Ajustes del Sistema.".into());
            }
            return Ok(());
        }
        AuthorizationStatus::Denied => {
            open_notification_settings();
            return Err("macOS ya rechazó los avisos y no vuelve a preguntar. Activa Ritmo en la ventana de Ajustes que se abrió.".into());
        }
        AuthorizationStatus::NotDetermined | AuthorizationStatus::Unknown => {}
    }

    match crate::shell::request_notification_auth(app) {
        Ok(true) => Ok(()),
        Ok(false) => {
            // The crate drops requestAuthorization's NSError and reports `false`. If the
            // status is still undetermined, macOS refused the bundle (bad signature) and
            // never showed the prompt, so Settings would not list Ritmo either.
            let undecided = mac_usernotifications::blocking::get_notification_settings()
                .map(|settings| {
                    matches!(
                        settings.authorization_status,
                        AuthorizationStatus::NotDetermined | AuthorizationStatus::Unknown
                    )
                })
                .unwrap_or(true);
            if undecided {
                return Err("macOS no deja avisar a esta copia de Ritmo: el bundle no está firmado. Instala una compilación firmada.".into());
            }
            open_notification_settings();
            Err("Rechazaste los avisos. Actívalos para Ritmo en Ajustes del Sistema.".into())
        }
        Err(mac_usernotifications::Error::NoBundleIdentifier) => {
            Err("Los avisos solo funcionan en Ritmo.app, no con `tauri dev`.".into())
        }
        Err(_) => Err("No se pudo pedir permiso para los avisos.".into()),
    }
}

#[cfg(target_os = "macos")]
fn post_native_alert(app: AppHandle, title: String, body: String, url: String) {
    use mac_usernotifications::{Action, InterruptionLevel, Notification};
    let mut note = Notification::new()
        .title(title)
        .message(body)
        .default_sound()
        .interruption_level(InterruptionLevel::Active);
    if !url.is_empty() {
        note = note.action(Action::button("join", "Unirse"));
    }
    let Ok(handle) = note.send_blocking() else {
        return;
    };
    if url.is_empty() {
        return;
    }
    let Ok(response) = mac_usernotifications::block_on(handle.response()) else {
        return;
    };
    if response.is_default_action() || response.action_identifier == "join" {
        tauri::async_runtime::spawn(async move {
            if let Some(state) = app.try_state::<crate::application::AppState>() {
                let _ = state.inner.open_meeting(&url).await;
            }
        });
    }
}

struct CachedAccess {
    token: String,
    expires_at: DateTime<Local>,
}

pub struct Inner {
    clock: SystemClock,
    secrets: Arc<dyn SecretPort>,
    http: reqwest::Client,
    oauth: OAuthConfig,
    prefs: Mutex<Preferences>,
    pomodoro: Mutex<PomodoroState>,
    notes: Mutex<Vec<Note>>,
    events: Mutex<Vec<CalendarEvent>>,
    sync_tokens: Mutex<HashMap<String, String>>,
    tasks: Mutex<Vec<TaskItem>>,
    calendars: Mutex<Vec<RemoteCalendar>>,
    account: Mutex<Option<crate::domain::Account>>,
    access: Mutex<Option<CachedAccess>>,
    notified: Mutex<HashMap<String, ()>>,
    joined: Mutex<HashMap<String, ()>>,
    paused_for: Mutex<Option<String>>,
    refreshing: Mutex<bool>,
    events_loading: AtomicBool,
    tasks_loading: AtomicBool,
    links_pending: AtomicBool,
    link_cache: Mutex<HashMap<String, MeetingLink>>,
    setup_done: AtomicBool,
    directory_events: Mutex<Vec<CalendarEvent>>,
    desarrollo_tasks: Mutex<Vec<TaskItem>>,
    work_logs: Mutex<Vec<WorkLog>>,
    site_connected: AtomicBool,
    desarrollo_loading: AtomicBool,
    site_statuses: Mutex<HashMap<String, site::StatusCache>>,
    site_user_id: Mutex<Option<String>>,
    site_reverb: Mutex<Option<site::ReverbConfig>>,
    reverb_generation: std::sync::atomic::AtomicU64,
    known_update: Mutex<Option<KnownUpdate>>,
    app: AppHandle,
    mail_cache: Mutex<Vec<crate::domain::MailHint>>,
    ai_suggestions: Mutex<Vec<crate::domain::Suggestion>>,
    avatar: Mutex<(String, String)>,
    briefing: Mutex<Briefing>,
}

struct Briefing {
    text: String,
    running: bool,
}

#[derive(Clone)]
pub struct KnownUpdate {
    pub available: bool,
    pub current: String,
    pub version: String,
    pub notes: String,
}

#[derive(Clone)]
pub struct AppState {
    pub inner: Arc<Inner>,
}

impl AppState {
    pub fn bootstrap(app: &AppHandle) -> Self {
        let config_dir = app.path().app_config_dir().ok();
        let oauth = oauth::load_oauth_config(config_dir.as_deref());
        let disk = persist::load(app);
        let prefs = disk.preferences.clone();
        let pomodoro = disk
            .pomodoro
            .clone()
            .unwrap_or_else(|| PomodoroState::fresh(&prefs));
        let http = reqwest::Client::builder()
            .user_agent("Ritmo/0.1.0")
            // Google Tasks answers "JSON mal formado" when the POST body arrives over HTTP/2.
            .http1_only()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let inner = Arc::new(Inner {
            clock: SystemClock,
            secrets: Arc::new(KeyringSecrets::new(config_dir.as_deref())),
            http,
            oauth,
            prefs: Mutex::new(prefs),
            pomodoro: Mutex::new(pomodoro),
            notes: Mutex::new(disk.notes.clone()),
            events: Mutex::new(disk.events.clone()),
            sync_tokens: Mutex::new(disk.sync_tokens.clone()),
            tasks: Mutex::new(disk.tasks.clone()),
            calendars: Mutex::new(Vec::new()),
            account: Mutex::new(disk.account.clone()),
            access: Mutex::new(None),
            notified: Mutex::new(HashMap::new()),
            joined: Mutex::new(HashMap::new()),
            paused_for: Mutex::new(None),
            refreshing: Mutex::new(false),
            events_loading: AtomicBool::new(false),
            tasks_loading: AtomicBool::new(false),
            links_pending: AtomicBool::new(false),
            link_cache: Mutex::new(HashMap::new()),
            setup_done: AtomicBool::new(disk.setup_complete),
            directory_events: Mutex::new(disk.directory_events.clone()),
            desarrollo_tasks: Mutex::new(disk.desarrollo_tasks.clone()),
            work_logs: Mutex::new(disk.work_logs.clone()),
            site_connected: AtomicBool::new(false),
            desarrollo_loading: AtomicBool::new(false),
            site_statuses: Mutex::new(disk.site_statuses.clone()),
            site_user_id: Mutex::new(disk.site_user_id.clone()),
            site_reverb: Mutex::new(disk.site_reverb.clone()),
            reverb_generation: std::sync::atomic::AtomicU64::new(1),
            known_update: Mutex::new(None),
            app: app.clone(),
            mail_cache: Mutex::new(Vec::new()),
            ai_suggestions: Mutex::new(Vec::new()),
            avatar: Mutex::new((String::new(), String::new())),
            briefing: Mutex::new(Briefing {
                text: String::new(),
                running: false,
            }),
        });
        let state = Self { inner };
        if disk.preferences.open_at_login {
            let _ = state.inner.set_autostart(true);
        }
        #[cfg(not(target_os = "macos"))]
        state.inner.arm_alerts();
        state
    }

    pub fn setup_complete(&self) -> bool {
        self.inner.setup_done.load(Ordering::Relaxed)
    }

    pub fn show_dock_icon(&self) -> bool {
        self.inner
            .prefs
            .try_lock()
            .map(|prefs| prefs.show_dock_icon)
            .unwrap_or(false)
    }

    pub fn panel_shortcut(&self) -> String {
        self.inner
            .prefs
            .try_lock()
            .map(|prefs| prefs.panel_shortcut.clone())
            .unwrap_or_else(|_| "alt+super+Space".into())
    }

    pub fn bubble_on_launch(&self) -> Option<(Option<f64>, Option<f64>)> {
        let prefs = self.inner.prefs.try_lock().ok()?;
        if !prefs.bubble_avatar {
            return None;
        }
        Some((prefs.bubble_x, prefs.bubble_y))
    }

    pub fn spawn(&self) {
        let inner = Arc::clone(&self.inner);
        tauri::async_runtime::spawn(async move {
            let _ = inner.refresh_remote().await;
            inner.emit_snapshot().await;
            let notices = Arc::clone(&inner);
            tauri::async_runtime::spawn(async move {
                notices.watch_site_notices().await;
            });
            let mut step = 0u32;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                step = step.wrapping_add(1);
                inner.tick(step).await;
            }
        });
    }
}

impl Inner {
    pub async fn snapshot(&self) -> Snapshot {
        let now = self.clock.now();
        let prefs = self.prefs.lock().await.clone();
        let account = self.account.lock().await.clone();
        let events = self.events.lock().await.clone();
        let tasks = self.tasks.lock().await.clone();
        let notes = self.notes.lock().await.clone();
        let pomodoro = self.pomodoro.lock().await.clone();
        let calendars = self.calendars.lock().await.clone();
        let gemini_mask = self.secret_mask(oauth::GEMINI_KEY).await;
        let directory_events = self.directory_events.lock().await.clone();
        let desarrollo_tasks = self.desarrollo_tasks.lock().await.clone();
        let site_connected = self.site_connected.load(Ordering::Relaxed);
        let (links, links_pending) = self.agenda_links().await;
        let account_avatar = match account.as_ref() {
            Some(account) if !account.email.is_empty() => self.account_avatar(&account.email).await,
            _ => String::new(),
        };
        let mail = if prefs.read_mail {
            self.mail_cache.lock().await.clone()
        } else {
            Vec::new()
        };
        let ai_suggestions = self.ai_suggestions.lock().await.clone();
        present(PresentInput {
            now,
            prefs: &prefs,
            account: account.as_ref(),
            events: &events,
            tasks: &tasks,
            notes: &notes,
            pomodoro: &pomodoro,
            calendars: &calendars,
            oauth_configured: self.oauth.configured(),
            gemini_key_set: !gemini_mask.is_empty(),
            gemini_key_mask: gemini_mask,
            site_connected,
            events_loading: self.events_loading.load(Ordering::Relaxed),
            tasks_loading: self.tasks_loading.load(Ordering::Relaxed),
            clickup_loading: self.desarrollo_loading.load(Ordering::Relaxed),
            directory_events: &directory_events,
            desarrollo_tasks: &desarrollo_tasks,
            links: &links,
            links_pending,
            account_avatar,
            mail: &mail,
            ai_suggestions: &ai_suggestions,
        })
    }

    async fn account_avatar(&self, email: &str) -> String {
        let email = email.trim().to_lowercase();
        {
            let cached = self.avatar.lock().await;
            if cached.0 == email {
                return cached.1.clone();
            }
        }
        let cache = self
            .app
            .path()
            .app_cache_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("gravatar");
        let url = crate::infrastructure::gravatar::load(&self.http, &cache, &email).await;
        *self.avatar.lock().await = (email, url.clone());
        url
    }

    async fn agenda_links(&self) -> (HashMap<String, MeetingLink>, bool) {
        let links = self.link_cache.lock().await.clone();
        let pending = self.links_pending.load(Ordering::Relaxed);
        (links, pending)
    }

    pub async fn emit_snapshot(&self) {
        let snapshot = self.snapshot().await;
        let _ = self.app.emit("ritmo-snapshot", snapshot);
    }

    pub async fn tick(&self, step: u32) {
        let now = self.clock.now();
        let prefs = self.prefs.lock().await.clone();
        let mut chime = false;
        let mut closed = None;
        {
            let mut pomodoro = self.pomodoro.lock().await;
            if pomodoro.tick(&prefs) == Some(PhaseEnd::FocusEnded) {
                chime = true;
                closed = pomodoro.close_focus(now);
            }
        }
        if let Some(interval) = closed {
            self.queue_work(interval).await;
            self.flush_work_logs().await;
        }
        if step % 60 == 0 {
            let _ = self.refresh_remote().await;
        }
        self.meeting_side_effects(&prefs, now).await;
        let mut events = self.events.lock().await.clone();
        if self.site_connected.load(Ordering::Relaxed) {
            events.extend(self.directory_events.lock().await.clone());
        }
        let pomodoro = self.pomodoro.lock().await.clone();
        let connected = self.account.lock().await.is_some();
        let (links, links_pending) = self.agenda_links().await;
        let tick = tick_from_with(now, &prefs, &pomodoro, &events, connected, chime, &links, links_pending);
        self.update_tray(&tick);
        let _ = self.app.emit("ritmo-tick", tick);
        if step % 5 == 0 {
            let _ = self.persist().await;
        }
    }

    pub async fn sign_in(&self) -> Result<(), AppError> {
        let prefs = self.prefs.lock().await.clone();
        self.sign_in_with(&prefs).await?;
        self.refresh_remote().await?;
        self.persist().await?;
        Ok(())
    }

    pub async fn sign_out(&self) -> Result<(), AppError> {
        self.revoke_site_session().await;
        let _ = self.secrets.delete(oauth::REFRESH_TOKEN);
        let _ = self.secrets.delete(oauth::ID_TOKEN);
        let _ = self.secrets.delete(site::DEVICE_TOKEN);
        *self.access.lock().await = None;
        *self.account.lock().await = None;
        *self.events.lock().await = Vec::new();
        *self.tasks.lock().await = Vec::new();
        *self.sync_tokens.lock().await = HashMap::new();
        *self.calendars.lock().await = Vec::new();
        self.directory_events.lock().await.clear();
        self.desarrollo_tasks.lock().await.clear();
        self.site_statuses.lock().await.clear();
        *self.site_user_id.lock().await = None;
        *self.site_reverb.lock().await = None;
        self.reverb_generation.fetch_add(1, Ordering::Relaxed);
        self.site_connected.store(false, Ordering::Relaxed);
        self.persist().await?;
        self.emit_snapshot().await;
        Ok(())
    }

    pub async fn set_preferences(&self, patch: &Map<String, Value>) -> Result<(), AppError> {
        let current = self.prefs.lock().await.clone();
        let mut next = current.clone();
        let effects = apply_pref_patch(&mut next, patch)?;
        if effects.iter().any(|effect| matches!(effect, PrefEffect::NeedsScope(_))) {
            self.sign_in_with(&next).await?;
        }
        for effect in &effects {
            if let PrefEffect::Autostart(enabled) = effect {
                self.set_autostart(*enabled)?;
            }
        }
        if effects.iter().any(|effect| matches!(effect, PrefEffect::PomodoroTiming)) {
            self.pomodoro.lock().await.sync_duration(&next);
        }
        if effects.iter().any(|effect| matches!(effect, PrefEffect::Shortcut)) {
            if let Err(err) = crate::shell::register_panel_shortcut(&self.app, &next.panel_shortcut) {
                let _ = crate::shell::register_panel_shortcut(&self.app, &current.panel_shortcut);
                return Err(AppError::message(err));
            }
        }
        let show_bubble = effects.iter().find_map(|effect| match effect {
            PrefEffect::Bubble(enabled) => Some(*enabled),
            _ => None,
        });
        let show_dock = effects.iter().find_map(|effect| match effect {
            PrefEffect::Dock(enabled) => Some(*enabled),
            _ => None,
        });
        let bubble_at = (next.bubble_x, next.bubble_y);
        *self.prefs.lock().await = next;
        self.persist().await?;
        if let Some(enabled) = show_bubble {
            if enabled {
                let _ = crate::shell::show_bubble(&self.app, bubble_at.0, bubble_at.1);
            } else {
                crate::shell::hide_bubble(&self.app);
            }
        }
        if let Some(enabled) = show_dock {
            crate::shell::apply_dock_icon(&self.app, enabled);
        }
        if patch.keys().any(|key| {
            matches!(
                key.as_str(),
                "svcCal"
                    | "svcTasks"
                    | "siteUrl"
                    | "range"
                    | "hideDeclined"
                    | "detectDesc"
            )
        }) {
            let _ = self.refresh_remote().await;
        }
        self.emit_snapshot().await;
        Ok(())
    }

    pub async fn remember_bubble(&self) -> Result<(), AppError> {
        let (x, y) = crate::shell::bubble_origin(&self.app);
        self.remember_bubble_at(x, y).await
    }

    pub async fn remember_bubble_at(&self, x: f64, y: f64) -> Result<(), AppError> {
        {
            let mut prefs = self.prefs.lock().await;
            prefs.bubble_x = Some(x);
            prefs.bubble_y = Some(y);
        }
        self.persist().await?;
        Ok(())
    }

    pub async fn set_calendar(&self, id: &str, visible: bool) -> Result<(), AppError> {
        {
            let mut prefs = self.prefs.lock().await;
            set_calendar_visible(&mut prefs, id, visible);
        }
        self.persist().await?;
        self.refresh_remote().await?;
        Ok(())
    }

    pub async fn add_task(&self, title: &str) -> Result<(), AppError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(());
        }
        if !self.prefs.lock().await.service_tasks {
            return Err(AppError::message("Activa Google Tasks en Cuenta."));
        }
        let api = self.api().await?;
        let task = TaskPort::add_task(&api, title).await?;
        self.tasks.lock().await.insert(0, task);
        self.persist().await?;
        Ok(())
    }

    pub async fn toggle_task(&self, task_id: &str) -> Result<(), AppError> {
        if site::is_site_task(task_id) {
            return self.complete_site_task(task_id).await;
        }
        if !self.prefs.lock().await.service_tasks {
            return Err(AppError::message("Activa Google Tasks en Cuenta."));
        }
        let current = self
            .tasks
            .lock()
            .await
            .iter()
            .find(|task| task.id == task_id)
            .cloned()
            .ok_or_else(|| AppError::message("No encontré esa tarea."))?;
        let api = self.api().await?;
        let updated = TaskPort::set_done(&api, &current, !current.done).await?;
        let mut tasks = self.tasks.lock().await;
        if let Some(slot) = tasks.iter_mut().find(|task| task.id == task_id) {
            *slot = updated;
        }
        drop(tasks);
        self.persist().await?;
        Ok(())
    }

    pub async fn add_note(&self, title: String, body: String) -> Result<(), AppError> {
        let note = create_note(title, body, self.clock.now());
        self.notes.lock().await.insert(0, note);
        self.persist().await?;
        Ok(())
    }

    pub async fn pomodoro_action(&self, action: &str, task_id: Option<String>) -> Result<(), AppError> {
        let prefs = self.prefs.lock().await.clone();
        let now = self.clock.now();
        let mut closed = Vec::new();
        {
            let mut pomodoro = self.pomodoro.lock().await;
            match action {
                "toggle" => {
                    if pomodoro.running {
                        if pomodoro.mode == PomodoroMode::Focus {
                            if let Some(interval) = pomodoro.close_focus(now) {
                                closed.push(interval);
                            }
                        }
                        pomodoro.set_running(false);
                    } else {
                        pomodoro.set_running(true);
                        if pomodoro.mode == PomodoroMode::Focus {
                            pomodoro.begin_focus(now);
                        }
                    }
                }
                "reset" => {
                    if pomodoro.mode == PomodoroMode::Focus {
                        if let Some(interval) = pomodoro.close_focus(now) {
                            closed.push(interval);
                        }
                    }
                    pomodoro.reset(&prefs);
                }
                "focus" => {
                    if pomodoro.mode != PomodoroMode::Focus {
                        pomodoro.set_mode(PomodoroMode::Focus, &prefs);
                    }
                }
                "break" => {
                    if pomodoro.mode == PomodoroMode::Focus {
                        if let Some(interval) = pomodoro.close_focus(now) {
                            closed.push(interval);
                        }
                    }
                    pomodoro.set_mode(PomodoroMode::Break, &prefs);
                }
                "skip" => pomodoro.skip_break(&prefs),
                "task" | "start" => {
                    let id = task_id.filter(|value| !value.is_empty());
                    let changed = pomodoro.focus_task_id != id;
                    if changed && pomodoro.mode == PomodoroMode::Focus {
                        if let Some(interval) = pomodoro.close_focus(now) {
                            closed.push(interval);
                        }
                    }
                    pomodoro.set_focus_task(id);
                    if action == "start" {
                        if pomodoro.mode != PomodoroMode::Focus {
                            pomodoro.set_mode(PomodoroMode::Focus, &prefs);
                        }
                        pomodoro.set_running(true);
                    }
                    if pomodoro.running && pomodoro.mode == PomodoroMode::Focus {
                        pomodoro.begin_focus(now);
                    }
                }
                _ => return Err(AppError::message("Acción de pomodoro desconocida.")),
            }
        }
        if !closed.is_empty() {
            for interval in closed {
                self.queue_work(interval).await;
            }
            self.flush_work_logs().await;
        }
        self.persist().await?;
        Ok(())
    }

    pub async fn open_meeting(&self, url: &str) -> Result<String, AppError> {
        let prefs = self.prefs.lock().await.clone();
        let link = meeting_from_url(url);
        if link.kind == crate::domain::MeetingKind::None || link.url.is_empty() {
            if url.is_empty() {
                return Err(AppError::message("Ese elemento no tiene un enlace."));
            }
            let opener = prefs.link_openers.other;
            links::launch(url, opener.app_name())?;
            return Ok(format!("Abriendo en {}", opener.label()));
        }
        let opener = prefs.link_openers.for_provider(&link.provider_id);
        let Some(plan) = open_target(&link, opener) else {
            links::launch(url, None)?;
            return Ok("Abriendo el enlace".into());
        };
        links::launch(&plan.target, plan.app_name)?;
        Ok(open_message(&link, opener))
    }

    pub async fn briefing(&self) -> (String, bool) {
        let job = self.briefing.lock().await;
        (job.text.clone(), job.running)
    }

    /// Starts the day analysis away from the window that asked for it.
    /// A running query is left alone, and its text stays until the new one arrives.
    pub async fn request_summary(self: &Arc<Self>, force: bool) -> (String, bool) {
        let previous = {
            let mut job = self.briefing.lock().await;
            if job.running || (!force && !job.text.is_empty()) {
                return (job.text.clone(), job.running);
            }
            job.running = true;
            job.text.clone()
        };
        let inner = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let text = match tokio::time::timeout(std::time::Duration::from_secs(40), inner.summarize(true)).await {
                Ok(text) => text,
                Err(_) => "No alcancé a revisar el día. Pulsa actualizar para intentarlo otra vez.".into(),
            };
            {
                let mut job = inner.briefing.lock().await;
                job.text = text.clone();
                job.running = false;
            }
            let _ = inner.app.emit("ritmo-briefing", serde_json::json!({ "text": text, "running": false }));
        });
        (previous, true)
    }

    pub async fn ask(&self, question: &str) -> Result<String, AppError> {
        let prefs = self.prefs.lock().await.clone();
        if !prefs.service_gemini {
            return Err(AppError::message("Activa Gemini en Preferencias."));
        }
        let key = self
            .secrets
            .get(oauth::GEMINI_KEY)?
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| AppError::message("Agrega tu clave de Gemini en Preferencias."))?;
        let assistant = GeminiAssistant::new(self.http.clone(), key);
        let (system, prompt) = self.prompt(question).await;
        assistant.complete(&system, &prompt).await
    }

    pub async fn set_gemini_key(&self, key: &str) -> Result<(), AppError> {
        let key = key.trim();
        if key.is_empty() {
            return Err(AppError::message("La clave está vacía."));
        }
        self.secrets.set(oauth::GEMINI_KEY, key)?;
        self.prefs.lock().await.service_gemini = true;
        self.persist().await?;
        self.emit_snapshot().await;
        Ok(())
    }

    pub async fn clear_gemini_key(&self) -> Result<(), AppError> {
        self.secrets.delete(oauth::GEMINI_KEY)?;
        self.persist().await?;
        self.emit_snapshot().await;
        Ok(())
    }

    async fn site_base(&self) -> String {
        site::base_url(&self.prefs.lock().await.site_url)
    }

    async fn remember_id_token(&self, tokens: &oauth::TokenSet) -> Result<(), AppError> {
        if let Some(id_token) = tokens.id_token.as_deref().filter(|token| !token.trim().is_empty()) {
            self.secrets.set(oauth::ID_TOKEN, id_token)?;
        }
        Ok(())
    }

    async fn current_id_token(&self) -> Result<String, AppError> {
        if let Some(token) = self.secrets.get(oauth::ID_TOKEN)?.filter(|token| !token.trim().is_empty()) {
            if !oauth::id_token_expired(&token, self.clock.now()) {
                return Ok(token);
            }
        }
        let _ = self.access_token().await?;
        self.secrets
            .get(oauth::ID_TOKEN)?
            .filter(|token| !token.trim().is_empty())
            .ok_or_else(|| AppError::message("Google no devolvió el token de identidad. Vuelve a iniciar sesión."))
    }

    async fn device_token(&self) -> Result<String, AppError> {
        self.secrets
            .get(site::DEVICE_TOKEN)?
            .filter(|token| !token.trim().is_empty())
            .ok_or_else(|| AppError::message("PixelPay todavía no está conectado."))
    }

    async fn connect_site(&self) -> Result<(), AppError> {
        if self.account.lock().await.is_none() && self.secrets.get(oauth::REFRESH_TOKEN)?.is_none() {
            self.site_connected.store(false, Ordering::Relaxed);
            return Ok(());
        }
        if let Ok(token) = self.device_token().await {
            let base = self.site_base().await;
            if let Ok(body) = site::me(&self.http, &base, &token).await {
                self.remember_site_identity(site::identity_from(&body)).await;
                self.site_connected.store(true, Ordering::Relaxed);
                return Ok(());
            }
        }
        let id_token = self.current_id_token().await?;
        let base = self.site_base().await;
        let session = site::open_session(&self.http, &base, &id_token).await?;
        self.secrets.set(site::DEVICE_TOKEN, &session.token)?;
        self.remember_site_identity(session.identity).await;
        if self.site_user_id.lock().await.is_none() || self.site_reverb.lock().await.is_none() {
            if let Ok(body) = site::me(&self.http, &base, &session.token).await {
                self.remember_site_identity(site::identity_from(&body)).await;
            }
        }
        self.site_connected.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn remember_site_identity(&self, identity: site::SiteIdentity) {
        let mut changed = false;
        if let Some(user_id) = identity.user_id.filter(|id| !id.trim().is_empty()) {
            let mut current = self.site_user_id.lock().await;
            if current.as_deref() != Some(user_id.as_str()) {
                *current = Some(user_id);
                changed = true;
            }
        }
        if let Some(reverb) = identity.reverb.filter(|config| !config.key.trim().is_empty()) {
            let mut current = self.site_reverb.lock().await;
            if current.as_ref() != Some(&reverb) {
                *current = Some(reverb);
                changed = true;
            }
        }
        if changed {
            self.reverb_generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    async fn revoke_site_session(&self) {
        let base = self.site_base().await;
        if let Ok(token) = self.device_token().await {
            let _ = site::revoke_session(&self.http, &base, &token).await;
        }
    }

    async fn sign_in_with(&self, prefs: &Preferences) -> Result<(), AppError> {
        if !self.oauth.configured() {
            return Err(AppError::message(
                "Falta el cliente OAuth. Crea src-tauri/google.client.json como explica DEVELOPMENT.md.",
            ));
        }
        let scopes = crate::domain::scopes_for(prefs);
        let session = oauth::begin_auth(&self.oauth, &scopes)?;
        links::launch(&session.url, None)?;
        let listener = session.listener;
        let expected = session.state.clone();
        let redirect = session.redirect.clone();
        let verifier = session.verifier.clone();
        let code = tauri::async_runtime::spawn_blocking(move || oauth::wait_for_code(listener, &expected))
            .await
            .map_err(|err| AppError::message(err.to_string()))??;
        let tokens = oauth::exchange_code(&self.http, &self.oauth, &redirect, &verifier, &code).await?;
        if let Some(refresh) = &tokens.refresh_token {
            self.secrets.set(oauth::REFRESH_TOKEN, refresh)?;
        }
        self.remember_id_token(&tokens).await?;
        let mut account = fetch_profile(&self.http, &tokens.access_token).await?;
        account.scopes = tokens.scopes;
        *self.access.lock().await = Some(CachedAccess {
            token: tokens.access_token,
            expires_at: tokens.expires_at,
        });
        *self.account.lock().await = Some(account);
        if let Err(err) = self.connect_site().await {
            self.notice(&err.to_string()).await;
        }
        Ok(())
    }

    async fn refresh_remote(&self) -> Result<(), AppError> {
        {
            let mut refreshing = self.refreshing.lock().await;
            if *refreshing {
                return Ok(());
            }
            *refreshing = true;
        }
        let result = self.refresh_remote_inner().await;
        if result.is_err() {
            self.flush_work_logs().await;
        }
        self.events_loading.store(false, Ordering::Relaxed);
        self.tasks_loading.store(false, Ordering::Relaxed);
        if result.is_err() {
            self.links_pending.store(false, Ordering::Relaxed);
        }
        *self.refreshing.lock().await = false;
        self.emit_snapshot().await;
        result
    }

    async fn refresh_remote_inner(&self) -> Result<(), AppError> {
        self.refresh_external().await;
        if self.account.lock().await.is_none() && self.secrets.get(oauth::REFRESH_TOKEN)?.is_none() {
            self.flush_work_logs().await;
            self.persist().await?;
            return Ok(());
        }
        let prefs = self.prefs.lock().await.clone();
        let api = self.api().await?;
        let now = self.clock.now();
        self.events_loading.store(prefs.service_calendar, Ordering::Relaxed);
        self.tasks_loading.store(prefs.service_tasks, Ordering::Relaxed);
        self.links_pending.store(prefs.service_calendar, Ordering::Relaxed);
        self.emit_snapshot().await;
        if prefs.service_calendar {
            let mut events = self.events.lock().await.clone();
            merge_today(&api, &mut events, &prefs, now).await?;
            *self.events.lock().await = events;
            self.events_loading.store(false, Ordering::Relaxed);
            self.emit_snapshot().await;
        }
        let scan_links = async {
            if prefs.service_calendar {
                self.resolve_links().await;
            }
        };
        let load_tasks = async {
            if prefs.service_tasks {
                let tasks = TaskPort::list_tasks(&api).await?;
                *self.tasks.lock().await = tasks;
                self.tasks_loading.store(false, Ordering::Relaxed);
                self.emit_snapshot().await;
            }
            Ok::<(), AppError>(())
        };
        let (_, loaded) = tokio::join!(scan_links, load_tasks);
        loaded?;
        if prefs.service_calendar {
            let mut events = self.events.lock().await.clone();
            let mut tokens = self.sync_tokens.lock().await.clone();
            let calendars = pull_calendars(&api, &mut events, &mut tokens, &prefs, now).await?;
            *self.events.lock().await = events;
            *self.sync_tokens.lock().await = tokens;
            *self.calendars.lock().await = calendars;
            self.emit_snapshot().await;
            self.resolve_links().await;
        }
        self.links_pending.store(false, Ordering::Relaxed);
        if let Some(account) = self.account.lock().await.as_mut() {
            account.last_sync = Some(self.clock.now());
        }
        self.flush_work_logs().await;
        self.persist().await?;
        Ok(())
    }

    async fn refresh_external(&self) {
        if let Err(err) = self.connect_site().await {
            self.site_connected.store(false, Ordering::Relaxed);
            self.reverb_generation.fetch_add(1, Ordering::Relaxed);
            if self.account.lock().await.is_some() {
                self.notice(&err.to_string()).await;
            }
            return;
        }
        if !self.site_connected.load(Ordering::Relaxed) {
            self.directory_events.lock().await.clear();
            self.desarrollo_tasks.lock().await.clear();
            self.desarrollo_loading.store(false, Ordering::Relaxed);
            return;
        }
        self.reload_site_lists().await;
    }

    async fn reload_site_lists(&self) {
        let Ok(token) = self.device_token().await else {
            return;
        };
        let base = self.site_base().await;
        let prefs = self.prefs.lock().await.clone();
        let email = self.account.lock().await.as_ref().map(|account| account.email.clone());
        let today = self.clock.now().date_naive();
        let horizon = today + chrono::Duration::days(i64::from(prefs.range_days).max(15));
        if let Ok(events) = site::people_events(&self.http, &base, &token, today, horizon, email.as_deref()).await {
            *self.directory_events.lock().await = events;
        }
        self.desarrollo_loading.store(true, Ordering::Relaxed);
        if let Ok(tasks) = site::assigned_tasks(&self.http, &base, &token).await {
            *self.desarrollo_tasks.lock().await = tasks;
        }
        self.desarrollo_loading.store(false, Ordering::Relaxed);
    }

    async fn watch_site_notices(self: Arc<Self>) {
        let (push_tx, mut push_rx) = tokio::sync::mpsc::channel(32);
        let inner = Arc::clone(&self);
        tauri::async_runtime::spawn(async move {
            while let Some(push) = push_rx.recv().await {
                inner.handle_site_push(push).await;
            }
        });
        loop {
            let ready = self.site_connected.load(Ordering::Relaxed)
                && self.site_user_id.lock().await.as_ref().is_some_and(|id| !id.is_empty())
                && self.site_reverb.lock().await.as_ref().is_some_and(|config| !config.key.is_empty());
            if !ready {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
            let Ok(token) = self.device_token().await else {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            };
            let generation = self.reverb_generation.load(Ordering::Relaxed);
            let user_id = self.site_user_id.lock().await.clone().unwrap_or_default();
            let reverb = self.site_reverb.lock().await.clone().unwrap_or_default();
            let base = self.site_base().await;
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(generation);
            let watcher = Arc::clone(&self);
            let watch_task = tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    let current = watcher.reverb_generation.load(Ordering::Relaxed);
                    if current != generation || !watcher.site_connected.load(Ordering::Relaxed) {
                        let _ = stop_tx.send(current);
                        break;
                    }
                }
            });
            let _ = crate::infrastructure::reverb::listen_once(
                &self.http,
                &base,
                &token,
                &user_id,
                &reverb,
                push_tx.clone(),
                stop_rx,
                generation,
            )
            .await;
            watch_task.abort();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }

    async fn handle_site_push(&self, push: site::SitePush) {
        match push {
            site::SitePush::Notice(notice) => {
                let _ = self.deliver_alert(&crate::domain::JoinAlert {
                    key: format!("site:{}", notice.title),
                    title: notice.title,
                    body: notice.body,
                    url: notice.url,
                });
            }
            site::SitePush::Refresh => {
                self.reload_site_lists().await;
                self.emit_snapshot().await;
            }
        }
    }

    async fn secret_mask(&self, key: &str) -> String {
        self.secrets
            .get(key)
            .ok()
            .flatten()
            .map(|value| secrets::mask_secret(&value))
            .unwrap_or_default()
    }

    async fn notice(&self, text: &str) {
        let _ = self.app.emit("ritmo-notice", text.to_string());
    }

    async fn queue_work(&self, interval: FocusInterval) {
        if !self.site_connected.load(Ordering::Relaxed) && self.secrets.get(site::DEVICE_TOKEN).ok().flatten().is_none() {
            return;
        }
        let task = interval.task_id.as_deref().is_some_and(site::is_site_task);
        self.work_logs.lock().await.push(WorkLog {
            started_at: interval.started_at,
            ended_at: interval.ended_at,
            task_id: interval.task_id,
            clock: true,
            task,
        });
    }

    async fn flush_work_logs(&self) {
        let pending = self.work_logs.lock().await.clone();
        if pending.is_empty() {
            return;
        }
        let mut kept = Vec::new();
        for mut log in pending {
            if log.clock {
                match self.post_clock(&log).await {
                    Ok(site::ClockResult::Saved) => log.clock = false,
                    Ok(site::ClockResult::OpenShift) => {
                        log.clock = false;
                        self.notice("El sitio ya tiene un fichaje abierto. Este enfoque no se registró en el reloj.").await;
                    }
                    Err(_) => {}
                }
            }
            if log.task {
                if self.post_task_time(&log).await.is_ok() {
                    log.task = false;
                }
            }
            if log.clock || log.task {
                kept.push(log);
            }
        }
        *self.work_logs.lock().await = kept;
    }

    async fn post_clock(&self, log: &WorkLog) -> Result<site::ClockResult, AppError> {
        let token = self.device_token().await?;
        let base = self.site_base().await;
        site::clock_interval(&self.http, &base, &token, log.started_at, log.ended_at).await
    }

    async fn complete_site_task(&self, task_id: &str) -> Result<(), AppError> {
        if !self.site_connected.load(Ordering::Relaxed) {
            return Err(AppError::message("Conecta PixelPay iniciando sesión con Google."));
        }
        let known = self.desarrollo_tasks.lock().await.iter().any(|task| task.id == task_id);
        if !known {
            return Err(AppError::message("No encontré esa tarea."));
        }
        let token = self.device_token().await?;
        let base = self.site_base().await;
        site::complete_task(&self.http, &base, &token, task_id).await?;
        self.desarrollo_tasks.lock().await.retain(|task| task.id != task_id);
        self.persist().await?;
        Ok(())
    }

    pub async fn clickup_preview(&self, task_id: &str) -> Result<site::TaskPreview, AppError> {
        if !site::is_site_task(task_id) {
            return Err(AppError::message("No encontré esa tarea."));
        }
        let token = self.device_token().await?;
        let base = self.site_base().await;
        site::task_preview(&self.http, &base, &token, task_id).await
    }

    pub async fn clickup_statuses(&self, task_id: &str) -> Result<(String, Vec<site::ListStatus>), AppError> {
        let task = self
            .desarrollo_tasks
            .lock()
            .await
            .iter()
            .find(|task| task.id == task_id)
            .cloned()
            .ok_or_else(|| AppError::message("No encontré esa tarea."))?;
        let key = Self::status_key(&task);
        if let Some(statuses) = self.cached_statuses(&key).await {
            return Ok((task.status, statuses));
        }
        let token = self.device_token().await?;
        let base = self.site_base().await;
        let statuses = site::statuses(&self.http, &base, &token, task_id).await?;
        self.store_statuses(&key, statuses.clone()).await;
        Ok((task.status, statuses))
    }

    fn status_key(task: &crate::domain::TaskItem) -> String {
        if !task.clickup_group.is_empty() {
            return task.clickup_group.clone();
        }
        if !task.clickup_list.is_empty() {
            return format!("project:{}", task.clickup_list);
        }
        task.id.clone()
    }

    async fn cached_statuses(&self, key: &str) -> Option<Vec<site::ListStatus>> {
        if key.is_empty() {
            return None;
        }
        self.site_statuses
            .lock()
            .await
            .get(key)
            .filter(|row| {
                !row.statuses.is_empty()
                    && self.clock.now().timestamp() - row.fetched_at < site::STATUS_TTL_SECS
            })
            .map(|row| row.statuses.clone())
    }

    async fn store_statuses(&self, key: &str, statuses: Vec<site::ListStatus>) {
        if key.is_empty() || statuses.is_empty() {
            return;
        }
        self.site_statuses.lock().await.insert(
            key.to_string(),
            site::StatusCache {
                statuses,
                fetched_at: self.clock.now().timestamp(),
            },
        );
        let _ = self.persist().await;
    }

    pub async fn remember_update(&self, available: bool, current: String, version: String, notes: String) {
        *self.known_update.lock().await = Some(KnownUpdate {
            available,
            current,
            version,
            notes,
        });
    }

    pub async fn known_update(&self) -> Option<KnownUpdate> {
        self.known_update.lock().await.clone()
    }

    pub async fn set_clickup_status(&self, task_id: &str, status: &str) -> Result<(), AppError> {
        let known = self.desarrollo_tasks.lock().await.iter().any(|task| task.id == task_id);
        if !known {
            return Err(AppError::message("No encontré esa tarea."));
        }
        let token = self.device_token().await?;
        let base = self.site_base().await;
        let change = site::set_status(&self.http, &base, &token, task_id, status).await?;
        let mut tasks = self.desarrollo_tasks.lock().await;
        if change.closes {
            tasks.retain(|task| task.id != task_id);
        } else if let Some(task) = tasks.iter_mut().find(|task| task.id == task_id) {
            task.status = change.name;
            task.status_color = change.color;
            task.updated_at = self.clock.now();
        }
        drop(tasks);
        self.persist().await?;
        Ok(())
    }

    async fn post_task_time(&self, log: &WorkLog) -> Result<(), AppError> {
        let Some(task_id) = log.task_id.clone().filter(|id| site::is_site_task(id)) else {
            return Ok(());
        };
        let token = self.device_token().await?;
        let base = self.site_base().await;
        site::log_time(&self.http, &base, &token, &task_id, log.started_at, log.ended_at).await
    }

    async fn resolve_links(&self) {
        let prefs = self.prefs.lock().await.clone();
        let events = self.events.lock().await.clone();
        for chunk in events.chunks(4) {
            let mut found = false;
            {
                let mut cache = self.link_cache.lock().await;
                for event in chunk {
                    if cache.contains_key(&event.id) {
                        continue;
                    }
                    cache.insert(event.id.clone(), event_link(event, prefs.detect_in_description));
                    found = true;
                }
            }
            if found {
                self.emit_snapshot().await;
            }
        }
    }

    async fn api(&self) -> Result<GoogleApi, AppError> {
        Ok(GoogleApi {
            http: self.http.clone(),
            token: self.access_token().await?,
        })
    }

    async fn access_token(&self) -> Result<String, AppError> {
        if let Some(cached) = self.access.lock().await.as_ref() {
            if cached.expires_at > self.clock.now() {
                return Ok(cached.token.clone());
            }
        }
        let refresh = self.secrets.get(oauth::REFRESH_TOKEN)?.ok_or(AppError::SignedOut)?;
        let tokens = match refresh_access(&self.http, &self.oauth, &refresh).await {
            Ok(tokens) => tokens,
            Err(err) if session_expired(&err) => {
                let _ = self.secrets.delete(oauth::REFRESH_TOKEN);
                let _ = self.secrets.delete(oauth::ID_TOKEN);
                let _ = self.secrets.delete(site::DEVICE_TOKEN);
                *self.account.lock().await = None;
                *self.access.lock().await = None;
                *self.site_user_id.lock().await = None;
                *self.site_reverb.lock().await = None;
                self.reverb_generation.fetch_add(1, Ordering::Relaxed);
                self.site_connected.store(false, Ordering::Relaxed);
                return Err(AppError::message(
                    "La sesión de Google expiró. Vuelve a iniciar sesión.",
                ));
            }
            Err(err) => return Err(err),
        };
        if let Some(refresh) = &tokens.refresh_token {
            self.secrets.set(oauth::REFRESH_TOKEN, refresh)?;
        }
        self.remember_id_token(&tokens).await?;
        let access = tokens.access_token.clone();
        if self.account.lock().await.is_none() {
            let mut account = fetch_profile(&self.http, &access).await?;
            account.scopes = tokens.scopes.clone();
            *self.account.lock().await = Some(account);
        }
        *self.access.lock().await = Some(CachedAccess {
            token: tokens.access_token,
            expires_at: tokens.expires_at,
        });
        Ok(access)
    }

    async fn summarize(&self, manual: bool) -> String {
        let prefs = self.prefs.lock().await.clone();
        let now = self.clock.now();
        if !manual && !should_prepare_summary(now, &prefs) {
            return String::new();
        }
        let question = "Escribe un solo párrafo, de tres o cuatro frases como máximo. Cada frase dice un hecho de hoy: la próxima reunión, un hueco real, una tarea atrasada o un correo que pide algo que no está en la agenda. Sin párrafos extra, sin consejos, sin introducciones y sin frases vagas. No repitas la lista de reuniones ni de tareas. Si no hay nada concreto, una sola frase. No inventes. Después, solo si el correo trae algo nuevo, hasta tres líneas SUGERENCIA|título|detalle|cta.";
        let (system, prompt, local, events, tasks) = self.prompt_parts(question).await;
        if !prefs.service_gemini {
            self.ai_suggestions.lock().await.clear();
            return crate::domain::tighten_summary(&local);
        }
        let key = self.secrets.get(oauth::GEMINI_KEY).ok().flatten().unwrap_or_default();
        let assistant = GeminiAssistant::new(self.http.clone(), key);
        if !assistant.has_key() {
            self.ai_suggestions.lock().await.clear();
            return crate::domain::tighten_summary(&local);
        }
        match assistant.complete(&system, &prompt).await {
            Ok(text) => {
                let (summary, ideas) = crate::domain::split_briefing(&text);
                *self.ai_suggestions.lock().await = crate::domain::keep_novel(ideas, &events, &tasks);
                let summary = if summary.is_empty() { crate::domain::tighten_summary(&local) } else { summary };
                summary
            }
            Err(_) => {
                self.ai_suggestions.lock().await.clear();
                crate::domain::tighten_summary(&local)
            }
        }
    }

    async fn prompt(&self, question: &str) -> (String, String) {
        let (system, prompt, _, _, _) = self.prompt_parts(question).await;
        (system, prompt)
    }

    async fn prompt_parts(
        &self,
        question: &str,
    ) -> (String, String, String, Vec<crate::domain::CalendarEvent>, Vec<crate::domain::TaskItem>) {
        let now = self.clock.now();
        let prefs = self.prefs.lock().await.clone();
        let events = self.events.lock().await.clone();
        let tasks = self.tasks.lock().await.clone();
        let directory = self.directory_events.lock().await.clone();
        let desarrollo = self.desarrollo_tasks.lock().await.clone();
        let site_connected = self.site_connected.load(Ordering::Relaxed);
        let notes = self.notes.lock().await.clone();
        let connected = self.account.lock().await.is_some();
        let mail = self.load_mail(&prefs).await;
        let ctx = DayContext {
            now,
            events: &events,
            tasks: &tasks,
            notes: &notes,
            mail: &mail,
            directory: if site_connected { &directory } else { &[] },
            desarrollo: if site_connected { &desarrollo } else { &[] },
            connected,
        };
        let local = local_summary(&ctx, &prefs);
        let (system, prompt) = assistant_prompt(&ctx, &prefs, question);
        (system, prompt, local, events, tasks)
    }

    async fn load_mail(&self, prefs: &crate::domain::Preferences) -> Vec<crate::domain::MailHint> {
        if !prefs.read_mail {
            self.mail_cache.lock().await.clear();
            return Vec::new();
        }
        let allowed = self
            .account
            .lock()
            .await
            .as_ref()
            .is_some_and(|account| account.scopes.iter().any(|scope| scope.contains("gmail.readonly")));
        if !allowed {
            return self.mail_cache.lock().await.clone();
        }
        let Ok(api) = self.api().await else {
            return self.mail_cache.lock().await.clone();
        };
        match tokio::time::timeout(std::time::Duration::from_secs(12), api.recent_mail()).await {
            Ok(Ok(mail)) => {
                *self.mail_cache.lock().await = mail.clone();
                mail
            }
            _ => self.mail_cache.lock().await.clone(),
        }
    }

    async fn meeting_side_effects(&self, prefs: &Preferences, now: DateTime<Local>) {
        let events = self.events.lock().await.clone();
        let connected = self.account.lock().await.is_some();
        let (links, links_pending) = self.agenda_links().await;
        let agenda = crate::domain::build_agenda_with(now, &events, prefs, connected, &links, links_pending);
        let sent = self.notified.lock().await.clone();
        for alert in crate::domain::pending_join_alerts(now, &agenda.next, prefs.notify_lead_secs, links_pending, &sent) {
            self.notified.lock().await.insert(alert.key.clone(), ());
            let _ = self.deliver_alert(&alert);
        }
        let until = (agenda.next.starts_at - now).num_seconds();
        if prefs.auto_join && until <= 0 && until >= -20 && !agenda.next.join_url.is_empty() {
            let mut joined = self.joined.lock().await;
            if !joined.contains_key(&agenda.next.event_id) {
                joined.insert(agenda.next.event_id.clone(), ());
                drop(joined);
                let _ = self.open_meeting(&agenda.next.join_url).await;
            }
        }
        let in_progress = agenda.next.starts_at <= now && agenda.next.ends_at > now;
        if prefs.pause_on_meeting && in_progress {
            let mut paused = self.paused_for.lock().await;
            if paused.as_deref() != Some(agenda.next.event_id.as_str()) {
                let mut pomodoro = self.pomodoro.lock().await;
                if pomodoro.running && pomodoro.mode == PomodoroMode::Focus {
                    pomodoro.running = false;
                    *paused = Some(agenda.next.event_id.clone());
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn arm_alerts(&self) {
        use tauri_plugin_notification::{Action, ActionType, NotificationExt};
        let _ = self.app.notification().register_action_types(vec![ActionType::builder("join")
            .actions(vec![Action::builder("join", "Unirse").build()])
            .build()]);
        let app = self.app.clone();
        let _ = self.app.notification().on_action(move |performed| {
            let action = performed.action_id();
            if action != "tap" && action != "join" {
                return;
            }
            let Some(url) = performed
                .notification()
                .and_then(|note| note.extra().get("url"))
                .and_then(|value| value.as_str())
                .filter(|url| !url.is_empty())
                .map(str::to_string)
            else {
                return;
            };
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(state) = app.try_state::<crate::application::AppState>() {
                    let _ = state.inner.open_meeting(&url).await;
                }
            });
        });
    }

    pub async fn preview_alert(&self) -> Result<String, AppError> {
        #[cfg(target_os = "macos")]
        {
            let app = self.app.clone();
            tokio::task::spawn_blocking(move || ensure_notification_permission(&app))
                .await
                .map_err(|_| AppError::message("No se pudo pedir permiso para los avisos."))?
                .map_err(AppError::message)?;
        }
        self.deliver_alert(&crate::domain::JoinAlert {
            key: "preview".into(),
            title: "Reunión de prueba".into(),
            body: "Ya puedes unirte. Si ves este aviso, las alertas funcionan.".into(),
            url: "https://meet.google.com/".into(),
        })
        .map_err(AppError::message)?;
        Ok("Aviso enviado. Mira la esquina de la pantalla.".into())
    }

    fn deliver_alert(&self, alert: &crate::domain::JoinAlert) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let title = alert.title.clone();
            let body = alert.body.clone();
            let url = alert.url.clone();
            let app = self.app.clone();
            std::thread::spawn(move || post_native_alert(app, title, body, url));
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            use tauri_plugin_notification::NotificationExt;
            let mut builder = self.app.notification().builder().title(&alert.title).body(&alert.body);
            if !alert.url.is_empty() {
                builder = builder.action_type_id("join").extra("url", alert.url.clone());
            }
            builder.show().map_err(|err| err.to_string())
        }
    }

    fn update_tray(&self, tick: &TickDto) {
        let Some(tray) = self.app.tray_by_id("main") else {
            return;
        };
        let title = tick.tray_title.clone();
        #[cfg(target_os = "macos")]
        {
            if title.is_empty() {
                let _ = tray.set_title(None::<&str>);
            } else {
                let _ = tray.set_title(Some(title.as_str()));
            }
        }
        let tooltip = if title.is_empty() {
            "Ritmo".to_string()
        } else {
            format!("Ritmo  {title}")
        };
        let _ = tray.set_tooltip(Some(tooltip));
    }

    fn set_autostart(&self, enabled: bool) -> Result<(), AppError> {
        use tauri_plugin_autostart::ManagerExt;
        let manager = self.app.autolaunch();
        let result = if enabled { manager.enable() } else { manager.disable() };
        result.map_err(|err| AppError::message(format!("No se pudo cambiar el arranque: {err}")))
    }

    pub async fn finish_setup(&self) -> Result<(), AppError> {
        self.setup_done.store(true, Ordering::Relaxed);
        self.persist().await?;
        if let Some(window) = self.app.get_webview_window("welcome") {
            let _ = window.close();
        }
        Ok(())
    }

    /// The welcome window's "Permitir" button. Same checks as the preview alert,
    /// so a denied or unsigned copy explains itself instead of failing silently.
    pub async fn request_notifications(&self) -> Result<(), AppError> {
        #[cfg(target_os = "macos")]
        {
            let app = self.app.clone();
            return tokio::task::spawn_blocking(move || ensure_notification_permission(&app))
                .await
                .map_err(|_| AppError::message("No se pudo pedir permiso para los avisos."))?
                .map_err(AppError::message);
        }
        #[cfg(not(target_os = "macos"))]
        Ok(())
    }

    /// True when macOS already lets Ritmo show alerts. Never prompts.
    pub async fn notifications_allowed(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            use mac_usernotifications::{AuthorizationStatus, NotificationSettingStatus};
            return tokio::task::spawn_blocking(|| {
                mac_usernotifications::blocking::get_notification_settings()
                    .map(|settings| {
                        matches!(
                            settings.authorization_status,
                            AuthorizationStatus::Authorized | AuthorizationStatus::Provisional | AuthorizationStatus::Ephemeral
                        ) && settings.alert_enabled != NotificationSettingStatus::Disabled
                    })
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
        }
        #[cfg(not(target_os = "macos"))]
        true
    }

    pub async fn persist(&self) -> Result<(), AppError> {
        let data = Persisted {
            preferences: self.prefs.lock().await.clone(),
            pomodoro: Some(self.pomodoro.lock().await.clone()),
            notes: self.notes.lock().await.clone(),
            account: self.account.lock().await.clone(),
            sync_tokens: self.sync_tokens.lock().await.clone(),
            events: self.events.lock().await.clone(),
            tasks: self.tasks.lock().await.clone(),
            calendar_revision: 2,
            setup_complete: self.setup_done.load(Ordering::Relaxed),
            directory_events: self.directory_events.lock().await.clone(),
            desarrollo_tasks: self.desarrollo_tasks.lock().await.clone(),
            work_logs: self.work_logs.lock().await.clone(),
            site_statuses: self.site_statuses.lock().await.clone(),
            site_user_id: self.site_user_id.lock().await.clone(),
            site_reverb: self.site_reverb.lock().await.clone(),
        };
        persist::save(&self.app, &data)
    }
}

fn session_expired(err: &AppError) -> bool {
    match err {
        AppError::Message(text) => {
            let lower = text.to_ascii_lowercase();
            lower.contains("invalid_grant") || lower.contains("expired or revoked")
        }
        _ => false,
    }
}

