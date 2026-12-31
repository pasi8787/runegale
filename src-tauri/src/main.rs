#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod events;
mod state;

use std::path::{Path, PathBuf};

use tauri::Manager;
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::prelude::*;

use crate::state::AppState;

const LOG_FILE_PREFIX: &str = "runegale";
const LOG_FILE_SUFFIX: &str = "log";
const LOG_MAX_FILES: usize = 30;
const LOG_DEFAULT_FILTER: &str = "info";

fn main() {
    let context = tauri::generate_context!();
    // Resolve the data directory and initialize logging before the builder,
    // so failures ahead of setup (plugin init, context preparation) are
    // logged too.
    let data_dir =
        app_data_dir(context.config()).expect("app data directory could not be resolved");
    let log_guard = init_tracing(&data_dir);
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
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
        .run(context)
        .expect("error while running tauri application");
    // run() returns only after the event loop ends, i.e. on a clean exit;
    // dropping the guard here signals the log worker to shut down and waits
    // for it to flush, so buffered file lines survive a normal exit. (Crash
    // exits lose whatever is still buffered, which is acceptable.)
    drop(log_guard);
}

/// Mirrors `app.path().app_data_dir()` for configs without an
/// `app > appDirectoriesOverride`: the platform data directory plus the
/// config identifier. If an override is ever added to tauri.conf.json, this
/// resolution must follow it or the log file and database will diverge.
fn app_data_dir(config: &tauri::utils::config::Config) -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join(&config.identifier))
}

fn init_tracing(data_dir: &Path) -> WorkerGuard {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(LOG_DEFAULT_FILTER));
    let (subscriber, guard) = tracing_stack(data_dir, filter);
    subscriber.init();
    guard
}

fn tracing_stack(
    data_dir: &Path,
    filter: tracing_subscriber::EnvFilter,
) -> (
    impl tracing::Subscriber + Send + Sync + 'static,
    WorkerGuard,
) {
    let (file_writer, guard) = rolling_log_writer(data_dir);
    let console = tracing_subscriber::fmt::layer().with_writer(std::io::stdout);
    let file = tracing_subscriber::fmt::layer()
        .with_writer(file_writer)
        .with_ansi(false);
    let stack = runegale_gmail::redact::RedactingSubscriber::new(
        tracing_subscriber::registry()
            .with(console)
            .with(file)
            .with(filter),
    );
    (stack, guard)
}

fn rolling_log_writer(data_dir: &Path) -> (NonBlocking, WorkerGuard) {
    match RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(LOG_FILE_PREFIX)
        .filename_suffix(LOG_FILE_SUFFIX)
        .max_log_files(LOG_MAX_FILES)
        .build(data_dir)
    {
        Ok(appender) => tracing_appender::non_blocking(appender),
        Err(error) => {
            eprintln!("file log sink unavailable ({error}); logging to the console only");
            tracing_appender::non_blocking(std::io::sink())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::fs;
    use std::path::PathBuf;

    fn temp_log_dir(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("runegale-main-tests-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp log directory should be creatable");
        dir
    }

    fn log_files(dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = fs::read_dir(dir)
            .expect("log directory should be readable")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension() == Some(OsStr::new(LOG_FILE_SUFFIX)))
            .collect();
        files.sort();
        files
    }

    #[test]
    fn rolling_log_writer_creates_the_log_file() {
        let dir = temp_log_dir("sink-creates-file");
        let (writer, guard) = rolling_log_writer(&dir);
        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer)
            .with_ansi(false)
            .finish();
        let default = tracing::subscriber::set_default(subscriber);
        tracing::info!("runegale log sink smoke test");
        drop(default);
        // Dropping the guard signals the worker to shut down and flush; this
        // is the behavior main() relies on for a clean exit.
        drop(guard);
        let files = log_files(&dir);
        assert_eq!(files.len(), 1, "exactly one daily log file should exist");
        let content = fs::read_to_string(&files[0]).expect("log file should be readable");
        assert!(content.contains("runegale log sink smoke test"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rolling_log_writer_falls_back_when_directory_is_invalid() {
        let dir = temp_log_dir("sink-fallback");
        let blocker = dir.join("blocked");
        fs::write(&blocker, b"not a directory").expect("blocker file should be written");
        let invalid = blocker.join("logs");
        let (writer, guard) = rolling_log_writer(&invalid);
        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer)
            .with_ansi(false)
            .finish();
        let default = tracing::subscriber::set_default(subscriber);
        tracing::info!("the fallback sink should accept records without panicking");
        drop(default);
        drop(guard);
        assert!(log_files(&dir).is_empty(), "no log file should be created");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_sink_redacts_sensitive_fields() {
        let dir = temp_log_dir("sink-redaction");
        let (subscriber, guard) =
            tracing_stack(&dir, tracing_subscriber::EnvFilter::new(LOG_DEFAULT_FILTER));
        let default = tracing::subscriber::set_default(subscriber);
        tracing::info!(
            account_id = "acct-1",
            client_secret = "super-secret-client-secret",
            refresh_token = "ya29.super-secret-refresh-token",
            "redaction smoke test"
        );
        drop(default);
        drop(guard);
        let files = log_files(&dir);
        assert_eq!(files.len(), 1);
        let content = fs::read_to_string(&files[0]).expect("log file should be readable");
        assert!(content.contains("[REDACTED]"));
        assert!(!content.contains("super-secret-client-secret"));
        assert!(!content.contains("ya29.super-secret-refresh-token"));
        assert!(
            content.contains("acct-1"),
            "non-sensitive fields should survive"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
