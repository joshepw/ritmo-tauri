use std::time::Duration as StdDuration;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::{AppError, CalendarEvent, TaskItem};

pub const TASK_PREFIX: &str = "site:";
pub const DEVICE_TOKEN: &str = "ritmo-device";
pub const DEFAULT_BASE_URL: &str = "https://website.test";
pub const STATUS_TTL_SECS: i64 = 24 * 60 * 60;

const DIRECTORY_COLOR: &str = "#30d158";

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ReverbConfig {
    pub key: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    #[serde(default)]
    pub auth_endpoint: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SiteIdentity {
    pub user_id: Option<String>,
    pub reverb: Option<ReverbConfig>,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub token: String,
    pub identity: SiteIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteNotice {
    pub title: String,
    pub body: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SitePush {
    Notice(SiteNotice),
    Refresh,
}

pub enum ClockResult {
    Saved,
    OpenShift,
}

pub fn is_site_task(id: &str) -> bool {
    id.starts_with(TASK_PREFIX)
}

pub fn raw_task_id(id: &str) -> Option<&str> {
    id.strip_prefix(TASK_PREFIX).filter(|id| !id.is_empty())
}

pub fn base_url(configured: &str) -> String {
    if let Ok(from_env) = std::env::var("RITMO_SITE_URL") {
        let trimmed = from_env.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let trimmed = configured.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        trimmed.to_string()
    }
}

pub async fn open_session(http: &reqwest::Client, base: &str, id_token: &str) -> Result<Session, AppError> {
    let id_token = id_token.trim();
    if id_token.is_empty() {
        return Err(AppError::message(
            "Google no devolvió el token de identidad. Vuelve a iniciar sesión.",
        ));
    }
    let body = post_json(
        http,
        base,
        None,
        "/ritmo/session",
        &serde_json::json!({ "id_token": id_token, "idToken": id_token }),
    )
    .await?;
    let identity = identity_from(&body);
    let body = unwrap_data(&body);
    let token = text_field(&body, &["token", "device_token", "deviceToken", "access_token"])
        .ok_or_else(|| AppError::message("El sitio no devolvió el token del dispositivo."))?;
    Ok(Session { token, identity })
}

pub fn identity_from(value: &Value) -> SiteIdentity {
    let root = unwrap_data(value);
    let user_id = user_id_from(value).or_else(|| user_id_from(&root));
    let reverb = reverb_from(value).or_else(|| reverb_from(&root));
    SiteIdentity { user_id, reverb }
}

pub fn channel_name(user_id: &str) -> String {
    format!("private-ritmo.{user_id}")
}

pub fn socket_url(config: &ReverbConfig, base: &str) -> Result<String, AppError> {
    let filled = fill_reverb(config, base);
    if filled.key.trim().is_empty() || filled.host.trim().is_empty() {
        return Err(AppError::message("El sitio no devolvió la config pública de Reverb."));
    }
    let scheme = if filled.tls { "wss" } else { "ws" };
    let key = urlencoding::encode(filled.key.trim());
    Ok(format!(
        "{scheme}://{}:{}/app/{key}?protocol=7&client=ritmo&version=0.2.2",
        filled.host.trim(),
        filled.port
    ))
}

pub fn fill_reverb(config: &ReverbConfig, base: &str) -> ReverbConfig {
    let mut next = config.clone();
    if next.host.trim().is_empty() {
        next.host = host_from_base(base);
    }
    if next.port == 0 {
        next.port = if next.tls { 443 } else { 80 };
    }
    if next.auth_endpoint.trim().is_empty() {
        next.auth_endpoint = "/broadcasting/auth".into();
    }
    next
}

pub async fn authorize_channel(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    auth_endpoint: &str,
    socket_id: &str,
    channel: &str,
) -> Result<String, AppError> {
    let endpoint = auth_endpoint.trim();
    let url = if endpoint.starts_with("https://") || endpoint.starts_with("http://") {
        endpoint.to_string()
    } else {
        let path = if endpoint.starts_with('/') {
            endpoint.to_string()
        } else {
            format!("/{endpoint}")
        };
        format!("{}{path}", base.trim_end_matches('/'))
    };
    let response = http
        .post(url)
        .header("accept", "application/json")
        .header("x-requested-with", "XMLHttpRequest")
        .bearer_auth(token.trim())
        .timeout(StdDuration::from_secs(20))
        .form(&[("socket_id", socket_id), ("channel_name", channel)])
        .send()
        .await
        .map_err(|_| AppError::message("No se pudo autorizar el canal de avisos."))?;
    let body = read_json(response).await?;
    let root = unwrap_data(&body);
    text_field(&root, &["auth"])
        .or_else(|| text_field(&body, &["auth"]))
        .ok_or_else(|| AppError::message("El sitio no autorizó el canal de avisos."))
}

pub fn pushes_from_event(event: &str, data: &Value) -> Vec<SitePush> {
    let name = event_name(event);
    if name.starts_with("pusher:") || name.starts_with("pusher_internal:") {
        return Vec::new();
    }
    let payload = event_payload(data);
    let mut pushes = Vec::new();
    if is_notice_event(&name) {
        if let Some(notice) = notice_from(&payload) {
            pushes.push(SitePush::Notice(notice));
        }
    }
    if is_refresh_event(&name, &payload) {
        pushes.push(SitePush::Refresh);
    }
    pushes
}

pub fn event_belongs_to_channel(channel: Option<&str>, expected: &str) -> bool {
    match channel.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => name == expected,
        None => true,
    }
}

pub async fn revoke_session(http: &reqwest::Client, base: &str, token: &str) -> Result<(), AppError> {
    let _ = send(http, reqwest::Method::DELETE, base, Some(token), "/ritmo/session", None, &[]).await;
    Ok(())
}

pub async fn me(http: &reqwest::Client, base: &str, token: &str) -> Result<Value, AppError> {
    get_json(http, base, token, "/ritmo/me", &[]).await
}

pub async fn assigned_tasks(http: &reqwest::Client, base: &str, token: &str) -> Result<Vec<TaskItem>, AppError> {
    let body = get_json(http, base, token, "/ritmo/tasks", &[]).await?;
    Ok(tasks_from(&body))
}

pub async fn task_preview(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    task_id: &str,
) -> Result<TaskPreview, AppError> {
    let raw = raw_task_id(task_id).ok_or_else(|| AppError::message("No encontré esa tarea."))?;
    let body = get_json(http, base, token, &format!("/ritmo/tasks/{raw}"), &[]).await?;
    Ok(preview_from(&unwrap_data(&body), raw))
}

pub async fn statuses(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    task_id: &str,
) -> Result<Vec<ListStatus>, AppError> {
    let raw = raw_task_id(task_id).ok_or_else(|| AppError::message("No encontré esa tarea."))?;
    let body = get_json(http, base, token, &format!("/ritmo/tasks/{raw}"), &[]).await?;
    let preview = unwrap_data(&body);
    let mut statuses = statuses_from(&preview);
    if statuses.is_empty() {
        let name = status_name(&preview);
        if name.is_empty() {
            return Err(AppError::message("El sitio no devolvió estados para esa tarea."));
        }
        statuses.push(ListStatus {
            name,
            color: status_color(&preview),
            closes: is_closed(&preview),
        });
    }
    Ok(statuses)
}

pub async fn set_status(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    task_id: &str,
    status: &str,
) -> Result<StatusChange, AppError> {
    let status = status.trim();
    if status.is_empty() {
        return Err(AppError::message("Elige un estado."));
    }
    let raw = raw_task_id(task_id).ok_or_else(|| AppError::message("No encontré esa tarea."))?;
    let body = post_json(
        http,
        base,
        Some(token),
        &format!("/ritmo/tasks/{raw}/status"),
        &serde_json::json!({ "status": status }),
    )
    .await?;
    Ok(status_change(&unwrap_data(&body), status))
}

pub async fn complete_task(http: &reqwest::Client, base: &str, token: &str, task_id: &str) -> Result<(), AppError> {
    let raw = raw_task_id(task_id).ok_or_else(|| AppError::message("No encontré esa tarea."))?;
    let path = format!("/ritmo/tasks/{raw}/status");
    match post_json(http, base, Some(token), &path, &serde_json::json!({ "complete": true })).await {
        Ok(_) => Ok(()),
        Err(_) => {
            let _ = post_json(
                http,
                base,
                Some(token),
                &path,
                &serde_json::json!({ "status": "completada" }),
            )
            .await?;
            Ok(())
        }
    }
}

pub async fn log_time(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    task_id: &str,
    start: DateTime<Local>,
    end: DateTime<Local>,
) -> Result<(), AppError> {
    let Some(raw) = raw_task_id(task_id) else {
        return Ok(());
    };
    let _ = post_json(
        http,
        base,
        Some(token),
        &format!("/ritmo/tasks/{raw}/time"),
        &serde_json::json!({
            "started_at": start.to_rfc3339(),
            "ended_at": end.to_rfc3339(),
            "startedAt": start.to_rfc3339(),
            "endedAt": end.to_rfc3339(),
            "source": "pomodoro",
        }),
    )
    .await?;
    Ok(())
}

pub async fn people_events(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    today: NaiveDate,
    horizon: NaiveDate,
    account_email: Option<&str>,
) -> Result<Vec<CalendarEvent>, AppError> {
    let body = get_json(http, base, token, "/ritmo/people", &[]).await?;
    Ok(events_from_people(&body, today, horizon, account_email))
}

pub async fn clock_state(http: &reqwest::Client, base: &str, token: &str) -> Result<Value, AppError> {
    get_json(http, base, token, "/ritmo/clock", &[]).await
}

pub async fn clock_interval(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    start: DateTime<Local>,
    end: DateTime<Local>,
) -> Result<ClockResult, AppError> {
    if let Ok(state) = clock_state(http, base, token).await {
        if clock_is_open(&state) {
            return Ok(ClockResult::OpenShift);
        }
    }
    let _ = post_json(
        http,
        base,
        Some(token),
        "/ritmo/clock",
        &serde_json::json!({
            "started_at": start.to_rfc3339(),
            "ended_at": end.to_rfc3339(),
            "startedAt": start.to_rfc3339(),
            "endedAt": end.to_rfc3339(),
            "source": "ritmo",
        }),
    )
    .await?;
    Ok(ClockResult::Saved)
}

#[cfg(test)]
pub fn parse_tasks(body: &str) -> Result<Vec<TaskItem>, AppError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|_| AppError::message("El sitio devolvió una respuesta ilegible."))?;
    Ok(tasks_from(&value))
}

#[cfg(test)]
pub fn parse_people(body: &str, today: NaiveDate, horizon: NaiveDate, email: Option<&str>) -> Result<Vec<CalendarEvent>, AppError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|_| AppError::message("El sitio devolvió una respuesta ilegible."))?;
    Ok(events_from_people(&value, today, horizon, email))
}

pub fn preview_from(value: &Value, raw_id: &str) -> TaskPreview {
    let title = text_field(value, &["title", "name"]).unwrap_or_else(|| "Tarea".into());
    let url = text_field(value, &["url"]).unwrap_or_default();
    let status = status_name(value);
    let status_color = status_color(value);
    let description = text_field(value, &["description", "text", "body"]).unwrap_or_default();
    let mut preview = TaskPreview {
        title,
        url,
        status,
        status_color,
        description,
        images: images_from(value),
        facts: facts_from(value),
        subtasks: Vec::new(),
    };
    let _ = raw_id;
    for child in children_of(value) {
        let id = json_id(child.get("id").unwrap_or(&Value::Null)).unwrap_or_default();
        preview.subtasks.push(preview_from(child, &id));
    }
    preview
}

fn tasks_from(value: &Value) -> Vec<TaskItem> {
    let root = unwrap_data(value);
    if let Some(spaces) = root.get("spaces").and_then(Value::as_array) {
        let mut tasks = Vec::new();
        for space in spaces {
            let space_name = text_field(space, &["name", "title"]).unwrap_or_default();
            let space_id = json_id(space.get("id").unwrap_or(&Value::Null)).unwrap_or_default();
            if let Some(projects) = space.get("projects").and_then(Value::as_array) {
                for project in projects {
                    let project_name = text_field(project, &["name", "title"]).unwrap_or_default();
                    let project_id = json_id(project.get("id").unwrap_or(&Value::Null)).unwrap_or_default();
                    for task in project.get("tasks").and_then(Value::as_array).into_iter().flatten() {
                        if let Some(item) = task_from(task, &space_name, &space_id, &project_name, &project_id) {
                            tasks.push(item);
                        }
                    }
                }
            }
            for task in space.get("tasks").and_then(Value::as_array).into_iter().flatten() {
                if let Some(item) = task_from(task, &space_name, &space_id, "", "") {
                    tasks.push(item);
                }
            }
        }
        return tasks;
    }
    if let Some(groups) = root.get("groups").and_then(Value::as_array) {
        let mut tasks = Vec::new();
        for group in groups {
            let label = text_field(group, &["name", "title", "label", "project"]).unwrap_or_default();
            let id = json_id(group.get("id").unwrap_or(&Value::Null)).unwrap_or_default();
            for task in group.get("tasks").and_then(Value::as_array).into_iter().flatten() {
                if let Some(item) = task_from(task, "", "", &label, &id) {
                    tasks.push(item);
                }
            }
        }
        return tasks;
    }
    task_rows(&root)
        .into_iter()
        .filter_map(|task| task_from(task, "", "", "", ""))
        .collect()
}

fn task_from(
    value: &Value,
    space_name: &str,
    space_id: &str,
    project_name: &str,
    project_id: &str,
) -> Option<TaskItem> {
    if is_closed(value) {
        return None;
    }
    let id = json_id(value.get("id")?)?;
    let title = text_field(value, &["title", "name"]).unwrap_or_default();
    if title.is_empty() {
        return None;
    }
    let project = named(value.get("project")).or_else(|| named(value.get("folder")));
    let space = named(value.get("space"));
    let list_id = project
        .as_ref()
        .map(|(_, name)| name.clone())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            if project_name.is_empty() {
                None
            } else {
                Some(project_name.to_string())
            }
        })
        .or_else(|| space.as_ref().map(|(_, name)| name.clone()).filter(|name| !name.is_empty()))
        .or_else(|| {
            if space_name.is_empty() {
                None
            } else {
                Some(space_name.to_string())
            }
        })
        .unwrap_or_default();
    let group_id = project
        .as_ref()
        .map(|(id, _)| id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| {
            if project_id.is_empty() {
                None
            } else {
                Some(project_id.to_string())
            }
        });
    let space_key = space
        .as_ref()
        .map(|(id, _)| id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| {
            if space_id.is_empty() {
                None
            } else {
                Some(space_id.to_string())
            }
        });
    let clickup_group = if let Some(id) = group_id.clone() {
        format!("project:{id}")
    } else if let Some(id) = space_key {
        format!("space:{id}")
    } else {
        String::new()
    };
    Some(TaskItem {
        id: format!("{TASK_PREFIX}{id}"),
        title,
        due: due_date(value),
        done: false,
        list_id,
        clickup_list: group_id.unwrap_or_default(),
        clickup_group,
        clickup_parent: parent_id(value),
        status: status_name(value),
        status_color: status_color(value),
        priority: priority_of(value),
        updated_at: timestamp(value, &["updated_at", "updatedAt", "date_updated"]).unwrap_or_else(Local::now),
        completed_at: None,
    })
}

fn events_from_people(value: &Value, today: NaiveDate, horizon: NaiveDate, account_email: Option<&str>) -> Vec<CalendarEvent> {
    let root = unwrap_data(value);
    let people = people_rows(&root);
    let absences = absence_rows(&root);
    let me = match_person(&people, account_email).or_else(|| {
        root.get("me")
            .and_then(|me| json_id(me.get("id").unwrap_or(me)))
    });
    let mut events = Vec::new();
    let mut day = today;
    while day <= horizon {
        for person in &people {
            if person.birthday.is_some_and(|birthday| birthday.month() == day.month() && birthday.day() == day.day()) {
                let mine = me.as_deref() == Some(person.id.as_str());
                events.push(all_day(
                    format!("directory:birthday:{}:{day}", person.id),
                    if mine {
                        "Tu cumpleaños".into()
                    } else {
                        format!("Cumpleaños de {}", person.name)
                    },
                    "Cumpleaños".into(),
                    day,
                ));
            }
        }
        for absence in &absences {
            if absence.approved == Some(false) {
                continue;
            }
            if absence.start_on > day {
                continue;
            }
            if absence.finish_on.is_some_and(|finish| finish < day) {
                continue;
            }
            let person = people.iter().find(|person| person.id == absence.person_id);
            let name = absence
                .name
                .clone()
                .or_else(|| person.map(|person| person.name.clone()))
                .unwrap_or_else(|| "Compañero".into());
            let mine = me.as_deref() == Some(absence.person_id.as_str());
            let mut detail = if absence.leave_type.is_empty() {
                "Ausencia".into()
            } else {
                absence.leave_type.clone()
            };
            if absence.half_day {
                detail = format!("{detail} · medio día");
            }
            events.push(all_day(
                format!("directory:leave:{}:{day}", absence.id),
                if mine { "Ausente".into() } else { name },
                detail,
                day,
            ));
        }
        day += Duration::days(1);
    }
    events
}

#[derive(Clone, Debug)]
struct Person {
    id: String,
    name: String,
    email: String,
    birthday: Option<NaiveDate>,
}

#[derive(Clone, Debug)]
struct Absence {
    id: String,
    person_id: String,
    name: Option<String>,
    start_on: NaiveDate,
    finish_on: Option<NaiveDate>,
    approved: Option<bool>,
    leave_type: String,
    half_day: bool,
}

fn people_rows(value: &Value) -> Vec<Person> {
    let rows = value
        .get("people")
        .or_else(|| value.get("employees"))
        .or_else(|| value.get("directory"))
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| value.as_array().cloned())
        .unwrap_or_default();
    rows.iter().filter_map(person_from).collect()
}

fn absence_rows(value: &Value) -> Vec<Absence> {
    let mut rows: Vec<Absence> = value
        .get("absences")
        .or_else(|| value.get("leaves"))
        .or_else(|| value.get("ausencias"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(absence_from)
        .collect();
    if rows.is_empty() {
        let people = value
            .get("people")
            .or_else(|| value.get("employees"))
            .or_else(|| value.get("directory"))
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| value.as_array().cloned())
            .unwrap_or_default();
        for person in people {
            let person_id = json_id(person.get("id").unwrap_or(&Value::Null));
            for absence in person
                .get("absences")
                .or_else(|| person.get("leaves"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let mut owned = absence.clone();
                if owned.get("person_id").is_none() && owned.get("personId").is_none() {
                    if let (Some(object), Some(id)) = (owned.as_object_mut(), person_id.clone()) {
                        object.insert("person_id".into(), Value::String(id));
                    }
                }
                if let Some(parsed) = absence_from(&owned) {
                    rows.push(parsed);
                }
            }
        }
    }
    rows
}

fn person_from(value: &Value) -> Option<Person> {
    let id = json_id(value.get("id")?)?;
    let name = text_field(value, &["name", "full_name", "fullName"]).unwrap_or_else(|| "Compañero".into());
    Some(Person {
        id,
        name,
        email: text_field(value, &["email", "login_email"]).unwrap_or_default(),
        birthday: date_field(value, &["birthday", "birthday_on", "birthdate", "born_on"]),
    })
}

fn absence_from(value: &Value) -> Option<Absence> {
    Some(Absence {
        id: json_id(value.get("id")?)?,
        person_id: json_id(
            value
                .get("person_id")
                .or_else(|| value.get("personId"))
                .or_else(|| value.get("employee_id"))
                .or_else(|| value.get("user_id"))
                .unwrap_or(&Value::Null),
        )?,
        name: text_field(value, &["name", "person", "employee"]),
        start_on: date_field(value, &["start_on", "starts_on", "startOn", "startsOn", "from"])?,
        finish_on: date_field(value, &["finish_on", "ends_on", "end_on", "finishOn", "endsOn", "to"]),
        approved: value
            .get("approved")
            .and_then(Value::as_bool)
            .or_else(|| match text_field(value, &["status"]).as_deref() {
                Some("approved") | Some("aprobada") => Some(true),
                Some("pending") | Some("rejected") => Some(false),
                _ => None,
            }),
        leave_type: text_field(value, &["type", "leave_type", "leaveType", "leave_type_name", "kind"]).unwrap_or_default(),
        half_day: value.get("half_day").and_then(Value::as_bool).unwrap_or(false)
            || value.get("halfDay").and_then(Value::as_bool).unwrap_or(false)
            || value
                .get("half_day")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.is_empty()),
    })
}

fn match_person(people: &[Person], account_email: Option<&str>) -> Option<String> {
    let email = account_email?.trim();
    if email.is_empty() {
        return None;
    }
    people
        .iter()
        .find(|person| person.email.eq_ignore_ascii_case(email))
        .map(|person| person.id.clone())
}

fn facts_from(value: &Value) -> Vec<TaskFact> {
    let mut facts = Vec::new();
    let place = [
        named(value.get("space")).map(|(_, name)| name),
        named(value.get("project")).or_else(|| named(value.get("folder"))).map(|(_, name)| name),
    ]
    .into_iter()
    .flatten()
    .filter(|name| !name.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    push_fact(&mut facts, "Lugar", &place);
    if let Some(date) = due_date(value) {
        push_fact(&mut facts, "Vence", &spanish_date(date));
    }
    if let Some(priority) = priority_label(&priority_of(value)) {
        push_fact(&mut facts, "Prioridad", &priority);
    }
    push_fact(&mut facts, "Personas", &assignee_names(value));
    facts
}

fn images_from(value: &Value) -> Vec<TaskImage> {
    value
        .get("images")
        .or_else(|| value.get("attachments"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let url = text_field(item, &["url", "src"])?;
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return None;
            }
            Some(TaskImage {
                name: text_field(item, &["name", "title"]).unwrap_or_else(|| "Imagen".into()),
                url,
            })
        })
        .collect()
}

fn statuses_from(value: &Value) -> Vec<ListStatus> {
    value
        .get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|status| {
            let name = text_field(status, &["name", "status", "label"])?;
            Some(ListStatus {
                name,
                color: text_field(status, &["color"]).unwrap_or_default(),
                closes: status.get("closes").and_then(Value::as_bool).unwrap_or(false)
                    || status.get("closed").and_then(Value::as_bool).unwrap_or(false)
                    || matches!(
                        text_field(status, &["type", "kind"]).as_deref(),
                        Some("closed") | Some("done") | Some("complete")
                    ),
            })
        })
        .collect()
}

fn status_change(value: &Value, fallback: &str) -> StatusChange {
    let name = status_name(value);
    StatusChange {
        name: if name.is_empty() { fallback.to_string() } else { name },
        color: status_color(value),
        closes: is_closed(value)
            || value.get("closes").and_then(Value::as_bool).unwrap_or(false)
            || value.get("done").and_then(Value::as_bool).unwrap_or(false),
    }
}

fn clock_is_open(value: &Value) -> bool {
    let root = unwrap_data(value);
    root.get("open").and_then(Value::as_bool).unwrap_or(false)
        || root.get("clocked_in").and_then(Value::as_bool).unwrap_or(false)
        || root.get("clockedIn").and_then(Value::as_bool).unwrap_or(false)
        || root.get("in").and_then(Value::as_bool).unwrap_or(false)
}

async fn get_json(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Value, AppError> {
    send(http, reqwest::Method::GET, base, Some(token), path, None, query).await
}

async fn post_json(
    http: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    path: &str,
    body: &Value,
) -> Result<Value, AppError> {
    send(http, reqwest::Method::POST, base, token, path, Some(body), &[]).await
}

async fn send(
    http: &reqwest::Client,
    method: reqwest::Method,
    base: &str,
    token: Option<&str>,
    path: &str,
    body: Option<&Value>,
    query: &[(&str, &str)],
) -> Result<Value, AppError> {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let mut request = http
        .request(method, url)
        .header("accept", "application/json")
        .timeout(StdDuration::from_secs(20))
        .query(query);
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        request = request.bearer_auth(token.trim());
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .map_err(|_| AppError::message("No se pudo contactar con el sitio."))?;
    read_json(response).await
}

async fn read_json(response: reqwest::Response) -> Result<Value, AppError> {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(AppError::message("El sitio rechazó la sesión."));
    }
    if !status.is_success() {
        let detail = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| text_field(&value, &["message", "error"]))
            .unwrap_or_else(|| format!("El sitio respondió {status}."));
        return Err(AppError::message(detail));
    }
    if body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&body).map_err(|_| AppError::message("El sitio devolvió una respuesta ilegible."))
}

fn unwrap_data(value: &Value) -> Value {
    value.get("data").cloned().unwrap_or_else(|| value.clone())
}

fn user_id_from(value: &Value) -> Option<String> {
    json_id(value.get("user_id").unwrap_or(&Value::Null))
        .or_else(|| json_id(value.get("userId").unwrap_or(&Value::Null)))
        .or_else(|| value.get("user").and_then(|user| json_id(user.get("id").unwrap_or(user))))
        .or_else(|| value.get("me").and_then(|user| json_id(user.get("id").unwrap_or(user))))
        .or_else(|| json_id(value.get("id").unwrap_or(&Value::Null)))
}

fn reverb_from(value: &Value) -> Option<ReverbConfig> {
    for key in ["reverb", "broadcast", "broadcasting", "echo", "pusher", "websocket"] {
        if let Some(found) = value.get(key).and_then(reverb_config) {
            return Some(found);
        }
    }
    reverb_config(value)
}

fn reverb_config(value: &Value) -> Option<ReverbConfig> {
    let key = text_field(value, &["key", "app_key", "appKey", "reverb_key", "reverbKey"])?;
    let host = text_field(value, &["host", "wsHost", "ws_host", "hostname", "reverb_host", "reverbHost"]).unwrap_or_default();
    let scheme = text_field(value, &["scheme", "wsScheme", "ws_scheme"]).unwrap_or_default();
    let tls = value
        .get("tls")
        .and_then(Value::as_bool)
        .or_else(|| value.get("forceTLS").and_then(Value::as_bool))
        .or_else(|| value.get("force_tls").and_then(Value::as_bool))
        .unwrap_or_else(|| {
            matches!(scheme.as_str(), "https" | "wss")
                || (!scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("ws") && scheme.is_empty())
        });
    let port = port_field(value, tls);
    let auth_endpoint = text_field(value, &["auth_endpoint", "authEndpoint", "authEndpointPath", "auth"])
        .filter(|endpoint| endpoint.starts_with('/') || endpoint.starts_with("http"))
        .unwrap_or_default();
    Some(ReverbConfig {
        key,
        host: host_only(&host),
        port,
        tls,
        auth_endpoint,
    })
}

fn port_field(value: &Value, tls: bool) -> u16 {
    let keys = if tls {
        ["wssPort", "wss_port", "port", "wsPort", "ws_port"]
    } else {
        ["wsPort", "ws_port", "port", "wssPort", "wss_port"]
    };
    for key in keys {
        if let Some(port) = value.get(key).and_then(json_port) {
            return port;
        }
    }
    0
}

fn json_port(value: &Value) -> Option<u16> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|port| u64::try_from(port).ok()))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port > 0)
}

fn host_only(host: &str) -> String {
    let trimmed = host.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("wss://"))
        .or_else(|| trimmed.strip_prefix("ws://"))
        .unwrap_or(trimmed);
    without_scheme
        .split('/')
        .next()
        .unwrap_or(without_scheme)
        .split(':')
        .next()
        .unwrap_or(without_scheme)
        .to_string()
}

fn host_from_base(base: &str) -> String {
    host_only(base)
}

fn event_name(event: &str) -> String {
    event.trim().trim_start_matches('.').to_string()
}

fn event_payload(data: &Value) -> Value {
    match data {
        Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| data.clone()),
        other => other.clone(),
    }
}

fn is_notice_event(name: &str) -> bool {
    name == "RitmoNotice"
}

fn notice_from(payload: &Value) -> Option<SiteNotice> {
    let title = text_field(payload, &["title"]).unwrap_or_default();
    let body = text_field(payload, &["body"]).unwrap_or_default();
    let url = text_field(payload, &["url"]).unwrap_or_default();
    if title.is_empty() && body.is_empty() {
        return None;
    }
    Some(SiteNotice { title, body, url })
}

fn is_refresh_event(name: &str, payload: &Value) -> bool {
    let mut hay = name.to_ascii_lowercase();
    for key in ["model", "type", "resource", "entity", "kind", "event", "table"] {
        if let Some(value) = text_field(payload, &[key]) {
            hay.push(' ');
            hay.push_str(&value.to_ascii_lowercase());
        }
    }
    hay.contains("employee_profile")
        || hay.contains("employee-profile")
        || hay.contains("employeeprofile")
        || hay.contains("absence")
        || hay.contains("ausencia")
        || (hay.contains("task") && !hay.contains("ritmonotice"))
}

fn task_rows(value: &Value) -> Vec<&Value> {
    if let Some(rows) = value.as_array() {
        return rows.iter().collect();
    }
    value
        .get("tasks")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().collect())
        .unwrap_or_default()
}

fn children_of(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .get("subtasks")
        .or_else(|| value.get("children"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn parent_id(value: &Value) -> String {
    let parent = value
        .get("parent_id")
        .or_else(|| value.get("parentId"))
        .or_else(|| value.get("parent"));
    let Some(parent) = parent.filter(|item| !item.is_null()) else {
        return String::new();
    };
    let id = json_id(parent).or_else(|| parent.get("id").and_then(json_id));
    match id {
        Some(id) if !id.is_empty() => format!("{TASK_PREFIX}{id}"),
        _ => String::new(),
    }
}

fn is_closed(value: &Value) -> bool {
    value.get("done").and_then(Value::as_bool).unwrap_or(false)
        || value.get("closed").and_then(Value::as_bool).unwrap_or(false)
        || value.get("completed").and_then(Value::as_bool).unwrap_or(false)
        || matches!(
            text_field(value, &["status_type", "statusType"]).as_deref(),
            Some("closed") | Some("done")
        )
}

fn status_name(value: &Value) -> String {
    if let Some(status) = value.get("status") {
        if let Some(name) = status.as_str() {
            return name.trim().to_string();
        }
        if let Some(name) = text_field(status, &["name", "status", "label"]) {
            return name;
        }
    }
    text_field(value, &["status_name", "statusName"]).unwrap_or_default()
}

fn status_color(value: &Value) -> String {
    if let Some(color) = value.get("status").and_then(|status| text_field(status, &["color"])) {
        return color;
    }
    text_field(value, &["status_color", "statusColor"]).unwrap_or_default()
}

fn priority_of(value: &Value) -> String {
    if let Some(priority) = value.get("priority") {
        if let Some(text) = priority.as_str() {
            return text.trim().to_ascii_lowercase();
        }
        if let Some(text) = text_field(priority, &["name", "priority", "label"]) {
            return text.to_ascii_lowercase();
        }
    }
    String::new()
}

fn priority_label(raw: &str) -> Option<String> {
    match raw {
        "" => None,
        "urgent" | "urgente" => Some("Urgente".into()),
        "high" | "alta" => Some("Alta".into()),
        "normal" | "medium" => Some("Normal".into()),
        "low" | "baja" => Some("Baja".into()),
        other => Some(other.to_string()),
    }
}

fn assignee_names(value: &Value) -> String {
    value
        .get("assignees")
        .or_else(|| value.get("people"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| text_field(item, &["name", "username", "email"]))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn named(value: Option<&Value>) -> Option<(String, String)> {
    let value = value?;
    if let Some(name) = value.as_str().map(str::trim).filter(|name| !name.is_empty()) {
        return Some((String::new(), name.to_string()));
    }
    let id = json_id(value.get("id").unwrap_or(&Value::Null)).unwrap_or_default();
    let name = text_field(value, &["name", "title"]).unwrap_or_default();
    if id.is_empty() && name.is_empty() {
        None
    } else {
        Some((id, name))
    }
}

fn due_date(value: &Value) -> Option<NaiveDate> {
    date_field(value, &["due", "due_on", "dueOn", "due_date", "dueDate"])
}

fn date_field(value: &Value, keys: &[&str]) -> Option<NaiveDate> {
    for key in keys {
        let Some(raw) = value.get(*key) else { continue };
        if let Some(text) = raw.as_str() {
            let text = text.trim();
            if let Ok(date) = NaiveDate::parse_from_str(&text[..text.len().min(10)], "%Y-%m-%d") {
                return Some(date);
            }
            if let Ok(millis) = text.parse::<i64>() {
                if let Some(time) = DateTime::from_timestamp_millis(millis) {
                    return Some(time.with_timezone(&Local).date_naive());
                }
            }
        }
        if let Some(millis) = raw.as_i64() {
            if millis > 10_000_000_000 {
                if let Some(time) = DateTime::from_timestamp_millis(millis) {
                    return Some(time.with_timezone(&Local).date_naive());
                }
            }
        }
    }
    None
}

fn timestamp(value: &Value, keys: &[&str]) -> Option<DateTime<Local>> {
    for key in keys {
        let Some(raw) = value.get(*key) else { continue };
        if let Some(text) = raw.as_str() {
            if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
                return Some(parsed.with_timezone(&Local));
            }
        }
        if let Some(millis) = raw.as_i64().or_else(|| raw.as_str().and_then(|text| text.parse().ok())) {
            let stamp = if millis > 10_000_000_000 {
                DateTime::from_timestamp_millis(millis)
            } else {
                DateTime::from_timestamp(millis, 0)
            };
            if let Some(time) = stamp {
                return Some(time.with_timezone(&Local));
            }
        }
    }
    None
}

fn text_field(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()) {
            return Some(text.to_string());
        }
    }
    None
}

fn json_id(value: &Value) -> Option<String> {
    match value {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

fn push_fact(facts: &mut Vec<TaskFact>, label: &str, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    facts.push(TaskFact {
        label: label.to_string(),
        value: value.to_string(),
    });
}

fn spanish_date(date: NaiveDate) -> String {
    const MONTHS: [&str; 12] = ["ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic"];
    format!("{} {} {}", date.day(), MONTHS[date.month0() as usize], date.year())
}

fn all_day(id: String, title: String, description: String, day: NaiveDate) -> CalendarEvent {
    let start = local_midnight(day);
    let end = local_midnight(day + Duration::days(1));
    CalendarEvent {
        id,
        calendar_id: "directory".into(),
        calendar_color: DIRECTORY_COLOR.into(),
        title,
        start,
        end,
        all_day: true,
        location: String::new(),
        description,
        declined: false,
        conference_url: String::new(),
        event_type: "directory".into(),
    }
}

fn local_midnight(day: NaiveDate) -> DateTime<Local> {
    let naive = day.and_hms_opt(0, 0, 0).unwrap_or_default();
    Local.from_local_datetime(&naive).earliest().unwrap_or_else(Local::now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_tasks_keep_the_project_and_the_parent() {
        let tasks = parse_tasks(
            r##"{
              "spaces": [{
                "id": 1,
                "name": "Producto",
                "projects": [{
                  "id": 7,
                  "name": "Sitio web",
                  "tasks": [
                    {"id": 12, "title": "Informe", "due": "2026-11-05", "status": {"name": "en curso", "color": "#4194f6"}, "priority": "high", "updated_at": "2026-11-01T10:00:00Z"},
                    {"id": 13, "title": "Detalle", "parent_id": 12, "status": "abierta"},
                    {"id": 14, "title": "Cerrada", "done": true}
                  ]
                }]
              }]
            }"##,
        )
        .unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].id, "site:12");
        assert_eq!(tasks[0].title, "Informe");
        assert_eq!(tasks[0].list_id, "Sitio web");
        assert_eq!(tasks[0].clickup_list, "7");
        assert_eq!(tasks[0].clickup_group, "project:7");
        assert_eq!(tasks[0].clickup_parent, "");
        assert_eq!(tasks[0].status, "en curso");
        assert_eq!(tasks[0].status_color, "#4194f6");
        assert_eq!(tasks[0].priority, "high");
        assert_eq!(tasks[0].due, NaiveDate::from_ymd_opt(2026, 11, 5));
        assert_eq!(tasks[1].id, "site:13");
        assert_eq!(tasks[1].clickup_parent, "site:12");
        assert!(is_site_task(&tasks[0].id));
        assert_eq!(raw_task_id("task-1"), None);
    }

    #[test]
    fn a_flat_task_list_still_maps() {
        let tasks = parse_tasks(
            r#"{"tasks":[{"id":"abc","name":"Pago","space":{"id":9,"name":"Cliente"},"project":{"id":3,"name":"Cobros"},"priority":{"name":"urgent"}}]}"#,
        )
        .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].list_id, "Cobros");
        assert_eq!(tasks[0].clickup_group, "project:3");
        assert_eq!(tasks[0].priority, "urgent");
    }

    #[test]
    fn preview_keeps_description_people_and_subtasks() {
        let preview = preview_from(
            &serde_json::json!({
                "id": 12,
                "title": "Informe",
                "url": "https://website.test/admin/desarrollo/12",
                "description": "Texto de la tarea",
                "status": "en curso",
                "status_color": "#4194f6",
                "priority": "high",
                "due": "2026-11-05",
                "space": {"name": "Producto"},
                "project": {"name": "Sitio web"},
                "assignees": [{"name": "Ana"}],
                "subtasks": [{"id": 13, "title": "Detalle", "status": "abierta", "description": "Hijo"}]
            }),
            "12",
        );
        assert_eq!(preview.title, "Informe");
        assert_eq!(preview.description, "Texto de la tarea");
        assert_eq!(preview.status, "en curso");
        assert!(preview.facts.iter().any(|fact| fact.label == "Lugar" && fact.value == "Producto · Sitio web"));
        assert!(preview.facts.iter().any(|fact| fact.label == "Prioridad" && fact.value == "Alta"));
        assert!(preview.facts.iter().any(|fact| fact.label == "Personas" && fact.value == "Ana"));
        assert_eq!(preview.subtasks.len(), 1);
        assert_eq!(preview.subtasks[0].title, "Detalle");
    }

    #[test]
    fn birthdays_and_absences_keep_the_owner_apart() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 5).unwrap();
        let events = parse_people(
            r#"{
              "me": {"id": 1, "email": "ana@ritmo.test"},
              "people": [
                {"id": 1, "name": "Ana", "email": "ana@ritmo.test", "birthday": "1990-11-05"},
                {"id": 2, "name": "Luis", "email": "luis@ritmo.test", "birthday": "1988-11-06"}
              ],
              "absences": [
                {"id": 9, "person_id": 1, "start_on": "2026-11-05", "finish_on": "2026-11-05", "approved": true, "type": "Vacaciones"},
                {"id": 10, "person_id": 2, "start_on": "2026-11-05", "finish_on": "2026-11-06", "approved": false, "type": "Permiso"},
                {"id": 11, "person_id": 2, "start_on": "2026-11-06", "finish_on": "2026-11-06", "approved": true, "type": "Permiso", "half_day": true}
              ]
            }"#,
            today,
            today + Duration::days(1),
            Some("Ana@ritmo.test"),
        )
        .unwrap();
        let titles: Vec<_> = events.iter().map(|event| event.title.as_str()).collect();
        assert!(titles.contains(&"Tu cumpleaños"));
        assert!(titles.contains(&"Ausente"));
        assert!(titles.contains(&"Cumpleaños de Luis"));
        assert!(!titles.contains(&"Vacaciones"));
        assert!(events.iter().all(|event| event.all_day && event.event_type == "directory"));
        let mine = events.iter().find(|event| event.title == "Ausente").unwrap();
        assert_eq!(mine.description, "Vacaciones");
        let half = events.iter().find(|event| event.title == "Luis").unwrap();
        assert_eq!(half.description, "Permiso · medio día");
        assert_eq!(half.start.date_naive(), today + Duration::days(1));
    }

    #[test]
    fn the_local_site_url_is_the_default() {
        assert_eq!(base_url(""), DEFAULT_BASE_URL);
        assert_eq!(base_url("https://pixelpay.test/"), "https://pixelpay.test");
    }

    #[test]
    fn session_keeps_the_user_and_the_public_reverb_config() {
        let identity = identity_from(&serde_json::json!({
            "token": "dev-token",
            "user": { "id": 42 },
            "reverb": {
                "key": "ritmo-key",
                "host": "website.test",
                "port": 8080,
                "scheme": "https",
                "authEndpoint": "/broadcasting/auth"
            }
        }));
        assert_eq!(identity.user_id.as_deref(), Some("42"));
        let reverb = identity.reverb.expect("reverb");
        assert_eq!(reverb.key, "ritmo-key");
        assert_eq!(reverb.host, "website.test");
        assert_eq!(reverb.port, 8080);
        assert!(reverb.tls);
        assert_eq!(channel_name("42"), "private-ritmo.42");
        assert_eq!(
            socket_url(&reverb, "https://website.test").unwrap(),
            "wss://website.test:8080/app/ritmo-key?protocol=7&client=ritmo&version=0.2.2"
        );
    }

    #[test]
    fn echo_style_reverb_config_fills_the_site_host() {
        let identity = identity_from(&serde_json::json!({
            "id": 7,
            "broadcast": {
                "appKey": "public",
                "wsHost": "",
                "wssPort": 443,
                "forceTLS": true
            }
        }));
        assert_eq!(identity.user_id.as_deref(), Some("7"));
        let filled = fill_reverb(&identity.reverb.expect("reverb"), "https://website.test");
        assert_eq!(filled.host, "website.test");
        assert_eq!(filled.port, 443);
        assert_eq!(filled.auth_endpoint, "/broadcasting/auth");
    }

    #[test]
    fn ritmo_notice_and_model_changes_are_classified() {
        let notices = pushes_from_event(
            "RitmoNotice",
            &serde_json::json!("{\"title\":\"Nueva tarea\",\"body\":\"Informe\",\"url\":\"https://website.test/admin/desarrollo/12\"}"),
        );
        assert_eq!(
            notices,
            vec![SitePush::Notice(SiteNotice {
                title: "Nueva tarea".into(),
                body: "Informe".into(),
                url: "https://website.test/admin/desarrollo/12".into(),
            })]
        );
        assert!(event_belongs_to_channel(Some("private-ritmo.42"), "private-ritmo.42"));
        assert!(!event_belongs_to_channel(Some("private-ritmo.7"), "private-ritmo.42"));
        assert!(pushes_from_event(
            "App\\Events\\RitmoNotice",
            &serde_json::json!({"title": "Nueva tarea", "body": "Informe", "url": "https://website.test"}),
        )
        .is_empty());
        assert_eq!(
            pushes_from_event("task.updated", &serde_json::json!({"id": 12})),
            vec![SitePush::Refresh]
        );
        assert_eq!(
            pushes_from_event(".AbsenceUpdated", &serde_json::json!({"model": "absence"})),
            vec![SitePush::Refresh]
        );
        assert_eq!(
            pushes_from_event("EmployeeProfileSaved", &serde_json::json!({})),
            vec![SitePush::Refresh]
        );
        assert!(pushes_from_event("pusher:ping", &serde_json::json!({})).is_empty());
    }
}
