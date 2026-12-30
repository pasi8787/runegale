#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod events;
mod state;

use tauri::Manager;

use crate::state::AppState;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .expect("app data directory could not be resolved");
            let state = AppState::new(&data_dir)
                .expect("account state could not be initialized; is the data directory writable?");
            state.engine().start_connected_accounts(app.handle());
            app.manage(state);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::account_add_gmail,
            commands::account_list,
            commands::account_reconnect,
            commands::account_check_now,
            commands::check_now_global,
            commands::thread_fetch_bodies,
            commands::thread_get,
            commands::thread_prefetch,
            commands::threads_list
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
