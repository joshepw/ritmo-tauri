use serde::Serialize;
use serde_json::Value;
use tauri::State;
use tauri_plugin_updater::UpdaterExt;

use crate::application::present::Snapshot;
use crate::application::AppState;

#[tauri::command]
pub fn quit(app: tauri::AppHandle) {
    app.exit(0);
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDto {
    pub available: bool,
    pub current: String,
    pub version: String,
    pub notes: String,
}

fn update_error(err: impl std::fmt::Display) -> String {
    let text = err.to_string();
    let lower = text.to_lowercase();
    if lower.contains("404") || lower.contains("not found") || lower.contains("release") {
        return "Todavía no hay una versión publicada.".into();
    }
    if lower.contains("signature") || lower.contains("pubkey") || lower.contains("minisign") {
        return "La actualización no pasó la verificación.".into();
    }
    format!("No se pudo buscar la actualización. {text}")
}

pub async fn fetch_update(app: &tauri::AppHandle) -> Result<UpdateDto, String> {
    let current = app.package_info().version.to_string();
    let updater = app.updater().map_err(update_error)?;
    match updater.check().await {
        Ok(Some(update)) => Ok(UpdateDto {
            available: true,
            current,
            version: update.version,
            notes: update.body.unwrap_or_default(),
        }),
        Ok(None) => Ok(UpdateDto {
            available: false,
            version: current.clone(),
            notes: String::new(),
            current,
        }),
        Err(err) => Err(update_error(err)),
    }
}

async fn remember(state: &AppState, update: &UpdateDto) {
    state
        .inner
        .remember_update(update.available, update.current.clone(), update.version.clone(), update.notes.clone())
        .await;
}

#[tauri::command]
pub async fn check_update(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<UpdateDto, String> {
    let update = fetch_update(&app).await?;
    remember(&state, &update).await;
    Ok(update)
}

#[tauri::command]
pub async fn pending_update(state: State<'_, AppState>) -> Result<Option<UpdateDto>, String> {
    Ok(state.inner.known_update().await.map(|known| UpdateDto {
        available: known.available,
        current: known.current,
        version: known.version,
        notes: known.notes,
    }))
}

#[tauri::command]
pub async fn install_update(app: tauri::AppHandle) -> Result<(), String> {
    let updater = app.updater().map_err(update_error)?;
    let Some(update) = updater.check().await.map_err(update_error)? else {
        return Err("Ya tienes la última versión.".into());
    };
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(update_error)?;
    app.restart();
}

fn failure(error: impl ToString) -> String {
    error.to_string()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDto {
    pub text: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefingDto {
    pub text: String,
    pub running: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenDto {
    pub message: String,
}

#[tauri::command]
pub fn mcp_info() -> Result<crate::mcp::McpCard, String> {
    crate::mcp::card().ok_or_else(|| "El puente todavía no está listo.".to_string())
}

#[tauri::command]
pub async fn snapshot(state: State<'_, AppState>) -> Result<Snapshot, String> {
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn sign_in(state: State<'_, AppState>) -> Result<Snapshot, String> {
    state.inner.sign_in().await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn sign_out(state: State<'_, AppState>) -> Result<Snapshot, String> {
    state.inner.sign_out().await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn set_preferences(state: State<'_, AppState>, patch: Value) -> Result<Snapshot, String> {
    let patch = patch
        .as_object()
        .cloned()
        .ok_or_else(|| "Preferencia no válida.".to_string())?;
    state.inner.set_preferences(&patch).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn set_calendar_visible(
    state: State<'_, AppState>,
    id: String,
    visible: bool,
) -> Result<Snapshot, String> {
    state.inner.set_calendar(&id, visible).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn add_task(state: State<'_, AppState>, title: String) -> Result<Snapshot, String> {
    state.inner.add_task(&title).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn toggle_task(state: State<'_, AppState>, task_id: String) -> Result<Snapshot, String> {
    state.inner.toggle_task(&task_id).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickUpStatusDto {
    pub name: String,
    pub color: String,
    pub current: bool,
    pub closes: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickUpStatusesDto {
    pub statuses: Vec<ClickUpStatusDto>,
}

#[tauri::command]
pub async fn clickup_statuses(state: State<'_, AppState>, task_id: String) -> Result<ClickUpStatusesDto, String> {
    let (current, statuses) = state.inner.clickup_statuses(&task_id).await.map_err(failure)?;
    Ok(ClickUpStatusesDto {
        statuses: statuses
            .into_iter()
            .map(|status| ClickUpStatusDto {
                current: !current.is_empty() && status.name.eq_ignore_ascii_case(&current),
                name: status.name,
                color: status.color,
                closes: status.closes,
            })
            .collect(),
    })
}

#[tauri::command]
pub async fn set_clickup_status(
    state: State<'_, AppState>,
    task_id: String,
    status: String,
) -> Result<Snapshot, String> {
    state.inner.set_clickup_status(&task_id, &status).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn clickup_preview(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<crate::infrastructure::clickup::TaskPreview, String> {
    state.inner.clickup_preview(&task_id).await.map_err(failure)
}

#[tauri::command]
pub fn show_task_window(app: tauri::AppHandle, task_id: String) -> Result<(), String> {
    let task_id = task_id.trim();
    if task_id.is_empty() {
        return Err("No encontré esa tarea.".into());
    }
    crate::shell::show_task_window(&app, task_id)
}

#[tauri::command]
pub fn hide_task_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::shell::hide_task_window(&app)
}

#[tauri::command]
pub fn task_preview_id() -> String {
    crate::shell::task_preview_id()
}

#[tauri::command]
pub async fn add_note(
    state: State<'_, AppState>,
    title: String,
    body: String,
) -> Result<Snapshot, String> {
    state.inner.add_note(title, body).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn pomodoro_action(
    state: State<'_, AppState>,
    action: String,
    task_id: Option<String>,
) -> Result<Snapshot, String> {
    state.inner.pomodoro_action(&action, task_id).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn open_meeting(state: State<'_, AppState>, url: String) -> Result<OpenDto, String> {
    let message = state.inner.open_meeting(&url).await.map_err(failure)?;
    Ok(OpenDto { message })
}

#[tauri::command]
pub async fn assistant_summary(
    state: State<'_, AppState>,
    manual: Option<bool>,
) -> Result<BriefingDto, String> {
    let (text, running) = state.inner.request_summary(manual.unwrap_or(true)).await;
    Ok(BriefingDto { text, running })
}

#[tauri::command]
pub async fn assistant_ask(state: State<'_, AppState>, question: String) -> Result<TextDto, String> {
    Ok(TextDto {
        text: state.inner.ask(&question).await.map_err(failure)?,
    })
}

#[tauri::command]
pub async fn set_gemini_key(state: State<'_, AppState>, key: String) -> Result<Snapshot, String> {
    state.inner.set_gemini_key(&key).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn clear_gemini_key(state: State<'_, AppState>) -> Result<Snapshot, String> {
    state.inner.clear_gemini_key().await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn set_factorial_key(state: State<'_, AppState>, key: String) -> Result<Snapshot, String> {
    state.inner.set_factorial_key(&key).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn clear_factorial_key(state: State<'_, AppState>) -> Result<Snapshot, String> {
    state.inner.clear_factorial_key().await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn set_clickup_key(state: State<'_, AppState>, key: String) -> Result<Snapshot, String> {
    state.inner.set_clickup_key(&key).await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn clear_clickup_key(state: State<'_, AppState>) -> Result<Snapshot, String> {
    state.inner.clear_clickup_key().await.map_err(failure)?;
    Ok(state.inner.snapshot().await)
}

#[tauri::command]
pub async fn finish_setup(state: State<'_, AppState>) -> Result<(), String> {
    state.inner.finish_setup().await.map_err(failure)
}

#[tauri::command]
pub async fn request_notifications(state: State<'_, AppState>) -> Result<(), String> {
    state.inner.request_notifications().await.map_err(failure)
}

#[tauri::command]
pub async fn notifications_allowed(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(state.inner.notifications_allowed().await)
}

#[tauri::command]
pub fn video_apps() -> Vec<crate::shell::VideoApp> {
    crate::shell::video_apps()
}

#[tauri::command]
pub async fn preview_notification(state: State<'_, AppState>) -> Result<TextDto, String> {
    let text = state.inner.preview_alert().await.map_err(failure)?;
    Ok(TextDto { text })
}

#[tauri::command]
pub fn show_chat_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::shell::show_chat_window(&app)
}

#[tauri::command]
pub fn hide_chat_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::shell::hide_chat_window(&app)
}

#[tauri::command]
pub fn show_gemini_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::shell::show_gemini_window(&app)
}

#[tauri::command]
pub fn hide_gemini_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::shell::hide_gemini_window(&app)
}

#[tauri::command]
pub fn bubble_origin(app: tauri::AppHandle) -> (f64, f64) {
    crate::shell::bubble_origin(&app)
}

#[tauri::command]
pub fn place_bubble(app: tauri::AppHandle, x: f64, y: f64) {
    crate::shell::place_bubble(&app, x, y);
}

#[tauri::command]
pub fn toggle_bubble_chat(app: tauri::AppHandle) -> Result<(), String> {
    crate::shell::toggle_bubble_chat(&app)
}

#[tauri::command]
pub fn bubble_chat_open(app: tauri::AppHandle) -> bool {
    crate::shell::bubble_chat_open(&app)
}

#[tauri::command]
pub async fn save_bubble_spot(state: State<'_, AppState>) -> Result<(), String> {
    state.inner.remember_bubble().await.map_err(failure)
}

#[tauri::command]
pub fn show_settings_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::shell::show_settings_window(&app)
}

#[tauri::command]
pub fn hide_settings_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::shell::hide_settings_window(&app)
}
