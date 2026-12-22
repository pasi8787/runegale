#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[derive(Default)]
struct AppState;

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(AppState::default())
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}