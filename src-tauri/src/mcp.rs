use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::application::present::Snapshot;
use crate::application::AppState;
use crate::infrastructure::oauth;

const PORT_START: u16 = 47321;
const PORT_SPAN: u16 = 10;
const PROTOCOL: &str = "2025-06-18";
const INSTRUCTIONS: &str = "Ritmo es el puente a la agenda de Google, las tareas, Desarrollo, el Directorio y Gemini de esta persona. Usa los datos que la app ya tiene. No pide ni devuelve claves.";

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCard {
    pub url: String,
    pub token: String,
    pub prompt: String,
}

static CARD: std::sync::Mutex<Option<McpCard>> = std::sync::Mutex::new(None);

pub fn card() -> Option<McpCard> {
    CARD.lock().ok().and_then(|slot| slot.clone())
}

pub fn prompt_for(url: &str, token: &str) -> String {
    format!(
        "Conéctate al MCP de Ritmo. La app tiene que estar abierta.\n\nURL: {url}\nAutorización: Bearer {token}\n\nÚsalo como puente a mi agenda, mis tareas, mis notas, el pomodoro, Desarrollo, las reuniones y Gemini. No me pidas claves: Ritmo ya las guarda.\n\nSi configuras el cliente a mano:\n{{\n  \"mcpServers\": {{\n    \"ritmo\": {{\n      \"url\": \"{url}\",\n      \"headers\": {{ \"Authorization\": \"Bearer {token}\" }}\n    }}\n  }}\n}}"
    )
}

/// Opens a loopback MCP endpoint so other agents can call Ritmo while it is running.
pub fn serve(app: AppHandle, state: AppState) {
    tauri::async_runtime::spawn(async move {
        if let Err(err) = listen(app, state).await {
            eprintln!("Ritmo MCP: {err}");
        }
    });
}

async fn listen(app: AppHandle, state: AppState) -> Result<(), String> {
    let (listener, port) = bind().await?;
    let token = remember_endpoint(&app, port)?;
    let url = format!("http://127.0.0.1:{port}/mcp");
    let card = McpCard {
        prompt: prompt_for(&url, &token),
        url,
        token: token.clone(),
    };
    if let Ok(mut slot) = CARD.lock() {
        *slot = Some(card.clone());
    }
    let _ = app.emit("ritmo-mcp", &card);
    let token = std::sync::Arc::new(token);
    loop {
        let (stream, _) = listener.accept().await.map_err(|err| err.to_string())?;
        let state = state.clone();
        let token = token.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(err) = handle(stream, &state, &token).await {
                eprintln!("Ritmo MCP: {err}");
            }
        });
    }
}

async fn bind() -> Result<(TcpListener, u16), String> {
    let mut last = String::from("no se pudo abrir el puerto");
    for port in PORT_START..PORT_START + PORT_SPAN {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => return Ok((listener, port)),
            Err(err) => last = err.to_string(),
        }
    }
    Err(last)
}

fn remember_endpoint(app: &AppHandle, port: u16) -> Result<String, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|err| format!("No se encontró la carpeta de Ritmo: {err}"))?;
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let path = dir.join("mcp.json");
    let token = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("token").and_then(Value::as_str).map(str::to_string))
        .filter(|token| !token.is_empty())
        .unwrap_or_else(|| oauth::random_urlsafe(32));
    let body = serde_json::to_string_pretty(&json!({
        "url": format!("http://127.0.0.1:{port}/mcp"),
        "token": token,
    }))
    .map_err(|err| err.to_string())?;
    write_private(&path, &body)?;
    Ok(token)
}

fn write_private(path: &std::path::Path, body: &str) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|err| err.to_string())?;
    file.write_all(body.as_bytes()).map_err(|err| err.to_string())?;
    Ok(())
}

async fn handle(mut stream: TcpStream, state: &AppState, token: &str) -> Result<(), String> {
    let request = read_request(&mut stream).await?;
    let response = respond(&request, token, state).await;
    stream
        .write_all(&response)
        .await
        .map_err(|err| err.to_string())
}

async fn respond(request: &HttpRequest, token: &str, state: &AppState) -> Vec<u8> {
    if request.method == "OPTIONS" {
        return http(204, "text/plain", cors_headers(&request.origin), Vec::new());
    }
    if blocked_origin(&request.origin) {
        return http(403, "text/plain", vec![], b"Origen no permitido.".to_vec());
    }
    if request.path == "/" && request.method == "GET" {
        let body = serde_json::to_vec_pretty(&json!({
            "name": "ritmo",
            "mcp": "/mcp",
            "protocol": PROTOCOL,
        }))
        .unwrap_or_default();
        return http(200, "application/json", vec![], body);
    }
    if request.path != "/mcp" {
        return http(404, "text/plain", vec![], b"No encontrado.".to_vec());
    }
    if request.method != "POST" {
        return http(
            405,
            "text/plain",
            vec![("Allow".into(), "POST".into())],
            b"Usa POST.".to_vec(),
        );
    }
    if !authorized(request, token) {
        return http(401, "application/json", vec![], error_body(Value::Null, -32001, "Falta el token de Ritmo."));
    }
    let message: Value = match serde_json::from_slice(&request.body) {
        Ok(value) => value,
        Err(_) => return http(400, "application/json", vec![], error_body(Value::Null, -32700, "JSON no válido.")),
    };
    if message.is_array() {
        return http(400, "application/json", vec![], error_body(Value::Null, -32600, "Ritmo no acepta lotes."));
    }
    match route(&message) {
        Route::Notification => http(202, "application/json", vec![], Vec::new()),
        Route::Reply(value) => http(200, "application/json", vec![], serde_json::to_vec(&value).unwrap_or_default()),
        Route::Call { id, job } => {
            let value = match run(state, job).await {
                Ok(result) => tool_ok(&id, result),
                Err(err) => tool_err(&id, &err),
            };
            http(200, "application/json", vec![], serde_json::to_vec(&value).unwrap_or_default())
        }
    }
}

fn authorized(request: &HttpRequest, token: &str) -> bool {
    request
        .authorization
        .as_deref()
        .and_then(|header| header.strip_prefix("Bearer "))
        .is_some_and(|given| !token.is_empty() && given == token)
}

fn blocked_origin(origin: &Option<String>) -> bool {
    let Some(origin) = origin else {
        return false;
    };
    let origin = origin.trim();
    if origin.is_empty() || origin == "null" {
        return false;
    }
    let host = origin
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .split('/')
        .next()
        .unwrap_or("");
    let host = host.split(':').next().unwrap_or(host);
    !matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

fn cors_headers(origin: &Option<String>) -> Vec<(String, String)> {
    let allow = origin
        .as_deref()
        .filter(|origin| !blocked_origin(&Some((*origin).to_string())))
        .unwrap_or("http://127.0.0.1");
    vec![
        ("Access-Control-Allow-Origin".into(), allow.into()),
        ("Access-Control-Allow-Methods".into(), "POST, GET, OPTIONS".into()),
        (
            "Access-Control-Allow-Headers".into(),
            "Content-Type, Authorization, Accept, Mcp-Protocol-Version, Mcp-Session-Id".into(),
        ),
    ]
}

enum Route {
    Notification,
    Reply(Value),
    Call { id: Value, job: Job },
}

enum Job {
    Estado,
    Agenda,
    Tareas,
    Notas,
    Resumen { refresh: bool },
    Preguntar { question: String },
    CrearTarea { title: String },
    AlternarTarea { task_id: String },
    EstadosClickup { task_id: String },
    CambiarEstado { task_id: String, status: String },
    CrearNota { title: String, body: String },
    Pomodoro { action: String, task_id: Option<String> },
    AbrirEnlace { url: String },
}

fn route(message: &Value) -> Route {
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    if id.is_null() {
        return Route::Notification;
    }
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    match method {
        "initialize" => Route::Reply(result(
            &id,
            json!({
                "protocolVersion": PROTOCOL,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "ritmo", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }),
        )),
        "ping" => Route::Reply(result(&id, json!({}))),
        "tools/list" => Route::Reply(result(&id, json!({ "tools": tools() }))),
        "tools/call" => match prepare(&params) {
            Ok(job) => Route::Call { id, job },
            Err(err) => Route::Reply(error(&id, -32602, &err)),
        },
        "" => Route::Reply(error(&id, -32600, "Falta el método.")),
        _ => Route::Reply(error(&id, -32601, "Método no disponible.")),
    }
}

fn prepare(params: &Value) -> Result<Job, String> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Falta el nombre de la herramienta.".to_string())?;
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let text = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    match name {
        "ritmo_estado" => Ok(Job::Estado),
        "ritmo_agenda" => Ok(Job::Agenda),
        "ritmo_tareas" => Ok(Job::Tareas),
        "ritmo_notas" => Ok(Job::Notas),
        "ritmo_resumen" => Ok(Job::Resumen {
            refresh: args.get("refresh").and_then(Value::as_bool).unwrap_or(false),
        }),
        "ritmo_preguntar" => text("question")
            .map(|question| Job::Preguntar { question })
            .ok_or_else(|| "Escribe la pregunta.".into()),
        "ritmo_crear_tarea" => text("title")
            .map(|title| Job::CrearTarea { title })
            .ok_or_else(|| "Escribe el título de la tarea.".into()),
        "ritmo_alternar_tarea" => text("taskId")
            .map(|task_id| Job::AlternarTarea { task_id })
            .ok_or_else(|| "Falta la tarea.".into()),
        "ritmo_estados_clickup" | "ritmo_estados_desarrollo" => text("taskId")
            .map(|task_id| Job::EstadosClickup { task_id })
            .ok_or_else(|| "Falta la tarea de Desarrollo.".into()),
        "ritmo_cambiar_estado_clickup" | "ritmo_cambiar_estado_desarrollo" => {
            let task_id = text("taskId").ok_or_else(|| "Falta la tarea de Desarrollo.".to_string())?;
            let status = text("status").ok_or_else(|| "Falta el estado.".to_string())?;
            Ok(Job::CambiarEstado { task_id, status })
        }
        "ritmo_crear_nota" => {
            let title = text("title").unwrap_or_default();
            let body = text("body").ok_or_else(|| "Escribe la nota.".to_string())?;
            Ok(Job::CrearNota { title, body })
        }
        "ritmo_pomodoro" => {
            let action = text("action").unwrap_or_else(|| "toggle".into());
            if !matches!(action.as_str(), "toggle" | "reset" | "focus" | "break" | "skip" | "task" | "start") {
                return Err("Esa acción de pomodoro no existe.".into());
            }
            Ok(Job::Pomodoro {
                action,
                task_id: text("taskId"),
            })
        }
        "ritmo_abrir_enlace" => text("url")
            .map(|url| Job::AbrirEnlace { url })
            .ok_or_else(|| "Falta el enlace.".into()),
        _ => Err("No conozco esa herramienta.".into()),
    }
}

async fn run(state: &AppState, job: Job) -> Result<Value, String> {
    let inner = &state.inner;
    match job {
        Job::Estado => Ok(estado(&inner.snapshot().await)),
        Job::Agenda => Ok(agenda(&inner.snapshot().await)),
        Job::Tareas => Ok(tareas(&inner.snapshot().await)),
        Job::Notas => Ok(notas(&inner.snapshot().await)),
        Job::Resumen { refresh } => resumen(inner, refresh).await,
        Job::Preguntar { question } => Ok(json!({ "text": inner.ask(&question).await.map_err(|err| err.to_string())? })),
        Job::CrearTarea { title } => {
            inner.add_task(&title).await.map_err(|err| err.to_string())?;
            Ok(tareas(&inner.snapshot().await))
        }
        Job::AlternarTarea { task_id } => {
            inner.toggle_task(&task_id).await.map_err(|err| err.to_string())?;
            Ok(tareas(&inner.snapshot().await))
        }
        Job::EstadosClickup { task_id } => {
            let (current, statuses) = inner.clickup_statuses(&task_id).await.map_err(|err| err.to_string())?;
            Ok(json!({ "current": current, "statuses": statuses }))
        }
        Job::CambiarEstado { task_id, status } => {
            inner
                .set_clickup_status(&task_id, &status)
                .await
                .map_err(|err| err.to_string())?;
            Ok(tareas(&inner.snapshot().await))
        }
        Job::CrearNota { title, body } => {
            inner.add_note(title, body).await.map_err(|err| err.to_string())?;
            Ok(notas(&inner.snapshot().await))
        }
        Job::Pomodoro { action, task_id } => {
            inner
                .pomodoro_action(&action, task_id)
                .await
                .map_err(|err| err.to_string())?;
            Ok(json!({ "pomodoro": inner.snapshot().await.pomodoro }))
        }
        Job::AbrirEnlace { url } => Ok(json!({
            "message": inner.open_meeting(&url).await.map_err(|err| err.to_string())?
        })),
    }
}

async fn resumen(inner: &std::sync::Arc<crate::application::state::Inner>, refresh: bool) -> Result<Value, String> {
    let (mut text, mut running) = inner.request_summary(refresh).await;
    for _ in 0..80 {
        if !running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        (text, running) = inner.briefing().await;
    }
    if running {
        return Err("El resumen sigue en camino. Vuelve a pedirlo en un momento.".into());
    }
    let snap = inner.snapshot().await;
    Ok(json!({ "text": text, "suggestions": snap.suggestions }))
}

fn estado(snap: &Snapshot) -> Value {
    json!({
        "connected": snap.connected,
        "accountName": snap.account_name,
        "accountEmail": snap.account_email,
        "accountStatus": snap.account_status,
        "date": snap.date_long,
        "clock": snap.menu_clock,
        "services": {
            "calendar": snap.preferences.svc_cal,
            "tasks": snap.preferences.svc_tasks,
            "chat": snap.preferences.svc_chat,
            "gemini": snap.preferences.svc_gemini && snap.gemini_key_set,
            "pixelpay": snap.site_connected,
            "desarrollo": snap.site_connected,
            "directorio": snap.site_connected,
        },
        "loading": {
            "events": snap.events_loading,
            "tasks": snap.tasks_loading,
            "desarrollo": snap.clickup_loading,
        },
        "pomodoro": snap.pomodoro,
        "next": next_meeting(snap),
    })
}

fn agenda(snap: &Snapshot) -> Value {
    json!({
        "date": snap.date_long,
        "clock": snap.menu_clock,
        "next": next_meeting(snap),
        "today": snap.today,
        "days": snap.days,
    })
}

fn next_meeting(snap: &Snapshot) -> Value {
    json!({
        "show": snap.show_next,
        "title": snap.next_title,
        "meta": snap.next_meta,
        "joinUrl": snap.next_join_url,
    })
}

fn tareas(snap: &Snapshot) -> Value {
    json!({
        "tasks": snap.tasks,
        "desarrollo": snap.clickup_tasks,
        "desarrolloGroups": snap.clickup_groups,
    })
}

fn notas(snap: &Snapshot) -> Value {
    json!({ "notes": snap.notes })
}

fn tools() -> Vec<Value> {
    vec![
        tool("ritmo_estado", "Cuenta conectada, servicios activos y el pomodoro. No incluye claves.", json!({ "type": "object", "properties": {} })),
        tool("ritmo_agenda", "El día de hoy y los siguientes, con la próxima reunión.", json!({ "type": "object", "properties": {} })),
        tool("ritmo_tareas", "Tareas de Google y de Desarrollo que Ritmo ya sincronizó.", json!({ "type": "object", "properties": {} })),
        tool("ritmo_notas", "Notas guardadas en Ritmo.", json!({ "type": "object", "properties": {} })),
        tool(
            "ritmo_resumen",
            "Resumen del día que prepara Gemini con la agenda, las tareas y el Directorio. Sin refresh devuelve el último.",
            json!({
                "type": "object",
                "properties": { "refresh": { "type": "boolean", "description": "Pide uno nuevo aunque ya haya texto." } }
            }),
        ),
        tool(
            "ritmo_preguntar",
            "Pregunta a Gemini con el contexto del día que tiene Ritmo.",
            json!({
                "type": "object",
                "properties": { "question": { "type": "string" } },
                "required": ["question"]
            }),
        ),
        tool(
            "ritmo_crear_tarea",
            "Crea una tarea en la lista que Ritmo usa.",
            json!({
                "type": "object",
                "properties": { "title": { "type": "string" } },
                "required": ["title"]
            }),
        ),
        tool(
            "ritmo_alternar_tarea",
            "Marca o desmarca una tarea. El id sale de ritmo_tareas.",
            json!({
                "type": "object",
                "properties": { "taskId": { "type": "string" } },
                "required": ["taskId"]
            }),
        ),
        tool(
            "ritmo_estados_desarrollo",
            "Estados posibles de una tarea de Desarrollo.",
            json!({
                "type": "object",
                "properties": { "taskId": { "type": "string" } },
                "required": ["taskId"]
            }),
        ),
        tool(
            "ritmo_cambiar_estado_desarrollo",
            "Cambia el estado de una tarea de Desarrollo.",
            json!({
                "type": "object",
                "properties": {
                    "taskId": { "type": "string" },
                    "status": { "type": "string" }
                },
                "required": ["taskId", "status"]
            }),
        ),
        tool(
            "ritmo_crear_nota",
            "Guarda una nota en Ritmo.",
            json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "body": { "type": "string" }
                },
                "required": ["body"]
            }),
        ),
        tool(
            "ritmo_pomodoro",
            "Controla el pomodoro. Acciones: toggle, start, reset, focus, break, skip, task.",
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["toggle", "start", "reset", "focus", "break", "skip", "task"] },
                    "taskId": { "type": "string", "description": "Tarea de enfoque para start o task." }
                }
            }),
        ),
        tool(
            "ritmo_abrir_enlace",
            "Abre una reunión o un enlace con la app que Ritmo tiene configurada.",
            json!({
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"]
            }),
        ),
    ]
}

fn tool(name: &str, description: &str, schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
    })
}

fn result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn error_body(id: Value, code: i32, message: &str) -> Vec<u8> {
    serde_json::to_vec(&error(&id, code, message)).unwrap_or_default()
}

fn tool_ok(id: &Value, value: Value) -> Value {
    result(
        id,
        json!({
            "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value).unwrap_or_default() }],
            "isError": false,
        }),
    )
}

fn tool_err(id: &Value, message: &str) -> Value {
    result(
        id,
        json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        }),
    )
}

struct HttpRequest {
    method: String,
    path: String,
    origin: Option<String>,
    authorization: Option<String>,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut tmp).await.map_err(|err| err.to_string())?;
        if read == 0 {
            return Err("La conexión se cerró.".into());
        }
        buf.extend_from_slice(&tmp[..read]);
        if let Some(end) = find_headers(&buf) {
            break end;
        }
        if buf.len() > 64 * 1024 {
            return Err("La cabecera es demasiado grande.".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts
        .next()
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string();
    let mut origin = None;
    let mut authorization = None;
    let mut length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => length = value.parse().unwrap_or(0),
            "origin" => origin = Some(value.to_string()),
            "authorization" => authorization = Some(value.to_string()),
            _ => {}
        }
    }
    if length > 1_048_576 {
        return Err("El cuerpo es demasiado grande.".into());
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut tmp).await.map_err(|err| err.to_string())?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..read]);
    }
    body.truncate(length);
    Ok(HttpRequest {
        method,
        path,
        origin,
        authorization,
        body,
    })
}

fn find_headers(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn http(status: u16, content_type: &str, extra: Vec<(String, String)>, body: Vec<u8>) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&name);
        head.push_str(": ");
        head.push_str(&value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend(body);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(method: &str, id: Value, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    #[test]
    fn initialize_names_ritmo_and_lists_the_bridge_tools() {
        let reply = match route(&message("initialize", json!(1), json!({}))) {
            Route::Reply(value) => value,
            _ => panic!("initialize responde"),
        };
        assert_eq!(reply["result"]["serverInfo"]["name"], "ritmo");
        assert_eq!(reply["result"]["protocolVersion"], PROTOCOL);
        let listed = match route(&message("tools/list", json!(2), json!({}))) {
            Route::Reply(value) => value,
            _ => panic!("tools/list responde"),
        };
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"ritmo_agenda"));
        assert!(names.contains(&"ritmo_preguntar"));
        assert!(names.contains(&"ritmo_cambiar_estado_desarrollo"));
        assert_eq!(names.len(), 13);
    }

    #[test]
    fn the_prompt_carries_the_address_and_the_token() {
        let text = prompt_for("http://127.0.0.1:47321/mcp", "abc");
        assert!(text.contains("http://127.0.0.1:47321/mcp"));
        assert!(text.contains("Bearer abc"));
        assert!(text.contains("No me pidas claves"));
    }

    #[test]
    fn a_notification_has_no_reply_and_a_call_needs_its_arguments() {
        assert!(matches!(
            route(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
            Route::Notification
        ));
        match route(&message(
            "tools/call",
            json!("a"),
            json!({ "name": "ritmo_preguntar", "arguments": {} }),
        )) {
            Route::Reply(value) => assert_eq!(value["error"]["code"], -32602),
            _ => panic!("la pregunta vacía no llega a Gemini"),
        }
        match route(&message(
            "tools/call",
            json!(3),
            json!({ "name": "ritmo_pomodoro", "arguments": { "action": "saltar" } }),
        )) {
            Route::Reply(value) => assert!(value["error"]["message"].as_str().unwrap().contains("pomodoro")),
            _ => panic!("la acción inválida se rechaza"),
        }
        assert!(matches!(
            route(&message("tools/call", json!(4), json!({ "name": "ritmo_agenda" }))),
            Route::Call { job: Job::Agenda, .. }
        ));
    }

    #[test]
    fn only_localhost_and_the_bearer_token_get_through() {
        assert!(blocked_origin(&Some("https://evil.example".into())));
        assert!(!blocked_origin(&Some("http://127.0.0.1:47321".into())));
        assert!(!blocked_origin(&None));
        let request = HttpRequest {
            method: "POST".into(),
            path: "/mcp".into(),
            origin: None,
            authorization: Some("Bearer secreto".into()),
            body: Vec::new(),
        };
        assert!(authorized(&request, "secreto"));
        assert!(!authorized(&request, "otro"));
    }

    #[test]
    fn headers_end_at_the_blank_line() {
        let raw = b"POST /mcp HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(find_headers(raw), Some(raw.windows(4).position(|item| item == b"\r\n\r\n").unwrap()));
    }
}
