use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::de::DeserializeOwned;
use serde::Serialize;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 应用配置以 JSON 持久化在 `<app_data_dir>/<文件名>`。
///
/// 泛型是为了让 `LlmSettings`（config.json）和 `WebDavSettings`（webdav.json）
/// 共用同一套"缺文件/坏文件就回退默认值"的容错逻辑——这是最容易写错的地方，
/// 不该抄两遍。两者分开存的原因见 `sync::webdav_config_path` 的注释。
pub struct ConfigStore<T> {
    path: PathBuf,
    _marker: std::marker::PhantomData<T>,
}

impl<T> ConfigStore<T>
where
    T: Serialize + DeserializeOwned + Default,
{
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            _marker: std::marker::PhantomData,
        }
    }

    /// 读取配置；文件不存在或损坏时回退到默认值。
    pub fn load(&self) -> T {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str::<T>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, value: &T) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("无法创建配置目录：{e}"))?;
        }
        let json =
            serde_json::to_string_pretty(value).map_err(|e| format!("序列化配置失败：{e}"))?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "配置文件路径缺少有效文件名".to_string())?;
        let temp_path = parent.join(format!(
            ".{file_name}.tmp-{}-{}",
            std::process::id(),
            TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| -> Result<(), String> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut temp = options
                .open(&temp_path)
                .map_err(|e| format!("无法创建配置临时文件：{e}"))?;
            temp.write_all(json.as_bytes())
                .map_err(|e| format!("无法写入配置临时文件：{e}"))?;
            temp.sync_all()
                .map_err(|e| format!("无法刷新配置临时文件：{e}"))?;
            std::fs::rename(&temp_path, &self.path)
                .map_err(|e| format!("无法原子替换配置文件：{e}"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp_path);
        }
        result
    }
}

pub fn config_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::LlmSettings;

    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ai-teacher-config-{}-{}-{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_when_missing_or_corrupt() {
        let dir = temp_dir("defaults");
        let store = ConfigStore::<LlmSettings>::new(dir.join("config.json"));
        let s = store.load();
        assert_eq!(s.base_url, "https://api.deepseek.com");
        assert_eq!(s.model, "deepseek-chat");
        assert_eq!(s.api_key, "");
        std::fs::write(dir.join("config.json"), "这不是 JSON").unwrap();
        let s = store.load();
        assert_eq!(s.base_url, "https://api.deepseek.com");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_atomically_replaces_existing_file_without_temp_residue() {
        let dir = temp_dir("atomic");
        let path = dir.join("config.json");
        let store = ConfigStore::<LlmSettings>::new(&path);
        std::fs::write(&path, r#"{"model":"old-model","api_key":"old-key"}"#).unwrap();
        store
            .save(&LlmSettings {
                model: "new-model".to_string(),
                ..LlmSettings::default()
            })
            .unwrap();

        assert_eq!(store.load().model, "new-model");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains("old-key"));
        assert!(!content.contains("old-model"));
        let entries = std::fs::read_dir(&dir)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1, "原子替换后不应残留临时文件");
        assert_eq!(entries[0].path(), path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_sets_config_permissions_to_0600_on_unix() {
        let dir = temp_dir("permissions");
        let path = dir.join("config.json");
        let store = ConfigStore::<LlmSettings>::new(&path);
        store.save(&LlmSettings::default()).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .mode(0o666)
            .open(&path)
            .unwrap()
            .set_permissions(std::fs::Permissions::from_mode(0o666))
            .unwrap();
        store
            .save(&LlmSettings {
                model: "tightened".to_string(),
                ..LlmSettings::default()
            })
            .unwrap();
        assert_eq!(store.load().model, "tightened");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "覆盖旧配置时也必须收紧权限"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_and_partial_files() {
        let dir = temp_dir("roundtrip");
        let store = ConfigStore::<LlmSettings>::new(dir.join("config.json"));
        store
            .save(&LlmSettings {
                base_url: "https://api.example.com".to_string(),
                api_key: "sk-test".to_string(),
                model: "my-model".to_string(),
                auto_start_reading: true,
                disable_thinking: true,
                ..LlmSettings::default()
            })
            .unwrap();
        let s = store.load();
        assert_eq!(s.base_url, "https://api.example.com");
        assert_eq!(s.api_key, "sk-test");
        assert_eq!(s.model, "my-model");
        assert!(s.auto_start_reading);
        assert!(s.disable_thinking);

        // 缺字段的配置文件按默认值补全（含 auto_start_reading / disable_thinking）
        std::fs::write(dir.join("config.json"), r#"{"model":"m2"}"#).unwrap();
        let s = store.load();
        assert_eq!(s.model, "m2");
        assert_eq!(s.base_url, "https://api.deepseek.com");
        assert_eq!(s.api_key, "");
        assert!(!s.auto_start_reading);
        assert!(s.disable_thinking, "默认应关闭思考");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
