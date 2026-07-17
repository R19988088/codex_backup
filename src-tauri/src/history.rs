use crate::config::ProviderProfile;
use crate::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const MAX_HISTORY: usize = 20;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    pub id: String,
    pub provider_id: String,
    pub name: String,
    pub base_url: String,
    pub last_used: i64,
}

fn upsert(mut items: Vec<HistoryItem>, item: HistoryItem) -> Vec<HistoryItem> {
    items.retain(|existing| !(existing.name == item.name && existing.base_url == item.base_url));
    items.push(item);
    items.sort_by_key(|item| Reverse(item.last_used));
    items.truncate(MAX_HISTORY);
    items
}

pub fn list(app_data: &Path) -> AppResult<Vec<HistoryItem>> {
    let path = app_data.join("profiles.json");
    if !path.exists() {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&fs::read(&path)?)
        .map_err(|error| AppError::Message(format!("历史配置格式错误: {error}")))
}

pub fn save(app_data: &Path, profile: &ProviderProfile) -> AppResult<HistoryItem> {
    save_with(app_data, profile, |id, key| {
        credential(id)?.set_password(key).map_err(keyring_error)
    })
}

fn save_with(
    app_data: &Path,
    profile: &ProviderProfile,
    store_password: impl FnOnce(&str, &str) -> AppResult<()>,
) -> AppResult<HistoryItem> {
    let items = list(app_data)?;
    let id = items
        .iter()
        .find(|item| item.name == profile.name && item.base_url == profile.base_url)
        .map(|item| item.id.clone())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    store_password(&id, &profile.api_key)?;
    let saved = HistoryItem {
        id,
        provider_id: profile.provider_id.clone(),
        name: profile.name.clone(),
        base_url: profile.base_url.clone(),
        last_used: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| AppError::Message(format!("系统时间错误: {error}")))?
            .as_secs() as i64,
    };
    write_items(app_data, &upsert(items, saved.clone()))?;
    Ok(saved)
}

pub fn load_profile(app_data: &Path, id: &str) -> AppResult<ProviderProfile> {
    let item = list(app_data)?
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| AppError::Message("找不到历史配置".into()))?;
    let api_key = credential(id)?.get_password().map_err(keyring_error)?;
    Ok(ProviderProfile {
        provider_id: item.provider_id,
        name: item.name,
        base_url: item.base_url,
        api_key,
    })
}

pub fn delete(app_data: &Path, id: &str) -> AppResult<()> {
    match credential(id)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(error) => return Err(keyring_error(error)),
    }
    let mut items = list(app_data)?;
    items.retain(|item| item.id != id);
    write_items(app_data, &items)
}

fn write_items(app_data: &Path, items: &[HistoryItem]) -> AppResult<()> {
    fs::create_dir_all(app_data)?;
    let path = app_data.join("profiles.json");
    let temp = app_data.join("profiles.json.tmp");
    let bytes = serde_json::to_vec_pretty(items)
        .map_err(|error| AppError::Message(format!("无法生成历史配置: {error}")))?;
    fs::write(&temp, bytes)?;
    if path.exists() {
        fs::remove_file(&path)?;
    }
    fs::rename(temp, path)?;
    Ok(())
}

fn credential(id: &str) -> AppResult<keyring::Entry> {
    keyring::Entry::new("codex-bridge", &format!("profile:{id}")).map_err(keyring_error)
}

fn keyring_error(error: keyring::Error) -> AppError {
    AppError::Message(format!("系统凭据库不可用: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{HistoryItem, list, save_with, upsert};
    use crate::config::ProviderProfile;
    use std::cell::RefCell;
    use std::fs;

    fn item(id: &str, name: &str, base_url: &str, last_used: i64) -> HistoryItem {
        HistoryItem {
            id: id.into(),
            provider_id: name.to_lowercase(),
            name: name.into(),
            base_url: base_url.into(),
            last_used,
        }
    }

    #[test]
    fn upsert_replaces_matching_endpoint_and_sorts_recent_first() {
        let old = vec![
            item("old", "Acme", "https://acme.test/v1", 1),
            item("other", "Other", "https://other.test/v1", 2),
        ];

        let result = upsert(old, item("new", "Acme", "https://acme.test/v1", 3));

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].id, "new");
        assert_eq!(result[1].id, "other");
    }

    #[test]
    fn upsert_limits_history_to_twenty_items() {
        let old = (0..20)
            .map(|index| {
                item(
                    &index.to_string(),
                    &format!("Vendor {index}"),
                    &format!("https://{index}.test/v1"),
                    index,
                )
            })
            .collect();

        let result = upsert(old, item("new", "New", "https://new.test/v1", 100));

        assert_eq!(result.len(), 20);
        assert_eq!(result[0].id, "new");
        assert!(!result.iter().any(|entry| entry.id == "0"));
    }

    #[test]
    fn save_keeps_api_key_out_of_history_json() {
        let temp = tempfile::tempdir().unwrap();
        let captured = RefCell::new(None);
        let profile = ProviderProfile::new("Acme", "https://acme.test/v1", "sk-private").unwrap();

        let saved = save_with(temp.path(), &profile, |id, key| {
            captured.replace(Some((id.to_owned(), key.to_owned())));
            Ok(())
        })
        .unwrap();

        let metadata = fs::read_to_string(temp.path().join("profiles.json")).unwrap();
        assert!(!metadata.contains("sk-private"));
        assert_eq!(captured.borrow().as_ref().unwrap().1, "sk-private");
        assert_eq!(list(temp.path()).unwrap(), vec![saved]);
    }
}
