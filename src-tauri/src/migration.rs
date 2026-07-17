use crate::config::ProviderProfile;
use crate::{AppError, AppResult};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value as TomlValue};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use sha2::{Digest, Sha256};

pub const PROVIDER_PLACEHOLDER: &str = "$ACTIVE_PROVIDER";
const FORMAT_VERSION: u32 = 1;
const BUFFER_SIZE: usize = 128 * 1024;
const PROGRESS_INTERVAL: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format_version: u32,
    pub created_at: String,
    pub source_platform: String,
    pub codex_version: Option<String>,
    pub files: Vec<ManifestFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub stage: String,
    pub completed: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    Merge,
    Replace,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub imported: u64,
    pub skipped: u64,
    pub conflicts: Vec<String>,
    pub backup_path: Option<PathBuf>,
}

const EXPORT_DIRECTORIES: &[&str] = &[
    "rules",
    "skills",
    "automations",
    "memories",
    "ambient-suggestions",
];

const EXPORT_FILES: &[&str] = &["AGENTS.md", "config.toml"];

fn export_candidates(home: &Path) -> AppResult<Vec<PathBuf>> {
    let mut files = Vec::new();
    for name in EXPORT_DIRECTORIES {
        collect_files(&home.join(name), &mut files)?;
    }
    for name in EXPORT_FILES {
        let path = home.join(name);
        if path.is_file() {
            files.push(path);
        }
    }
    if let Ok(entries) = fs::read_dir(home) {
        for entry in entries {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if path.is_file()
                && name.ends_with(".sqlite")
                && (name.starts_with("goals_") || name.starts_with("memories_"))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn collect_files(path: &Path, files: &mut Vec<PathBuf>) -> AppResult<()> {
    if !path.exists() {
        return Ok(());
    }
    if path.is_file() {
        files.push(path.to_owned());
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        collect_files(&entry?.path(), files)?;
    }
    Ok(())
}

fn sanitize_jsonl_line(line: &str, provider_id: &str) -> AppResult<String> {
    let mut value: Value = serde_json::from_str(line)
        .map_err(|error| AppError::Message(format!("任务记录 JSON 格式错误: {error}")))?;
    sanitize_provider_fields(&mut value, provider_id);
    serde_json::to_string(&value)
        .map_err(|error| AppError::Message(format!("无法生成任务记录 JSON: {error}")))
}

fn sanitize_provider_fields(value: &mut Value, provider_id: &str) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if matches!(key.as_str(), "model_provider" | "model_provider_id")
                    && child.as_str() == Some(provider_id)
                {
                    *child = Value::String(PROVIDER_PLACEHOLDER.into());
                } else {
                    sanitize_provider_fields(child, provider_id);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                sanitize_provider_fields(child, provider_id);
            }
        }
        _ => {}
    }
}

pub fn export_bundle(
    home: &Path,
    destination: &Path,
    profile: &ProviderProfile,
    progress: impl Fn(Progress),
) -> AppResult<()> {
    export_bundle_with_cancel(home, destination, profile, || false, progress)
}

pub fn export_bundle_with_cancel(
    home: &Path,
    destination: &Path,
    profile: &ProviderProfile,
    is_cancelled: impl Fn() -> bool,
    progress: impl Fn(Progress),
) -> AppResult<()> {
    let candidates = export_candidates(home)?;
    let total = candidates
        .iter()
        .filter_map(|path| fs::metadata(path).ok())
        .map(|metadata| metadata.len())
        .sum();
    let parent = destination
        .parent()
        .ok_or_else(|| AppError::Message("导出路径缺少父目录".into()))?;
    fs::create_dir_all(parent)?;
    let staging = tempfile::tempdir_in(parent)?;
    let output = staging.path().join("bundle.tmp");
    let file = fs::File::create(&output)?;
    let mut archive = ZipWriter::new(file);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1));
    let mut manifest_files = Vec::new();
    let mut completed: u64 = 0;
    let mut last_reported: u64 = 0;

    for source in candidates {
        check_cancelled(&is_cancelled)?;
        let relative = source
            .strip_prefix(home)
            .map_err(|_| AppError::Message("导出文件不在 CODEX_HOME 中".into()))?;
        let archive_path = archive_path(relative)?;
        let stage = format!("正在导出 {archive_path}");
        archive
            .start_file(&archive_path, options)
            .map_err(zip_error)?;
        let (size, sha256) = {
            let mut on_bytes = |count: u64| -> AppResult<()> {
                check_cancelled(&is_cancelled)?;
                completed = completed.saturating_add(count).min(total);
                if completed.saturating_sub(last_reported) >= PROGRESS_INTERVAL {
                    progress(Progress {
                        stage: stage.clone(),
                        completed,
                        total,
                    });
                    last_reported = completed;
                }
                Ok(())
            };
            if source.extension().and_then(|value| value.to_str()) == Some("sqlite") {
                let snapshot = staging
                    .path()
                    .join(format!("{}.snapshot", manifest_files.len()));
                snapshot_database(&source, &snapshot, profile)?;
                check_cancelled(&is_cancelled)?;
                write_raw(&snapshot, &mut archive, &mut on_bytes)?
            } else if archive_path.ends_with(".jsonl") {
                write_sanitized_jsonl(&source, &mut archive, &profile.provider_id, &mut on_bytes)?
            } else if archive_path == "config.toml" {
                write_sanitized_config(&source, &mut archive, &mut on_bytes)?
            } else if archive_path == ".codex-global-state.json" {
                write_sanitized_global_state(&source, &mut archive, &mut on_bytes)?
            } else {
                write_raw(&source, &mut archive, &mut on_bytes)?
            }
        };
        manifest_files.push(ManifestFile {
            path: archive_path,
            size,
            sha256,
        });
        last_reported = completed;
        progress(Progress {
            stage,
            completed,
            total,
        });
    }

    check_cancelled(&is_cancelled)?;
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| AppError::Message(format!("系统时间错误: {error}")))?
            .as_secs()
            .to_string(),
        source_platform: std::env::consts::OS.into(),
        codex_version: codex_version(),
        files: manifest_files,
    };
    archive
        .start_file("manifest.json", options)
        .map_err(zip_error)?;
    serde_json::to_writer_pretty(&mut archive, &manifest)
        .map_err(|error| AppError::Message(format!("无法生成迁移清单: {error}")))?;
    archive.finish().map_err(zip_error)?;
    check_cancelled(&is_cancelled)?;
    verify_bundle(&output)?;
    check_cancelled(&is_cancelled)?;

    if destination.exists() {
        fs::remove_file(destination)?;
    }
    fs::rename(output, destination)?;
    progress(Progress {
        stage: "导出完成".into(),
        completed: total,
        total,
    });
    Ok(())
}

fn check_cancelled(is_cancelled: &impl Fn() -> bool) -> AppResult<()> {
    if is_cancelled() {
        Err(AppError::Message("导出已取消".into()))
    } else {
        Ok(())
    }
}

fn write_raw(
    source: &Path,
    output: &mut impl Write,
    on_bytes: &mut impl FnMut(u64) -> AppResult<()>,
) -> AppResult<(u64, String)> {
    let mut input = fs::File::open(source)?;
    let mut buffer = vec![0; BUFFER_SIZE];
    let mut hasher = Sha256::new();
    let mut size = 0;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]);
        size += count as u64;
        on_bytes(count as u64)?;
    }
    Ok((size, format_hash(hasher.finalize())))
}

fn write_sanitized_jsonl(
    source: &Path,
    output: &mut impl Write,
    provider_id: &str,
    on_bytes: &mut impl FnMut(u64) -> AppResult<()>,
) -> AppResult<(u64, String)> {
    let input = BufReader::new(fs::File::open(source)?);
    let mut hasher = Sha256::new();
    let mut size = 0;
    for line in input.lines() {
        let line = line?;
        let input_size = line.len() as u64 + 1;
        let sanitized = if line.trim().is_empty() {
            line
        } else {
            sanitize_jsonl_line(&line, provider_id)?
        };
        let bytes = format!("{sanitized}\n").into_bytes();
        output.write_all(&bytes)?;
        hasher.update(&bytes);
        size += bytes.len() as u64;
        on_bytes(input_size)?;
    }
    Ok((size, format_hash(hasher.finalize())))
}

fn write_sanitized_config(
    source: &Path,
    output: &mut impl Write,
    on_bytes: &mut impl FnMut(u64) -> AppResult<()>,
) -> AppResult<(u64, String)> {
    let sanitized = sanitize_config_text(&fs::read_to_string(source)?)?;
    let bytes = sanitized.into_bytes();
    output.write_all(&bytes)?;
    on_bytes(bytes.len() as u64)?;
    Ok((bytes.len() as u64, sha256(&bytes)))
}

fn sanitize_config_text(text: &str) -> AppResult<String> {
    let mut config = text
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("config.toml 格式错误: {error}")))?;
    config.remove("model_provider");
    config.remove("model_providers");
    sanitize_table(config.as_table_mut());
    Ok(config.to_string())
}

fn sanitize_table(table: &mut Table) {
    let keys: Vec<String> = table.iter().map(|(key, _)| key.to_owned()).collect();
    for key in keys {
        if sensitive_key(&key) {
            table.remove(&key);
            continue;
        }
        let Some(item) = table.get_mut(&key) else {
            continue;
        };
        sanitize_toml_item(item);
    }
}

fn sanitize_toml_item(item: &mut Item) {
    if let Some(table) = item.as_table_mut() {
        sanitize_table(table);
    } else if let Some(tables) = item.as_array_of_tables_mut() {
        for table in tables.iter_mut() {
            sanitize_table(table);
        }
    } else if let Some(value) = item.as_value_mut() {
        sanitize_toml_value(value);
    }
}

fn sanitize_toml_value(value: &mut TomlValue) {
    if let Some(table) = value.as_inline_table_mut() {
        sanitize_inline_table(table);
    } else if let Some(array) = value.as_array_mut() {
        for value in array.iter_mut() {
            sanitize_toml_value(value);
        }
    }
}

fn sanitize_inline_table(table: &mut InlineTable) {
    let keys: Vec<String> = table.iter().map(|(key, _)| key.to_owned()).collect();
    for key in keys {
        if sensitive_key(&key) {
            table.remove(&key);
        } else if let Some(value) = table.get_mut(&key) {
            sanitize_toml_value(value);
        }
    }
}

fn sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    ["api_key", "token", "secret", "password", "credential"]
        .iter()
        .any(|needle| key.contains(needle))
}

fn write_sanitized_global_state(
    source: &Path,
    output: &mut impl Write,
    on_bytes: &mut impl FnMut(u64) -> AppResult<()>,
) -> AppResult<(u64, String)> {
    let sanitized = sanitize_global_state_text(&fs::read_to_string(source)?)?;
    let bytes = sanitized.into_bytes();
    output.write_all(&bytes)?;
    on_bytes(bytes.len() as u64)?;
    Ok((bytes.len() as u64, sha256(&bytes)))
}

fn sanitize_global_state_text(text: &str) -> AppResult<String> {
    const ALLOWED: &[&str] = &[
        "active-workspace-roots",
        "appearanceLightChromeTheme",
        "electron-saved-workspace-roots",
        "electron-workspace-root-labels",
        "local-projects",
        "pinned-project-ids",
        "pinned-thread-ids",
        "project-order",
        "selected-project",
        "thread-project-assignments",
    ];
    let source: Value = serde_json::from_str(text)
        .map_err(|error| AppError::Message(format!("全局状态 JSON 格式错误: {error}")))?;
    let source = source
        .as_object()
        .ok_or_else(|| AppError::Message("全局状态 JSON 根节点必须是对象".into()))?;
    let mut sanitized = serde_json::Map::new();
    for key in ALLOWED {
        if let Some(value) = source.get(*key) {
            sanitized.insert((*key).into(), value.clone());
        }
    }
    serde_json::to_string_pretty(&Value::Object(sanitized))
        .map_err(|error| AppError::Message(format!("无法生成全局状态 JSON: {error}")))
}

fn snapshot_database(
    source: &Path,
    destination: &Path,
    profile: &ProviderProfile,
) -> AppResult<()> {
    let source_connection = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(sqlite_error)?;
    let mut destination_connection = Connection::open(destination).map_err(sqlite_error)?;
    let backup =
        Backup::new(&source_connection, &mut destination_connection).map_err(sqlite_error)?;
    backup
        .run_to_completion(128, Duration::from_millis(5), None)
        .map_err(sqlite_error)?;
    drop(backup);
    if source
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("state_"))
    {
        if table_exists(&destination_connection, "threads")? {
            destination_connection
                .execute(
                    "UPDATE threads SET model_provider = ?1 WHERE model_provider = ?2",
                    (PROVIDER_PLACEHOLDER, &profile.provider_id),
                )
                .map_err(sqlite_error)?;
        }
        if table_exists(&destination_connection, "remote_control_enrollments")? {
            destination_connection
                .execute("DELETE FROM remote_control_enrollments", [])
                .map_err(sqlite_error)?;
        }
    }
    Ok(())
}

fn table_exists(connection: &Connection, table: &str) -> AppResult<bool> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )
        .map_err(sqlite_error)
}

fn verify_bundle(path: &Path) -> AppResult<Manifest> {
    let mut archive = ZipArchive::new(fs::File::open(path)?).map_err(zip_error)?;
    let manifest: Manifest =
        serde_json::from_reader(archive.by_name("manifest.json").map_err(zip_error)?)
            .map_err(|error| AppError::Message(format!("迁移清单格式错误: {error}")))?;
    if manifest.format_version != FORMAT_VERSION {
        return Err(AppError::Message("不支持的迁移包版本".into()));
    }
    let expected: HashSet<&str> = manifest
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    if expected.len() != manifest.files.len() {
        return Err(AppError::Message("迁移清单包含重复路径".into()));
    }
    let mut found = HashSet::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(zip_error)?;
        let name = entry.name().to_owned();
        if name == "manifest.json" {
            continue;
        }
        ensure_safe_archive_path(&name)?;
        if !expected.contains(name.as_str()) || !found.insert(name.clone()) {
            return Err(AppError::Message(format!(
                "迁移包包含未声明或重复文件: {name}"
            )));
        }
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(AppError::Message(format!("迁移包不允许符号链接: {name}")));
        }
    }
    if found.len() != expected.len() {
        return Err(AppError::Message("迁移包缺少清单文件".into()));
    }
    for expected in &manifest.files {
        let mut entry = archive.by_name(&expected.path).map_err(zip_error)?;
        let mut hasher = Sha256::new();
        let size = std::io::copy(&mut entry, &mut HashWriter(&mut hasher))?;
        if size != expected.size || format_hash(hasher.finalize()) != expected.sha256 {
            return Err(AppError::Message(format!(
                "迁移包文件校验失败: {}",
                expected.path
            )));
        }
    }
    Ok(manifest)
}

fn validate_bundle(path: &Path) -> AppResult<Manifest> {
    verify_bundle(path)
}

fn ensure_safe_archive_path(path: &str) -> AppResult<()> {
    if path.is_empty() || path.contains(['\\', '\0']) {
        return Err(AppError::Message(format!("迁移包路径无效: {path}")));
    }
    let mut components = Path::new(path).components();
    if !components.all(|component| matches!(component, std::path::Component::Normal(_))) {
        return Err(AppError::Message(format!("迁移包路径无效: {path}")));
    }
    Ok(())
}

pub fn import_bundle(
    bundle: &Path,
    home: &Path,
    mode: ImportMode,
    active: &ProviderProfile,
    progress: impl Fn(Progress),
) -> AppResult<ImportReport> {
    let manifest = validate_bundle(bundle)?;
    let parent = home
        .parent()
        .ok_or_else(|| AppError::Message("CODEX_HOME 缺少父目录".into()))?;
    fs::create_dir_all(parent)?;
    let staging = tempfile::tempdir_in(parent)?;
    extract_verified(bundle, staging.path(), &manifest, active, &progress)?;
    match mode {
        ImportMode::Merge => merge_import(staging.path(), home, &manifest, progress),
        ImportMode::Replace => replace_import(staging.path(), home, &manifest, active, progress),
    }
}

fn extract_verified(
    bundle: &Path,
    staging: &Path,
    manifest: &Manifest,
    active: &ProviderProfile,
    progress: &impl Fn(Progress),
) -> AppResult<()> {
    let mut archive = ZipArchive::new(fs::File::open(bundle)?).map_err(zip_error)?;
    let total = manifest.files.iter().map(|file| file.size).sum();
    let mut completed = 0;
    for expected in &manifest.files {
        ensure_safe_archive_path(&expected.path)?;
        let destination = staging.join(&expected.path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let entry = archive.by_name(&expected.path).map_err(zip_error)?;
        if expected.path.ends_with(".jsonl") {
            write_remapped_jsonl(entry, &destination, &active.provider_id)?;
        } else {
            let mut output = fs::File::create(&destination)?;
            std::io::copy(&mut BufReader::new(entry), &mut output)?;
        }
        if expected.path.ends_with(".sqlite")
            && Path::new(&expected.path)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("state_"))
        {
            remap_database_provider(&destination, &active.provider_id)?;
        }
        completed += expected.size;
        progress(Progress {
            stage: "正在验证并解包".into(),
            completed,
            total,
        });
    }
    Ok(())
}

fn write_remapped_jsonl(input: impl Read, destination: &Path, provider_id: &str) -> AppResult<()> {
    let input = BufReader::new(input);
    let mut output = fs::File::create(destination)?;
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            output.write_all(b"\n")?;
            continue;
        }
        let mut value: Value = serde_json::from_str(&line)
            .map_err(|error| AppError::Message(format!("任务记录 JSON 格式错误: {error}")))?;
        replace_provider_placeholder(&mut value, provider_id);
        serde_json::to_writer(&mut output, &value)
            .map_err(|error| AppError::Message(format!("无法生成任务记录: {error}")))?;
        output.write_all(b"\n")?;
    }
    Ok(())
}

fn replace_provider_placeholder(value: &mut Value, provider_id: &str) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if matches!(key.as_str(), "model_provider" | "model_provider_id")
                    && child.as_str() == Some(PROVIDER_PLACEHOLDER)
                {
                    *child = Value::String(provider_id.into());
                } else {
                    replace_provider_placeholder(child, provider_id);
                }
            }
        }
        Value::Array(values) => {
            for child in values {
                replace_provider_placeholder(child, provider_id);
            }
        }
        _ => {}
    }
}

fn remap_database_provider(path: &Path, provider_id: &str) -> AppResult<()> {
    let connection = Connection::open(path).map_err(sqlite_error)?;
    if table_exists(&connection, "threads")? {
        connection
            .execute(
                "UPDATE threads SET model_provider = ?1 WHERE model_provider = ?2",
                (provider_id, PROVIDER_PLACEHOLDER),
            )
            .map_err(sqlite_error)?;
    }
    Ok(())
}

fn merge_import(
    staging: &Path,
    home: &Path,
    manifest: &Manifest,
    progress: impl Fn(Progress),
) -> AppResult<ImportReport> {
    fs::create_dir_all(home)?;
    let mut report = ImportReport::default();
    let total = manifest.files.len() as u64;
    let conflict_root = home.join("codex-bridge-conflicts").join(timestamp());
    for (index, entry) in manifest.files.iter().enumerate() {
        let source = staging.join(&entry.path);
        let target = home.join(&entry.path);
        if entry.path == "config.toml" {
            merge_config(&source, &target)?;
            report.imported += 1;
        } else if entry.path == "session_index.jsonl" {
            merge_session_index(&source, &target)?;
            report.imported += 1;
        } else if entry.path.ends_with(".sqlite") {
            merge_database(&source, &target)?;
            report.imported += 1;
        } else if !target.exists() {
            copy_file(&source, &target)?;
            report.imported += 1;
        } else if files_equal(&source, &target)? {
            report.skipped += 1;
        } else {
            let conflict = conflict_root.join(&entry.path);
            copy_file(&source, &conflict)?;
            report.conflicts.push(entry.path.clone());
        }
        progress(Progress {
            stage: "正在合并".into(),
            completed: index as u64 + 1,
            total,
        });
    }
    Ok(report)
}

fn replace_import(
    staging: &Path,
    home: &Path,
    manifest: &Manifest,
    active: &ProviderProfile,
    progress: impl Fn(Progress),
) -> AppResult<ImportReport> {
    let parent = home
        .parent()
        .ok_or_else(|| AppError::Message("CODEX_HOME 缺少父目录".into()))?;
    let backup_dir = parent.join("codex-bridge-backups");
    fs::create_dir_all(&backup_dir)?;
    let backup = backup_dir.join(format!("codex-backup-{}.codexbridge", timestamp()));
    export_bundle(home, &backup, active, |_| {})?;
    prepare_replacement_config(&staging.join("config.toml"), &home.join("config.toml"))?;

    swap_staged_roots_with(staging, home, install_staged_roots)?;
    progress(Progress {
        stage: "替换完成".into(),
        completed: manifest.files.len() as u64,
        total: manifest.files.len() as u64,
    });
    Ok(ImportReport {
        imported: manifest.files.len() as u64,
        backup_path: Some(backup),
        ..ImportReport::default()
    })
}

fn swap_staged_roots_with(
    staging: &Path,
    home: &Path,
    install: impl FnOnce(&Path, &Path) -> AppResult<()>,
) -> AppResult<()> {
    let parent = home
        .parent()
        .ok_or_else(|| AppError::Message("CODEX_HOME 缺少父目录".into()))?;
    let rollback = tempfile::tempdir_in(parent)?;
    let roots = current_export_roots(home)?;
    for name in &roots {
        let source = home.join(name);
        let destination = rollback.path().join(name);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(source, destination)?;
    }
    if let Err(error) = install(staging, home) {
        let _ = remove_export_roots(home);
        restore_roots(rollback.path(), home)?;
        return Err(error);
    }
    Ok(())
}

fn prepare_replacement_config(imported: &Path, current: &Path) -> AppResult<()> {
    let mut imported_document = if imported.exists() {
        fs::read_to_string(imported)?
            .parse::<DocumentMut>()
            .map_err(|error| AppError::Message(format!("导入 config.toml 格式错误: {error}")))?
    } else {
        DocumentMut::new()
    };
    let current_document = fs::read_to_string(current)?
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("当前 config.toml 格式错误: {error}")))?;
    for key in ["model_provider", "model_providers"] {
        if let Some(value) = current_document.get(key) {
            imported_document.insert(key, value.clone());
        }
    }
    atomic_write(imported, imported_document.to_string().as_bytes())
}

fn current_export_roots(home: &Path) -> AppResult<BTreeSet<String>> {
    let mut roots = BTreeSet::new();
    for path in export_candidates(home)? {
        let relative = path
            .strip_prefix(home)
            .map_err(|_| AppError::Message("工作数据路径无效".into()))?;
        if let Some(root) = relative.components().next()
            && let std::path::Component::Normal(name) = root
        {
            roots.insert(name.to_string_lossy().into_owned());
        }
    }
    Ok(roots)
}

fn install_staged_roots(staging: &Path, home: &Path) -> AppResult<()> {
    for entry in fs::read_dir(staging)? {
        let entry = entry?;
        fs::rename(entry.path(), home.join(entry.file_name()))?;
    }
    Ok(())
}

fn remove_export_roots(home: &Path) -> AppResult<()> {
    for root in current_export_roots(home)? {
        remove_path(&home.join(root))?;
    }
    Ok(())
}

fn restore_roots(rollback: &Path, home: &Path) -> AppResult<()> {
    for entry in fs::read_dir(rollback)? {
        let entry = entry?;
        fs::rename(entry.path(), home.join(entry.file_name()))?;
    }
    Ok(())
}

fn remove_path(path: &Path) -> AppResult<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)?;
    } else if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn merge_config(imported: &Path, current: &Path) -> AppResult<()> {
    if !current.exists() {
        return copy_file(imported, current);
    }
    let mut current_document = fs::read_to_string(current)?
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("当前 config.toml 格式错误: {error}")))?;
    let imported_document = fs::read_to_string(imported)?
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("导入 config.toml 格式错误: {error}")))?;
    merge_missing_table(
        current_document.as_table_mut(),
        imported_document.as_table(),
    );
    atomic_write(current, current_document.to_string().as_bytes())
}

fn merge_missing_table(current: &mut Table, imported: &Table) {
    for (key, imported_item) in imported {
        if !current.contains_key(key) {
            current.insert(key, imported_item.clone());
            continue;
        }
        if let (Some(current_table), Some(imported_table)) = (
            current.get_mut(key).and_then(Item::as_table_mut),
            imported_item.as_table(),
        ) {
            merge_missing_table(current_table, imported_table);
        }
    }
}

fn merge_session_index(imported: &Path, current: &Path) -> AppResult<()> {
    let mut entries = if current.exists() {
        read_index(current)?
    } else {
        BTreeMap::new()
    };
    for (id, imported_entry) in read_index(imported)? {
        let replace = entries
            .get(&id)
            .map(|current_entry| updated_at(&imported_entry) > updated_at(current_entry))
            .unwrap_or(true);
        if replace {
            entries.insert(id, imported_entry);
        }
    }
    let mut bytes = Vec::new();
    for value in entries.values() {
        serde_json::to_writer(&mut bytes, value)
            .map_err(|error| AppError::Message(format!("无法生成任务索引: {error}")))?;
        bytes.push(b'\n');
    }
    atomic_write(current, &bytes)
}

fn read_index(path: &Path) -> AppResult<BTreeMap<String, Value>> {
    let mut entries = BTreeMap::new();
    for line in BufReader::new(fs::File::open(path)?).lines() {
        let value: Value = serde_json::from_str(&line?)
            .map_err(|error| AppError::Message(format!("任务索引格式错误: {error}")))?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::Message("任务索引缺少 id".into()))?;
        entries.insert(id.into(), value);
    }
    Ok(entries)
}

fn updated_at(value: &Value) -> &str {
    value
        .get("updated_at")
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn merge_database(imported: &Path, current: &Path) -> AppResult<()> {
    if !current.exists() {
        return copy_file(imported, current);
    }
    let connection = Connection::open(current).map_err(sqlite_error)?;
    connection
        .execute(
            "ATTACH DATABASE ?1 AS imported",
            [imported.to_string_lossy()],
        )
        .map_err(sqlite_error)?;
    connection
        .execute_batch("PRAGMA foreign_keys = OFF;")
        .map_err(sqlite_error)?;
    let main_tables = database_tables(&connection, "main")?;
    let imported_tables: HashSet<String> = database_tables(&connection, "imported")?
        .into_iter()
        .collect();
    for table in main_tables {
        if !imported_tables.contains(&table) || !mergeable_table(&table) {
            continue;
        }
        let main_columns = table_columns(&connection, "main", &table)?;
        let imported_columns = table_columns(&connection, "imported", &table)?;
        if main_columns.is_empty() || main_columns != imported_columns {
            continue;
        }
        let table = quote_identifier(&table);
        let columns = main_columns
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", ");
        connection
            .execute(
                &format!(
                    "INSERT OR IGNORE INTO main.{table} ({columns}) SELECT {columns} FROM imported.{table}"
                ),
                [],
            )
            .map_err(sqlite_error)?;
    }
    connection
        .execute("DETACH DATABASE imported", [])
        .map_err(sqlite_error)?;
    Ok(())
}

fn database_tables(connection: &Connection, schema: &str) -> AppResult<Vec<String>> {
    let mut statement = connection
        .prepare(&format!(
            "SELECT name FROM {schema}.sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'"
        ))
        .map_err(sqlite_error)?;
    let rows = statement
        .query_map([], |row| row.get(0))
        .map_err(sqlite_error)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sqlite_error)
}

fn table_columns(connection: &Connection, schema: &str, table: &str) -> AppResult<Vec<String>> {
    let mut statement = connection
        .prepare(&format!(
            "PRAGMA {schema}.table_info({})",
            quote_identifier(table)
        ))
        .map_err(sqlite_error)?;
    let rows = statement
        .query_map([], |row| row.get(1))
        .map_err(sqlite_error)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sqlite_error)
}

fn mergeable_table(table: &str) -> bool {
    matches!(
        table,
        "threads"
            | "thread_dynamic_tools"
            | "thread_spawn_edges"
            | "backfill_state"
            | "agent_jobs"
            | "agent_job_items"
            | "thread_goals"
            | "thread_goal_continuation_deferrals"
            | "jobs"
            | "stage1_outputs"
    )
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn copy_file(source: &Path, target: &Path) -> AppResult<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(source, target)?;
    Ok(())
}

fn files_equal(left: &Path, right: &Path) -> AppResult<bool> {
    if fs::metadata(left)?.len() != fs::metadata(right)?.len() {
        return Ok(false);
    }
    Ok(file_hash(left)? == file_hash(right)?)
}

fn file_hash(path: &Path) -> AppResult<String> {
    let mut input = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; BUFFER_SIZE];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format_hash(hasher.finalize()))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("codex-bridge.tmp");
    fs::write(&temp, bytes)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(temp, path)?;
    Ok(())
}

fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

pub fn ensure_import_ready(bundle: &Path, home: &Path) -> AppResult<()> {
    let system = sysinfo::System::new_all();
    ensure_codex_stopped(
        system
            .processes()
            .values()
            .map(|process| process.name().to_string_lossy().into_owned()),
    )?;
    let manifest = validate_bundle(bundle)?;
    let required = manifest
        .files
        .iter()
        .map(|file| file.size)
        .sum::<u64>()
        .saturating_mul(2);
    let target = home.parent().unwrap_or(home);
    let available = fs2::available_space(target)?;
    ensure_space(required, available)
}

fn ensure_codex_stopped(processes: impl Iterator<Item = String>) -> AppResult<()> {
    let blocked = [
        "codex",
        "codex.exe",
        "codex desktop",
        "codex desktop.exe",
        "chatgpt",
        "chatgpt.exe",
    ];
    if let Some(process) = processes
        .map(|process| process.to_lowercase())
        .find(|process| blocked.contains(&process.as_str()))
    {
        return Err(AppError::Message(format!(
            "请先关闭 Codex 再导入数据（检测到进程: {process}）"
        )));
    }
    Ok(())
}

fn ensure_space(required: u64, available: u64) -> AppResult<()> {
    if available < required {
        return Err(AppError::Message(format!(
            "磁盘空间不足：需要至少 {required} 字节，当前可用 {available} 字节"
        )));
    }
    Ok(())
}

struct HashWriter<'a>(&'a mut Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.update(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn archive_path(relative: &Path) -> AppResult<String> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(value) => parts.push(value.to_string_lossy()),
            _ => return Err(AppError::Message("导出路径无效".into())),
        }
    }
    Ok(parts.join("/"))
}

fn sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format_hash(hasher.finalize())
}

fn format_hash(hash: impl AsRef<[u8]>) -> String {
    hash.as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn codex_version() -> Option<String> {
    std::process::Command::new("codex")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|output| output.trim().to_owned())
}

fn zip_error(error: zip::result::ZipError) -> AppError {
    AppError::Message(format!("迁移包错误: {error}"))
}

fn sqlite_error(error: rusqlite::Error) -> AppError {
    AppError::Message(format!("SQLite 错误: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{
        ImportMode, Manifest, ManifestFile, PROVIDER_PLACEHOLDER, ensure_codex_stopped,
        ensure_space, export_bundle, export_bundle_with_cancel, export_candidates, import_bundle,
        sanitize_config_text, sanitize_global_state_text, sanitize_jsonl_line,
        swap_staged_roots_with, validate_bundle,
    };
    use crate::config::read_current;
    use std::cell::Cell;
    use std::fs;
    use std::io::{Read, Write};
    use zip::write::SimpleFileOptions;
    use zip::{ZipArchive, ZipWriter};

    #[test]
    fn sanitizes_provider_metadata_but_preserves_message_text() {
        let line = r#"{"payload":{"model_provider":"old","message":"use old provider"}}"#;

        let output = sanitize_jsonl_line(line, "old").unwrap();

        assert!(output.contains(&format!(r#""model_provider":"{PROVIDER_PLACEHOLDER}""#)));
        assert!(output.contains("use old provider"));
    }

    #[test]
    fn sanitized_config_removes_sensitive_values() {
        let config = r#"model = "gpt-test"
[mcp_servers.example.env]
API_TOKEN = "private-token"
PASSWORD = "private-password"
SAFE_VALUE = "keep"
"#;

        let output = sanitize_config_text(config).unwrap();

        assert!(!output.contains("private-token"));
        assert!(!output.contains("private-password"));
        assert!(output.contains("SAFE_VALUE = \"keep\""));
        assert!(output.contains("model = \"gpt-test\""));
    }

    #[test]
    fn global_state_keeps_workspace_data_and_drops_device_identity() {
        let input = r#"{
            "pinned-thread-ids":["thread-1"],
            "thread-project-assignments":{"thread-1":"project-1"},
            "electron-local-remote-control-installation-id":"private-device",
            "queued-follow-ups":["transient"]
        }"#;

        let output = sanitize_global_state_text(input).unwrap();

        assert!(output.contains("thread-1"));
        assert!(output.contains("project-1"));
        assert!(!output.contains("private-device"));
        assert!(!output.contains("transient"));
    }

    #[test]
    fn rejects_parent_directory_entries() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bad.codexbridge");
        write_test_bundle(&bundle, "../outside.txt", b"bad", None);

        assert!(validate_bundle(&bundle).is_err());
    }

    #[test]
    fn rejects_hash_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bad.codexbridge");
        write_test_bundle(&bundle, "rules/default.rules", b"data", Some("wrong"));

        assert!(validate_bundle(&bundle).is_err());
    }

    #[test]
    fn blocks_import_while_codex_is_running() {
        assert!(ensure_codex_stopped(["Finder".into(), "codex".into()].into_iter()).is_err());
        assert!(ensure_codex_stopped(["Finder".into(), "Terminal".into()].into_iter()).is_ok());
    }

    #[test]
    fn blocks_import_when_disk_space_is_too_small() {
        assert!(ensure_space(101, 100).is_err());
        assert!(ensure_space(100, 100).is_ok());
    }

    #[test]
    fn lightweight_export_excludes_task_history_and_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        fs::create_dir(home.join("sessions")).unwrap();
        fs::create_dir(home.join("rules")).unwrap();
        fs::create_dir(home.join("memories")).unwrap();
        fs::create_dir(home.join("attachments")).unwrap();
        fs::create_dir(home.join("cache")).unwrap();
        fs::write(home.join("sessions/task.jsonl"), "{}").unwrap();
        fs::write(home.join("rules/default.rules"), "allow").unwrap();
        fs::write(home.join("memories/note.md"), "remember").unwrap();
        fs::write(home.join("attachments/image.png"), "image").unwrap();
        fs::write(home.join("cache/model.bin"), "cache").unwrap();
        fs::write(home.join("auth.json"), "secret").unwrap();
        fs::write(home.join("logs_2.sqlite"), "log").unwrap();
        fs::write(home.join("state_5.sqlite"), "state").unwrap();

        let names = export_candidates(home).unwrap();

        assert!(!names.iter().any(|path| path.ends_with("auth.json")));
        assert!(
            !names
                .iter()
                .any(|path| path.to_string_lossy().contains("logs_"))
        );
        assert!(
            !names
                .iter()
                .any(|path| path.to_string_lossy().contains("cache"))
        );
        assert!(!names.iter().any(|path| path.ends_with("task.jsonl")));
        assert!(!names.iter().any(|path| path.ends_with("image.png")));
        assert!(!names.iter().any(|path| path.ends_with("state_5.sqlite")));
        assert!(names.iter().any(|path| path.ends_with("default.rules")));
        assert!(names.iter().any(|path| path.ends_with("note.md")));
    }

    #[test]
    fn cancelled_export_keeps_existing_destination() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("source");
        let output = temp.path().join("data.codexbridge");
        fs::create_dir_all(home.join("memories")).unwrap();
        fs::write(home.join("memories/large.bin"), vec![7_u8; 2 * 1024 * 1024]).unwrap();
        fs::write(&output, "existing bundle").unwrap();
        let profile = crate::config::ProviderProfile::new(
            "Test Vendor",
            "https://test.example/v1",
            "sk-test",
        )
        .unwrap();

        let checks = Cell::new(0);
        let error = export_bundle_with_cancel(
            &home,
            &output,
            &profile,
            || {
                checks.set(checks.get() + 1);
                checks.get() >= 4
            },
            |_| {},
        )
        .unwrap_err();

        assert!(error.to_string().contains("取消"));
        assert!(checks.get() >= 4);
        assert_eq!(fs::read_to_string(output).unwrap(), "existing bundle");
    }

    #[test]
    fn lightweight_bundle_has_manifest_and_no_configured_secret() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("source");
        let output = temp.path().join("data.codexbridge");
        fs::create_dir_all(home.join("sessions/2026/07/17")).unwrap();
        fs::create_dir_all(home.join("memories")).unwrap();
        fs::write(
            home.join("sessions/2026/07/17/task.jsonl"),
            r#"{"payload":{"model_provider":"old","message":"keep old in message"}}
"#,
        )
        .unwrap();
        fs::write(home.join("memories/note.md"), "keep this memory").unwrap();
        fs::write(
            home.join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-export-secret"}"#,
        )
        .unwrap();
        fs::write(
            home.join("config.toml"),
            r#"model_provider = "old"
model = "gpt-test"
[model_providers.old]
name = "Old Vendor"
base_url = "https://old.test/v1"
"#,
        )
        .unwrap();
        fs::write(home.join("state_5.sqlite"), "task state").unwrap();
        let profile = read_current(&home).unwrap();

        export_bundle(&home, &output, &profile, |_| {}).unwrap();

        let mut archive = ZipArchive::new(fs::File::open(output).unwrap()).unwrap();
        let manifest: Manifest =
            serde_json::from_reader(archive.by_name("manifest.json").unwrap()).unwrap();
        assert_eq!(manifest.format_version, 1);
        let mut config = String::new();
        archive
            .by_name("config.toml")
            .unwrap()
            .read_to_string(&mut config)
            .unwrap();
        assert!(config.contains("model = \"gpt-test\""));
        assert!(!config.contains("old.test"));
        assert!(!config.contains("model_providers"));
        let paths: Vec<&str> = manifest
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert!(paths.contains(&"memories/note.md"));
        assert!(!paths.iter().any(|path| path.starts_with("sessions/")));
        assert!(!paths.contains(&"state_5.sqlite"));
        let mut memory = String::new();
        archive
            .by_name("memories/note.md")
            .unwrap()
            .read_to_string(&mut memory)
            .unwrap();
        assert_eq!(memory, "keep this memory");
    }

    #[test]
    fn merge_keeps_current_conflict_and_task_history() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let current = temp.path().join("current");
        let bundle = temp.path().join("data.codexbridge");
        create_test_home(&source, "old", "Old Vendor", "imported", "imported-thread");
        create_test_home(&current, "new", "New Vendor", "current", "current-thread");
        let source_profile = read_current(&source).unwrap();
        let active_profile = read_current(&current).unwrap();
        export_bundle(&source, &bundle, &source_profile, |_| {}).unwrap();

        let report = import_bundle(
            &bundle,
            &current,
            ImportMode::Merge,
            &active_profile,
            |_| {},
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(current.join("rules/default.rules")).unwrap(),
            "current"
        );
        assert!(!current.join("sessions/imported-thread.jsonl").exists());
        assert!(current.join("sessions/current-thread.jsonl").exists());
        assert_eq!(report.conflicts.len(), 1);
        let database = rusqlite::Connection::open(current.join("state_5.sqlite")).unwrap();
        let thread_count: i64 = database
            .query_row("SELECT COUNT(*) FROM threads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(thread_count, 1);
        assert_eq!(read_current(&current).unwrap(), active_profile);
    }

    #[test]
    fn replace_preserves_active_provider_and_creates_backup() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let current = temp.path().join("current");
        let bundle = temp.path().join("data.codexbridge");
        create_test_home(&source, "old", "Old Vendor", "imported", "imported-thread");
        create_test_home(&current, "new", "New Vendor", "current", "current-thread");
        let source_profile = read_current(&source).unwrap();
        let active_profile = read_current(&current).unwrap();
        export_bundle(&source, &bundle, &source_profile, |_| {}).unwrap();

        let report = import_bundle(
            &bundle,
            &current,
            ImportMode::Replace,
            &active_profile,
            |_| {},
        )
        .unwrap();

        assert!(report.backup_path.as_ref().unwrap().exists());
        assert_eq!(read_current(&current).unwrap(), active_profile);
        assert_eq!(
            fs::read_to_string(current.join("rules/default.rules")).unwrap(),
            "imported"
        );
        assert!(!current.join("sessions/imported-thread.jsonl").exists());
        assert!(current.join("sessions/current-thread.jsonl").exists());
        let database = rusqlite::Connection::open(current.join("state_5.sqlite")).unwrap();
        let provider: String = database
            .query_row("SELECT model_provider FROM threads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(provider, "new");
    }

    #[test]
    fn replace_restores_current_data_when_install_fails() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("current");
        let staging = temp.path().join("staging");
        fs::create_dir_all(home.join("rules")).unwrap();
        fs::create_dir_all(staging.join("rules")).unwrap();
        fs::write(home.join("rules/default.rules"), "current").unwrap();
        fs::write(staging.join("rules/default.rules"), "imported").unwrap();

        let result = swap_staged_roots_with(&staging, &home, |staging, home| {
            fs::rename(staging.join("rules"), home.join("rules")).unwrap();
            Err(super::AppError::Message("injected failure".into()))
        });

        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(home.join("rules/default.rules")).unwrap(),
            "current"
        );
    }

    fn write_test_bundle(path: &std::path::Path, name: &str, data: &[u8], hash: Option<&str>) {
        let file = fs::File::create(path).unwrap();
        let mut archive = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        archive.start_file(name, options).unwrap();
        archive.write_all(data).unwrap();
        let manifest = Manifest {
            format_version: 1,
            created_at: "0".into(),
            source_platform: "test".into(),
            codex_version: None,
            files: vec![ManifestFile {
                path: name.into(),
                size: data.len() as u64,
                sha256: hash
                    .map(str::to_owned)
                    .unwrap_or_else(|| super::sha256(data)),
            }],
        };
        archive.start_file("manifest.json", options).unwrap();
        serde_json::to_writer(&mut archive, &manifest).unwrap();
        archive.finish().unwrap();
    }

    fn create_test_home(
        home: &std::path::Path,
        provider_id: &str,
        provider_name: &str,
        rule: &str,
        thread_id: &str,
    ) {
        fs::create_dir_all(home.join("rules")).unwrap();
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::write(home.join("rules/default.rules"), rule).unwrap();
        fs::write(
            home.join("sessions").join(format!("{thread_id}.jsonl")),
            format!(
                "{{\"payload\":{{\"model_provider\":\"{provider_id}\",\"message\":\"{thread_id}\"}}}}\n"
            ),
        )
        .unwrap();
        fs::write(
            home.join("auth.json"),
            format!(r#"{{"OPENAI_API_KEY":"sk-{provider_id}"}}"#),
        )
        .unwrap();
        fs::write(
            home.join("config.toml"),
            format!(
                "model_provider = \"{provider_id}\"\nmodel = \"gpt-test\"\n[model_providers.{provider_id}]\nname = \"{provider_name}\"\nbase_url = \"https://{provider_id}.test/v1\"\n"
            ),
        )
        .unwrap();
        let database = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT NOT NULL);",
            )
            .unwrap();
        database
            .execute(
                "INSERT INTO threads VALUES (?1, ?2)",
                (thread_id, provider_id),
            )
            .unwrap();
    }
}
