use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::config::{PLUGIN_ID, StoredConfig, TranslationConfig, apply_patch};
use crate::engine::{Engine, Secret};
use crate::error::TranslationError;

pub const PLUGIN_NAME: &str = "Claude 语言转换";
pub const PLUGIN_VERSION: &str = "1.4.0";
pub const PLUGIN_CATEGORY: &str = "translation";
pub const PLUGIN_DESCRIPTION: &str = "翻译发往 Claude 槽位的本轮用户输入（中文→英文、英文→简体、简繁互转，或按地区用语改写的文→文）；历史、代码与字面量原样保留。默认关闭，超时或质量异常时保留原文。";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl PluginError {
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 400,
            code,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            code: "plugin_error",
            message: message.into(),
        }
    }
}

impl From<TranslationError> for PluginError {
    fn from(error: TranslationError) -> Self {
        let status = match error.code {
            "translation_bad_config" | "translation_bad_key" | "translation_bad_input" => 400,
            "translation_key_missing"
            | "translation_key_locked"
            | "translation_encryption_required" => 409,
            _ => 502,
        };
        Self {
            status,
            code: error.code,
            message: panel_message(&error),
        }
    }
}

fn panel_message(error: &TranslationError) -> String {
    const KEY_ENV: &str = "DEEPSEEK_API_KEY";
    const DB_SECRET: &str = "VM2API_DB_SECRET";
    match error.code {
        "translation_bad_config" => "翻译设置不合法：检查方向、模型名和各数值范围".into(),
        "translation_bad_key" => "API Key 格式不正确：需要 8 到 512 位可见字符".into(),
        "translation_bad_input" => "测试文本不能为空，且不能超过 4000 字".into(),
        "translation_key_missing" => {
            format!("缺少 DeepSeek 密钥：填写 API Key，或设置环境变量 {KEY_ENV}")
        }
        "translation_key_locked" => format!(
            "已保存的密钥无法解密（数据库密钥 {DB_SECRET} 已变更或丢失），请重新填写 API Key"
        ),
        "translation_encryption_required" => {
            format!("保存密钥需要先配置数据库密钥 {DB_SECRET}，或改用环境变量 {KEY_ENV}")
        }
        "translation_auth" => "DeepSeek 拒绝了密钥，请检查 API Key".into(),
        "translation_rate_limit" => "DeepSeek 限流，请稍后重试".into(),
        "translation_timeout" => "DeepSeek 响应超时".into(),
        "translation_unavailable" => "DeepSeek 暂时不可用".into(),
        "translation_redaction_blocked" => {
            "本机脱敏规则命中了本轮文本：文本未外发，按失败策略继续或拒绝".into()
        }
        "translation_envelope" => {
            "本轮文本里有未闭合的 <system-reminder> 标签，无法整段保留：本轮不翻译，按失败策略继续或拒绝".into()
        }
        "translation_stale" => {
            "插件设置在接管后未能重新读取（数据库不可达）：本轮按既有失败策略处理，恢复读库前不外发".into()
        }
        "translation_input_too_large" => "本轮文本过长，无法在时限内翻译".into(),
        "translation_invalid" => match error.reason {
            "translation_response_parse"
            | "translation_response_empty"
            | "translation_response_truncated" => {
                format!("DeepSeek 返回了无法使用的译文（{}）", error.reason)
            }
            _ => format!("译文未通过校验（{}）", error.reason),
        },
        _ => error.code.to_owned(),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stored {
    pub enabled: bool,
    pub config: Value,
    pub updated_at: Option<String>,
}

impl Stored {
    fn public(&self) -> TranslationConfig {
        TranslationConfig::from_stored(Some(&self.config))
    }
}

#[async_trait]
pub trait World: Send + Sync {
    async fn load(&self) -> Result<Option<Stored>, String>;
    async fn save(&self, stored: &Stored) -> Result<(), String>;
    fn can_seal(&self) -> bool;
    fn seal(&self, key: &str) -> Result<String, TranslationError>;
    fn open(&self, secret: &str) -> Result<String, TranslationError>;
}

pub struct Plugin {
    engine: Arc<Engine>,
    world: Arc<dyn World>,
    env_key: Option<Secret>,
    changes: Mutex<()>,
}

impl Plugin {
    pub fn new(engine: Arc<Engine>, world: Arc<dyn World>, env_key: Option<String>) -> Self {
        Self {
            engine,
            world,
            env_key: env_key
                .filter(|key| !key.is_empty())
                .map(Secret::Environment),
            changes: Mutex::new(()),
        }
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    fn resolve(&self, config: &Value) -> Result<Option<Secret>, TranslationError> {
        match config.get("secret").and_then(Value::as_str) {
            None => Ok(self.env_key.clone()),
            Some(secret) => Ok(Some(Secret::Database(self.world.open(secret)?))),
        }
    }

    pub async fn load(&self) -> Result<(), String> {
        let stored = self.world.load().await?;
        let (mut config, secret) = match &stored {
            None => (TranslationConfig::default(), self.env_key.clone()),
            Some(stored) => (
                stored.public(),
                self.resolve(&stored.config).unwrap_or(None),
            ),
        };
        if let Some(stored) = &stored {
            config.enabled &= stored.enabled;
        }
        let unopenable = secret.is_none()
            && stored
                .as_ref()
                .is_some_and(|stored| stored.config.get("secret").is_some_and(Value::is_string));
        let secret = if unopenable {
            Some(Secret::Locked)
        } else {
            secret
        };
        self.engine.configure(config, secret);
        Ok(())
    }

    /// Keeps last-known `on_failure` in force while blocking outbound calls until reload succeeds.
    pub async fn mark_stale(&self) {
        let _change = self.changes.lock().await;
        self.engine.mark_stale();
    }

    pub async fn retry_load(&self) -> bool {
        let _change = self.changes.lock().await;
        self.load().await.is_ok()
    }

    /// Serialized with panel saves via `changes` so a stale/stuck read cannot overwrite a newer save.
    pub async fn locked_load(&self) -> Result<(), String> {
        let _change = self.changes.lock().await;
        let outcome = self.load().await;
        if outcome.is_err() {
            self.engine.mark_stale();
        }
        outcome
    }

    pub async fn update(&self, body: &Value) -> Result<Value, PluginError> {
        let _change = self.changes.lock().await;
        let Some(obj) = body.as_object() else {
            return Err(PluginError::bad_request(
                "invalid_body",
                "request body must be a JSON object",
            ));
        };
        let mut patch = obj.clone();
        match patch.remove("config") {
            Some(Value::Object(config)) => {
                for (key, value) in config {
                    patch.entry(key).or_insert(value);
                }
            }
            Some(_) => {
                return Err(PluginError::bad_request(
                    "invalid_config",
                    "config must be a JSON object",
                ));
            }
            None => {}
        }
        let current = self.world.load().await.map_err(PluginError::internal)?;
        let previous = match &current {
            None => StoredConfig::default(),
            Some(stored) => StoredConfig {
                public: TranslationConfig {
                    enabled: stored.enabled,
                    ..stored.public()
                },
                secret: stored
                    .config
                    .get("secret")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        };
        let patched = apply_patch(&previous, &Value::Object(patch.clone()))?;
        let clear = patch.get("clear_key") == Some(&Value::Bool(true));
        let secret = if clear { None } else { previous.secret.clone() };
        let secret = match patched.api_key {
            Some(key) => {
                if !self.world.can_seal() {
                    return Err(TranslationError::new("translation_encryption_required").into());
                }
                Some(self.world.seal(&key)?)
            }
            None => secret,
        };
        let public = patched.stored.public;
        let mut config =
            serde_json::to_value(&public).map_err(|e| PluginError::internal(e.to_string()))?;
        if let Some(secret) = &secret {
            config["secret"] = json!(secret);
        }
        let stored = Stored {
            enabled: public.enabled,
            config,
            updated_at: current.and_then(|current| current.updated_at),
        };
        // Disabling never requires decrypting a locked key; enabling still fails closed.
        let secret = if stored.enabled {
            match self.resolve(&stored.config) {
                Ok(secret) => {
                    if public.needs_provider() && secret.is_none() {
                        return Err(TranslationError::new("translation_key_missing").into());
                    }
                    secret
                }
                // A direction that never calls the provider does not depend on the stored
                // key. The row keeps its ciphertext (and its unopenable state) for the day
                // the administrator switches back to a direction that does.
                Err(_) if !public.needs_provider() => Some(Secret::Locked),
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        self.world
            .save(&stored)
            .await
            .map_err(PluginError::internal)?;
        self.engine.configure(public, secret);
        self.summary().await
    }

    pub async fn summary(&self) -> Result<Value, PluginError> {
        let stored = self.world.load().await.map_err(PluginError::internal)?;
        let settings = self.engine.settings();
        let mut config = self.engine.public_config();
        config["can_store"] = json!(self.world.can_seal());
        Ok(json!({
            "id": PLUGIN_ID,
            "name": PLUGIN_NAME,
            "description": PLUGIN_DESCRIPTION,
            "version": PLUGIN_VERSION,
            "category": PLUGIN_CATEGORY,
            "builtin": true,
            "enabled": settings.config.enabled,
            "running": false,
            "config": config,
            "default_config": default_config(),
            "stats": self.engine.stats(),
            "last_run_at": null,
            "last_run_summary": null,
            "updated_at": stored.and_then(|stored| stored.updated_at),
        }))
    }

    pub async fn preview(
        &self,
        body: &Value,
        redaction: crate::engine::OutboundFilter<'_>,
    ) -> Result<Value, PluginError> {
        let preview = self.engine.preview(body, redaction).await?;
        Ok(json!({
            "plugin_id": PLUGIN_ID,
            "text": preview.text,
            "skipped": preview.skipped,
        }))
    }
}

fn default_config() -> Value {
    let mut out = serde_json::to_value(TranslationConfig::default()).unwrap_or_else(|_| json!({}));
    if let Some(obj) = out.as_object_mut() {
        obj.insert("has_key".into(), json!(false));
        obj.insert("key_source".into(), json!("none"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::mock::{Mock, Step};

    struct Memory {
        row: parking_lot::Mutex<Option<Stored>>,
        secret: Option<String>,
        fail_load: std::sync::atomic::AtomicBool,
    }

    impl Memory {
        fn new(secret: Option<&str>) -> Arc<Self> {
            Arc::new(Self {
                row: parking_lot::Mutex::new(None),
                secret: secret.map(str::to_owned),
                fail_load: std::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    #[async_trait]
    impl World for Memory {
        async fn load(&self) -> Result<Option<Stored>, String> {
            if self.fail_load.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("database unreachable".to_owned());
            }
            Ok(self.row.lock().clone())
        }

        async fn save(&self, stored: &Stored) -> Result<(), String> {
            *self.row.lock() = Some(stored.clone());
            Ok(())
        }

        fn can_seal(&self) -> bool {
            self.secret.is_some()
        }

        fn seal(&self, key: &str) -> Result<String, TranslationError> {
            Ok(format!(
                "enc:v1:{}:{key}",
                self.secret.as_deref().unwrap_or_default()
            ))
        }

        fn open(&self, secret: &str) -> Result<String, TranslationError> {
            let locked = || TranslationError::new("translation_key_locked");
            let (tag, key) = secret
                .strip_prefix("enc:v1:")
                .and_then(|rest| rest.split_once(':'))
                .ok_or_else(locked)?;
            (tag == self.secret.as_deref().unwrap_or_default())
                .then(|| key.to_owned())
                .ok_or_else(locked)
        }
    }

    fn plugin(world: Arc<Memory>, env_key: Option<&str>) -> Arc<Plugin> {
        let transport = Mock::scripted(vec![Step::Ok("Continue"); 8]);
        let engine = Arc::new(Engine::new(transport, crate::prompt::Validator::Shadow));
        Arc::new(Plugin::new(engine, world, env_key.map(str::to_owned)))
    }

    async fn load(world: Arc<Memory>, env_key: Option<&str>) -> Arc<Plugin> {
        let plugin = plugin(world, env_key);
        plugin.load().await.unwrap();
        plugin
    }

    fn field(value: &Value, key: &str) -> Value {
        value[key].clone()
    }

    #[tokio::test]
    async fn a_fresh_install_is_off_and_enabling_needs_a_key() {
        let world = Memory::new(Some("unit-test-only"));
        let plugin = load(world.clone(), None).await;
        assert!(!plugin.engine.enabled());
        assert_eq!(
            plugin
                .update(&json!({"enabled": true}))
                .await
                .unwrap_err()
                .code,
            "translation_key_missing"
        );
        assert_eq!(
            plugin
                .update(&json!({"timeout_ms": -1}))
                .await
                .unwrap_err()
                .code,
            "translation_bad_config"
        );
        let saved = plugin
            .update(&json!({"api_key": "fixture-secret", "enabled": true}))
            .await
            .unwrap();
        let row = world.row.lock().clone().unwrap();
        assert!(
            row.config["secret"]
                .as_str()
                .unwrap()
                .starts_with("enc:v1:")
        );
        assert!(!saved.to_string().contains("fixture-secret"), "{saved}");
        assert!(!saved.to_string().contains("enc:v1:"), "{saved}");
        let reloaded = load(world, None).await;
        assert_eq!(
            field(&reloaded.summary().await.unwrap(), "config")["key_source"],
            "database"
        );
        assert_eq!(
            reloaded
                .preview(&json!({"action": "connect"}), &|_: &str| false)
                .await
                .unwrap()["text"],
            "Continue"
        );
        assert_eq!(
            reloaded
                .engine()
                .preview(
                    &json!({"text": "继续", "action": "preview"}),
                    &|_: &str| false
                )
                .await
                .unwrap()
                .text,
            "Continue"
        );
        let saved = reloaded
            .update(&json!({"enabled": false, "clear_key": true}))
            .await
            .unwrap();
        assert_eq!(field(&saved, "config")["has_key"], json!(false));
        assert!(!reloaded.engine.enabled());
    }

    #[test]
    fn the_panel_message_says_what_to_do_and_keeps_the_code() {
        for (error, status, hint) in [
            (
                TranslationError::new("translation_key_missing"),
                409,
                "DEEPSEEK_API_KEY",
            ),
            (
                TranslationError::new("translation_encryption_required"),
                409,
                "VM2API_DB_SECRET",
            ),
            (
                TranslationError::new("translation_key_locked"),
                409,
                "重新填写 API Key",
            ),
            (TranslationError::new("translation_bad_key"), 400, "API Key"),
            (
                TranslationError::new("translation_auth"),
                502,
                "请检查 API Key",
            ),
            (TranslationError::new("translation_timeout"), 502, "超时"),
        ] {
            let code = error.code;
            let mapped = PluginError::from(error);
            assert_eq!((mapped.status, mapped.code), (status, code));
            assert!(mapped.message.contains(hint), "{}", mapped.message);
        }
        assert_eq!(
            PluginError::from(TranslationError::invalid("translation_marker")).message,
            "译文未通过校验（translation_marker）"
        );
        assert_eq!(
            PluginError::from(TranslationError::invalid("translation_response_empty")).message,
            "DeepSeek 返回了无法使用的译文（translation_response_empty）"
        );
    }

    #[tokio::test]
    async fn a_stored_key_that_cannot_be_opened_stays_closed() {
        let world = Memory::new(Some("unit-test-only"));
        let plugin = load(world.clone(), None).await;
        plugin
            .update(&json!({"api_key": "fixture-secret", "enabled": true}))
            .await
            .unwrap();
        let moved = Memory::new(None);
        *moved.row.lock() = world.row.lock().clone();
        let plugin = load(moved, None).await;
        assert!(plugin.engine.enabled());
        assert_eq!(
            field(&plugin.summary().await.unwrap(), "config")["key_source"],
            "database"
        );
        let mut items = [gateway_ir::FlatItem::user_text(0, "继续")];
        let failure = plugin
            .engine()
            .translate(&mut items, crate::engine::Request::default())
            .await
            .unwrap_err();
        assert_eq!(failure.error.code, "translation_key_locked");
        assert_eq!(
            plugin
                .preview(&json!({"action": "connect"}), &|_: &str| false)
                .await
                .unwrap_err()
                .code,
            "translation_key_locked"
        );
        let public = field(&plugin.summary().await.unwrap(), "config");
        assert_eq!(
            (public["key_source"].clone(), public["key_locked"].clone()),
            (json!("database"), json!(true))
        );
        // A direction that never calls the provider can be saved even while the stored key
        // cannot be opened; the ciphertext stays in the row for the switch back.
        let rewrite = plugin
            .update(&json!({"mode": "zh-zh", "zh_style": "default"}))
            .await
            .unwrap();
        assert_eq!(field(&rewrite, "enabled"), json!(true));
        assert!(plugin.engine.enabled());
        let config = field(&rewrite, "config");
        assert_eq!(
            (config["key_source"].clone(), config["key_locked"].clone()),
            (json!("database"), json!(true))
        );
        assert_eq!(
            plugin
                .update(&json!({"mode": "en-zh"}))
                .await
                .unwrap_err()
                .code,
            "translation_key_locked"
        );
        // Storing a key needs the database secret.
        let bare = load(Memory::new(None), None).await;
        assert_eq!(
            bare.update(&json!({"api_key": "fixture-secret"}))
                .await
                .unwrap_err()
                .code,
            "translation_encryption_required"
        );
        assert_eq!(
            bare.update(&json!({"api_key": "short"}))
                .await
                .unwrap_err()
                .code,
            "translation_bad_key"
        );
        let saved = plugin.update(&json!({"enabled": false})).await.unwrap();
        assert_eq!(field(&saved, "enabled"), json!(false));
        assert!(!plugin.engine.enabled());
        assert_eq!(
            plugin
                .update(&json!({"enabled": true, "mode": "zh-en"}))
                .await
                .unwrap_err()
                .code,
            "translation_key_locked"
        );
    }

    #[tokio::test]
    async fn a_failed_reload_marks_the_settings_stale_not_off() {
        let world = Memory::new(Some("unit-test-only"));
        let plugin = load(world.clone(), None).await;
        plugin
            .update(&json!({
                "api_key": "fixture-secret",
                "enabled": true,
                "on_failure": "reject"
            }))
            .await
            .unwrap();
        assert!(plugin.engine.enabled());
        world
            .fail_load
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(plugin.load().await.is_err());
        plugin.mark_stale().await;
        assert!(plugin.engine.enabled());
        let mut items = [gateway_ir::FlatItem::user_text(0, "请整理会议纪要")];
        let failure = plugin
            .engine()
            .translate(&mut items, crate::engine::Request::default())
            .await
            .unwrap_err();
        assert_eq!(failure.error.code, "translation_stale");
        match &items.last().unwrap().block {
            gateway_ir::FlatBlock::Text { text, .. } => assert_eq!(
                text, "请整理会议纪要",
                "the original text is never rewritten while stale"
            ),
            _ => panic!("a text block"),
        }
        world
            .fail_load
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(plugin.retry_load().await);
        let out = plugin
            .engine()
            .translate(&mut items, crate::engine::Request::default())
            .await
            .unwrap();
        assert!(out.changed, "translation works again once reloaded");
    }

    #[tokio::test]
    async fn changes_apply_without_restart_and_the_plugin_page_patch_is_understood() {
        let world = Memory::new(None);
        let plugin = load(world.clone(), Some("env-fixture")).await;
        let saved = plugin
            .update(&json!({"enabled": true, "config": {"on_failure": "reject"}}))
            .await
            .unwrap();
        let config = field(&saved, "config");
        assert_eq!(
            (field(&saved, "enabled"), config["on_failure"].clone()),
            (json!(true), json!("reject"))
        );
        let mut items = [gateway_ir::FlatItem::user_text(0, "继续")];
        plugin
            .engine()
            .translate(&mut items, crate::engine::Request::default())
            .await
            .unwrap();
        assert_eq!(
            field(&plugin.summary().await.unwrap(), "stats")["translated"],
            json!(1)
        );
        assert_eq!(
            plugin
                .update(&json!({"enabled": "yes"}))
                .await
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            plugin.update(&json!({"config": 7})).await.unwrap_err().code,
            "invalid_config"
        );
        let saved = plugin
            .update(&json!({"mode": "s2t", "enabled": true, "clear_key": true}))
            .await
            .unwrap();
        assert_eq!(field(&saved, "config")["key_source"], "environment");
        assert!(plugin.engine.enabled());
    }

    #[tokio::test]
    async fn a_damaged_row_never_fails_to_load() {
        for (row, enabled) in [
            (json!({}), false),
            (json!({"enabled": false}), false),
            (json!({"enabled": "false"}), false),
            (json!({"enabled": 1}), false),
            (json!({"mode": "typo", "on_failure": "bogus"}), false),
        ] {
            let world = Memory::new(None);
            *world.row.lock() = Some(Stored {
                enabled: true,
                config: row.clone(),
                updated_at: None,
            });
            let plugin = load(world, Some("env-fixture")).await;
            let settings = plugin.engine.settings();
            assert_eq!(settings.config.enabled, enabled, "{row}");
            assert_eq!(
                settings.config.on_failure,
                crate::config::OnFailure::Forward,
                "{row}"
            );
        }
        let world = Memory::new(None);
        *world.row.lock() = Some(Stored {
            enabled: false,
            config: json!({"enabled": true}),
            updated_at: None,
        });
        let plugin = load(world, Some("env-fixture")).await;
        assert!(!plugin.engine.enabled());
    }
}
