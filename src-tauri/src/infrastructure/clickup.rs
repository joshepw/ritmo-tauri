use std::collections::HashMap;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Datelike, Local};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::{AppError, TaskItem};

pub const TASK_PREFIX: &str = "clickup:";
pub const STATUS_TTL_SECS: i64 = 24 * 60 * 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub team_id: String,
    pub user_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListStatus {
    pub name: String,
    pub color: String,
    pub closes: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusCache {
    pub statuses: Vec<ListStatus>,
    pub fetched_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusChange {
    pub name: String,
    pub color: String,
    pub closes: bool,
}

pub fn is_clickup_task(id: &str) -> bool {
    id.starts_with(TASK_PREFIX)
}

pub fn raw_task_id(id: &str) -> Option<&str> {
    id.strip_prefix(TASK_PREFIX).filter(|id| !id.is_empty())
}

pub async fn check_key(http: &reqwest::Client, token: &str) -> Result<(), AppError> {
    let _ = get_json(http, token, "/user", &[]).await?;
    Ok(())
}

pub async fn workspace(http: &reqwest::Client, token: &str) -> Result<Workspace, AppError> {
    let user = get_json(http, token, "/user", &[]).await?;
    let user_id = json_id(user.get("user").and_then(|user| user.get("id")).unwrap_or(&Value::Null))
        .ok_or_else(|| AppError::message("ClickUp no dijo qué usuario eres."))?;
    let teams = get_json(http, token, "/team", &[]).await?;
    let team_id = teams
        .get("teams")
        .and_then(Value::as_array)
        .and_then(|teams| teams.first())
        .and_then(|team| json_id(team.get("id").unwrap_or(&Value::Null)))
        .ok_or_else(|| AppError::message("ClickUp no devolvió un espacio de trabajo."))?;
    Ok(Workspace { team_id, user_id })
}

pub async fn assigned_tasks(
    http: &reqwest::Client,
    token: &str,
    workspace: &Workspace,
) -> Result<Vec<TaskItem>, AppError> {
    let spaces = space_names(http, token, &workspace.team_id).await.unwrap_or_default();
    let mut tasks = Vec::new();
    for page in 0..5 {
        let page_label = page.to_string();
        let body = get_json(
            http,
            token,
            &format!("/team/{}/task", workspace.team_id),
            &[
                ("assignees[]", workspace.user_id.as_str()),
                ("include_closed", "false"),
                ("subtasks", "true"),
                ("page", page_label.as_str()),
            ],
        )
        .await?;
        let batch = body.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default();
        let count = batch.len();
        tasks.extend(batch.iter().filter_map(|task| task_from(task, &spaces)));
        if count < 100 {
            break;
        }
    }
    Ok(tasks)
}

pub async fn list_id(http: &reqwest::Client, token: &str, task_id: &str) -> Result<String, AppError> {
    let raw = raw_task_id(task_id).ok_or_else(|| AppError::message("No encontré esa tarea."))?;
    let task = get_json(http, token, &format!("/task/{raw}"), &[]).await?;
    task.get("list")
        .and_then(|list| list.get("id"))
        .and_then(json_id)
        .ok_or_else(|| AppError::message("ClickUp no dijo en qué lista está la tarea."))
}

pub async fn statuses(http: &reqwest::Client, token: &str, list_id: &str) -> Result<Vec<ListStatus>, AppError> {
    let list = get_json(http, token, &format!("/list/{list_id}"), &[]).await?;
    let statuses = list_statuses(&list);
    if statuses.is_empty() {
        return Err(AppError::message("Esa lista de ClickUp no tiene estados."));
    }
    Ok(statuses)
}

pub async fn set_status(
    http: &reqwest::Client,
    token: &str,
    task_id: &str,
    status: &str,
) -> Result<StatusChange, AppError> {
    let status = status.trim();
    if status.is_empty() {
        return Err(AppError::message("Elige un estado."));
    }
    let raw = raw_task_id(task_id).ok_or_else(|| AppError::message("No encontré esa tarea."))?;
    let response = http
        .put(format!("https://api.clickup.com/api/v2/task/{raw}"))
        .header("Authorization", token)
        .header("accept", "application/json")
        .timeout(StdDuration::from_secs(20))
        .json(&serde_json::json!({ "status": status }))
        .send()
        .await
        .map_err(|_| AppError::message("No se pudo contactar con ClickUp."))?;
    let body = read_json(response).await?;
    let applied = body
        .get("status")
        .and_then(|item| item.get("status"))
        .and_then(Value::as_str)
        .unwrap_or(status)
        .trim()
        .to_string();
    let kind = body.get("status").and_then(|item| item.get("type")).and_then(Value::as_str);
    let color = body
        .get("status")
        .and_then(|item| item.get("color"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(StatusChange {
        name: if applied.is_empty() { status.to_string() } else { applied },
        color,
        closes: kind == Some("closed"),
    })
}

pub async fn complete_task(http: &reqwest::Client, token: &str, task_id: &str) -> Result<(), AppError> {
    let Some(raw) = raw_task_id(task_id) else {
        return Err(AppError::message("No encontré esa tarea."));
    };
    let task = get_json(http, token, &format!("/task/{raw}"), &[]).await?;
    let list_id = task
        .get("list")
        .and_then(|list| list.get("id"))
        .and_then(json_id)
        .ok_or_else(|| AppError::message("ClickUp no dijo en qué lista está la tarea."))?;
    let list = get_json(http, token, &format!("/list/{list_id}"), &[]).await?;
    let status = closed_status_name(&list)
        .ok_or_else(|| AppError::message("Esa lista de ClickUp no tiene un estado de completado."))?;
    let response = http
        .put(format!("https://api.clickup.com/api/v2/task/{raw}"))
        .header("Authorization", token)
        .header("accept", "application/json")
        .timeout(StdDuration::from_secs(20))
        .json(&serde_json::json!({ "status": status }))
        .send()
        .await
        .map_err(|_| AppError::message("No se pudo contactar con ClickUp."))?;
    let _ = read_json(response).await?;
    Ok(())
}

pub async fn log_time(
    http: &reqwest::Client,
    token: &str,
    team_id: &str,
    task_id: &str,
    start: DateTime<Local>,
    end: DateTime<Local>,
) -> Result<(), AppError> {
    let Some(task_id) = raw_task_id(task_id) else {
        return Ok(());
    };
    let body = serde_json::json!({
        "tid": task_id,
        "start": start.timestamp_millis(),
        "end": end.timestamp_millis(),
        "description": "Ritmo",
    });
    let response = http
        .post(format!("https://api.clickup.com/api/v2/team/{team_id}/time_entries"))
        .header("Authorization", token)
        .header("accept", "application/json")
        .timeout(StdDuration::from_secs(20))
        .json(&body)
        .send()
        .await
        .map_err(|_| AppError::message("No se pudo contactar con ClickUp."))?;
    let _ = read_json(response).await?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskImage {
    pub url: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskFact {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPreview {
    pub title: String,
    pub url: String,
    pub status: String,
    pub status_color: String,
    pub description: String,
    pub images: Vec<TaskImage>,
    pub facts: Vec<TaskFact>,
    pub subtasks: Vec<TaskPreview>,
}

const SUBTASK_FETCH_LIMIT: usize = 30;

pub async fn task_preview(http: &reqwest::Client, token: &str, task_id: &str) -> Result<TaskPreview, AppError> {
    let raw = raw_task_id(task_id).ok_or_else(|| AppError::message("No encontré esa tarea."))?;
    let mut fetched = 0;
    load_preview(http, token, raw, 0, &mut fetched).await
}

async fn load_preview(
    http: &reqwest::Client,
    token: &str,
    raw: &str,
    depth: u8,
    fetched: &mut usize,
) -> Result<TaskPreview, AppError> {
    let task = get_json(
        http,
        token,
        &format!("/task/{raw}"),
        &[("include_markdown_description", "true"), ("include_subtasks", "true")],
    )
    .await?;
    let mut preview = preview_from(&task, raw);
    if depth >= 3 {
        return Ok(preview);
    }
    let embedded = embedded_subtasks(&task);
    let mut children = Vec::new();
    for id in subtask_ids(&task, raw) {
        if *fetched >= SUBTASK_FETCH_LIMIT {
            break;
        }
        *fetched += 1;
        match Box::pin(load_preview(http, token, &id, depth + 1, fetched)).await {
            Ok(child) => children.push(child),
            Err(_) => {
                if let Some(value) = embedded.iter().find(|(known, _)| known == &id) {
                    children.push(preview_from(&value.1, &id));
                }
            }
        }
    }
    preview.subtasks = children;
    Ok(preview)
}

pub fn preview_from(value: &Value, raw_id: &str) -> TaskPreview {
    let title = text_name(value.get("name")).unwrap_or_else(|| "Tarea".into());
    let url = text_name(value.get("url")).unwrap_or_else(|| format!("https://app.clickup.com/t/{raw_id}"));
    let status = value
        .get("status")
        .and_then(|item| item.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let status_color = value
        .get("status")
        .and_then(|item| item.get("color"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let markdown = value
        .get("markdown_description")
        .and_then(Value::as_str)
        .or_else(|| value.get("description").and_then(Value::as_str))
        .unwrap_or("");
    TaskPreview {
        title,
        url,
        status,
        status_color,
        description: readable_description(value, markdown),
        images: task_images(value, markdown),
        facts: task_facts(value),
        subtasks: Vec::new(),
    }
}

pub fn subtask_ids(value: &Value, parent_id: &str) -> Vec<String> {
    let mut rows = value
        .get("subtasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item.get("id").and_then(json_id)?;
            if id == parent_id {
                return None;
            }
            let order = item
                .get("orderindex")
                .and_then(|index| index.as_i64().or_else(|| index.as_str().and_then(|text| text.parse().ok())))
                .unwrap_or(i64::MAX);
            Some((order, id))
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|(order, _)| *order);
    rows.into_iter().map(|(_, id)| id).collect()
}

fn embedded_subtasks(value: &Value) -> Vec<(String, Value)> {
    value
        .get("subtasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| Some((item.get("id").and_then(json_id)?, item.clone())))
        .collect()
}

pub fn parse_tasks(body: &str) -> Result<Vec<TaskItem>, AppError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|_| AppError::message("ClickUp devolvió una respuesta ilegible."))?;
    Ok(value
        .get("tasks")
        .and_then(Value::as_array)
        .map(|tasks| tasks.iter().filter_map(|task| task_from(task, &HashMap::new())).collect())
        .unwrap_or_default())
}

async fn get_json(
    http: &reqwest::Client,
    token: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Value, AppError> {
    let response = http
        .get(format!("https://api.clickup.com/api/v2{path}"))
        .header("Authorization", token)
        .header("accept", "application/json")
        .timeout(StdDuration::from_secs(20))
        .query(query)
        .send()
        .await
        .map_err(|_| AppError::message("No se pudo contactar con ClickUp."))?;
    read_json(response).await
}

async fn read_json(response: reqwest::Response) -> Result<Value, AppError> {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(AppError::message("ClickUp rechazó la clave."));
    }
    if !status.is_success() {
        return Err(AppError::message(format!("ClickUp respondió {status}.")));
    }
    if body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&body).map_err(|_| AppError::message("ClickUp devolvió una respuesta ilegible."))
}

async fn space_names(
    http: &reqwest::Client,
    token: &str,
    team_id: &str,
) -> Result<HashMap<String, String>, AppError> {
    let body = get_json(http, token, &format!("/team/{team_id}/space"), &[("archived", "false")]).await?;
    let mut names = HashMap::new();
    for space in body.get("spaces").and_then(Value::as_array).into_iter().flatten() {
        let Some(id) = space.get("id").and_then(json_id) else {
            continue;
        };
        let Some(name) = text_name(space.get("name")) else {
            continue;
        };
        names.insert(id, name);
    }
    Ok(names)
}

fn task_from(value: &Value, spaces: &HashMap<String, String>) -> Option<TaskItem> {
    let id = json_id(value.get("id")?)?;
    let status = value.get("status").and_then(|status| status.get("type")).and_then(Value::as_str);
    if status == Some("closed") {
        return None;
    }
    let title = value.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if title.is_empty() {
        return None;
    }
    Some(TaskItem {
        id: format!("{TASK_PREFIX}{id}"),
        title,
        due: due_date(value.get("due_date")),
        done: false,
        list_id: place_name(value, spaces),
        clickup_list: value.get("list").and_then(|list| list.get("id")).and_then(json_id).unwrap_or_default(),
        clickup_group: status_group(value),
        clickup_parent: parent_task_id(value),
        status: value
            .get("status")
            .and_then(|item| item.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        status_color: value
            .get("status")
            .and_then(|item| item.get("color"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        priority: value
            .get("priority")
            .and_then(|item| item.as_str().or_else(|| item.get("priority").and_then(Value::as_str)))
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase(),
        updated_at: clickup_time(value, "date_updated")
            .or_else(|| clickup_time(value, "date_created"))
            .unwrap_or_else(Local::now),
        completed_at: None,
    })
}

fn parent_task_id(value: &Value) -> String {
    let parent = match value.get("parent") {
        Some(parent) if !parent.is_null() => parent,
        _ => return String::new(),
    };
    let id = json_id(parent).or_else(|| parent.get("id").and_then(json_id));
    match id {
        Some(id) if !id.is_empty() => format!("{TASK_PREFIX}{id}"),
        _ => String::new(),
    }
}

pub fn status_group(value: &Value) -> String {
    if let Some(id) = visible_container_id(value.get("folder")).or_else(|| visible_container_id(value.get("project"))) {
        return format!("folder:{id}");
    }
    if let Some(id) = value.get("space").and_then(|space| space.get("id")).and_then(json_id) {
        return format!("space:{id}");
    }
    if let Some(id) = value.get("list").and_then(|list| list.get("id")).and_then(json_id) {
        return format!("list:{id}");
    }
    String::new()
}

fn visible_container_id(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if value.get("hidden").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    if value.get("name").and_then(Value::as_str).unwrap_or("").eq_ignore_ascii_case("hidden") {
        return None;
    }
    value.get("id").and_then(json_id)
}

fn place_name(value: &Value, spaces: &HashMap<String, String>) -> String {
    if let Some(name) = container_name(value.get("folder")).or_else(|| container_name(value.get("project"))) {
        return name;
    }
    let space_id = value
        .get("space")
        .and_then(|space| space.get("id"))
        .and_then(json_id)
        .unwrap_or_default();
    if let Some(name) = spaces.get(&space_id) {
        return name.clone();
    }
    if let Some(name) = text_name(value.get("space").and_then(|space| space.get("name"))) {
        return name;
    }
    text_name(value.get("list").and_then(|list| list.get("name"))).unwrap_or_default()
}

fn container_name(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if value.get("hidden").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    text_name(value.get("name")).filter(|name| !name.eq_ignore_ascii_case("hidden"))
}

fn text_name(value: Option<&Value>) -> Option<String> {
    let name = value?.as_str()?.trim();
    if name.is_empty() { None } else { Some(name.to_string()) }
}

fn clickup_time(value: &Value, field: &str) -> Option<DateTime<Local>> {
    let millis = match value.get(field)? {
        Value::String(text) => text.parse::<i64>().ok()?,
        Value::Number(number) => number.as_i64()?,
        _ => return None,
    };
    DateTime::from_timestamp_millis(millis).map(|time| time.with_timezone(&Local))
}

fn readable_description(value: &Value, markdown: &str) -> String {
    if let Some(text) = text_name(value.get("text_content")) {
        return text;
    }
    plain_markdown(markdown)
}

fn plain_markdown(text: &str) -> String {
    let mut rest = text;
    let mut out = String::new();
    while !rest.is_empty() {
        if let Some(end) = markdown_span(rest, "![") {
            rest = &rest[end..];
            continue;
        }
        if rest.starts_with('[') {
            if let Some(alt_end) = rest.find("](") {
                if let Some(url_end) = rest[alt_end + 2..].find(')') {
                    out.push_str(&rest[1..alt_end]);
                    rest = &rest[alt_end + 2 + url_end + 1..];
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out.trim().to_string()
}

fn markdown_span(text: &str, start: &str) -> Option<usize> {
    if !text.starts_with(start) {
        return None;
    }
    let alt_end = text.find("](")?;
    let url_end = text[alt_end + 2..].find(')')?;
    Some(alt_end + 2 + url_end + 1)
}

fn task_images(value: &Value, markdown: &str) -> Vec<TaskImage> {
    let mut images = Vec::new();
    let mut seen = Vec::new();
    for item in value.get("attachments").and_then(Value::as_array).into_iter().flatten() {
        if !attachment_is_image(item) {
            continue;
        }
        let url = text_name(item.get("url")).or_else(|| text_name(item.get("thumbnail")));
        let Some(url) = url else { continue };
        let name = text_name(item.get("title")).unwrap_or_else(|| "Imagen".into());
        push_image(&mut images, &mut seen, &url, &name);
    }
    let mut rest = markdown;
    while let Some(start) = rest.find("![") {
        rest = &rest[start..];
        let Some(alt_end) = rest.find("](") else { break };
        let Some(url_end) = rest[alt_end + 2..].find(')') else { break };
        let name = rest[2..alt_end].trim();
        let url = rest[alt_end + 2..alt_end + 2 + url_end].trim();
        push_image(&mut images, &mut seen, url, if name.is_empty() { "Imagen" } else { name });
        rest = &rest[alt_end + 2 + url_end + 1..];
    }
    for url in html_image_urls(markdown) {
        if looks_like_image(&url) {
            push_image(&mut images, &mut seen, &url, "Imagen");
        }
    }
    images
}

fn push_image(images: &mut Vec<TaskImage>, seen: &mut Vec<String>, url: &str, name: &str) {
    let url = url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) || seen.iter().any(|known| known == url) {
        return;
    }
    seen.push(url.to_string());
    let name = name.trim();
    images.push(TaskImage {
        url: url.to_string(),
        name: if name.is_empty() { "Imagen".into() } else { name.to_string() },
    });
}

fn attachment_is_image(item: &Value) -> bool {
    let mime = item
        .get("mimetype")
        .or_else(|| item.get("mime_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if mime.to_ascii_lowercase().starts_with("image/") {
        return true;
    }
    let ext = item.get("extension").and_then(Value::as_str).unwrap_or("").trim_start_matches('.').to_ascii_lowercase();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "avif" | "heic")
        || looks_like_image(item.get("url").and_then(Value::as_str).unwrap_or(""))
}

fn looks_like_image(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".avif", ".heic"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

fn html_image_urls(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut urls = Vec::new();
    let mut offset = 0;
    while let Some(found) = lower[offset..].find("src=") {
        let abs = offset + found + 4;
        let Some(quote) = text[abs..].chars().next() else { break };
        if quote != '"' && quote != '\'' {
            offset = abs + 1;
            continue;
        }
        let start = abs + quote.len_utf8();
        let Some(end) = text[start..].find(quote) else { break };
        urls.push(text[start..start + end].to_string());
        offset = start + end + 1;
    }
    urls
}

fn task_facts(value: &Value) -> Vec<TaskFact> {
    let mut facts = Vec::new();
    push_fact(&mut facts, "Lugar", &place_label(value));
    if let Some(date) = due_date(value.get("due_date")) {
        push_fact(&mut facts, "Vence", &spanish_date(date));
    }
    if let Some(priority) = priority_label(value) {
        push_fact(&mut facts, "Prioridad", &priority);
    }
    push_fact(&mut facts, "Personas", &joined_names(value.get("assignees"), &["username", "email"]));
    push_fact(&mut facts, "Etiquetas", &joined_names(value.get("tags"), &["name"]));
    for field in value.get("custom_fields").and_then(Value::as_array).into_iter().flatten() {
        let Some(label) = text_name(field.get("name")) else { continue };
        let Some(text) = custom_value(field) else { continue };
        push_fact(&mut facts, &label, &text);
    }
    let files = value
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| !attachment_is_image(item))
        .filter_map(|item| text_name(item.get("title")))
        .collect::<Vec<_>>()
        .join(", ");
    push_fact(&mut facts, "Archivos", &files);
    facts
}

fn push_fact(facts: &mut Vec<TaskFact>, label: &str, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    facts.push(TaskFact { label: label.to_string(), value: value.to_string() });
}

fn place_label(value: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(name) = text_name(value.get("space").and_then(|space| space.get("name"))) {
        parts.push(name);
    }
    if let Some(name) = container_name(value.get("folder")).or_else(|| container_name(value.get("project"))) {
        parts.push(name);
    }
    if let Some(name) = text_name(value.get("list").and_then(|list| list.get("name"))) {
        parts.push(name);
    }
    parts.join(" · ")
}

fn priority_label(value: &Value) -> Option<String> {
    let raw = value
        .get("priority")
        .and_then(|item| item.as_str().or_else(|| item.get("priority").and_then(Value::as_str)))
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match raw.as_str() {
        "" => None,
        "urgent" => Some("Urgente".into()),
        "high" => Some("Alta".into()),
        "normal" => Some("Normal".into()),
        "low" => Some("Baja".into()),
        other => Some(other.to_string()),
    }
}

fn joined_names(value: Option<&Value>, keys: &[&str]) -> String {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| keys.iter().find_map(|key| text_name(item.get(*key))))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn custom_value(field: &Value) -> Option<String> {
    let value = field.get("value")?;
    if value.is_null() {
        return None;
    }
    let kind = field.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "drop_down" {
        let index = value.as_i64().or_else(|| value.as_str().and_then(|text| text.parse().ok()))?;
        return field
            .get("type_config")
            .and_then(|config| config.get("options"))
            .and_then(Value::as_array)
            .and_then(|options| {
                options.iter().find(|option| option.get("orderindex").and_then(Value::as_i64) == Some(index))
            })
            .and_then(|option| text_name(option.get("name")).or_else(|| text_name(option.get("label"))));
    }
    match value {
        Value::String(text) if kind == "date" => date_text(text),
        Value::Number(number) if kind == "date" => number.as_i64().and_then(|millis| {
            DateTime::from_timestamp_millis(millis).map(|time| spanish_date(time.with_timezone(&Local).date_naive()))
        }),
        Value::Bool(checked) => Some(if *checked { "Sí".into() } else { "No".into() }),
        Value::String(text) if text.eq_ignore_ascii_case("true") && kind == "checkbox" => Some("Sí".into()),
        Value::String(text) if text.eq_ignore_ascii_case("false") && kind == "checkbox" => Some("No".into()),
        Value::String(text) => text_name(Some(value)).or_else(|| {
            if text.trim().is_empty() { None } else { Some(text.trim().to_string()) }
        }),
        Value::Number(number) => Some(number.to_string()),
        Value::Array(items) => {
            let names = items
                .iter()
                .filter_map(|item| {
                    text_name(Some(item))
                        .or_else(|| text_name(item.get("username")))
                        .or_else(|| text_name(item.get("name")))
                        .or_else(|| text_name(item.get("label")))
                })
                .collect::<Vec<_>>()
                .join(", ");
            if names.is_empty() { None } else { Some(names) }
        }
        _ => None,
    }
}

fn date_text(text: &str) -> Option<String> {
    let millis = text.trim().parse::<i64>().ok()?;
    DateTime::from_timestamp_millis(millis).map(|time| spanish_date(time.with_timezone(&Local).date_naive()))
}

fn spanish_date(date: chrono::NaiveDate) -> String {
    const MONTHS: [&str; 12] = ["ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic"];
    format!("{} {} {}", date.day(), MONTHS[date.month0() as usize], date.year())
}

fn due_date(value: Option<&Value>) -> Option<chrono::NaiveDate> {
    let millis = match value? {
        Value::String(text) => text.parse::<i64>().ok()?,
        Value::Number(number) => number.as_i64()?,
        _ => return None,
    };
    DateTime::from_timestamp_millis(millis).map(|time| time.with_timezone(&Local).date_naive())
}

pub fn list_statuses(list: &Value) -> Vec<ListStatus> {
    let mut rows = list
        .get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|status| {
            let name = status.get("status").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            let order = status.get("orderindex").and_then(Value::as_i64).unwrap_or(i64::MAX);
            let color = status.get("color").and_then(Value::as_str).unwrap_or("").trim().to_string();
            Some((
                order,
                ListStatus {
                    name: name.to_string(),
                    color,
                    closes: status.get("type").and_then(Value::as_str) == Some("closed"),
                },
            ))
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|(order, _)| *order);
    rows.into_iter().map(|(_, status)| status).collect()
}

fn closed_status_name(list: &Value) -> Option<String> {
    let statuses = list.get("statuses").and_then(Value::as_array)?;
    status_named(statuses, "closed").or_else(|| status_named(statuses, "done"))
}

fn status_named(statuses: &[Value], kind: &str) -> Option<String> {
    statuses.iter().find_map(|status| {
        if status.get("type").and_then(Value::as_str) != Some(kind) {
            return None;
        }
        let name = status.get("status").and_then(Value::as_str)?.trim();
        if name.is_empty() { None } else { Some(name.to_string()) }
    })
}

fn json_id(value: &Value) -> Option<String> {
    match value {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assigned_tasks_show_the_folder_instead_of_the_list() {
        let tasks = parse_tasks(
            r##"{"tasks":[
                {"id":"abc","name":"Informe","parent":null,"due_date":"1762340400000","status":{"status":"en curso","type":"custom","color":"#4194f6"},"priority":{"priority":"high","color":"#f8ae00"},"list":{"id":"44","name":"Backlog"},"folder":{"id":"7","name":"Sitio web","hidden":false}},
                {"id":"sub","name":"Detalle","parent":"abc","status":{"status":"abierta","type":"open"},"list":{"id":"44","name":"Backlog"},"folder":{"id":"7","name":"Sitio web","hidden":false}},
                {"id":"done","name":"Cerrada","status":{"type":"closed"},"list":{"name":"Backlog"},"folder":{"name":"Sitio web"}}
            ]}"##,
        )
        .unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].id, "clickup:abc");
        assert_eq!(tasks[0].title, "Informe");
        assert_eq!(tasks[0].clickup_parent, "");
        assert_eq!(tasks[1].id, "clickup:sub");
        assert_eq!(tasks[1].clickup_parent, "clickup:abc");
        assert_eq!(tasks[0].list_id, "Sitio web");
        assert_eq!(tasks[0].clickup_list, "44");
        assert_eq!(tasks[0].clickup_group, "folder:7");
        assert_eq!(tasks[0].clickup_parent, "");
        assert_eq!(tasks[0].status, "en curso");
        assert_eq!(tasks[0].status_color, "#4194f6");
        assert_eq!(tasks[0].priority, "high");
        assert!(tasks[0].due.is_some());
        assert!(is_clickup_task(&tasks[0].id));
        assert_eq!(raw_task_id("task-1"), None);
    }

    #[test]
    fn preview_keeps_description_images_and_the_task_link() {
        let task = serde_json::json!({
            "id": "abc",
            "name": "Informe",
            "url": "https://app.clickup.com/t/abc",
            "text_content": "Texto de la tarea",
            "markdown_description": "Texto de la tarea\n\n![plano](https://cdn.example/plano.png)\n<img src=\"https://cdn.example/extra.jpg\">",
            "status": {"status": "en curso", "color": "#4194f6"},
            "priority": {"priority": "high"},
            "due_date": "1762340400000",
            "list": {"name": "Backlog"},
            "folder": {"name": "Sitio web", "hidden": false},
            "space": {"name": "Producto"},
            "assignees": [{"username": "Ana"}],
            "tags": [{"name": "diseño"}],
            "attachments": [
                {"title": "captura.png", "url": "https://cdn.example/captura.png", "extension": "png"},
                {"title": "brief.pdf", "url": "https://cdn.example/brief.pdf", "extension": "pdf"}
            ],
            "custom_fields": [{"name": "Cliente", "type": "short_text", "value": "Acme"}]
        });
        let preview = preview_from(&task, "abc");
        assert_eq!(preview.title, "Informe");
        assert_eq!(preview.url, "https://app.clickup.com/t/abc");
        assert_eq!(preview.status, "en curso");
        assert_eq!(preview.status_color, "#4194f6");
        assert_eq!(preview.description, "Texto de la tarea");
        assert_eq!(preview.images.len(), 3);
        assert_eq!(preview.images[0].name, "captura.png");
        assert!(preview.images.iter().any(|image| image.url.ends_with("plano.png")));
        assert!(preview.images.iter().any(|image| image.url.ends_with("extra.jpg")));
        assert!(preview.facts.iter().any(|fact| fact.label == "Lugar" && fact.value == "Producto · Sitio web · Backlog"));
        assert!(preview.facts.iter().any(|fact| fact.label == "Prioridad" && fact.value == "Alta"));
        assert!(preview.facts.iter().any(|fact| fact.label == "Personas" && fact.value == "Ana"));
        assert!(preview.facts.iter().any(|fact| fact.label == "Etiquetas" && fact.value == "diseño"));
        assert!(preview.facts.iter().any(|fact| fact.label == "Cliente" && fact.value == "Acme"));
        assert!(preview.facts.iter().any(|fact| fact.label == "Archivos" && fact.value == "brief.pdf"));
        assert!(preview.facts.iter().any(|fact| fact.label == "Vence" && !fact.value.is_empty()));
        assert!(preview.subtasks.is_empty());
    }

    #[test]
    fn subtasks_keep_order_and_their_own_detail() {
        let task = serde_json::json!({
            "id": "parent",
            "name": "Informe",
            "subtasks": [
                {"id": "b", "orderindex": "2", "name": "Segundo"},
                {
                    "id": "a",
                    "orderindex": "1",
                    "name": "Primero",
                    "url": "https://app.clickup.com/t/a",
                    "text_content": "Detalle de la subtarea",
                    "status": {"status": "abierta", "color": "#6bc950"},
                    "assignees": [{"username": "Luis"}],
                    "attachments": [{"title": "nota.png", "url": "https://cdn.example/nota.png", "extension": "png"}]
                },
                {"id": "parent", "orderindex": "0", "name": "La misma"}
            ]
        });
        assert_eq!(subtask_ids(&task, "parent"), vec!["a".to_string(), "b".to_string()]);
        let child = preview_from(&task["subtasks"][1], "a");
        assert_eq!(child.title, "Primero");
        assert_eq!(child.status, "abierta");
        assert_eq!(child.description, "Detalle de la subtarea");
        assert_eq!(child.images[0].name, "nota.png");
        assert!(child.facts.iter().any(|fact| fact.label == "Personas" && fact.value == "Luis"));
    }

    #[test]
    fn a_list_without_folder_uses_the_space() {
        let task = serde_json::json!({
            "id": "abc",
            "name": "Informe",
            "status": { "type": "open" },
            "list": { "name": "Backlog" },
            "folder": { "name": "hidden", "hidden": true },
            "space": { "id": "9" }
        });
        let spaces = HashMap::from([("9".into(), "Cliente".into())]);
        let task = task_from(&task, &spaces).unwrap();
        assert_eq!(task.list_id, "Cliente");
        assert_eq!(task.clickup_group, "space:9");
    }

    #[test]
    fn a_list_closes_with_its_own_completed_status() {
        let named = serde_json::json!({
            "statuses": [
                { "status": "por hacer", "type": "open" },
                { "status": "hecho", "type": "done" },
                { "status": "cerrada", "type": "closed" }
            ]
        });
        assert_eq!(closed_status_name(&named).as_deref(), Some("cerrada"));
        let only_done = serde_json::json!({
            "statuses": [{ "status": "listo", "type": "done" }]
        });
        assert_eq!(closed_status_name(&only_done).as_deref(), Some("listo"));
    }

    #[test]
    fn a_list_exposes_every_status_in_order() {
        let list = serde_json::json!({
            "statuses": [
                { "status": "cerrada", "type": "closed", "orderindex": 2, "color": "#6bc950" },
                { "status": "por hacer", "type": "open", "orderindex": 0, "color": "#d3d3d3" },
                { "status": "en curso", "type": "custom", "orderindex": 1, "color": "#4194f6" }
            ]
        });
        let statuses = list_statuses(&list);
        assert_eq!(
            statuses.iter().map(|status| status.name.as_str()).collect::<Vec<_>>(),
            ["por hacer", "en curso", "cerrada"]
        );
        assert!(statuses[2].closes);
        assert!(!statuses[1].closes);
        assert_eq!(statuses[1].color, "#4194f6");
    }
}
