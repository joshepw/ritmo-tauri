use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::domain::AppError;
use crate::infrastructure::site::{self, ReverbConfig, SitePush};

const PING_EVERY: Duration = Duration::from_secs(25);
const READ_IDLE: Duration = Duration::from_secs(90);

pub async fn listen_once(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    user_id: &str,
    reverb: &ReverbConfig,
    pushes: mpsc::Sender<SitePush>,
    mut stop: tokio::sync::watch::Receiver<u64>,
    generation: u64,
) -> Result<(), AppError> {
    let config = site::fill_reverb(reverb, base);
    let url = site::socket_url(&config, base)?;
    let channel = site::channel_name(user_id);
    let (socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .map_err(|_| AppError::message("No se pudo abrir el canal de avisos."))?;
    let (mut write, mut read) = socket.split();
    let mut subscribed = false;
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = stop.changed() => {
                if *stop.borrow() != generation {
                    let _ = write.close().await;
                    return Ok(());
                }
            }
            _ = ping.tick() => {
                let payload = json!({ "event": "pusher:ping", "data": {} }).to_string();
                if write.send(Message::Text(payload.into())).await.is_err() {
                    return Err(AppError::message("Se cortó el canal de avisos."));
                }
            }
            incoming = tokio::time::timeout(READ_IDLE, read.next()) => {
                let message = match incoming {
                    Ok(Some(Ok(message))) => message,
                    Ok(Some(Err(_))) | Ok(None) => {
                        return Err(AppError::message("Se cortó el canal de avisos."));
                    }
                    Err(_) => return Err(AppError::message("El canal de avisos no respondió.")),
                };
                match message {
                    Message::Ping(payload) => {
                        let _ = write.send(Message::Pong(payload)).await;
                    }
                    Message::Pong(_) | Message::Frame(_) => {}
                    Message::Close(_) => {
                        return Err(AppError::message("Se cortó el canal de avisos."));
                    }
                    Message::Binary(_) => {}
                    Message::Text(text) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let event = value.get("event").and_then(Value::as_str).unwrap_or("");
                        if event == "pusher:ping" {
                            let payload = json!({ "event": "pusher:pong", "data": {} }).to_string();
                            let _ = write.send(Message::Text(payload.into())).await;
                            continue;
                        }
                        if event == "pusher:connection_established" && !subscribed {
                            let socket_id = socket_id_from(value.get("data").unwrap_or(&Value::Null))
                                .ok_or_else(|| AppError::message("Reverb no devolvió el socket."))?;
                            let auth = site::authorize_channel(
                                http,
                                base,
                                token,
                                &config.auth_endpoint,
                                &socket_id,
                                &channel,
                            )
                            .await?;
                            let subscribe = json!({
                                "event": "pusher:subscribe",
                                "data": { "channel": channel, "auth": auth }
                            })
                            .to_string();
                            write
                                .send(Message::Text(subscribe.into()))
                                .await
                                .map_err(|_| AppError::message("No se pudo suscribir a los avisos."))?;
                            subscribed = true;
                            continue;
                        }
                        if event == "pusher:error" || event == "pusher:subscription_error" {
                            return Err(AppError::message("Reverb rechazó la suscripción."));
                        }
                        if !subscribed {
                            continue;
                        }
                        let incoming_channel = value.get("channel").and_then(Value::as_str);
                        if !site::event_belongs_to_channel(incoming_channel, &channel) {
                            continue;
                        }
                        let data = value.get("data").cloned().unwrap_or(Value::Null);
                        for push in site::pushes_from_event(event, &data) {
                            if pushes.send(push).await.is_err() {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
    }
}

fn socket_id_from(data: &Value) -> Option<String> {
    let payload = match data {
        Value::String(text) => serde_json::from_str(text).ok()?,
        other => other.clone(),
    };
    payload
        .get("socket_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_payload_keeps_the_socket() {
        assert_eq!(
            socket_id_from(&Value::String(
                r#"{"socket_id":"12.34","activity_timeout":30}"#.into()
            ))
            .as_deref(),
            Some("12.34")
        );
    }
}
