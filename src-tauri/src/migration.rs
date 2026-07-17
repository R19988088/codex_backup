use crate::config::ProviderProfile;
use crate::{AppError, AppResult};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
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

const EXPORT_DIRECTORIES: &[&str] = &[
    "rules",
    "skills",
    "sessions",
    "archived_sessions",
    "attachments",
    "automations",
    "memories",
    "ambient-suggestions",
];

const EXPORT_FILES: &[&str] = &["AGENTS.md", "session_index.jsonl", "config.toml"];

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
                && (name.starts_with("goals_")
                    || name.starts_with("memories_")
                    || name.starts_with("state_"))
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
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut manifest_files = Vec::new();
    let mut completed = 0;

    for source in candidates {
        let relative = source
            .strip_prefix(home)
            .map_err(|_| AppError::Message("导出文件不在 CODEX_HOME 中".into()))?;
        let archive_path = archive_path(relative)?;
        archive
            .start_file(&archive_path, options)
            .map_err(zip_error)?;
        let (size, sha256) =
            if source.extension().and_then(|value| value.to_str()) == Some("sqlite") {
                let snapshot = staging
                    .path()
                    .join(format!("{}.snapshot", manifest_files.len()));
                snapshot_database(&source, &snapshot, profile)?;
                write_raw(&snapshot, &mut archive)?
            } else if archive_path.ends_with(".jsonl") {
                write_sanitized_jsonl(&source, &mut archive, &profile.provider_id)?
            } else if archive_path == "config.toml" {
                write_sanitized_config(&source, &mut archive)?
            } else {
                write_raw(&source, &mut archive)?
            };
        completed += fs::metadata(&source).map(|value| value.len()).unwrap_or(0);
        manifest_files.push(ManifestFile {
            path: archive_path,
            size,
            sha256,
        });
        progress(Progress {
            stage: "正在导出".into(),
            completed,
            total,
        });
    }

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
    verify_bundle(&output)?;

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

fn write_raw(source: &Path, output: &mut impl Write) -> AppResult<(u64, String)> {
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
    }
    Ok((size, format_hash(hasher.finalize())))
}

fn write_sanitized_jsonl(
    source: &Path,
    output: &mut impl Write,
    provider_id: &str,
) -> AppResult<(u64, String)> {
    let input = BufReader::new(fs::File::open(source)?);
    let mut hasher = Sha256::new();
    let mut size = 0;
    for line in input.lines() {
        let line = line?;
        let sanitized = if line.trim().is_empty() {
            line
        } else {
            sanitize_jsonl_line(&line, provider_id)?
        };
        let bytes = format!("{sanitized}\n").into_bytes();
        output.write_all(&bytes)?;
        hasher.update(&bytes);
        size += bytes.len() as u64;
    }
    Ok((size, format_hash(hasher.finalize())))
}

fn write_sanitized_config(source: &Path, output: &mut impl Write) -> AppResult<(u64, String)> {
    let sanitized = sanitize_config_text(&fs::read_to_string(source)?)?;
    let bytes = sanitized.into_bytes();
    output.write_all(&bytes)?;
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
        Manifest, PROVIDER_PLACEHOLDER, export_bundle, export_candidates, sanitize_config_text,
        sanitize_jsonl_line,
    };
    use crate::config::read_current;
    use std::fs;
    use std::io::Read;
    use zip::ZipArchive;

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
    fn export_candidates_exclude_credentials_logs_and_cache() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        fs::create_dir(home.join("sessions")).unwrap();
        fs::create_dir(home.join("rules")).unwrap();
        fs::create_dir(home.join("cache")).unwrap();
        fs::write(home.join("sessions/task.jsonl"), "{}").unwrap();
        fs::write(home.join("rules/default.rules"), "allow").unwrap();
        fs::write(home.join("cache/model.bin"), "cache").unwrap();
        fs::write(home.join("auth.json"), "secret").unwrap();
        fs::write(home.join("logs_2.sqlite"), "log").unwrap();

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
        assert!(names.iter().any(|path| path.ends_with("task.jsonl")));
        assert!(names.iter().any(|path| path.ends_with("default.rules")));
    }

    #[test]
    fn exported_bundle_has_manifest_and_no_configured_secret() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("source");
        let output = temp.path().join("data.codexbridge");
        fs::create_dir_all(home.join("sessions/2026/07/17")).unwrap();
        fs::write(
            home.join("sessions/2026/07/17/task.jsonl"),
            r#"{"payload":{"model_provider":"old","message":"keep old in message"}}
"#,
        )
        .unwrap();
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
        let database = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT NOT NULL);
                 INSERT INTO threads VALUES ('thread-1', 'old');
                 CREATE TABLE remote_control_enrollments (id INTEGER PRIMARY KEY);
                 INSERT INTO remote_control_enrollments VALUES (1);",
            )
            .unwrap();
        drop(database);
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
        let mut session = String::new();
        archive
            .by_name("sessions/2026/07/17/task.jsonl")
            .unwrap()
            .read_to_string(&mut session)
            .unwrap();
        assert!(session.contains(PROVIDER_PLACEHOLDER));
        assert!(session.contains("keep old in message"));
        let mut state = Vec::new();
        archive
            .by_name("state_5.sqlite")
            .unwrap()
            .read_to_end(&mut state)
            .unwrap();
        let state_path = temp.path().join("exported-state.sqlite");
        fs::write(&state_path, state).unwrap();
        let state = rusqlite::Connection::open(state_path).unwrap();
        let provider: String = state
            .query_row("SELECT model_provider FROM threads", [], |row| row.get(0))
            .unwrap();
        let remote_rows: i64 = state
            .query_row(
                "SELECT COUNT(*) FROM remote_control_enrollments",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(provider, PROVIDER_PLACEHOLDER);
        assert_eq!(remote_rows, 0);
    }
}
