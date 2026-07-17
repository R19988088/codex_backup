pub mod config;
mod history;
pub mod migration;

use config::ProviderProfile;
use history::HistoryItem;
use migration::{ImportMode, ImportReport, Progress};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type AppResult<T> = std::result::Result<T, AppError>;
pub type CommandResult<T> = std::result::Result<T, String>;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ApplyResult {
    profile: ProviderProfile,
    history_saved: bool,
    warning: Option<String>,
}

#[derive(Default)]
struct OperationState {
    cancelled: Arc<AtomicBool>,
}

fn command<T>(result: AppResult<T>) -> CommandResult<T> {
    result.map_err(|error| error.to_string())
}

fn app_data_dir(app: &AppHandle) -> CommandResult<PathBuf> {
    app.path().app_data_dir().map_err(|error| error.to_string())
}

fn export_path(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.extension().and_then(|value| value.to_str()) == Some("codexbridge") {
        path.to_owned()
    } else {
        path.with_extension("codexbridge")
    }
}

#[tauri::command]
fn get_current_config() -> CommandResult<ProviderProfile> {
    command(config::read_current(&command(config::codex_home())?))
}

#[tauri::command]
fn list_profiles(app: AppHandle) -> CommandResult<Vec<HistoryItem>> {
    command(history::list(&app_data_dir(&app)?))
}

#[tauri::command]
fn get_profile(id: String, app: AppHandle) -> CommandResult<ProviderProfile> {
    command(history::load_profile(&app_data_dir(&app)?, &id))
}

#[tauri::command]
fn delete_profile(id: String, app: AppHandle) -> CommandResult<()> {
    command(history::delete(&app_data_dir(&app)?, &id))
}

#[tauri::command]
fn apply_config(profile: ProviderProfile, app: AppHandle) -> CommandResult<ApplyResult> {
    let home = command(config::codex_home())?;
    let active_provider_id = config::read_current(&home)
        .ok()
        .map(|current| current.provider_id);
    let mut profile = command(ProviderProfile::new(
        &profile.name,
        &profile.base_url,
        &profile.api_key,
    ))?;
    if let Some(provider_id) = active_provider_id {
        profile.provider_id = provider_id;
    }
    command(config::apply_profile(&home, &profile))?;
    let history_result =
        app_data_dir(&app).and_then(|path| command(history::save(&path, &profile)));
    Ok(ApplyResult {
        profile,
        history_saved: history_result.is_ok(),
        warning: history_result.err().map(|error| error.to_string()),
    })
}

#[tauri::command]
async fn export_data(
    path: String,
    app: AppHandle,
    state: State<'_, OperationState>,
) -> CommandResult<PathBuf> {
    let destination = export_path(path);
    let emitted_from = app.clone();
    let cancelled = Arc::clone(&state.cancelled);
    cancelled.store(false, Ordering::Release);
    let result = tauri::async_runtime::spawn_blocking(move || {
        let home = config::codex_home()?;
        let profile = config::read_current(&home)?;
        migration::export_bundle_with_cancel(
            &home,
            &destination,
            &profile,
            || cancelled.load(Ordering::Acquire),
            |progress: Progress| {
                let _ = emitted_from.emit("operation-progress", progress);
            },
        )?;
        Ok::<_, AppError>(destination)
    })
    .await
    .map_err(|error| format!("导出任务异常结束: {error}"))?;
    command(result)
}

#[tauri::command]
fn cancel_operation(state: State<'_, OperationState>) {
    state.cancelled.store(true, Ordering::Release);
}

#[tauri::command]
async fn import_data(
    path: String,
    mode: ImportMode,
    app: AppHandle,
) -> CommandResult<ImportReport> {
    let bundle = PathBuf::from(path);
    let emitted_from = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let home = config::codex_home()?;
        migration::ensure_import_ready(&bundle, &home)?;
        let profile = config::read_current(&home)?;
        migration::import_bundle(&bundle, &home, mode, &profile, |progress: Progress| {
            let _ = emitted_from.emit("operation-progress", progress);
        })
    })
    .await
    .map_err(|error| format!("导入任务异常结束: {error}"))?;
    command(result)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(OperationState::default())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            get_current_config,
            list_profiles,
            get_profile,
            delete_profile,
            apply_config,
            export_data,
            cancel_operation,
            import_data
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Codex Bridge");
}

#[cfg(test)]
mod tests {
    use super::export_path;
    use std::path::PathBuf;

    #[test]
    fn export_path_adds_bundle_extension() {
        assert_eq!(
            export_path("/tmp/codex-backup"),
            PathBuf::from("/tmp/codex-backup.codexbridge")
        );
        assert_eq!(
            export_path("/tmp/codex-backup.codexbridge"),
            PathBuf::from("/tmp/codex-backup.codexbridge")
        );
    }
}
