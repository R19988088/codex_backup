use crate::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table, value};
use url::Url;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderProfile {
    pub provider_id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
}

impl ProviderProfile {
    pub fn new(name: &str, base_url: &str, api_key: &str) -> AppResult<Self> {
        let name = name.trim();
        let base_url = base_url.trim();
        let api_key = api_key.trim();
        if name.is_empty() {
            return Err(AppError::Message("供应商名称不能为空".into()));
        }
        if api_key.is_empty() {
            return Err(AppError::Message("API Key 不能为空".into()));
        }
        let parsed = Url::parse(base_url)
            .map_err(|_| AppError::Message("Base URL 必须是有效的 http 或 https 地址".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(AppError::Message(
                "Base URL 必须是有效的 http 或 https 地址".into(),
            ));
        }
        Ok(Self {
            provider_id: provider_id(name)?,
            name: name.into(),
            base_url: base_url.trim_end_matches('/').into(),
            api_key: api_key.into(),
        })
    }
}

pub fn codex_home() -> AppResult<PathBuf> {
    if let Some(path) = std::env::var_os("CODEX_HOME").filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    dirs::home_dir()
        .map(|home| home.join(".codex"))
        .ok_or_else(|| AppError::Message("无法确定用户主目录".into()))
}

pub fn read_current(home: &Path) -> AppResult<ProviderProfile> {
    let auth: Value = serde_json::from_slice(&fs::read(home.join("auth.json"))?)
        .map_err(|error| AppError::Message(format!("auth.json 格式错误: {error}")))?;
    let api_key = auth
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::Message("auth.json 中缺少 OPENAI_API_KEY".into()))?;

    let config_text = fs::read_to_string(home.join("config.toml"))?;
    let config = config_text
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("config.toml 格式错误: {error}")))?;
    let provider_id = config
        .get("model_provider")
        .and_then(Item::as_str)
        .ok_or_else(|| AppError::Message("config.toml 中缺少 model_provider".into()))?;
    let provider = config
        .get("model_providers")
        .and_then(Item::as_table)
        .and_then(|providers| providers.get(provider_id))
        .and_then(Item::as_table)
        .ok_or_else(|| AppError::Message(format!("找不到供应商配置: {provider_id}")))?;
    let name = provider
        .get("name")
        .and_then(Item::as_str)
        .unwrap_or(provider_id);
    let base_url = provider
        .get("base_url")
        .and_then(Item::as_str)
        .ok_or_else(|| AppError::Message("供应商配置中缺少 base_url".into()))?;

    Ok(ProviderProfile {
        provider_id: provider_id.into(),
        name: name.into(),
        base_url: base_url.into(),
        api_key: api_key.into(),
    })
}

pub fn apply_profile(home: &Path, profile: &ProviderProfile) -> AppResult<()> {
    let mut validated = ProviderProfile::new(&profile.name, &profile.base_url, &profile.api_key)?;
    let provider_id = profile.provider_id.trim();
    if provider_id.is_empty() {
        return Err(AppError::Message("Provider ID 不能为空".into()));
    }
    validated.provider_id = provider_id.into();
    fs::create_dir_all(home)?;

    let auth_path = home.join("auth.json");
    let config_path = home.join("config.toml");
    let mut auth = if auth_path.exists() {
        serde_json::from_slice::<Value>(&fs::read(&auth_path)?)
            .map_err(|error| AppError::Message(format!("auth.json 格式错误: {error}")))?
    } else {
        Value::Object(Map::new())
    };
    auth.as_object_mut()
        .ok_or_else(|| AppError::Message("auth.json 根节点必须是对象".into()))?
        .insert("OPENAI_API_KEY".into(), Value::String(validated.api_key));
    let auth_bytes = serde_json::to_vec_pretty(&auth)
        .map_err(|error| AppError::Message(format!("无法生成 auth.json: {error}")))?;

    let config_text = if config_path.exists() {
        fs::read_to_string(&config_path)?
    } else {
        String::new()
    };
    let mut config = config_text
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("config.toml 格式错误: {error}")))?;
    config["model_provider"] = value(&validated.provider_id);
    let providers = config
        .entry("model_providers")
        .or_insert(Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| AppError::Message("model_providers 必须是 TOML 表".into()))?;
    if !providers.contains_key(&validated.provider_id) {
        providers.insert(&validated.provider_id, Item::Table(Table::new()));
    }
    let provider = providers
        .get_mut(&validated.provider_id)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| AppError::Message("供应商配置必须是 TOML 表".into()))?;
    provider["name"] = value(&validated.name);
    provider["base_url"] = value(&validated.base_url);
    provider["wire_api"] = value("responses");
    provider["requires_openai_auth"] = value(true);
    let config_bytes = config.to_string().into_bytes();

    atomic_write_pair(&auth_path, &auth_bytes, &config_path, &config_bytes)
}

fn provider_id(name: &str) -> AppResult<String> {
    let mut id = String::new();
    for character in name.trim().chars() {
        if character.is_alphanumeric() {
            id.extend(character.to_lowercase());
        } else if !id.is_empty() && !id.ends_with('_') {
            id.push('_');
        }
    }
    let id = id.trim_matches('_').to_owned();
    if id.is_empty() {
        return Err(AppError::Message("无法从供应商名称生成配置 ID".into()));
    }
    Ok(id)
}

fn atomic_write_pair(
    auth_path: &Path,
    auth: &[u8],
    config_path: &Path,
    config: &[u8],
) -> AppResult<()> {
    let auth_temp = auth_path.with_extension("json.codex-bridge.tmp");
    let config_temp = config_path.with_extension("toml.codex-bridge.tmp");
    let auth_backup = auth_path.with_extension("json.codex-bridge.bak");
    let config_backup = config_path.with_extension("toml.codex-bridge.bak");
    fs::write(&auth_temp, auth)?;
    fs::write(&config_temp, config)?;

    serde_json::from_slice::<Value>(&fs::read(&auth_temp)?)
        .map_err(|error| AppError::Message(format!("生成的 auth.json 无效: {error}")))?;
    fs::read_to_string(&config_temp)?
        .parse::<DocumentMut>()
        .map_err(|error| AppError::Message(format!("生成的 config.toml 无效: {error}")))?;

    if auth_backup.is_file() {
        fs::remove_file(&auth_backup)?;
    }
    if config_backup.is_file() {
        fs::remove_file(&config_backup)?;
    }
    let had_auth = auth_path.is_file();
    let had_config = config_path.is_file();
    if had_auth {
        fs::rename(auth_path, &auth_backup)?;
    }
    if let Err(error) = fs::rename(&auth_temp, auth_path) {
        if had_auth {
            let _ = fs::rename(&auth_backup, auth_path);
        }
        return Err(error.into());
    }
    if had_config {
        if let Err(error) = fs::rename(config_path, &config_backup) {
            let _ = fs::remove_file(auth_path);
            if had_auth {
                let _ = fs::rename(&auth_backup, auth_path);
            }
            return Err(error.into());
        }
    }
    if let Err(error) = fs::rename(&config_temp, config_path) {
        let _ = fs::remove_file(auth_path);
        if had_auth {
            let _ = fs::rename(&auth_backup, auth_path);
        }
        if had_config {
            let _ = fs::rename(&config_backup, config_path);
        }
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ProviderProfile, apply_profile, read_current};
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn fixture_home() -> (TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join(".codex");
        fs::create_dir(&home).unwrap();
        fs::write(
            home.join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-test-secret"}"#,
        )
        .unwrap();
        fs::write(
            home.join("config.toml"),
            r#"# keep this comment
model_provider = "acme"
model = "gpt-5.6-sol"

[model_providers.acme]
name = "Acme API"
base_url = "https://api.acme.test/v1"
wire_api = "responses"
requires_openai_auth = true
"#,
        )
        .unwrap();
        (temp, home)
    }

    #[test]
    fn reads_active_provider_without_losing_key() {
        let (_temp, home) = fixture_home();
        let profile = read_current(&home).unwrap();
        assert_eq!(profile.api_key, "sk-test-secret");
        assert_eq!(profile.provider_id, "acme");
        assert_eq!(profile.name, "Acme API");
        assert_eq!(profile.base_url, "https://api.acme.test/v1");
    }

    #[test]
    fn applying_profile_preserves_unrelated_toml() {
        let (_temp, home) = fixture_home();
        let next = ProviderProfile::new("New Vendor", "https://new.test/v1", "sk-new").unwrap();

        apply_profile(&home, &next).unwrap();

        let text = fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(text.contains("model = \"gpt-5.6-sol\""));
        assert!(text.contains("# keep this comment"));
        assert_eq!(read_current(&home).unwrap(), next);
    }

    #[test]
    fn applying_profile_can_reuse_active_provider_id() {
        let (_temp, home) = fixture_home();
        let mut next = ProviderProfile::new("New Vendor", "https://new.test/v1", "sk-new").unwrap();
        next.provider_id = "acme".into();

        apply_profile(&home, &next).unwrap();

        assert_eq!(read_current(&home).unwrap(), next);
        let config = fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(config.contains("model_provider = \"acme\""));
        assert!(!config.contains("model_provider = \"new-vendor\""));
    }

    #[test]
    fn rejects_invalid_base_url() {
        let error = ProviderProfile::new("Vendor", "file:///tmp/api", "sk-key").unwrap_err();
        assert!(error.to_string().contains("http"));
    }

    #[test]
    fn restores_auth_when_config_replacement_fails() {
        let (_temp, home) = fixture_home();
        let original_auth = fs::read(home.join("auth.json")).unwrap();
        fs::remove_file(home.join("config.toml")).unwrap();
        fs::create_dir(home.join("config.toml")).unwrap();
        let next = ProviderProfile::new("New Vendor", "https://new.test/v1", "sk-new").unwrap();

        assert!(apply_profile(&home, &next).is_err());
        assert_eq!(fs::read(home.join("auth.json")).unwrap(), original_auth);
    }
}
