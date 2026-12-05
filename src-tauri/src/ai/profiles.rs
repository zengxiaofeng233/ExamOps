//! User-configured AI models (BYOK OpenAI-compatible APIs and local CLI/desktop Harnesses).
//! Keys live in the OS credential store; Harnesses reuse the user's local sign-in at zero API cost.

use super::error::GatewayError;
use crate::error::{AppError, AppResult, OptionalRow};
use crate::security::{key_hint, SecretStore};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

pub const PROVIDER_OPENAI: &str = "openai_compat";
pub const PROVIDER_HARNESS: &str = "harness";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Antigravity,
    Workbuddy,
    WorkbuddyCli,
    Codex,
    Claude,
    Dsh,
    Opencode,
    Kimi,
    Custom,
}

impl HarnessKind {
    pub const ALL: &'static [HarnessKind] = &[
        HarnessKind::Antigravity,
        HarnessKind::WorkbuddyCli,
        HarnessKind::Workbuddy,
        HarnessKind::Codex,
        HarnessKind::Claude,
        HarnessKind::Dsh,
        HarnessKind::Opencode,
        HarnessKind::Kimi,
        HarnessKind::Custom,
    ];

    pub fn from_id(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "antigravity" | "agy" => Some(Self::Antigravity),
            "workbuddy" => Some(Self::Workbuddy),
            "workbuddy_cli" | "workbuddy-cli" => Some(Self::WorkbuddyCli),
            "codex" => Some(Self::Codex),
            "claude" | "claude_code" => Some(Self::Claude),
            "dsh" | "deepseek" => Some(Self::Dsh),
            "opencode" => Some(Self::Opencode),
            "kimi" => Some(Self::Kimi),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Workbuddy => "workbuddy",
            Self::WorkbuddyCli => "workbuddy_cli",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Dsh => "dsh",
            Self::Opencode => "opencode",
            Self::Kimi => "kimi",
            Self::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::Workbuddy => "WorkBuddy 桌面端",
            Self::WorkbuddyCli => "WorkBuddy CLI (ACP)",
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::Dsh => "DeepSeek Harness",
            Self::Opencode => "OpenCode",
            Self::Kimi => "Kimi Code",
            Self::Custom => "自定义命令",
        }
    }
}

fn default_provider_kind() -> String {
    PROVIDER_OPENAI.to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelProfile {
    pub id: i64,
    pub name: String,
    pub provider_kind: String,
    pub harness: String,
    pub base_url: String,
    pub model: String,
    pub temperature: f64,
    pub top_p: Option<f64>,
    pub max_output_tokens: i64,
    pub context_window: i64,
    pub timeout_secs: i64,
    pub json_mode: bool,
    pub is_default: bool,
    pub has_key: bool,
    pub key_storage: String,
    pub key_hint: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProfileInput {
    pub id: Option<i64>,
    pub name: String,
    #[serde(default = "default_provider_kind")]
    pub provider_kind: String,
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    pub temperature: f64,
    pub top_p: Option<f64>,
    pub max_output_tokens: i64,
    pub context_window: i64,
    pub timeout_secs: i64,
    #[serde(default)]
    pub json_mode: bool,
    /// `None` keeps the stored key, `Some("")` removes it.
    pub api_key: Option<String>,
}

impl Default for ProfileInput {
    fn default() -> Self {
        ProfileInput {
            id: None,
            name: String::new(),
            provider_kind: PROVIDER_OPENAI.into(),
            harness: String::new(),
            base_url: String::new(),
            model: String::new(),
            temperature: 0.3,
            top_p: None,
            max_output_tokens: 2048,
            context_window: 32000,
            timeout_secs: 120,
            json_mode: false,
            api_key: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SaveResult {
    pub profile: ModelProfile,
    pub warning: Option<String>,
}

/// Everything needed to call the API or local Harness, including any secret.
#[derive(Clone)]
pub struct ResolvedProfile {
    pub id: Option<i64>,
    pub name: String,
    pub harness: Option<HarnessKind>,
    pub model_override: Option<String>,
    /// Normalized `/chat/completions` URL for OpenAI-compatible APIs, or optional custom path/command for Harnesses.
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
    pub temperature: f64,
    pub top_p: Option<f64>,
    pub max_output_tokens: u32,
    pub context_window: usize,
    pub timeout_secs: u64,
    pub json_mode: bool,
}

impl std::fmt::Debug for ResolvedProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the key.
        f.debug_struct("ResolvedProfile")
            .field("name", &self.name)
            .field("harness", &self.harness)
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .finish()
    }
}

const COLUMNS: &str = "id, name, provider_kind, harness, base_url, model, temperature, top_p, max_output_tokens, context_window, timeout_secs,
    json_mode, is_default, key_storage, key_hint, created_at, updated_at";

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelProfile> {
    let key_storage: String = row.get(13)?;
    Ok(ModelProfile {
        id: row.get(0)?,
        name: row.get(1)?,
        provider_kind: row.get(2)?,
        harness: row.get(3)?,
        base_url: row.get(4)?,
        model: row.get(5)?,
        temperature: row.get(6)?,
        top_p: row.get(7)?,
        max_output_tokens: row.get(8)?,
        context_window: row.get(9)?,
        timeout_secs: row.get(10)?,
        json_mode: row.get(11)?,
        is_default: row.get(12)?,
        has_key: key_storage != "none",
        key_storage,
        key_hint: row.get(14)?,
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
    })
}

fn secret_name(id: i64) -> String {
    format!("model-profile-{id}")
}

/// `https://host/v1` → `https://host/v1/chat/completions` (full paths are kept).
pub fn endpoint(base_url: &str) -> Result<String, GatewayError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed).map_err(|_| GatewayError::InvalidUrl(trimmed.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(GatewayError::InvalidUrl(trimmed.to_string()));
    }
    if trimmed.ends_with("/chat/completions") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}/chat/completions"))
    }
}

#[derive(Deserialize)]
pub struct ModelListInput {
    pub id: Option<i64>,
    #[serde(default = "default_provider_kind")]
    pub provider_kind: String,
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub base_url: String,
    pub api_key: Option<String>,
    pub timeout_secs: u64,
}

/// Accept the same base paths as chat configuration, including a full chat URL.
pub fn models_endpoint(base_url: &str) -> Result<String, GatewayError> {
    let trimmed = base_url.trim();
    let mut parsed = url::Url::parse(trimmed).map_err(|_| GatewayError::InvalidUrl(trimmed.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(GatewayError::InvalidUrl(trimmed.to_string()));
    }
    let path = parsed.path().trim_end_matches('/');
    let base = path.strip_suffix("/chat/completions").unwrap_or(path);
    let path = format!("{base}/models");
    parsed.set_path(&path);
    parsed.set_fragment(None);
    Ok(parsed.into())
}

fn normalize_kind_and_harness(provider_kind: &str, harness: &str) -> AppResult<(String, Option<HarnessKind>)> {
    let kind = provider_kind.trim();
    if kind.is_empty() || kind == PROVIDER_OPENAI {
        return Ok((PROVIDER_OPENAI.to_string(), None));
    }
    if kind == PROVIDER_HARNESS {
        let parsed = HarnessKind::from_id(harness)
            .ok_or_else(|| AppError::invalid("请选择要连接的本机 Harness 类型（如 Antigravity、WorkBuddy、Codex）"))?;
        return Ok((PROVIDER_HARNESS.to_string(), Some(parsed)));
    }
    Err(AppError::invalid("未知的模型接入方式"))
}

fn normalize_model_override(model: &str) -> Option<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") || trimmed.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn validate(input: &ProfileInput) -> AppResult<()> {
    if input.name.trim().is_empty() {
        return Err(AppError::invalid("请填写配置名称"));
    }
    let (_, harness) = normalize_kind_and_harness(&input.provider_kind, &input.harness)?;
    match harness {
        None => {
            if input.model.trim().is_empty() {
                return Err(AppError::invalid("请填写模型名称"));
            }
            endpoint(&input.base_url).map_err(|e| AppError::invalid(e.to_string()))?;
        }
        Some(HarnessKind::Custom) => {
            if input.base_url.trim().is_empty() {
                return Err(AppError::invalid("自定义命令 Harness 请填写启动命令或程序路径"));
            }
        }
        Some(_) => {}
    }
    let checks = [
        ((0.0..=2.0).contains(&input.temperature), "温度需在 0–2 之间"),
        (input.top_p.map(|p| (0.0..=1.0).contains(&p)).unwrap_or(true), "Top P 需在 0–1 之间"),
        ((64..=65536).contains(&input.max_output_tokens), "最大输出 tokens 需在 64–65536 之间"),
        ((2048..=2_000_000).contains(&input.context_window), "上下文预算需在 2048–2000000 tokens 之间"),
        ((10..=900).contains(&input.timeout_secs), "超时时间需在 10–900 秒之间"),
        (input.max_output_tokens < input.context_window, "最大输出 tokens 必须小于上下文预算"),
    ];
    for (ok, message) in checks {
        if !ok {
            return Err(AppError::invalid(message));
        }
    }
    Ok(())
}

pub fn list(conn: &Connection) -> AppResult<Vec<ModelProfile>> {
    let mut stmt = conn.prepare(&format!("SELECT {COLUMNS} FROM model_profiles ORDER BY is_default DESC, id"))?;
    let rows = stmt.query_map([], from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn get(conn: &Connection, id: i64) -> AppResult<ModelProfile> {
    conn.query_row(&format!("SELECT {COLUMNS} FROM model_profiles WHERE id = ?1"), [id], from_row)
        .or_not_found("模型配置")
}

pub fn save(conn: &mut Connection, store: &dyn SecretStore, input: ProfileInput) -> AppResult<SaveResult> {
    validate(&input)?;
    let (provider_kind, harness_kind) = normalize_kind_and_harness(&input.provider_kind, &input.harness)?;
    let harness_id = harness_kind.map(HarnessKind::id).unwrap_or("");
    let tx = conn.transaction()?;
    let id = match input.id {
        Some(id) => {
            let updated = tx.execute(
                "UPDATE model_profiles SET name = ?1, provider_kind = ?2, harness = ?3, base_url = ?4, model = ?5,
                 temperature = ?6, top_p = ?7, max_output_tokens = ?8, context_window = ?9, timeout_secs = ?10, json_mode = ?11,
                 updated_at = datetime('now', 'localtime') WHERE id = ?12",
                params![input.name.trim(), provider_kind, harness_id, input.base_url.trim(), input.model.trim(),
                        input.temperature, input.top_p, input.max_output_tokens, input.context_window, input.timeout_secs, input.json_mode, id],
            )?;
            if updated == 0 {
                return Err(AppError::NotFound("模型配置"));
            }
            id
        }
        None => {
            let first: bool = tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM model_profiles)", [], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO model_profiles (name, provider_kind, harness, base_url, model, temperature, top_p,
                 max_output_tokens, context_window, timeout_secs, json_mode, is_default)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![input.name.trim(), provider_kind, harness_id, input.base_url.trim(), input.model.trim(),
                        input.temperature, input.top_p, input.max_output_tokens, input.context_window, input.timeout_secs, input.json_mode, first],
            )?;
            tx.last_insert_rowid()
        }
    };
    let mut warning = None;
    let key_input = if harness_kind.is_some() { Some("") } else { input.api_key.as_deref().map(str::trim) };
    if let Some(key) = key_input {
        let _ = store.delete(&secret_name(id));
        if key.is_empty() {
            tx.execute(
                "UPDATE model_profiles SET key_storage = 'none', api_key_local = NULL, key_hint = NULL WHERE id = ?1",
                [id],
            )?;
        } else {
            let (storage, local) = match store.set(&secret_name(id), key) {
                Ok(()) => ("keyring", None),
                Err(error) => {
                    warning = Some(format!(
                        "{}不可用（{error}），API Key 已改为保存在本机数据库中。",
                        store.label()
                    ));
                    ("local", Some(key.to_string()))
                }
            };
            tx.execute(
                "UPDATE model_profiles SET key_storage = ?1, api_key_local = ?2, key_hint = ?3 WHERE id = ?4",
                params![storage, local, key_hint(key), id],
            )?;
        }
    }
    tx.commit()?;
    Ok(SaveResult { profile: get(conn, id)?, warning })
}

pub fn delete(conn: &mut Connection, store: &dyn SecretStore, id: i64) -> AppResult<()> {
    let was_default: bool = conn
        .query_row("SELECT is_default FROM model_profiles WHERE id = ?1", [id], |r| r.get(0))
        .or_not_found("模型配置")?;
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM model_profiles WHERE id = ?1", [id])?;
    if was_default {
        tx.execute("UPDATE model_profiles SET is_default = 1 WHERE id = (SELECT MIN(id) FROM model_profiles)", [])?;
    }
    tx.commit()?;
    let _ = store.delete(&secret_name(id));
    Ok(())
}

pub fn set_default(conn: &Connection, id: i64) -> AppResult<()> {
    get(conn, id)?;
    conn.execute("UPDATE model_profiles SET is_default = (id = ?1)", [id])?;
    Ok(())
}

/// Picks the requested profile, else the default one, and loads its key.
pub fn resolve(conn: &Connection, store: &dyn SecretStore, id: Option<i64>) -> Result<ResolvedProfile, AppError> {
    let chosen: Option<i64> = match id {
        Some(id) => conn.query_row("SELECT id FROM model_profiles WHERE id = ?1", [id], |r| r.get(0)).optional()?,
        None => None,
    };
    let chosen = match chosen {
        Some(id) => Some(id),
        None => conn
            .query_row("SELECT id FROM model_profiles ORDER BY is_default DESC, id LIMIT 1", [], |r| r.get(0))
            .optional()?,
    };
    let Some(id) = chosen else {
        return Err(GatewayError::NoProfile.into());
    };
    let (storage, local): (String, Option<String>) = conn.query_row(
        "SELECT key_storage, api_key_local FROM model_profiles WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let profile = get(conn, id)?;
    let api_key = if profile.provider_kind == PROVIDER_HARNESS {
        None
    } else {
        match storage.as_str() {
            "keyring" => Some(store.get(&secret_name(id)).map_err(|e| AppError::msg(format!("无法读取 API Key：{e}")))?
                .ok_or_else(|| AppError::msg("系统凭据中找不到该模型的 API Key，请在设置中重新填写"))?),
            "local" => local,
            _ => None,
        }
    };
    to_resolved(&profile, api_key)
}

pub fn to_resolved(profile: &ModelProfile, api_key: Option<String>) -> Result<ResolvedProfile, AppError> {
    let (_, harness) = normalize_kind_and_harness(&profile.provider_kind, &profile.harness)?;
    let model_override = normalize_model_override(&profile.model);
    let (endpoint_value, model_display) = match harness {
        None => (endpoint(&profile.base_url)?, profile.model.clone()),
        Some(kind) => {
            let label = match &model_override {
                Some(m) => format!("{} · {m}", kind.label()),
                None => format!("{} (默认)", kind.label()),
            };
            (profile.base_url.trim().to_string(), label)
        }
    };
    Ok(ResolvedProfile {
        id: Some(profile.id),
        name: profile.name.clone(),
        harness,
        model_override,
        endpoint: endpoint_value,
        model: model_display,
        api_key,
        temperature: profile.temperature,
        top_p: profile.top_p,
        max_output_tokens: profile.max_output_tokens.max(64) as u32,
        context_window: profile.context_window.max(2048) as usize,
        timeout_secs: profile.timeout_secs.max(10) as u64,
        json_mode: profile.json_mode,
    })
}

/// A profile built from unsaved form values (for "test connection" before saving).
pub fn from_input(input: &ProfileInput, api_key: Option<String>) -> Result<ResolvedProfile, AppError> {
    validate(input)?;
    let (_, harness) = normalize_kind_and_harness(&input.provider_kind, &input.harness)?;
    let model_override = normalize_model_override(&input.model);
    let (endpoint_value, model_display, resolved_key) = match harness {
        None => (endpoint(&input.base_url)?, input.model.trim().to_string(), api_key),
        Some(kind) => {
            let label = match &model_override {
                Some(m) => format!("{} · {m}", kind.label()),
                None => format!("{} (默认)", kind.label()),
            };
            (input.base_url.trim().to_string(), label, None)
        }
    };
    Ok(ResolvedProfile {
        id: input.id,
        name: input.name.clone(),
        harness,
        model_override,
        endpoint: endpoint_value,
        model: model_display,
        api_key: resolved_key,
        temperature: input.temperature,
        top_p: input.top_p,
        max_output_tokens: input.max_output_tokens as u32,
        context_window: input.context_window as usize,
        timeout_secs: input.timeout_secs as u64,
        json_mode: input.json_mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::MemoryStore;

    fn input(name: &str) -> ProfileInput {
        ProfileInput {
            id: None,
            name: name.into(),
            provider_kind: PROVIDER_OPENAI.into(),
            harness: String::new(),
            base_url: "https://api.example.com/v1/".into(),
            model: "test-model".into(),
            temperature: 0.3,
            top_p: None,
            max_output_tokens: 1024,
            context_window: 32000,
            timeout_secs: 60,
            json_mode: false,
            api_key: Some("sk-test-1234567890".into()),
        }
    }

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::database::migrations::migrate(&mut conn).unwrap();
        conn
    }

    #[test]
    fn endpoints_are_normalized_and_validated() {
        assert_eq!(endpoint("https://api.deepseek.com/v1/").unwrap(), "https://api.deepseek.com/v1/chat/completions");
        assert_eq!(endpoint("http://localhost:11434/v1/chat/completions").unwrap(), "http://localhost:11434/v1/chat/completions");
        assert!(endpoint("ftp://x").is_err());
        assert!(endpoint("not a url").is_err());
    }

    #[test]
    fn model_discovery_endpoints_preserve_provider_prefixes() {
        assert_eq!(models_endpoint(" https://api.example.com/v1/ ").unwrap(), "https://api.example.com/v1/models");
        assert_eq!(models_endpoint("http://localhost:11434/v1/chat/completions/").unwrap(), "http://localhost:11434/v1/models");
        assert_eq!(models_endpoint("https://example.com/api/paas/v4").unwrap(), "https://example.com/api/paas/v4/models");
        assert_eq!(models_endpoint("https://example.com/v1?region=cn").unwrap(), "https://example.com/v1/models?region=cn");
        assert!(models_endpoint("file:///tmp/models").is_err());
        assert!(models_endpoint("").is_err());
    }

    #[test]
    fn keys_go_to_the_secret_store_and_never_to_the_profile() {
        let mut conn = db();
        let store = MemoryStore::default();
        let saved = save(&mut conn, &store, input("DeepSeek")).unwrap();
        assert!(saved.warning.is_none());
        assert!(saved.profile.is_default && saved.profile.has_key);
        assert_eq!(saved.profile.key_storage, "keyring");
        assert_eq!(saved.profile.key_hint.as_deref(), Some("sk-t…7890"));
        let local: Option<String> = conn.query_row("SELECT api_key_local FROM model_profiles", [], |r| r.get(0)).unwrap();
        assert!(local.is_none());
        let resolved = resolve(&conn, &store, None).unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some("sk-test-1234567890"));
        assert!(!format!("{resolved:?}").contains("sk-test"));
        // Editing without a key keeps it; an empty key removes it.
        let mut edit = input("DeepSeek 2");
        edit.id = Some(saved.profile.id);
        edit.api_key = None;
        assert!(save(&mut conn, &store, edit.clone()).unwrap().profile.has_key);
        edit.api_key = Some(String::new());
        assert!(!save(&mut conn, &store, edit).unwrap().profile.has_key);
        assert!(resolve(&conn, &store, None).unwrap().api_key.is_none());
    }

    #[test]
    fn harness_profiles_need_no_url_or_key_and_resolve_cleanly() {
        let mut conn = db();
        let store = MemoryStore::default();
        let agy = ProfileInput {
            name: "Antigravity".into(),
            provider_kind: PROVIDER_HARNESS.into(),
            harness: "antigravity".into(),
            base_url: String::new(),
            model: String::new(),
            ..ProfileInput::default()
        };
        let saved = save(&mut conn, &store, agy).unwrap();
        assert_eq!(saved.profile.provider_kind, PROVIDER_HARNESS);
        assert_eq!(saved.profile.harness, "antigravity");
        assert!(!saved.profile.has_key);
        let resolved = resolve(&conn, &store, Some(saved.profile.id)).unwrap();
        assert_eq!(resolved.harness, Some(HarnessKind::Antigravity));
        assert_eq!(resolved.model_override, None);
        assert_eq!(resolved.model, "Antigravity (默认)");

        let custom_bad = ProfileInput {
            name: "自定义".into(),
            provider_kind: PROVIDER_HARNESS.into(),
            harness: "custom".into(),
            base_url: String::new(),
            ..ProfileInput::default()
        };
        assert!(save(&mut conn, &store, custom_bad).is_err());
    }

    #[test]
    fn unavailable_store_falls_back_with_a_warning() {
        let mut conn = db();
        let store = MemoryStore::failing();
        let saved = save(&mut conn, &store, input("本地")).unwrap();
        assert!(saved.warning.unwrap().contains("本机数据库"));
        assert_eq!(saved.profile.key_storage, "local");
        assert_eq!(resolve(&conn, &store, None).unwrap().api_key.as_deref(), Some("sk-test-1234567890"));
    }

    #[test]
    fn defaults_follow_deletion_and_validation_rejects_bad_values() {
        let mut conn = db();
        let store = MemoryStore::default();
        let first = save(&mut conn, &store, input("A")).unwrap().profile;
        let second = save(&mut conn, &store, input("B")).unwrap().profile;
        assert!(!second.is_default);
        set_default(&conn, second.id).unwrap();
        assert!(get(&conn, second.id).unwrap().is_default && !get(&conn, first.id).unwrap().is_default);
        delete(&mut conn, &store, second.id).unwrap();
        assert!(get(&conn, first.id).unwrap().is_default);
        let mut bad = input("C");
        bad.temperature = 3.0;
        assert!(save(&mut conn, &store, bad).is_err());
        let mut bad = input("D");
        bad.max_output_tokens = 40000;
        assert!(save(&mut conn, &store, bad).unwrap_err().to_string().contains("小于"));
        delete(&mut conn, &store, first.id).unwrap();
        assert_eq!(resolve(&conn, &store, None).unwrap_err().to_string(), GatewayError::NoProfile.to_string());
    }
}
