//! Универсальный нативный OAuth 2.0 backend KAIC (RFC 6749 / RFC 7636 PKCE / RFC 8628 Device Code / OIDC Discovery).
//!
//! Безопасность:
//! - KAIC никогда не читает чужие файлы токенов (`~/.codex/auth.json`, `~/.claude`, keyring)
//!   и не подменяет приватные `client_secret` сторонних CLI.
//! - Пользователь регистрирует собственный OAuth client_id (или использует OpenRouter PKCE,
//!   не требующий `client_id`).
//! - Токены и конфигурации клиентов хранятся строго отдельно от `state.json` и Git в:
//!   - `<data_dir>/oauth-clients.json` (`chmod 0600`, атомарная запись)
//!   - `<data_dir>/oauth-tokens.json` (`chmod 0600`, атомарная запись)
//! - Кастомные `Debug`-реализации скрывают `client_secret`, `access_token`, `refresh_token` и `id_token`.

use super::{
    ProviderKind,
    cloud_providers::{
        base64url_no_pad, endpoint_origin, is_vertex_ai_endpoint, pkce_s256_challenge, read_dotenv,
        remove_dotenv_key, set_dotenv_key, write_http_response,
    },
};
use crate::{kaic::Secret, network::Cancel};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::Write,
    net::IpAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use url::Url;
use uuid::Uuid;

pub const OAUTH_CLIENTS_FILE: &str = "oauth-clients.json";
pub const OAUTH_TOKENS_FILE: &str = "oauth-tokens.json";
pub const DEFAULT_EXPIRY_LEEWAY_SECS: u64 = 60;
const RFC8628_SLOW_DOWN_BUMP: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthFlowKind {
    /// Стандартный Authorization Code + PKCE (`S256`) с проверкой CSRF `state`.
    Pkce,
    /// RFC 8628 Device Authorization Grant (`authorization_pending`, `slow_down`).
    DeviceCode,
    /// Официальный поток OpenRouter PKCE (`POST /api/v1/auth/keys`).
    OpenRouterPkce,
}

impl OAuthFlowKind {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Pkce => "PKCE (Authorization Code)",
            Self::DeviceCode => "Device Code (RFC 8628)",
            Self::OpenRouterPkce => "OpenRouter PKCE",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct OAuthProviderPreset {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub label: &'static str,
    pub flow: OAuthFlowKind,
    pub default_api_kind: ProviderKind,
    pub default_api_endpoint: &'static str,
    pub authorize_url: &'static str,
    pub token_url: &'static str,
    pub device_authorization_url: Option<&'static str>,
    pub default_scopes: &'static [&'static str],
    pub supports_client_secret: bool,
    pub description_ru: &'static str,
}

pub const OAUTH_PROVIDERS: &[OAuthProviderPreset] = &[
    OAuthProviderPreset {
        id: "openrouter",
        aliases: &["or"],
        label: "OpenRouter",
        flow: OAuthFlowKind::OpenRouterPkce,
        default_api_kind: ProviderKind::OpenAiCompat,
        default_api_endpoint: "https://openrouter.ai/api/v1",
        authorize_url: "https://openrouter.ai/auth",
        token_url: "https://openrouter.ai/api/v1/auth/keys",
        device_authorization_url: None,
        default_scopes: &[],
        supports_client_secret: false,
        description_ru: "Официальный OpenRouter PKCE без ручного client_id; синхронизирует OPENROUTER_API_KEY в .env",
    },
    OAuthProviderPreset {
        id: "google",
        aliases: &["gemini-oauth", "vertex-oauth", "gemini-native-oauth"],
        label: "Google OAuth (Gemini / Vertex)",
        flow: OAuthFlowKind::Pkce,
        default_api_kind: ProviderKind::GeminiApi,
        default_api_endpoint: "https://generativelanguage.googleapis.com",
        authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        device_authorization_url: Some("https://oauth2.googleapis.com/device/code"),
        default_scopes: &[
            "openid",
            "email",
            "https://www.googleapis.com/auth/cloud-platform",
        ],
        supports_client_secret: true,
        description_ru: "Google OAuth 2.0 (PKCE или Device Code) с пользовательским client_id для Gemini API / Vertex AI",
    },
    OAuthProviderPreset {
        id: "github",
        aliases: &["github-models", "gh-models"],
        label: "GitHub OAuth (Models)",
        flow: OAuthFlowKind::DeviceCode,
        default_api_kind: ProviderKind::OpenAiCompat,
        default_api_endpoint: "https://models.github.ai/inference",
        authorize_url: "https://github.com/login/oauth/authorize",
        token_url: "https://github.com/login/oauth/access_token",
        device_authorization_url: Some("https://github.com/login/device/code"),
        default_scopes: &["read:user"],
        supports_client_secret: false,
        description_ru: "GitHub OAuth Device Code (RFC 8628) с пользовательским client_id для GitHub Models",
    },
    OAuthProviderPreset {
        id: "huggingface",
        aliases: &["hf"],
        label: "Hugging Face OAuth",
        flow: OAuthFlowKind::Pkce,
        default_api_kind: ProviderKind::OpenAiCompat,
        default_api_endpoint: "https://router.huggingface.co/v1",
        authorize_url: "https://huggingface.co/oauth/authorize",
        token_url: "https://huggingface.co/oauth/token",
        device_authorization_url: None,
        default_scopes: &["openid", "profile", "inference-api"],
        supports_client_secret: false,
        description_ru: "Hugging Face OAuth PKCE с пользовательским client_id для Inference Router",
    },
];

pub fn find_oauth_provider(query: &str) -> Option<&'static OAuthProviderPreset> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    OAUTH_PROVIDERS.iter().find(|p| {
        p.id == q || p.aliases.iter().any(|a| *a == q) || p.label.to_ascii_lowercase() == q
    })
}

fn normalize_provider_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if let Some(preset) = find_oauth_provider(&trimmed) {
        return Ok(preset.id.to_string());
    }
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("Некорректный идентификатор OAuth-провайдера: «{raw}»");
    }
    Ok(trimmed)
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_loopback_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Проверяет OAuth/OIDC URL: запрещает учётные данные в URL, допускает HTTPS или loopback HTTP (для локальных тестов).
pub fn validate_oauth_url(raw: &str, label: &str) -> Result<Url> {
    let url = Url::parse(raw.trim()).with_context(|| format!("Некорректный {label} URL"))?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("Учётные данные в {label} URL запрещены");
    }
    if is_loopback_url(&url) {
        if !matches!(url.scheme(), "http" | "https") {
            bail!("Для loopback {label} URL ожидается http:// или https://");
        }
    } else if url.scheme() != "https" {
        bail!("Удалённый {label} URL разрешён только по HTTPS");
    }
    Ok(url)
}

/// Конфигурация OAuth-клиента (хранится в `<data_dir>/oauth-clients.json`, `0600`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthClientConfig {
    pub provider_id: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub authorize_url: String,
    pub token_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_authorization_url: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub api_kind: ProviderKind,
    pub api_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer_url: Option<String>,
    #[serde(default)]
    pub use_basic_auth: bool,
}

impl fmt::Debug for OAuthClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthClientConfig")
            .field("provider_id", &self.provider_id)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("authorize_url", &self.authorize_url)
            .field("token_url", &self.token_url)
            .field("device_authorization_url", &self.device_authorization_url)
            .field("scopes", &self.scopes)
            .field("api_kind", &self.api_kind)
            .field("api_endpoint", &self.api_endpoint)
            .field("issuer_url", &self.issuer_url)
            .field("use_basic_auth", &self.use_basic_auth)
            .finish()
    }
}

impl OAuthClientConfig {
    pub fn from_preset(
        preset: &OAuthProviderPreset,
        client_id: String,
        client_secret: Option<String>,
    ) -> Self {
        Self {
            provider_id: preset.id.to_string(),
            client_id,
            client_secret: client_secret.filter(|s| !s.trim().is_empty()),
            authorize_url: preset.authorize_url.to_string(),
            token_url: preset.token_url.to_string(),
            device_authorization_url: preset.device_authorization_url.map(str::to_string),
            scopes: preset
                .default_scopes
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            api_kind: preset.default_api_kind,
            api_endpoint: preset.default_api_endpoint.to_string(),
            issuer_url: None,
            use_basic_auth: false,
        }
    }

    pub fn is_openrouter_pkce(&self) -> bool {
        self.provider_id == "openrouter"
            || self.token_url.trim_end_matches('/').ends_with("/auth/keys")
    }

    fn same_binding(&self, other: &Self) -> bool {
        self.token_url == other.token_url
            && self.client_id.trim() == other.client_id.trim()
            && self.api_kind == other.api_kind
            && self.api_endpoint == other.api_endpoint
    }
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

/// Сохранённый OAuth-токен (хранится в `<data_dir>/oauth-tokens.json`, `0600`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOAuthToken {
    pub provider_id: String,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_epoch_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    pub api_kind: ProviderKind,
    pub api_endpoint: String,
    #[serde(default)]
    pub obtained_at_epoch_secs: u64,
}

impl fmt::Debug for StoredOAuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredOAuthToken")
            .field("provider_id", &self.provider_id)
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("expires_at_epoch_secs", &self.expires_at_epoch_secs)
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .field("api_kind", &self.api_kind)
            .field("api_endpoint", &self.api_endpoint)
            .field("obtained_at_epoch_secs", &self.obtained_at_epoch_secs)
            .finish()
    }
}

impl StoredOAuthToken {
    pub fn is_expired(&self, now_secs: u64, leeway_secs: u64) -> bool {
        self.expires_at_epoch_secs
            .is_some_and(|exp| now_secs.saturating_add(leeway_secs) >= exp)
    }

    pub fn access_secret(&self) -> Secret {
        Secret::new(self.access_token.clone())
    }
}

/// Безопасная сводка статуса OAuth-подключения (0 секретов).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthStatusSummary {
    pub provider_id: String,
    pub label: String,
    pub flow: OAuthFlowKind,
    pub configured_client: bool,
    pub connected: bool,
    pub has_refresh_token: bool,
    pub expires_at_epoch_secs: Option<u64>,
    pub expires_in_secs: Option<i64>,
    pub is_expired: bool,
    pub scope: Option<String>,
    pub api_kind: ProviderKind,
    pub api_endpoint: String,
    pub storage: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthDeviceChallenge {
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in_secs: u64,
    pub interval_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcDiscoveryMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_authorization_endpoint: Option<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
}

/// Активная PKCE-сессия с S256-челленджем и одноразовым CSRF `state`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthPkceSession {
    pub code_verifier: String,
    pub code_challenge: String,
    pub state: String,
    pub callback_url: String,
    pub auth_url: String,
}

fn generate_pkce_verifier() -> String {
    let mut entropy = [0u8; 48];
    entropy[0..16].copy_from_slice(Uuid::new_v4().as_bytes());
    entropy[16..32].copy_from_slice(Uuid::new_v4().as_bytes());
    entropy[32..48].copy_from_slice(Uuid::new_v4().as_bytes());
    base64url_no_pad(&entropy)
}

impl OAuthPkceSession {
    /// Создаёт стандартную OAuth 2.0 PKCE (`S256`) сессию с обязательным CSRF `state`.
    pub fn new(
        authorize_url: &str,
        client_id: &str,
        callback_port: u16,
        scopes: &[String],
        extra_params: &[(&str, &str)],
    ) -> Result<Self> {
        let mut url = validate_oauth_url(authorize_url, "authorize")?;
        if client_id.trim().is_empty() {
            bail!("Для OAuth PKCE требуется непустой client_id");
        }
        let code_verifier = generate_pkce_verifier();
        let code_challenge = pkce_s256_challenge(&code_verifier);
        let state = Uuid::new_v4().to_string();
        let callback_url = format!("http://127.0.0.1:{callback_port}/callback");
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("response_type", "code")
                .append_pair("client_id", client_id.trim())
                .append_pair("redirect_uri", &callback_url)
                .append_pair("code_challenge", &code_challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &state);
            let scope_joined = scopes
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !scope_joined.is_empty() {
                qp.append_pair("scope", &scope_joined);
            }
            for (k, v) in extra_params {
                if !k.trim().is_empty() && !v.trim().is_empty() {
                    qp.append_pair(k, v);
                }
            }
        }
        Ok(Self {
            code_verifier,
            code_challenge,
            state,
            callback_url,
            auth_url: url.to_string(),
        })
    }

    /// Создаёт сессию официального потока OpenRouter PKCE.
    pub fn new_openrouter(callback_port: u16, auth_base_url: Option<&str>) -> Result<Self> {
        let base = auth_base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("https://openrouter.ai/auth");
        let mut url = validate_oauth_url(base, "OpenRouter authorize")?;
        let code_verifier = generate_pkce_verifier();
        let code_challenge = pkce_s256_challenge(&code_verifier);
        let state = Uuid::new_v4().to_string();
        let callback_url = format!("http://127.0.0.1:{callback_port}/callback");
        url.query_pairs_mut()
            .append_pair("callback_url", &callback_url)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(Self {
            code_verifier,
            code_challenge,
            state,
            callback_url,
            auth_url: url.to_string(),
        })
    }
}

pub fn oauth_clients_path(data_dir: &Path) -> PathBuf {
    data_dir.join(OAUTH_CLIENTS_FILE)
}

pub fn oauth_tokens_path(data_dir: &Path) -> PathBuf {
    data_dir.join(OAUTH_TOKENS_FILE)
}

pub(crate) fn write_json_0600<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Некорректный путь хранения: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("Не удалось создать каталог {}", parent.display()))?;
    let serialized =
        serde_json::to_vec_pretty(value).context("Не удалось сериализовать данные OAuth")?;
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("oauth"),
        Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp_path)
        .with_context(|| format!("Не удалось создать временный файл {}", tmp_path.display()))?;
    if let Err(e) = file
        .set_permissions(fs::Permissions::from_mode(0o600))
        .and_then(|_| file.write_all(&serialized))
        .and_then(|_| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("Ошибка записи {}", tmp_path.display()));
    }
    drop(file);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("Не удалось сохранить {}", path.display()));
    }
    Ok(())
}

fn read_json_map<T: for<'de> Deserialize<'de>>(path: &Path) -> BTreeMap<String, T> {
    read_map_checked(path).unwrap_or_default()
}

// A damaged or unreadable store must not become an empty map on the next write.
fn read_map_checked<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<BTreeMap<String, T>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e).context("Не удалось открыть хранилище OAuth"),
    };
    if !file.metadata()?.is_file() {
        bail!("Ожидался обычный файл OAuth");
    }
    serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|_| anyhow::anyhow!("Повреждён файл OAuth, данные оставлены без изменений"))
}

fn oauth_lock_file(data_dir: &Path, name: &str) -> Result<File> {
    fs::create_dir_all(data_dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(data_dir.join(name))?;
    if !lock.metadata()?.is_file() {
        bail!("Некорректный файл блокировки OAuth");
    }
    Ok(lock)
}

// Only local read/modify/rename transactions hold this lock. In particular,
// disconnect must never wait for the HTTP exchange to finish.
fn lock_store(data_dir: &Path) -> Result<File> {
    let lock = oauth_lock_file(data_dir, ".oauth-state.lock")?;
    fs2::FileExt::lock_exclusive(&lock)?;
    Ok(lock)
}

// A separate lock per normalized provider spans its refresh request across
// CLI/TUI processes. Yield instead of blocking the single-threaded executor.
async fn lock_refresh(data_dir: &Path, id: &str) -> Result<File> {
    let lock = oauth_lock_file(data_dir, &format!(".oauth-refresh-{id}.lock"))?;
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            match fs2::FileExt::try_lock_exclusive(&lock) {
                Ok(()) => return Ok(lock),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    })
    .await
    .context("Истекло время ожидания обновления OAuth")?
}

pub fn save_oauth_client_config(data_dir: &Path, config: &OAuthClientConfig) -> Result<()> {
    let id = normalize_provider_id(&config.provider_id)?;
    validate_oauth_url(&config.authorize_url, "authorize")?;
    validate_oauth_url(&config.token_url, "token")?;
    if let Some(dev_url) = config
        .device_authorization_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        validate_oauth_url(dev_url, "device_authorization")?;
    }
    validate_oauth_url(&config.api_endpoint, "api_endpoint")?;
    if !config.is_openrouter_pkce() && config.client_id.trim().is_empty() {
        bail!("Для OAuth-клиента «{id}» требуется непустой client_id");
    }
    let path = oauth_clients_path(data_dir);
    let _lock = lock_store(data_dir)?;
    let mut map: BTreeMap<String, OAuthClientConfig> = read_map_checked(&path)?;
    let mut stored = config.clone();
    stored.provider_id = id.clone();
    stored.client_id = stored.client_id.trim().to_string();
    stored.client_secret = stored
        .client_secret
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // The CLI writes the client before starting authorization. Never rebind
    // an existing grant to another client, even if the new login fails.
    let tokens: BTreeMap<String, StoredOAuthToken> =
        read_map_checked(&oauth_tokens_path(data_dir))?;
    if let Some(token) = tokens.get(&id)
        && (!map.get(&id).is_some_and(|old| old.same_binding(&stored))
            || token.api_kind != stored.api_kind
            || token.api_endpoint != stored.api_endpoint)
    {
        bail!("Перед сменой OAuth-клиента отключите локальное подключение: kaic auth revoke {id}");
    }
    map.insert(id, stored);
    write_json_0600(&path, &map)
}

pub fn load_oauth_client_config(data_dir: &Path, provider_id: &str) -> Option<OAuthClientConfig> {
    let id = normalize_provider_id(provider_id).ok()?;
    let map: BTreeMap<String, OAuthClientConfig> = read_json_map(&oauth_clients_path(data_dir));
    map.get(&id).cloned()
}

pub fn list_oauth_client_configs(data_dir: &Path) -> Vec<OAuthClientConfig> {
    let map: BTreeMap<String, OAuthClientConfig> = read_json_map(&oauth_clients_path(data_dir));
    map.into_values().collect()
}

pub fn save_oauth_token(data_dir: &Path, token: &StoredOAuthToken) -> Result<()> {
    commit_token(data_dir, token, None, None)
}

fn commit_token(
    data_dir: &Path,
    token: &StoredOAuthToken,
    expected: Option<&StoredOAuthToken>,
    login_client: Option<&OAuthClientConfig>,
) -> Result<()> {
    let id = normalize_provider_id(&token.provider_id)?;
    if token.access_token.trim().is_empty() {
        bail!("Нельзя сохранить пустой OAuth access_token");
    }
    let path = oauth_tokens_path(data_dir);
    let _lock = lock_store(data_dir)?;
    if let Some(client) = login_client {
        let clients: BTreeMap<String, OAuthClientConfig> =
            read_map_checked(&oauth_clients_path(data_dir))?;
        if clients
            .get(&id)
            .is_some_and(|saved| !saved.same_binding(client))
        {
            bail!("OAuth-клиент изменился во время входа");
        }
    }
    let mut map: BTreeMap<String, StoredOAuthToken> = read_map_checked(&path)?;
    if expected.is_some() && map.get(&id) != expected {
        bail!("Подключение OAuth изменилось во время обновления");
    }
    let mut stored = token.clone();
    stored.provider_id = id.clone();
    map.insert(id, stored);
    write_json_0600(&path, &map)
}

pub fn load_oauth_token(data_dir: &Path, provider_id: &str) -> Option<StoredOAuthToken> {
    let id = normalize_provider_id(provider_id).ok()?;
    let map: BTreeMap<String, StoredOAuthToken> = read_json_map(&oauth_tokens_path(data_dir));
    map.get(&id).cloned()
}

pub fn list_oauth_tokens(data_dir: &Path) -> Vec<StoredOAuthToken> {
    let map: BTreeMap<String, StoredOAuthToken> = read_json_map(&oauth_tokens_path(data_dir));
    map.into_values().collect()
}

/// Удаляет локально сохранённый OAuth-токен (а для OpenRouter — также `OPENROUTER_API_KEY` из `.env`).
pub fn revoke_local_oauth_token(data_dir: &Path, provider_id: &str) -> Result<bool> {
    let id = normalize_provider_id(provider_id)?;
    let path = oauth_tokens_path(data_dir);
    let _lock = lock_store(data_dir)?;
    let mut map: BTreeMap<String, StoredOAuthToken> = read_map_checked(&path)?;
    let mut removed = map.remove(&id).is_some();
    if removed {
        write_json_0600(&path, &map)?;
    }
    if id == "openrouter" {
        let dotenv_removed = remove_dotenv_key(data_dir, "OPENROUTER_API_KEY")?;
        removed = removed || dotenv_removed;
    }
    Ok(removed)
}

fn oauth_http_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .context("Не удалось создать HTTP-клиент для OAuth")
}

/// Получает метаданные OIDC Discovery (`/.well-known/openid-configuration`).
pub async fn discover_oidc_endpoints(issuer_url: &str) -> Result<OidcDiscoveryMetadata> {
    let base = validate_oauth_url(issuer_url, "OIDC issuer")?;
    let trimmed = base.as_str().trim_end_matches('/');
    let discovery_url = if trimmed.ends_with("/.well-known/openid-configuration") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/.well-known/openid-configuration")
    };
    validate_oauth_url(&discovery_url, "OIDC discovery")?;
    let client = oauth_http_client(Duration::from_secs(10))?;
    let resp = client
        .get(&discovery_url)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Не удалось запросить документ OIDC Discovery")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("OIDC Discovery отклонил запрос (HTTP {status}).");
    }
    let body: Value = resp
        .json()
        .await
        .context("Некорректный JSON-ответ OIDC Discovery")?;
    let issuer = body["issuer"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string();
    let authorization_endpoint = body["authorization_endpoint"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("OIDC Discovery не содержит authorization_endpoint"))?
        .to_string();
    let token_endpoint = body["token_endpoint"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("OIDC Discovery не содержит token_endpoint"))?
        .to_string();
    let device_authorization_endpoint = body["device_authorization_endpoint"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    validate_oauth_url(&authorization_endpoint, "authorization_endpoint")?;
    validate_oauth_url(&token_endpoint, "token_endpoint")?;
    if let Some(ref dev) = device_authorization_endpoint {
        validate_oauth_url(dev, "device_authorization_endpoint")?;
    }
    let scopes_supported = body["scopes_supported"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(OidcDiscoveryMetadata {
        issuer,
        authorization_endpoint,
        token_endpoint,
        device_authorization_endpoint,
        scopes_supported,
    })
}

fn encode_form_body(pairs: &[(&str, &str)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

fn apply_client_auth(
    mut req: reqwest::RequestBuilder,
    config: &OAuthClientConfig,
    form_pairs: &mut Vec<(String, String)>,
) -> reqwest::RequestBuilder {
    if config.use_basic_auth
        && let Some(ref secret) = config.client_secret
        && !secret.is_empty()
    {
        let creds = format!("{}:{}", config.client_id, secret);
        let encoded = crate::attachments::base64_encode(creds.as_bytes());
        req = req.header("Authorization", format!("Basic {encoded}"));
    } else {
        if !config.client_id.is_empty() {
            form_pairs.push(("client_id".into(), config.client_id.clone()));
        }
        if let Some(ref secret) = config.client_secret
            && !secret.is_empty()
        {
            form_pairs.push(("client_secret".into(), secret.clone()));
        }
    }
    req
}

fn parse_token_response(
    provider_id: &str,
    api_kind: ProviderKind,
    api_endpoint: &str,
    body: &Value,
    existing_refresh: Option<&str>,
    existing_id_token: Option<&str>,
    existing_scope: Option<&str>,
) -> Result<StoredOAuthToken> {
    let access_token = body["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Ответ OAuth не содержит непустого access_token."))?
        .to_string();
    let refresh_token = body["refresh_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| existing_refresh.map(str::to_string));
    let token_type = body["token_type"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Bearer")
        .to_string();
    let scope = body["scope"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| existing_scope.map(str::to_string));
    let id_token = body["id_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| existing_id_token.map(str::to_string));
    let now = now_epoch_secs();
    let expires_at_epoch_secs = body["expires_in"]
        .as_u64()
        .or_else(|| {
            body["expires_in"]
                .as_str()
                .and_then(|s| s.trim().parse::<u64>().ok())
        })
        .map(|secs| now.saturating_add(secs));
    Ok(StoredOAuthToken {
        provider_id: provider_id.to_string(),
        access_token,
        refresh_token,
        token_type,
        scope,
        expires_at_epoch_secs,
        id_token,
        api_kind,
        api_endpoint: api_endpoint.to_string(),
        obtained_at_epoch_secs: now,
    })
}

fn sanitize_oauth_error_field(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' ' | '.'))
                .take(80)
                .collect::<String>()
        })
        .unwrap_or_else(|| "unknown_error".into())
}

fn open_system_browser(url: &str) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

/// Запускает OAuth 2.0 Authorization Code + PKCE (`S256`) (или OpenRouter PKCE)
/// через локальный loopback-сервер с обязательной проверкой CSRF `state` для стандартного OAuth.
pub async fn run_oauth_pkce_flow(
    data_dir: &Path,
    config: &OAuthClientConfig,
    open_browser: bool,
    timeout: Duration,
    cancel: &Cancel,
    on_url: impl FnOnce(&str),
) -> Result<StoredOAuthToken> {
    let provider_id = normalize_provider_id(&config.provider_id)?;
    let is_openrouter = config.is_openrouter_pkce();
    validate_oauth_url(&config.token_url, "token")?;
    validate_oauth_url(&config.api_endpoint, "api_endpoint")?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("Не удалось открыть локальный loopback-порт для OAuth callback")?;
    let port = listener.local_addr()?.port();
    let session = if is_openrouter {
        OAuthPkceSession::new_openrouter(port, Some(&config.authorize_url))?
    } else {
        let extra: &[(&str, &str)] = if provider_id == "google" {
            &[("access_type", "offline"), ("prompt", "consent")]
        } else {
            &[]
        };
        OAuthPkceSession::new(
            &config.authorize_url,
            &config.client_id,
            port,
            &config.scopes,
            extra,
        )?
    };
    on_url(&session.auth_url);
    if open_browser {
        open_system_browser(&session.auth_url);
    }

    let wait_callback = async {
        loop {
            let (mut stream, _) = listener
                .accept()
                .await
                .context("Ошибка приёма OAuth callback")?;
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let Some(first_line) = req.lines().next() else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "Bad request",
                )
                .await;
                continue;
            };
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("");
            if method != "GET" {
                write_http_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "text/plain; charset=utf-8",
                    "Method not allowed",
                )
                .await;
                continue;
            }
            let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "Invalid callback URL",
                )
                .await;
                continue;
            };
            if parsed.path() != "/callback" {
                write_http_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    "Not found",
                )
                .await;
                continue;
            }
            let params: BTreeMap<String, String> = parsed.query_pairs().into_owned().collect();

            if !is_openrouter {
                let got_state = params.get("state").map(String::as_str).unwrap_or("");
                if got_state != session.state {
                    write_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "text/plain; charset=utf-8",
                        "Invalid OAuth CSRF state parameter.",
                    )
                    .await;
                    bail!(
                        "OAuth callback отклонён: несоответствие CSRF state (возможная подмена запроса)."
                    );
                }
            }

            if let Some(err) = params.get("error") {
                let safe_err = sanitize_oauth_error_field(Some(err));
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "OAuth authorization was denied or failed.",
                )
                .await;
                bail!("OAuth авторизация отклонена провайдером ({safe_err}).");
            }

            let found_code = params
                .get("code")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if let Some(code) = found_code {
                let html = format!(
                    "<!doctype html><html lang=\"ru\"><head><meta charset=\"utf-8\"><title>KAIC · OAuth</title></head>\
                    <body style=\"font-family:sans-serif;background:#111110;color:#efeae2;display:flex;align-items:center;justify-content:center;height:100vh;margin:0\">\
                    <div style=\"max-width:440px;padding:24px;border:1px solid #3a3733;border-radius:10px;background:#191816\">\
                    <h2 style=\"margin:0 0 10px 0\">KAIC подключён ({provider_id})</h2>\
                    <p style=\"margin:0;opacity:.85\">Авторизация OAuth PKCE завершена. Эту вкладку можно закрыть.</p>\
                    </div></body></html>"
                );
                write_http_response(&mut stream, "200 OK", "text/html; charset=utf-8", &html).await;
                return Ok::<String, anyhow::Error>(code);
            }
            write_http_response(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                "OAuth callback did not contain a valid code parameter.",
            )
            .await;
            bail!("OAuth callback не содержал код авторизации `code`.");
        }
    };

    let code = tokio::select! {
        _ = cancel.cancelled() => bail!("OAuth PKCE авторизация отменена пользователем."),
        r = tokio::time::timeout(timeout, wait_callback) => r
            .map_err(|_| anyhow::anyhow!("Превышено время ожидания OAuth callback ({} с).", timeout.as_secs()))??,
    };

    let client = oauth_http_client(Duration::from_secs(20))?;
    let token = if is_openrouter {
        let resp = client
            .post(&config.token_url)
            .json(&serde_json::json!({
                "code": code,
                "code_verifier": session.code_verifier,
                "code_challenge_method": "S256",
            }))
            .send()
            .await
            .context("Не удалось отправить запрос обмена кода OpenRouter OAuth")?;
        let status = resp.status();
        if !status.is_success() {
            bail!("OpenRouter OAuth отклонил обмен кода (HTTP {status}).");
        }
        let body: Value = resp
            .json()
            .await
            .context("Некорректный JSON-ответ OpenRouter OAuth")?;
        let key = body["key"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Ответ OpenRouter OAuth не содержит поле `key`."))?;
        set_dotenv_key(data_dir, "OPENROUTER_API_KEY", key)?;
        StoredOAuthToken {
            provider_id: provider_id.clone(),
            access_token: key.to_string(),
            refresh_token: None,
            token_type: "Bearer".to_string(),
            scope: None,
            expires_at_epoch_secs: None,
            id_token: None,
            api_kind: config.api_kind,
            api_endpoint: config.api_endpoint.clone(),
            obtained_at_epoch_secs: now_epoch_secs(),
        }
    } else {
        let mut form_pairs = vec![
            ("grant_type".into(), "authorization_code".into()),
            ("code".into(), code),
            ("redirect_uri".into(), session.callback_url),
            ("code_verifier".into(), session.code_verifier),
        ];
        let req = apply_client_auth(client.post(&config.token_url), config, &mut form_pairs);
        let refs: Vec<(&str, &str)> = form_pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let resp = req
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(encode_form_body(&refs))
            .send()
            .await
            .context("Не удалось обменять код авторизации OAuth на токен")?;
        let status = resp.status();
        if !status.is_success() {
            let err_code = resp
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string));
            let safe_err = sanitize_oauth_error_field(err_code.as_deref());
            bail!("OAuth token endpoint отклонил обмен кода (HTTP {status}: {safe_err}).");
        }
        let body: Value = resp
            .json()
            .await
            .context("Некорректный JSON-ответ OAuth token endpoint")?;
        parse_token_response(
            &provider_id,
            config.api_kind,
            &config.api_endpoint,
            &body,
            None,
            None,
            None,
        )?
    };

    commit_token(data_dir, &token, None, Some(config))?;
    Ok(token)
}

/// Запускает RFC 8628 Device Authorization Grant (`authorization_pending`, `slow_down`, `Cancel`).
pub async fn run_oauth_device_flow(
    data_dir: &Path,
    config: &OAuthClientConfig,
    timeout: Duration,
    cancel: &Cancel,
    on_challenge: impl FnOnce(&OAuthDeviceChallenge),
) -> Result<StoredOAuthToken> {
    run_oauth_device_flow_with_bump(
        data_dir,
        config,
        timeout,
        RFC8628_SLOW_DOWN_BUMP,
        cancel,
        on_challenge,
    )
    .await
}

pub(crate) async fn run_oauth_device_flow_with_bump(
    data_dir: &Path,
    config: &OAuthClientConfig,
    timeout: Duration,
    slow_down_bump: Duration,
    cancel: &Cancel,
    on_challenge: impl FnOnce(&OAuthDeviceChallenge),
) -> Result<StoredOAuthToken> {
    let provider_id = normalize_provider_id(&config.provider_id)?;
    let device_url = config
        .device_authorization_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("Для провайдера «{provider_id}» не задан device_authorization_url.")
        })?;
    validate_oauth_url(device_url, "device_authorization")?;
    validate_oauth_url(&config.token_url, "token")?;
    validate_oauth_url(&config.api_endpoint, "api_endpoint")?;
    if config.client_id.trim().is_empty() {
        bail!("Для Device Code Flow «{provider_id}» требуется непустой client_id.");
    }

    let client = oauth_http_client(Duration::from_secs(20))?;
    let mut start_pairs = vec![("client_id".to_string(), config.client_id.trim().to_string())];
    let scope_joined = config
        .scopes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !scope_joined.is_empty() {
        start_pairs.push(("scope".to_string(), scope_joined));
    }
    let start_refs: Vec<(&str, &str)> = start_pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let start_resp = tokio::select! {
        _ = cancel.cancelled() => bail!("OAuth Device Code авторизация отменена пользователем."),
        r = client
            .post(device_url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(encode_form_body(&start_refs))
            .send() => r.context("Не удалось инициировать OAuth Device Code запрос")?,
    };
    let start_status = start_resp.status();
    if !start_status.is_success() {
        bail!("Device authorization endpoint отклонил запрос (HTTP {start_status}).");
    }
    let start_body: Value = start_resp
        .json()
        .await
        .context("Некорректный JSON-ответ device authorization endpoint")?;
    let device_code = start_body["device_code"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Ответ device_authorization не содержит device_code."))?
        .to_string();
    let user_code = start_body["user_code"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Ответ device_authorization не содержит user_code."))?
        .to_string();
    let verification_uri = start_body["verification_uri"]
        .as_str()
        .or_else(|| start_body["verification_url"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Ответ device_authorization не содержит verification_uri."))?
        .to_string();
    let verification_uri_complete = start_body["verification_uri_complete"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_in_secs = start_body["expires_in"].as_u64().unwrap_or(900).max(1);
    let raw_interval_secs = start_body["interval"].as_u64().unwrap_or(5);

    let challenge = OAuthDeviceChallenge {
        user_code,
        verification_uri,
        verification_uri_complete,
        expires_in_secs,
        interval_secs: raw_interval_secs,
    };
    on_challenge(&challenge);

    let mut poll_interval = if raw_interval_secs == 0 {
        Duration::from_millis(25)
    } else {
        Duration::from_secs(raw_interval_secs)
    };
    let effective_timeout = timeout.min(Duration::from_secs(expires_in_secs));
    let deadline = tokio::time::Instant::now() + effective_timeout;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => bail!("OAuth Device Code авторизация отменена пользователем."),
            _ = tokio::time::sleep(poll_interval) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "Превышено время ожидания OAuth Device Code ({} с).",
                effective_timeout.as_secs()
            );
        }

        let mut poll_pairs = vec![
            (
                "grant_type".into(),
                "urn:ietf:params:oauth:grant-type:device_code".into(),
            ),
            ("device_code".into(), device_code.clone()),
        ];
        let req = apply_client_auth(client.post(&config.token_url), config, &mut poll_pairs);
        let poll_refs: Vec<(&str, &str)> = poll_pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let resp = tokio::select! {
            _ = cancel.cancelled() => bail!("OAuth Device Code авторизация отменена пользователем."),
            r = req
                .header("Accept", "application/json")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(encode_form_body(&poll_refs))
                .send() => r.context("Ошибка опроса OAuth token endpoint")?,
        };
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .context("Некорректный JSON-ответ OAuth token endpoint при Device Flow")?;
        if let Some(err) = body["error"].as_str() {
            match err {
                "authorization_pending" => continue,
                "slow_down" => {
                    poll_interval += slow_down_bump;
                    continue;
                }
                "expired_token" => {
                    bail!("Срок действия кода устройства OAuth истёк (expired_token).");
                }
                "access_denied" => {
                    bail!("Пользователь отклонил авторизацию OAuth (access_denied).");
                }
                other => {
                    let safe_err = sanitize_oauth_error_field(Some(other));
                    bail!("OAuth Device Flow завершился ошибкой ({safe_err}).");
                }
            }
        }
        if !status.is_success() {
            bail!("OAuth token endpoint отклонил Device Flow (HTTP {status}).");
        }
        let token = parse_token_response(
            &provider_id,
            config.api_kind,
            &config.api_endpoint,
            &body,
            None,
            None,
            None,
        )?;
        commit_token(data_dir, &token, None, Some(config))?;
        return Ok(token);
    }
}

/// Обновляет OAuth-токен через `refresh_token` с поддержкой ротации токена.
pub async fn refresh_oauth_token(data_dir: &Path, provider_id: &str) -> Result<StoredOAuthToken> {
    let id = normalize_provider_id(provider_id)?;
    let existing = load_oauth_token(data_dir, &id)
        .ok_or_else(|| anyhow::anyhow!("OAuth-токен для «{id}» не найден."))?;
    refresh_observed(data_dir, id, existing).await
}

async fn refresh_observed(
    data_dir: &Path,
    id: String,
    existing: StoredOAuthToken,
) -> Result<StoredOAuthToken> {
    let _refresh = lock_refresh(data_dir, &id).await?;
    // A disconnect/reconnect may replace both files. Snapshot them together
    // so the old refresh token cannot be paired with the new token URL.
    let store = lock_store(data_dir)?;
    let current = load_oauth_token(data_dir, &id)
        .ok_or_else(|| anyhow::anyhow!("Подключение OAuth отключено"))?;
    if current != existing {
        // A concurrent refresh already consumed the old, possibly single-use token.
        if current.api_kind == existing.api_kind
            && current.api_endpoint == existing.api_endpoint
            && !current.is_expired(now_epoch_secs(), 0)
        {
            return Ok(current);
        }
        bail!("Подключение OAuth изменилось во время ожидания");
    }
    let refresh_token = existing
        .refresh_token
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "OAuth-токен для «{id}» не содержит refresh_token; выполните повторную авторизацию."
            )
        })?;
    let client_cfg = load_oauth_client_config(data_dir, &id)
        .ok_or_else(|| anyhow::anyhow!("Конфигурация OAuth-клиента для «{id}» не найдена."))?;
    drop(store);
    if existing.api_kind != client_cfg.api_kind || existing.api_endpoint != client_cfg.api_endpoint
    {
        bail!("Сохранённый токен OAuth не соответствует конфигурации клиента");
    }
    validate_oauth_url(&client_cfg.token_url, "token")?;

    let client = oauth_http_client(Duration::from_secs(20))?;
    let mut form_pairs = vec![
        ("grant_type".into(), "refresh_token".into()),
        ("refresh_token".into(), refresh_token.to_string()),
    ];
    let req = apply_client_auth(
        client.post(&client_cfg.token_url),
        &client_cfg,
        &mut form_pairs,
    );
    let refs: Vec<(&str, &str)> = form_pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let resp = req
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(encode_form_body(&refs))
        .send()
        .await
        .context("Не удалось отправить запрос обновления OAuth-токена")?;
    let status = resp.status();
    if !status.is_success() {
        let err_code = resp
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_string));
        let safe_err = sanitize_oauth_error_field(err_code.as_deref());
        bail!("OAuth refresh отклонён (HTTP {status}: {safe_err}).");
    }
    let body: Value = resp
        .json()
        .await
        .context("Некорректный JSON-ответ при обновлении OAuth-токена")?;
    let updated = parse_token_response(
        &id,
        existing.api_kind,
        &existing.api_endpoint,
        &body,
        existing.refresh_token.as_deref(),
        existing.id_token.as_deref(),
        existing.scope.as_deref(),
    )?;
    commit_token(data_dir, &updated, Some(&existing), None)?;
    Ok(updated)
}

/// Возвращает валидный OAuth-токен, при необходимости автоматически обновляя его через `refresh_token`.
pub async fn resolve_valid_oauth_token(
    data_dir: &Path,
    provider_id: &str,
    force_refresh: bool,
) -> Result<StoredOAuthToken> {
    let id = normalize_provider_id(provider_id)?;
    let token = load_oauth_token(data_dir, &id)
        .ok_or_else(|| anyhow::anyhow!("OAuth-токен для «{id}» не найден."))?;
    let now = now_epoch_secs();
    let needs_refresh = force_refresh || token.is_expired(now, DEFAULT_EXPIRY_LEEWAY_SECS);
    if needs_refresh && token.refresh_token.is_some() {
        return refresh_observed(data_dir, id, token).await;
    }
    if token.is_expired(now, 0) {
        bail!(
            "Срок действия OAuth-токена для «{id}» истёк, refresh_token отсутствует; повторите `kaic auth oauth {id}`."
        );
    }
    Ok(token)
}

/// Ищет сохранённый OAuth-токен, привязанный к точному `scheme://host[:port]` и совместимому `ProviderKind`.
pub fn find_oauth_provider_for_endpoint(
    provider: ProviderKind,
    endpoint: &str,
    data_dir: Option<&Path>,
) -> Option<String> {
    let dir = data_dir?;
    let target_origin = endpoint_origin(endpoint)?;
    let tokens = list_oauth_tokens(dir);
    for tok in tokens {
        let exact_match = tok.api_kind == provider
            && endpoint_origin(&tok.api_endpoint).as_ref() == Some(&target_origin);
        let google_vertex_match = tok.provider_id == "google"
            && provider == ProviderKind::OpenAiCompat
            && is_vertex_ai_endpoint(endpoint);
        if exact_match || google_vertex_match {
            return Some(tok.provider_id);
        }
    }
    None
}

/// Возвращает безопасный список статусов всех встроенных и пользовательских OAuth-провайдеров (0 секретов).
pub fn list_oauth_statuses(data_dir: &Path) -> Vec<OAuthStatusSummary> {
    let clients: BTreeMap<String, OAuthClientConfig> = read_json_map(&oauth_clients_path(data_dir));
    let tokens: BTreeMap<String, StoredOAuthToken> = read_json_map(&oauth_tokens_path(data_dir));
    let dotenv = read_dotenv(data_dir);
    let has_or_dotenv = dotenv
        .get("OPENROUTER_API_KEY")
        .is_some_and(|v| !v.trim().is_empty());
    let now = now_epoch_secs();

    let mut out = Vec::new();
    let mut seen = BTreeMap::new();

    for preset in OAUTH_PROVIDERS {
        seen.insert(preset.id.to_string(), true);
        let client = clients.get(preset.id);
        let token = tokens.get(preset.id);
        let (connected, has_refresh, exp, exp_in, expired, scope, storage) =
            if let Some(tok) = token {
                let exp_in = tok.expires_at_epoch_secs.map(|e| e as i64 - now as i64);
                (
                    true,
                    tok.refresh_token.is_some(),
                    tok.expires_at_epoch_secs,
                    exp_in,
                    tok.is_expired(now, 0),
                    tok.scope.clone(),
                    OAUTH_TOKENS_FILE.to_string(),
                )
            } else if preset.id == "openrouter" && has_or_dotenv {
                (
                    true,
                    false,
                    None,
                    None,
                    false,
                    None,
                    ".env (OPENROUTER_API_KEY)".to_string(),
                )
            } else {
                (
                    false,
                    false,
                    None,
                    None,
                    false,
                    None,
                    OAUTH_TOKENS_FILE.to_string(),
                )
            };
        out.push(OAuthStatusSummary {
            provider_id: preset.id.to_string(),
            label: preset.label.to_string(),
            flow: preset.flow,
            configured_client: preset.flow == OAuthFlowKind::OpenRouterPkce || client.is_some(),
            connected,
            has_refresh_token: has_refresh,
            expires_at_epoch_secs: exp,
            expires_in_secs: exp_in,
            is_expired: expired,
            scope,
            api_kind: client
                .map(|c| c.api_kind)
                .unwrap_or(preset.default_api_kind),
            api_endpoint: client
                .map(|c| c.api_endpoint.clone())
                .unwrap_or_else(|| preset.default_api_endpoint.to_string()),
            storage,
        });
    }

    let mut custom_ids: Vec<String> = clients
        .keys()
        .chain(tokens.keys())
        .filter(|id| !seen.contains_key(*id))
        .cloned()
        .collect();
    custom_ids.sort();
    custom_ids.dedup();
    for id in custom_ids {
        let client = clients.get(&id);
        let token = tokens.get(&id);
        let flow = if client.is_some_and(|c| c.device_authorization_url.is_some()) {
            OAuthFlowKind::DeviceCode
        } else {
            OAuthFlowKind::Pkce
        };
        let (connected, has_refresh, exp, exp_in, expired, scope) = if let Some(tok) = token {
            let exp_in = tok.expires_at_epoch_secs.map(|e| e as i64 - now as i64);
            (
                true,
                tok.refresh_token.is_some(),
                tok.expires_at_epoch_secs,
                exp_in,
                tok.is_expired(now, 0),
                tok.scope.clone(),
            )
        } else {
            (false, false, None, None, false, None)
        };
        let api_kind = token
            .map(|t| t.api_kind)
            .or_else(|| client.map(|c| c.api_kind))
            .unwrap_or(ProviderKind::OpenAiCompat);
        let api_endpoint = token
            .map(|t| t.api_endpoint.clone())
            .or_else(|| client.map(|c| c.api_endpoint.clone()))
            .unwrap_or_default();
        out.push(OAuthStatusSummary {
            provider_id: id.clone(),
            label: format!("Custom OAuth ({id})"),
            flow,
            configured_client: client.is_some(),
            connected,
            has_refresh_token: has_refresh,
            expires_at_epoch_secs: exp,
            expires_in_secs: exp_in,
            is_expired: expired,
            scope,
            api_kind,
            api_endpoint,
            storage: OAUTH_TOKENS_FILE.to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end;
        loop {
            let n = stream.read(&mut chunk).await.expect("read");
            if n == 0 {
                return String::from_utf8_lossy(&raw).into_owned();
            }
            raw.extend_from_slice(&chunk[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let head = String::from_utf8_lossy(&raw[..header_end]);
        let content_len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while raw.len() < header_end + content_len {
            let n = stream.read(&mut chunk).await.expect("read body");
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    #[test]
    fn oauth_secrets_are_redacted_in_debug_and_stored_0600() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = OAuthClientConfig {
            provider_id: "custom-app".into(),
            client_id: "cid-123".into(),
            client_secret: Some("super-secret-client".into()),
            authorize_url: "https://auth.example.com/authorize".into(),
            token_url: "https://auth.example.com/token".into(),
            device_authorization_url: None,
            scopes: vec!["openid".into()],
            api_kind: ProviderKind::OpenAiCompat,
            api_endpoint: "https://api.example.com/v1".into(),
            issuer_url: None,
            use_basic_auth: false,
        };
        let cfg_dbg = format!("{cfg:?}");
        assert!(!cfg_dbg.contains("super-secret-client"));
        assert!(cfg_dbg.contains("[REDACTED]"));

        save_oauth_client_config(dir.path(), &cfg).unwrap();
        let tok = StoredOAuthToken {
            provider_id: "custom-app".into(),
            access_token: "tok-access-secret".into(),
            refresh_token: Some("tok-refresh-secret".into()),
            token_type: "Bearer".into(),
            scope: Some("openid".into()),
            expires_at_epoch_secs: Some(now_epoch_secs() + 3600),
            id_token: Some("tok-id-secret".into()),
            api_kind: ProviderKind::OpenAiCompat,
            api_endpoint: "https://api.example.com/v1".into(),
            obtained_at_epoch_secs: now_epoch_secs(),
        };
        let tok_dbg = format!("{tok:?}");
        assert!(!tok_dbg.contains("tok-access-secret"));
        assert!(!tok_dbg.contains("tok-refresh-secret"));
        assert!(!tok_dbg.contains("tok-id-secret"));
        assert!(tok_dbg.contains("[REDACTED]"));

        save_oauth_token(dir.path(), &tok).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let cmode = fs::metadata(oauth_clients_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let tmode = fs::metadata(oauth_tokens_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(cmode, 0o600);
            assert_eq!(tmode, 0o600);
        }

        let statuses = list_oauth_statuses(dir.path());
        let st = statuses
            .iter()
            .find(|s| s.provider_id == "custom-app")
            .expect("custom status");
        assert!(st.configured_client);
        assert!(st.connected);
        assert!(st.has_refresh_token);
        let st_json = serde_json::to_string(st).unwrap();
        assert!(!st_json.contains("tok-access-secret"));
        assert!(!st_json.contains("tok-refresh-secret"));

        assert_eq!(
            find_oauth_provider_for_endpoint(
                ProviderKind::OpenAiCompat,
                "https://api.example.com/v1/chat/completions",
                Some(dir.path())
            )
            .as_deref(),
            Some("custom-app")
        );
        assert!(
            find_oauth_provider_for_endpoint(
                ProviderKind::OpenAiCompat,
                "https://evil.example.com/v1",
                Some(dir.path())
            )
            .is_none()
        );
        assert!(revoke_local_oauth_token(dir.path(), "custom-app").unwrap());
        assert!(load_oauth_token(dir.path(), "custom-app").is_none());
    }

    #[tokio::test]
    async fn pkce_flow_validates_state_rejects_mismatch_and_exchanges_code() {
        let dir = tempfile::tempdir().unwrap();
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(None::<String>));
        let captured_srv = captured.clone();

        let server = tokio::spawn(async move {
            let (mut stream, _) = mock_listener.accept().await.unwrap();
            let raw = read_http_request(&mut stream).await;
            let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
            *captured_srv.lock().unwrap() = Some(body);
            let resp = r#"{"access_token":"at-pkce-1","refresh_token":"rt-pkce-1","token_type":"Bearer","expires_in":3600,"scope":"openid profile"}"#;
            write_http_response(&mut stream, "200 OK", "application/json", resp).await;
        });

        let cfg = OAuthClientConfig {
            provider_id: "test-pkce".into(),
            client_id: "my-client-id".into(),
            client_secret: None,
            authorize_url: format!("http://127.0.0.1:{mock_port}/authorize"),
            token_url: format!("http://127.0.0.1:{mock_port}/token"),
            device_authorization_url: None,
            scopes: vec!["openid".into(), "profile".into()],
            api_kind: ProviderKind::OpenAiCompat,
            api_endpoint: format!("http://127.0.0.1:{mock_port}/v1"),
            issuer_url: None,
            use_basic_auth: false,
        };
        save_oauth_client_config(dir.path(), &cfg).unwrap();

        // 1) Неверный CSRF state должен быть отклонён с HTTP 400
        let (bad_url_tx, bad_url_rx) = tokio::sync::oneshot::channel::<String>();
        let bad_browser = tokio::spawn(async move {
            let auth_url = bad_url_rx.await.unwrap();
            let parsed = Url::parse(&auth_url).unwrap();
            let redirect_uri = parsed
                .query_pairs()
                .find(|(k, _)| k == "redirect_uri")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let r = client
                .get(format!("{redirect_uri}?code=abc&state=WRONG"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
        });
        let err = run_oauth_pkce_flow(
            dir.path(),
            &cfg,
            false,
            Duration::from_secs(5),
            &Cancel::default(),
            |url| {
                let _ = bad_url_tx.send(url.to_string());
            },
        )
        .await
        .expect_err("mismatch state must fail");
        assert!(err.to_string().contains("CSRF state"));
        bad_browser.await.unwrap();

        // 2) Корректный state + code -> обмен на токен
        let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
        let browser = tokio::spawn(async move {
            let auth_url = url_rx.await.unwrap();
            let parsed = Url::parse(&auth_url).unwrap();
            let params: BTreeMap<_, _> = parsed.query_pairs().into_owned().collect();
            let redirect_uri = params.get("redirect_uri").unwrap();
            let state = params.get("state").unwrap();
            let challenge = params.get("code_challenge").unwrap().clone();
            assert_eq!(
                params.get("code_challenge_method").map(String::as_str),
                Some("S256")
            );
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let r = client
                .get(format!("{redirect_uri}?code=good-code-7&state={state}"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::OK);
            challenge
        });
        let tok = run_oauth_pkce_flow(
            dir.path(),
            &cfg,
            false,
            Duration::from_secs(5),
            &Cancel::default(),
            |url| {
                let _ = url_tx.send(url.to_string());
            },
        )
        .await
        .unwrap();
        let expected_challenge = browser.await.unwrap();
        server.await.unwrap();

        let form_str = captured.lock().unwrap().clone().unwrap();
        let form: BTreeMap<_, _> = url::form_urlencoded::parse(form_str.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert_eq!(form.get("code").map(String::as_str), Some("good-code-7"));
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some("my-client-id")
        );
        let verifier = form.get("code_verifier").unwrap();
        assert_eq!(pkce_s256_challenge(verifier), expected_challenge);
        assert_eq!(tok.access_token, "at-pkce-1");
        assert_eq!(tok.refresh_token.as_deref(), Some("rt-pkce-1"));
    }

    #[tokio::test]
    async fn device_code_flow_handles_pending_slow_down_token_denied_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let poll_times = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let poll_times_srv = poll_times.clone();

        let server = tokio::spawn(async move {
            // 1) /device
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let req = read_http_request(&mut s).await;
            assert!(req.starts_with("POST /device HTTP/1.1"));
            let dev_resp = format!(
                r#"{{"device_code":"dev-1","user_code":"ABCD-EFGH","verification_uri":"http://127.0.0.1:{mock_port}/verify","expires_in":60,"interval":0}}"#
            );
            write_http_response(&mut s, "200 OK", "application/json", &dev_resp).await;
            // 2) poll 1: authorization_pending
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            poll_times_srv.lock().unwrap().push(Instant::now());
            write_http_response(
                &mut s,
                "400 Bad Request",
                "application/json",
                r#"{"error":"authorization_pending"}"#,
            )
            .await;
            // 3) poll 2: slow_down
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            poll_times_srv.lock().unwrap().push(Instant::now());
            write_http_response(
                &mut s,
                "400 Bad Request",
                "application/json",
                r#"{"error":"slow_down"}"#,
            )
            .await;
            // 4) poll 3: token granted
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            poll_times_srv.lock().unwrap().push(Instant::now());
            write_http_response(
                &mut s,
                "200 OK",
                "application/json",
                r#"{"access_token":"at-dev-1","refresh_token":"rt-dev-1","expires_in":1800}"#,
            )
            .await;
            // 5) second flow: access_denied
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            let dev_resp2 = format!(
                r#"{{"device_code":"dev-2","user_code":"1111-2222","verification_uri":"http://127.0.0.1:{mock_port}/verify","expires_in":60,"interval":0}}"#
            );
            write_http_response(&mut s, "200 OK", "application/json", &dev_resp2).await;
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            write_http_response(
                &mut s,
                "400 Bad Request",
                "application/json",
                r#"{"error":"access_denied"}"#,
            )
            .await;
            // 6) third flow: cancelled while polling
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let _ = read_http_request(&mut s).await;
            let dev_resp3 = format!(
                r#"{{"device_code":"dev-3","user_code":"3333-4444","verification_uri":"http://127.0.0.1:{mock_port}/verify","expires_in":60,"interval":5}}"#
            );
            write_http_response(&mut s, "200 OK", "application/json", &dev_resp3).await;
        });

        let cfg = OAuthClientConfig {
            provider_id: "github".into(),
            client_id: "gh-client-1".into(),
            client_secret: None,
            authorize_url: format!("http://127.0.0.1:{mock_port}/authorize"),
            token_url: format!("http://127.0.0.1:{mock_port}/token"),
            device_authorization_url: Some(format!("http://127.0.0.1:{mock_port}/device")),
            scopes: vec!["read:user".into()],
            api_kind: ProviderKind::OpenAiCompat,
            api_endpoint: format!("http://127.0.0.1:{mock_port}/inference"),
            issuer_url: None,
            use_basic_auth: false,
        };
        let mut seen_code = String::new();
        let tok = run_oauth_device_flow_with_bump(
            dir.path(),
            &cfg,
            Duration::from_secs(5),
            Duration::from_millis(180),
            &Cancel::default(),
            |ch| seen_code = ch.user_code.clone(),
        )
        .await
        .unwrap();
        assert_eq!(seen_code, "ABCD-EFGH");
        assert_eq!(tok.access_token, "at-dev-1");
        let times = poll_times.lock().unwrap().clone();
        assert_eq!(times.len(), 3);
        assert!(
            times[2].duration_since(times[1]) >= Duration::from_millis(150),
            "slow_down должен увеличить интервал опроса"
        );

        let denied = run_oauth_device_flow_with_bump(
            dir.path(),
            &cfg,
            Duration::from_secs(5),
            Duration::from_millis(50),
            &Cancel::default(),
            |_| {},
        )
        .await
        .expect_err("access_denied must fail");
        assert!(denied.to_string().contains("access_denied"));

        let cancel = Cancel::default();
        let cancel_bg = cancel.clone();
        let cancelled = run_oauth_device_flow_with_bump(
            dir.path(),
            &cfg,
            Duration::from_secs(10),
            Duration::from_millis(50),
            &cancel,
            move |_| cancel_bg.cancel(),
        )
        .await
        .expect_err("cancel must stop device flow");
        assert!(cancelled.to_string().contains("отменена"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn refresh_rotates_token_and_oidc_discovery_parses_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            // 1) OIDC discovery
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let req = read_http_request(&mut s).await;
            assert!(req.starts_with("GET /.well-known/openid-configuration HTTP/1.1"));
            let meta = format!(
                r#"{{"issuer":"http://127.0.0.1:{mock_port}","authorization_endpoint":"http://127.0.0.1:{mock_port}/auth","token_endpoint":"http://127.0.0.1:{mock_port}/token","device_authorization_endpoint":"http://127.0.0.1:{mock_port}/dev","scopes_supported":["openid","offline_access"]}}"#
            );
            write_http_response(&mut s, "200 OK", "application/json", &meta).await;
            // 2) refresh token rotation
            let (mut s, _) = mock_listener.accept().await.unwrap();
            let req = read_http_request(&mut s).await;
            assert!(req.starts_with("POST /token HTTP/1.1"));
            let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
            assert!(body.contains("grant_type=refresh_token"));
            assert!(body.contains("refresh_token=rt-old"));
            write_http_response(
                &mut s,
                "200 OK",
                "application/json",
                r#"{"access_token":"at-new","refresh_token":"rt-rotated","expires_in":3600}"#,
            )
            .await;
        });

        let disc = discover_oidc_endpoints(&format!("http://127.0.0.1:{mock_port}"))
            .await
            .unwrap();
        assert_eq!(
            disc.authorization_endpoint,
            format!("http://127.0.0.1:{mock_port}/auth")
        );
        assert_eq!(
            disc.device_authorization_endpoint.as_deref(),
            Some(format!("http://127.0.0.1:{mock_port}/dev").as_str())
        );

        let cfg = OAuthClientConfig {
            provider_id: "oidc-test".into(),
            client_id: "cid".into(),
            client_secret: None,
            authorize_url: disc.authorization_endpoint,
            token_url: disc.token_endpoint,
            device_authorization_url: disc.device_authorization_endpoint,
            scopes: disc.scopes_supported,
            api_kind: ProviderKind::OpenAiCompat,
            api_endpoint: format!("http://127.0.0.1:{mock_port}/v1"),
            issuer_url: Some(disc.issuer),
            use_basic_auth: false,
        };
        save_oauth_client_config(dir.path(), &cfg).unwrap();
        save_oauth_token(
            dir.path(),
            &StoredOAuthToken {
                provider_id: "oidc-test".into(),
                access_token: "at-expired".into(),
                refresh_token: Some("rt-old".into()),
                token_type: "Bearer".into(),
                scope: Some("openid".into()),
                expires_at_epoch_secs: Some(now_epoch_secs().saturating_sub(10)),
                id_token: None,
                api_kind: ProviderKind::OpenAiCompat,
                api_endpoint: format!("http://127.0.0.1:{mock_port}/v1"),
                obtained_at_epoch_secs: now_epoch_secs().saturating_sub(100),
            },
        )
        .unwrap();

        let mut replacement = cfg.clone();
        replacement.token_url = format!("http://127.0.0.1:{mock_port}/different");
        assert!(save_oauth_client_config(dir.path(), &replacement).is_err());
        // The server accepts exactly one refresh at the ORIGINAL /token URL.
        // Both callers must observe
        // the rotated token, including the concurrent forced refresh.
        let (automatic, forced) = tokio::join!(
            resolve_valid_oauth_token(dir.path(), "oidc-test", false),
            refresh_oauth_token(dir.path(), "oidc-test"),
        );
        let refreshed = automatic.unwrap();
        assert_eq!(forced.unwrap(), refreshed);
        assert_eq!(refreshed.access_token, "at-new");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("rt-rotated"));
        assert_eq!(refreshed.scope.as_deref(), Some("openid"));
        let persisted = load_oauth_token(dir.path(), "oidc-test").unwrap();
        assert_eq!(persisted.refresh_token.as_deref(), Some("rt-rotated"));
        server.await.unwrap();
    }

    #[test]
    fn oauth_client_binding_is_pinned_until_local_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let client = OAuthClientConfig::from_preset(
            find_oauth_provider("google").unwrap(),
            "client".into(),
            None,
        );
        let token = parse_token_response(
            "google",
            client.api_kind,
            &client.api_endpoint,
            &serde_json::json!({"access_token":"access","refresh_token":"keep-secret"}),
            None,
            None,
            None,
        )
        .unwrap();
        save_oauth_client_config(path, &client).unwrap();
        save_oauth_token(path, &token).unwrap();
        save_oauth_client_config(path, &client).unwrap();
        let mut other = client.clone();
        other.token_url = "https://other.invalid/token".into();
        for attempt in [
            other.clone(),
            OAuthClientConfig {
                client_id: "different".into(),
                ..client.clone()
            },
            OAuthClientConfig {
                api_kind: ProviderKind::OpenAiCompat,
                ..client.clone()
            },
            OAuthClientConfig {
                api_endpoint: "https://other.invalid".into(),
                ..client.clone()
            },
        ] {
            let err = save_oauth_client_config(path, &attempt)
                .unwrap_err()
                .to_string();
            assert!(err.contains("kaic auth revoke google"));
            assert!(!err.contains("keep-secret"));
            assert_eq!(
                load_oauth_client_config(path, "google").as_ref(),
                Some(&client)
            );
            assert_eq!(load_oauth_token(path, "google").as_ref(), Some(&token));
        }
        assert!(revoke_local_oauth_token(path, "google").unwrap());
        save_oauth_client_config(path, &other).unwrap();
        // An older login completed after the new client was registered.
        assert!(commit_token(path, &token, None, Some(&client)).is_err());
        assert!(load_oauth_token(path, "google").is_none());
    }

    #[tokio::test]
    async fn disconnect_or_reconnect_wins_over_pending_refresh() {
        for reconnect in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let mut cfg = OAuthClientConfig::from_preset(
                find_oauth_provider("google").unwrap(),
                "client".into(),
                None,
            );
            cfg.token_url = format!("{url}/token");
            cfg.api_endpoint = format!("{url}/v1");
            save_oauth_client_config(dir.path(), &cfg).unwrap();
            let mut token = parse_token_response(
                "google",
                cfg.api_kind,
                &cfg.api_endpoint,
                &serde_json::json!({"access_token":"initial","refresh_token":"old"}),
                None,
                None,
                None,
            )
            .unwrap();
            save_oauth_token(dir.path(), &token).unwrap();
            let server = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert!(
                    read_http_request(&mut stream)
                        .await
                        .contains("refresh_token=old")
                );
                assert!(revoke_local_oauth_token(dir.path(), "google").unwrap());
                if reconnect {
                    token.access_token = "new-login".into();
                    token.refresh_token = Some("new-refresh".into());
                    save_oauth_token(dir.path(), &token).unwrap();
                }
                write_http_response(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    r#"{"access_token":"stale","refresh_token":"rotated"}"#,
                )
                .await;
            };
            let (response, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(refresh_oauth_token(dir.path(), "google"), server)
            })
            .await
            .expect("refresh must not block disconnect");
            assert!(response.is_err());
            assert_eq!(
                load_oauth_token(dir.path(), "google"),
                reconnect.then_some(token)
            );
        }
    }

    #[test]
    fn token_mutations_do_not_replace_unreadable_or_symlinked_stores() {
        let dir = tempfile::tempdir().unwrap();
        let path = oauth_tokens_path(dir.path());
        fs::write(&path, "broken").unwrap();
        assert!(revoke_local_oauth_token(dir.path(), "google").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "broken");
        let other = dir.path().join("other");
        fs::rename(&path, &other).unwrap();
        fs::write(&other, "{}").unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(revoke_local_oauth_token(dir.path(), "google").is_err());
        assert!(path.is_symlink());
    }
}
