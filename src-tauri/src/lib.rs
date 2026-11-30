mod application;
mod commands;
mod domain;
mod infrastructure;
mod mcp;
mod shell;

#[cfg(target_os = "macos")]
mod bubble_panel;

use tauri::{Emitter, Manager, WindowEvent};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let state = application::AppState::bootstrap(app.handle());
            app.manage(state.clone());
            shell::remember_dock_icon(state.show_dock_icon());
            let shortcut = state.panel_shortcut();
            shell::install(app, &shortcut)?;
            if !state.setup_complete() {
                shell::open_welcome(app.handle())?;
            }
            state.spawn();
            mcp::serve(app.handle().clone(), state.clone());
            let updater = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    if let Ok(update) = commands::fetch_update(&updater).await {
                        if let Some(state) = updater.try_state::<application::AppState>() {
                            state
                                .inner
                                .remember_update(
                                    update.available,
                                    update.current.clone(),
                                    update.version.clone(),
                                    update.notes.clone(),
                                )
                                .await;
                        }
                        let _ = updater.emit("ritmo-update", &update);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(24 * 60 * 60)).await;
                }
            });
            if let Some((x, y)) = state.bubble_on_launch() {
                let _ = shell::show_bubble(app.handle(), x, y);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::snapshot,
            commands::mcp_info,
            commands::sign_in,
            commands::sign_out,
            commands::set_preferences,
            commands::set_calendar_visible,
            commands::add_task,
            commands::toggle_task,
            commands::clickup_statuses,
            commands::set_clickup_status,
            commands::clickup_preview,
            commands::show_task_window,
            commands::hide_task_window,
            commands::task_preview_id,
            commands::add_note,
            commands::pomodoro_action,
            commands::open_meeting,
            commands::assistant_summary,
            commands::assistant_ask,
            commands::set_gemini_key,
            commands::clear_gemini_key,
            commands::set_factorial_key,
            commands::clear_factorial_key,
            commands::set_clickup_key,
            commands::clear_clickup_key,
            commands::show_chat_window,
            commands::hide_chat_window,
            commands::show_gemini_window,
            commands::hide_gemini_window,
            commands::bubble_origin,
            commands::place_bubble,
            commands::toggle_bubble_chat,
            commands::bubble_chat_open,
            commands::save_bubble_spot,
            commands::show_settings_window,
            commands::hide_settings_window,
            commands::preview_notification,
            commands::finish_setup,
            commands::request_notifications,
            commands::notifications_allowed,
            commands::video_apps,
            commands::check_update,
            commands::pending_update,
            commands::install_update,
            commands::quit
        ])
        .on_window_event(|window, event| {
            if window.label() == "welcome" {
                if let WindowEvent::Destroyed = event {
                    shell::release_welcome(window.app_handle());
                }
                return;
            }
            let label = window.label();
            if label == "bubble" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                }
                return;
            }
            if label == "gemini" && shell::gemini_bubble_open() {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    shell::close_owned(window.app_handle(), label);
                }
                return;
            }
            if label != "panel" && label != "chat" && label != "gemini" && label != "settings" && label != "task" {
                return;
            }
            match event {
                WindowEvent::Focused(true) => shell::note_panel_focused(),
                WindowEvent::Focused(false) if shell::should_hide_on_blur() => {
                    shell::schedule_hide(window.app_handle());
                }
                WindowEvent::CloseRequested { api, .. } if label != "panel" => {
                    api.prevent_close();
                    shell::close_owned(window.app_handle(), label);
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("error al iniciar Ritmo")
        .run(|app, event| {
            if let tauri::RunEvent::Ready = event {
                #[cfg(target_os = "macos")]
                shell::enter_menu_bar(app);
            }
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<application::AppState>() {
                    let inner = state.inner.clone();
                    tauri::async_runtime::block_on(async {
                        let _ = inner.persist().await;
                    });
                }
            }
        });
}
