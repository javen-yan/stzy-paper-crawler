use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Duration, Local};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::crypto::CredentialVault;
use crate::error::{AppError, AppResult};
use crate::models::{
    ensure_directory, expand_tilde, now_iso_seconds, AccountCredential, AppSettings, CrawlCombo,
    ResourceRecord, ResourceStatus,
};

pub const TASK_RESUMABLE: &[&str] = &[
    "paused",
    "partial_completed",
    "failed",
    "auth_expired",
    "interrupted",
    "cancelled",
];

const PUBLIC_SETTING_KEYS: &[&str] = &[
    "output_dir",
    "max_active_tasks",
    "max_download_workers",
    "max_convert_workers",
    "max_export_workers",
    "preview_max_pages",
    "preview_max_pixels",
    "preview_timeout_seconds",
    "proxy_mode",
    "proxy_provider",
    "proxy_pool",
    "proxy_api_url",
    "proxy_max_failures",
    "proxy_cooldown_seconds",
    "proxy_min_ttl_seconds",
    "shenlong_whitelist_key",
    "shenlong_whitelist_sign",
    "study_phase_code",
    "subject_code",
    "subject_name",
    "file_type",
    "max_pages_per_combo",
    "list_delay_seconds",
    "image_delay_seconds",
    "list_max_retries",
    "combo_failure_limit",
    "concurrency",
    "max_retries",
    "connect_timeout",
    "read_timeout",
    "word_font_policy",
    "word_font_auto_install",
    "word_font_dir",
    "soffice_path",
];

const SECRET_SETTING_KEYS: &[&str] = &[
    "proxy_pool",
    "proxy_api_url",
    "shenlong_whitelist_key",
    "shenlong_whitelist_sign",
];

#[derive(Clone)]
pub struct SqliteStore {
    db_path: PathBuf,
    vault: CredentialVault,
    account_state: Arc<Mutex<AccountPoolState>>,
}

struct AccountPoolState {
    next_index: usize,
    auth_locks: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
}

impl SqliteStore {
    pub fn open(data_dir: &Path) -> AppResult<Self> {
        ensure_directory(data_dir)?;
        let db_path = data_dir.join("stzy-desktop.db");
        let vault_path = CredentialVault::default_key_path(data_dir);
        let vault = CredentialVault::load_or_create(&vault_path)?;
        let store = Self {
            db_path,
            vault,
            account_state: Arc::new(Mutex::new(AccountPoolState {
                next_index: 0,
                auth_locks: HashMap::new(),
            })),
        };
        store.init_schema()?;
        Ok(store)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn connect(&self) -> AppResult<Connection> {
        let conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(conn)
    }

    fn init_schema(&self) -> AppResult<()> {
        let conn = self.connect()?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS app_kv (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS accounts (
                name TEXT PRIMARY KEY,
                cookie TEXT NOT NULL DEFAULT '',
                access_token TEXT NOT NULL DEFAULT '',
                refresh_token TEXT NOT NULL DEFAULT '',
                token_expires_at INTEGER,
                auth_state TEXT NOT NULL DEFAULT 'unknown',
                auth_generation INTEGER NOT NULL DEFAULT 0,
                last_refreshed_at TEXT NOT NULL DEFAULT '',
                consecutive_auth_failures INTEGER NOT NULL DEFAULT 0,
                relogin_cooldown_until TEXT NOT NULL DEFAULT '',
                user_uid TEXT NOT NULL DEFAULT '',
                user_agent TEXT NOT NULL DEFAULT '',
                request_headers_json TEXT NOT NULL DEFAULT '',
                import_method TEXT NOT NULL DEFAULT '',
                login_phone TEXT NOT NULL DEFAULT '',
                login_password TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1,
                user_type INTEGER,
                rank INTEGER,
                last_price REAL,
                surplus_num INTEGER,
                fail_count INTEGER NOT NULL DEFAULT 0,
                last_error TEXT NOT NULL DEFAULT '',
                cooldown_until TEXT NOT NULL DEFAULT '',
                last_checked_at TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS domain_tasks (
                id TEXT PRIMARY KEY,
                mode TEXT NOT NULL,
                status TEXT NOT NULL,
                archived INTEGER NOT NULL DEFAULT 0,
                idempotency_key TEXT,
                title TEXT NOT NULL DEFAULT '',
                spec_json TEXT NOT NULL DEFAULT '{}',
                stats_json TEXT NOT NULL DEFAULT '{}',
                output_dir TEXT NOT NULL DEFAULT '',
                active_proxy TEXT NOT NULL DEFAULT '',
                error TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                started_at TEXT,
                ended_at TEXT,
                updated_at TEXT NOT NULL
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_domain_tasks_idempotency
                ON domain_tasks(idempotency_key) WHERE idempotency_key IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_domain_tasks_status
                ON domain_tasks(status, archived);

            CREATE TABLE IF NOT EXISTS domain_task_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id TEXT NOT NULL,
                level TEXT NOT NULL DEFAULT 'info',
                message TEXT NOT NULL,
                created_at TEXT NOT NULL,
                FOREIGN KEY(task_id) REFERENCES domain_tasks(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_domain_task_logs_task_id
                ON domain_task_logs(task_id, id);

            CREATE TABLE IF NOT EXISTS domain_task_resources (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_id TEXT NOT NULL,
                resource_id TEXT NOT NULL,
                resource_name TEXT NOT NULL,
                subject TEXT NOT NULL DEFAULT '',
                year TEXT NOT NULL DEFAULT '',
                scene TEXT NOT NULL DEFAULT '',
                rank TEXT NOT NULL DEFAULT '',
                province TEXT NOT NULL DEFAULT '',
                grade TEXT NOT NULL DEFAULT '',
                term TEXT NOT NULL DEFAULT '',
                price REAL NOT NULL DEFAULT 0,
                page_count INTEGER NOT NULL DEFAULT 0,
                image_count INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                error TEXT NOT NULL DEFAULT '',
                local_dir TEXT NOT NULL DEFAULT '',
                raw_json TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(task_id, resource_id),
                FOREIGN KEY(task_id) REFERENCES domain_tasks(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_domain_resources_task_id
                ON domain_task_resources(task_id, id);

            CREATE TABLE IF NOT EXISTS domain_artifacts (
                id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL,
                resource_id TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL,
                path TEXT NOT NULL,
                display_name TEXT NOT NULL,
                media_type TEXT NOT NULL DEFAULT '',
                size_bytes INTEGER NOT NULL DEFAULT 0,
                page_index INTEGER,
                created_at TEXT NOT NULL,
                UNIQUE(task_id, path),
                FOREIGN KEY(task_id) REFERENCES domain_tasks(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_domain_artifacts_task_resource
                ON domain_artifacts(task_id, resource_id, kind);

            CREATE TABLE IF NOT EXISTS combo_states (
                task_id TEXT NOT NULL,
                combo_key TEXT NOT NULL,
                completed_at TEXT NOT NULL,
                PRIMARY KEY(task_id, combo_key),
                FOREIGN KEY(task_id) REFERENCES domain_tasks(id) ON DELETE CASCADE
            );
            "#,
        )?;
        Self::migrate_accounts_table(&conn)?;
        Ok(())
    }

    fn migrate_accounts_table(conn: &Connection) -> AppResult<()> {
        let mut stmt = conn.prepare("PRAGMA table_info(accounts)")?;
        let existing: HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        let additions: &[(&str, &str)] = &[
            ("refresh_token", "TEXT NOT NULL DEFAULT ''"),
            ("token_expires_at", "INTEGER"),
            ("auth_state", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("auth_generation", "INTEGER NOT NULL DEFAULT 0"),
            ("last_refreshed_at", "TEXT NOT NULL DEFAULT ''"),
            ("consecutive_auth_failures", "INTEGER NOT NULL DEFAULT 0"),
            ("relogin_cooldown_until", "TEXT NOT NULL DEFAULT ''"),
            ("user_uid", "TEXT NOT NULL DEFAULT ''"),
        ];
        for &(col, def) in additions {
            if !existing.contains(col) {
                conn.execute(&format!("ALTER TABLE accounts ADD COLUMN {col} {def}"), [])?;
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Key-Value Settings & Catalog Cache
    // -------------------------------------------------------------------------

    pub fn get_kv(&self, key: &str) -> AppResult<Option<Value>> {
        let conn = self.connect()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM app_kv WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn set_kv(&self, key: &str, value: &Value) -> AppResult<()> {
        let conn = self.connect()?;
        let encoded = serde_json::to_string(value)?;
        let now = now_iso_seconds();
        conn.execute(
            r#"
            INSERT INTO app_kv (key, value_json, updated_at)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at
            "#,
            params![key, encoded, now],
        )?;
        Ok(())
    }

    pub fn effective_settings(&self, base: &AppSettings) -> AppResult<AppSettings> {
        let mut merged = serde_json::to_value(base)?;
        if let Some(Value::Object(persisted)) = self.get_kv("app_settings")? {
            if let Value::Object(ref mut target) = merged {
                for (k, v) in persisted {
                    if !PUBLIC_SETTING_KEYS.contains(&k.as_str()) {
                        continue;
                    }
                    if SECRET_SETTING_KEYS.contains(&k.as_str()) {
                        if let Some(s) = v.as_str() {
                            match self.vault.decrypt(s) {
                                Ok(decrypted) => {
                                    target.insert(k, Value::String(decrypted));
                                }
                                Err(err) => {
                                    tracing::warn!("解密配置项 {k} 失败，已回退为空：{err}");
                                    target.insert(k, Value::String(String::new()));
                                }
                            }
                            continue;
                        }
                    }
                    target.insert(k, v);
                }
            }
        }
        let mut settings: AppSettings = serde_json::from_value(merged)?;
        settings.output_dir = expand_tilde(&settings.output_dir.to_string_lossy());
        Ok(settings)
    }

    pub fn get_public_settings(&self, base: &AppSettings) -> AppResult<Value> {
        let effective = self.effective_settings(base)?;
        let full = serde_json::to_value(&effective)?;
        let mut out = serde_json::Map::new();
        if let Value::Object(map) = full {
            for &key in PUBLIC_SETTING_KEYS {
                if let Some(mut val) = map.get(key).cloned() {
                    if SECRET_SETTING_KEYS.contains(&key) {
                        let raw_str = val.as_str().unwrap_or("");
                        let non_empty = !raw_str.trim().is_empty();
                        out.insert(format!("has_{key}"), Value::Bool(non_empty));
                        if key == "proxy_pool" {
                            let line_count = raw_str
                                .lines()
                                .filter(|line| !line.trim().is_empty())
                                .count();
                            out.insert("proxy_pool_count".to_string(), json!(line_count));
                        }
                        if non_empty {
                            val = Value::String(mask_secret_setting(key, raw_str));
                        }
                    }
                    out.insert(key.to_string(), val);
                }
            }
        }
        Ok(Value::Object(out))
    }

    pub fn update_settings(&self, base: &AppSettings, payload: &Value) -> AppResult<Value> {
        let effective = self.effective_settings(base)?;
        let effective_map = serde_json::to_value(&effective)?;
        let mut current = match self.get_kv("app_settings")? {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        if let Value::Object(incoming) = payload {
            for (k, v) in incoming {
                if !PUBLIC_SETTING_KEYS.contains(&k.as_str()) {
                    continue;
                }
                if k == "output_dir" {
                    if let Some(raw_dir) = v.as_str() {
                        let trimmed = raw_dir.trim();
                        if trimmed.is_empty() {
                            current.remove(k.as_str());
                            continue;
                        }
                        let expanded = expand_tilde(trimmed);
                        ensure_directory(&expanded)?;
                        current.insert(
                            k.clone(),
                            Value::String(expanded.to_string_lossy().to_string()),
                        );
                        continue;
                    }
                }
                if SECRET_SETTING_KEYS.contains(&k.as_str()) {
                    if let Some(s) = v.as_str() {
                        let trimmed = s.trim();
                        let existing_raw = effective_map
                            .get(k.as_str())
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let existing_masked = mask_secret_setting(k.as_str(), existing_raw);
                        if trimmed == "***"
                            || trimmed == "*****"
                            || (!existing_masked.is_empty() && trimmed == existing_masked)
                            || (trimmed.contains("*****") && !existing_raw.contains("*****"))
                        {
                            continue;
                        }
                        if trimmed.is_empty() {
                            current.insert(k.clone(), Value::String(String::new()));
                            continue;
                        }
                        let encrypted = self.vault.encrypt(trimmed)?;
                        current.insert(k.clone(), Value::String(encrypted));
                        continue;
                    }
                }
                current.insert(k.clone(), v.clone());
            }
        }
        self.set_kv("app_settings", &Value::Object(current))?;
        self.get_public_settings(base)
    }

    // -------------------------------------------------------------------------
    // Accounts Pool
    // -------------------------------------------------------------------------

    pub fn auth_lock(&self, account_name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut state = self.account_state.lock();
        state
            .auth_locks
            .entry(account_name.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    const ACCOUNT_SELECT_COLS: &str = r#"
        name, cookie, access_token, refresh_token, token_expires_at,
        auth_state, auth_generation, last_refreshed_at, consecutive_auth_failures,
        relogin_cooldown_until, user_uid,
        user_agent, request_headers_json, import_method,
        login_phone, login_password, enabled, user_type, rank, last_price,
        surplus_num, fail_count, last_error, cooldown_until, last_checked_at
    "#;

    fn map_account_row(&self, row: &rusqlite::Row<'_>) -> rusqlite::Result<AccountCredential> {
        let name: String = row.get(0)?;
        let cookie_enc: String = row.get(1)?;
        let token_enc: String = row.get(2)?;
        let refresh_enc: String = row.get(3)?;
        let token_expires_at: Option<i64> = row.get(4)?;
        let mut auth_state: String = row.get(5)?;
        let auth_generation: i64 = row.get(6)?;
        let last_refreshed_at: String = row.get(7)?;
        let consecutive_auth_failures: i64 = row.get(8)?;
        let relogin_cooldown_until: String = row.get(9)?;
        let user_uid: String = row.get(10)?;
        let user_agent: String = row.get(11)?;
        let headers_enc: String = row.get(12)?;
        let import_method: String = row.get(13)?;
        let login_phone: String = row.get(14)?;
        let pwd_enc: String = row.get(15)?;
        let enabled_int: i64 = row.get(16)?;
        let user_type: Option<i64> = row.get(17)?;
        let rank: Option<i64> = row.get(18)?;
        let last_price: Option<f64> = row.get(19)?;
        let surplus_num: Option<i64> = row.get(20)?;
        let fail_count: i64 = row.get(21)?;
        let mut last_error: String = row.get(22)?;
        let cooldown_until: String = row.get(23)?;
        let last_checked_at: String = row.get(24)?;

        let mut decrypt_failed = false;
        let mut dec = |field: &str, val: &str| -> String {
            match self.vault.decrypt(val) {
                Ok(plain) => plain,
                Err(err) => {
                    tracing::error!("账号 {name} 的 {field} 解密失败：{err}");
                    decrypt_failed = true;
                    String::new()
                }
            }
        };

        let cookie = dec("cookie", &cookie_enc);
        let access_token = dec("access_token", &token_enc);
        let refresh_token = dec("refresh_token", &refresh_enc);
        let request_headers_json = dec("request_headers_json", &headers_enc);
        let login_password = dec("login_password", &pwd_enc);

        if decrypt_failed {
            auth_state = "vault_error".to_string();
            last_error = "本地凭据密钥不匹配或密文已损坏，请重新登录或导入凭据".to_string();
        } else if auth_state.trim().is_empty() {
            auth_state = "unknown".to_string();
        }

        Ok(AccountCredential {
            name,
            cookie,
            access_token,
            refresh_token,
            token_expires_at,
            auth_state,
            auth_generation,
            last_refreshed_at,
            consecutive_auth_failures,
            relogin_cooldown_until,
            user_uid,
            user_agent,
            request_headers_json,
            import_method,
            login_phone,
            login_password,
            enabled: enabled_int != 0,
            user_type,
            rank,
            last_price,
            surplus_num,
            fail_count,
            last_error,
            cooldown_until,
            last_checked_at,
        })
    }

    pub fn list_accounts(&self) -> AppResult<Vec<AccountCredential>> {
        let conn = self.connect()?;
        let sql = format!(
            "SELECT {} FROM accounts ORDER BY created_at, name",
            Self::ACCOUNT_SELECT_COLS
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| self.map_account_row(row))?;
        let mut list = Vec::new();
        for item in rows {
            list.push(item?);
        }
        Ok(list)
    }

    pub fn get_account(&self, name: &str) -> AppResult<Option<AccountCredential>> {
        let conn = self.connect()?;
        let sql = format!(
            "SELECT {} FROM accounts WHERE name = ?1",
            Self::ACCOUNT_SELECT_COLS
        );
        conn.query_row(&sql, params![name], |row| self.map_account_row(row))
            .optional()
            .map_err(Into::into)
    }

    pub fn upsert_account(&self, incoming: AccountCredential) -> AppResult<AccountCredential> {
        let name = incoming.name.trim().to_string();
        if name.is_empty() {
            return Err(AppError::Validation("账号名称不能为空".to_string()));
        }
        let mut incoming = incoming;
        incoming.name = name.clone();

        let merged = if let Some(current) = self.get_account(&name)? {
            merge_account(&current, &incoming)
        } else {
            let mut clean = clean_masked_fields(incoming);
            if clean.auth_generation == 0 && !clean.effective_token().is_empty() {
                clean.auth_generation = 1;
            }
            if clean.auth_state == "unknown" && !clean.effective_token().is_empty() {
                clean.auth_state = "valid".to_string();
            }
            if clean.token_expires_at.is_none() {
                clean.token_expires_at = clean.effective_token_expires_at();
            }
            clean
        };

        self.write_account_row(&merged)?;
        Ok(merged)
    }

    fn write_account_row(&self, account: &AccountCredential) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        conn.execute(
            r#"
            INSERT INTO accounts (
                name, cookie, access_token, refresh_token, token_expires_at,
                auth_state, auth_generation, last_refreshed_at, consecutive_auth_failures,
                relogin_cooldown_until, user_uid,
                user_agent, request_headers_json, import_method,
                login_phone, login_password, enabled, user_type, rank, last_price,
                surplus_num, fail_count, last_error, cooldown_until, last_checked_at,
                created_at, updated_at
            )
            VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9,
                ?10, ?11,
                ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19, ?20,
                ?21, ?22, ?23, ?24, ?25,
                ?26, ?26
            )
            ON CONFLICT(name) DO UPDATE SET
                cookie = excluded.cookie,
                access_token = excluded.access_token,
                refresh_token = excluded.refresh_token,
                token_expires_at = excluded.token_expires_at,
                auth_state = excluded.auth_state,
                auth_generation = excluded.auth_generation,
                last_refreshed_at = excluded.last_refreshed_at,
                consecutive_auth_failures = excluded.consecutive_auth_failures,
                relogin_cooldown_until = excluded.relogin_cooldown_until,
                user_uid = excluded.user_uid,
                user_agent = excluded.user_agent,
                request_headers_json = excluded.request_headers_json,
                import_method = excluded.import_method,
                login_phone = excluded.login_phone,
                login_password = excluded.login_password,
                enabled = excluded.enabled,
                user_type = excluded.user_type,
                rank = excluded.rank,
                last_price = excluded.last_price,
                surplus_num = excluded.surplus_num,
                fail_count = excluded.fail_count,
                last_error = excluded.last_error,
                cooldown_until = excluded.cooldown_until,
                last_checked_at = excluded.last_checked_at,
                updated_at = excluded.updated_at
            "#,
            params![
                account.name,
                self.vault.encrypt(&account.cookie)?,
                self.vault.encrypt(&account.access_token)?,
                self.vault.encrypt(&account.refresh_token)?,
                account.token_expires_at,
                account.auth_state,
                account.auth_generation,
                account.last_refreshed_at,
                account.consecutive_auth_failures,
                account.relogin_cooldown_until,
                account.user_uid,
                account.user_agent,
                self.vault.encrypt(&account.request_headers_json)?,
                account.import_method,
                account.login_phone,
                self.vault.encrypt(&account.login_password)?,
                if account.enabled { 1 } else { 0 },
                account.user_type,
                account.rank,
                account.last_price,
                account.surplus_num,
                account.fail_count,
                account.last_error,
                account.cooldown_until,
                account.last_checked_at,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn set_account_enabled(&self, name: &str, enabled: bool) -> AppResult<AccountCredential> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let changed = conn.execute(
            "UPDATE accounts SET enabled = ?2, updated_at = ?3 WHERE name = ?1",
            params![name, if enabled { 1 } else { 0 }, now],
        )?;
        if changed == 0 {
            return Err(AppError::NotFound("Account not found".to_string()));
        }
        self.get_account(name)?
            .ok_or_else(|| AppError::NotFound("Account not found".to_string()))
    }

    pub fn delete_account(&self, name: &str) -> AppResult<()> {
        let conn = self.connect()?;
        conn.execute("DELETE FROM accounts WHERE name = ?1", params![name])?;
        Ok(())
    }

    pub fn schedulable_accounts(&self) -> AppResult<Vec<AccountCredential>> {
        Ok(self
            .list_accounts()?
            .into_iter()
            .filter(|a| a.usable() && !a.in_cooldown())
            .collect())
    }

    pub fn next_round_robin_account<F>(&self, mut predicate: F) -> AppResult<Option<AccountCredential>>
    where
        F: FnMut(&AccountCredential) -> bool,
    {
        let candidates: Vec<AccountCredential> = self
            .schedulable_accounts()?
            .into_iter()
            .filter(|a| predicate(a))
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }
        let mut state = self.account_state.lock();
        let idx = state.next_index % candidates.len();
        state.next_index = state.next_index.wrapping_add(1);
        Ok(Some(candidates[idx].clone()))
    }

    pub fn touch_account_checked(&self, name: &str) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        conn.execute(
            "UPDATE accounts SET last_checked_at = ?2, updated_at = ?2 WHERE name = ?1",
            params![name, now],
        )?;
        Ok(())
    }

    pub fn update_account_download_profile(&self, name: &str, info: &Value) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let user_type = info.get("userType").and_then(value_to_i64);
        let rank = info.get("rank").and_then(value_to_i64);
        let last_price = info.get("price").and_then(value_to_f64);
        let surplus_num = info.get("surplusNum").and_then(value_to_i64);
        conn.execute(
            r#"
            UPDATE accounts
            SET user_type = COALESCE(?2, user_type),
                rank = COALESCE(?3, rank),
                last_price = COALESCE(?4, last_price),
                surplus_num = COALESCE(?5, surplus_num),
                last_checked_at = ?6,
                updated_at = ?6
            WHERE name = ?1
            "#,
            params![name, user_type, rank, last_price, surplus_num, now],
        )?;
        Ok(())
    }

    /// Atomically persists newly obtained credentials and advances `auth_generation`.
    pub fn save_refreshed_credential(
        &self,
        name: &str,
        updated: &AccountCredential,
    ) -> AppResult<AccountCredential> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let current_gen: i64 = conn
            .query_row(
                "SELECT auth_generation FROM accounts WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let next_gen = current_gen.saturating_add(1).max(1);
        let changed = conn.execute(
            r#"
            UPDATE accounts
            SET cookie = ?2,
                access_token = ?3,
                refresh_token = CASE WHEN ?4 <> '' THEN ?4 ELSE refresh_token END,
                token_expires_at = ?5,
                request_headers_json = ?6,
                user_agent = CASE WHEN ?7 <> '' THEN ?7 ELSE user_agent END,
                user_uid = CASE WHEN ?8 <> '' THEN ?8 ELSE user_uid END,
                user_type = COALESCE(?9, user_type),
                auth_state = 'valid',
                auth_generation = ?10,
                fail_count = 0,
                consecutive_auth_failures = 0,
                last_error = '',
                cooldown_until = '',
                relogin_cooldown_until = '',
                last_checked_at = ?11,
                last_refreshed_at = ?11,
                updated_at = ?11
            WHERE name = ?1
            "#,
            params![
                name,
                self.vault.encrypt(&updated.cookie)?,
                self.vault.encrypt(&updated.access_token)?,
                self.vault.encrypt(&updated.refresh_token)?,
                updated.token_expires_at,
                self.vault.encrypt(&updated.request_headers_json)?,
                updated.user_agent,
                updated.user_uid,
                updated.user_type,
                next_gen,
                now,
            ],
        )?;
        if changed == 0 {
            return Err(AppError::NotFound("Account not found".to_string()));
        }
        self.get_account(name)?
            .ok_or_else(|| AppError::NotFound("Account not found".to_string()))
    }

    /// Marks an account verified by live probe, clearing any previous failure/cooldown state.
    pub fn mark_account_verified(
        &self,
        name: &str,
        user_uid: Option<&str>,
        user_type: Option<i64>,
    ) -> AppResult<AccountCredential> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let uid = user_uid.unwrap_or("").trim();
        let changed = conn.execute(
            r#"
            UPDATE accounts
            SET auth_state = 'valid',
                fail_count = 0,
                consecutive_auth_failures = 0,
                last_error = '',
                cooldown_until = '',
                last_checked_at = ?2,
                user_uid = CASE WHEN ?3 <> '' THEN ?3 ELSE user_uid END,
                user_type = COALESCE(?4, user_type),
                updated_at = ?2
            WHERE name = ?1
            "#,
            params![name, now, uid, user_type],
        )?;
        if changed == 0 {
            return Err(AppError::NotFound("Account not found".to_string()));
        }
        self.get_account(name)?
            .ok_or_else(|| AppError::NotFound("Account not found".to_string()))
    }

    /// Records a successful business API call, suppressing redundant keep-alive probes.
    pub fn mark_account_activity(&self, name: &str) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        conn.execute(
            r#"
            UPDATE accounts
            SET fail_count = 0,
                consecutive_auth_failures = 0,
                last_error = '',
                cooldown_until = '',
                last_checked_at = ?2,
                auth_state = CASE
                    WHEN auth_state IN ('cooldown', 'unknown', 'expiring') THEN 'valid'
                    ELSE auth_state
                END,
                updated_at = ?2
            WHERE name = ?1
            "#,
            params![name, now],
        )?;
        Ok(())
    }

    pub fn mark_account_auth_failure(
        &self,
        name: &str,
        error: &str,
        deterministic: bool,
        set_relogin_cooldown: bool,
    ) -> AppResult<AccountCredential> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let trimmed_err: String = error.chars().take(300).collect();
        let (current_fails, current_auth_fails): (i64, i64) = conn
            .query_row(
                "SELECT fail_count, consecutive_auth_failures FROM accounts WHERE name = ?1",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or((0, 0));
        let next_fails = current_fails.saturating_add(1);
        let next_auth_fails = current_auth_fails.saturating_add(1);
        let trip_circuit = deterministic || next_auth_fails >= 3;
        let (auth_state, cooldown_until) = if trip_circuit {
            ("reauth_required", String::new())
        } else {
            let secs = match next_auth_fails {
                1 => 30,
                _ => 120,
            };
            let until = (Local::now() + Duration::seconds(secs))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string();
            ("cooldown", until)
        };
        let relogin_cooldown = if set_relogin_cooldown {
            (Local::now() + Duration::seconds(60))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string()
        } else {
            String::new()
        };
        let changed = conn.execute(
            r#"
            UPDATE accounts
            SET fail_count = ?2,
                consecutive_auth_failures = ?3,
                last_error = ?4,
                auth_state = ?5,
                cooldown_until = ?6,
                relogin_cooldown_until = CASE WHEN ?7 <> '' THEN ?7 ELSE relogin_cooldown_until END,
                last_checked_at = '',
                updated_at = ?8
            WHERE name = ?1
            "#,
            params![
                name,
                next_fails,
                next_auth_fails,
                trimmed_err,
                auth_state,
                cooldown_until,
                relogin_cooldown,
                now
            ],
        )?;
        if changed == 0 {
            return Err(AppError::NotFound("Account not found".to_string()));
        }
        self.get_account(name)?
            .ok_or_else(|| AppError::NotFound("Account not found".to_string()))
    }

    pub fn mark_account_reauth_required(
        &self,
        name: &str,
        reason: &str,
    ) -> AppResult<AccountCredential> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let trimmed: String = reason.chars().take(300).collect();
        let changed = conn.execute(
            r#"
            UPDATE accounts
            SET auth_state = 'reauth_required',
                last_error = ?2,
                cooldown_until = '',
                last_checked_at = '',
                updated_at = ?3
            WHERE name = ?1
            "#,
            params![name, trimmed, now],
        )?;
        if changed == 0 {
            return Err(AppError::NotFound("Account not found".to_string()));
        }
        self.get_account(name)?
            .ok_or_else(|| AppError::NotFound("Account not found".to_string()))
    }

    pub fn merge_account_cookies(
        &self,
        name: &str,
        pairs: &[(String, String)],
    ) -> AppResult<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let Some(mut account) = self.get_account(name)? else {
            return Ok(());
        };
        let old_cookie = account.cookie.clone();
        let old_token = account.effective_token();
        let merged_cookie = crate::auth::merge_cookie_pairs(&account.cookie, pairs);
        let new_cookie_token = crate::auth::token_from_cookie_header(&merged_cookie);
        let token_changed = !new_cookie_token.is_empty() && new_cookie_token != old_token;
        if merged_cookie == old_cookie && !token_changed {
            return Ok(());
        }
        account.cookie = merged_cookie;
        if token_changed {
            account.access_token = new_cookie_token.clone();
            account.token_expires_at = crate::auth::token_expires_at(&new_cookie_token).map(|f| f as i64);
        }
        let mut headers = account.request_headers();
        headers.insert("cookie".to_string(), account.cookie.clone());
        let active_token = account.effective_token();
        if !active_token.is_empty() {
            headers.insert("token".to_string(), active_token);
        }
        account.request_headers_json = serde_json::to_string(&headers).unwrap_or_default();
        if token_changed {
            let _ = self.save_refreshed_credential(name, &account)?;
        } else {
            let conn = self.connect()?;
            let now = now_iso_seconds();
            conn.execute(
                r#"
                UPDATE accounts
                SET cookie = ?2,
                    request_headers_json = ?3,
                    updated_at = ?4
                WHERE name = ?1
                "#,
                params![
                    name,
                    self.vault.encrypt(&account.cookie)?,
                    self.vault.encrypt(&account.request_headers_json)?,
                    now
                ],
            )?;
        }
        Ok(())
    }

    pub fn mark_account_success(&self, name: &str) -> AppResult<()> {
        self.mark_account_activity(name)
    }

    pub fn mark_account_failure(&self, name: &str, error: &str) -> AppResult<()> {
        let _ = self.mark_account_auth_failure(name, error, false, false)?;
        Ok(())
    }

    pub fn count_auth_expired_tasks(&self) -> AppResult<usize> {
        let conn = self.connect()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM domain_tasks WHERE archived = 0 AND status = 'auth_expired'",
            [],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    // -------------------------------------------------------------------------
    // Tasks, Logs, Resources & Combo States
    // -------------------------------------------------------------------------

    pub fn mark_interrupted_running_tasks(&self) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        conn.execute(
            r#"
            UPDATE domain_tasks
            SET status = 'interrupted',
                error = CASE WHEN error = '' THEN '客户端上次退出时任务仍在运行，点击恢复可继续下载' ELSE error END,
                updated_at = ?1
            WHERE status IN ('running', 'pausing')
            "#,
            params![now],
        )?;
        conn.execute(
            r#"
            UPDATE domain_task_resources
            SET status = 'pending',
                error = '',
                updated_at = ?1
            WHERE status = 'downloading'
              AND task_id IN (SELECT id FROM domain_tasks WHERE status = 'interrupted')
            "#,
            params![now],
        )?;
        Ok(())
    }

    pub fn create_task(
        &self,
        task_id: &str,
        mode: &str,
        spec: &Value,
        output_dir: &Path,
        idempotency_key: Option<&str>,
    ) -> AppResult<Value> {
        let idem = idempotency_key
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(key) = idem {
            if let Some(existing) = self.find_task_by_idempotency(key)? {
                return Ok(existing);
            }
        }

        let conn = self.connect()?;
        let now = now_iso_seconds();
        let title = spec
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let spec_json = serde_json::to_string(spec)?;
        conn.execute(
            r#"
            INSERT INTO domain_tasks (
                id, mode, status, archived, idempotency_key, title,
                spec_json, stats_json, output_dir, active_proxy, error,
                created_at, updated_at
            )
            VALUES (?1, ?2, 'queued', 0, ?3, ?4, ?5, '{}', ?6, '', '', ?7, ?7)
            "#,
            params![
                task_id,
                mode,
                idem,
                title,
                spec_json,
                output_dir.to_string_lossy().to_string(),
                now
            ],
        )?;
        self.get_task(task_id)?
            .ok_or_else(|| AppError::NotFound("Task not found".to_string()))
    }

    fn find_task_by_idempotency(&self, key: &str) -> AppResult<Option<Value>> {
        let conn = self.connect()?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM domain_tasks WHERE idempotency_key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(tid) => self.get_task(&tid),
            None => Ok(None),
        }
    }

    pub fn get_task(&self, task_id: &str) -> AppResult<Option<Value>> {
        let conn = self.connect()?;
        conn.query_row(
            r#"
            SELECT id, mode, status, archived, title, spec_json, stats_json,
                   output_dir, active_proxy, error, created_at, started_at, ended_at, updated_at
            FROM domain_tasks
            WHERE id = ?1
            "#,
            params![task_id],
            Self::map_task_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_tasks(&self, archived: bool, limit: usize, offset: usize) -> AppResult<Vec<Value>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, mode, status, archived, title, spec_json, stats_json,
                   output_dir, active_proxy, error, created_at, started_at, ended_at, updated_at
            FROM domain_tasks
            WHERE archived = ?1
            ORDER BY created_at DESC, id DESC
            LIMIT ?2 OFFSET ?3
            "#,
        )?;
        let rows = stmt.query_map(
            params![if archived { 1 } else { 0 }, limit as i64, offset as i64],
            Self::map_task_row,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn queued_tasks(&self) -> AppResult<Vec<Value>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, mode, status, archived, title, spec_json, stats_json,
                   output_dir, active_proxy, error, created_at, started_at, ended_at, updated_at
            FROM domain_tasks
            WHERE status = 'queued' AND archived = 0
            ORDER BY created_at ASC
            "#,
        )?;
        let rows = stmt.query_map([], Self::map_task_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn map_task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
        let spec_str: String = row.get(5)?;
        let stats_str: String = row.get(6)?;
        let spec: Value = serde_json::from_str(&spec_str).unwrap_or_else(|_| json!({}));
        let stats: Value = serde_json::from_str(&stats_str).unwrap_or_else(|_| json!({}));
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "mode": row.get::<_, String>(1)?,
            "status": row.get::<_, String>(2)?,
            "archived": row.get::<_, i64>(3)? != 0,
            "title": row.get::<_, String>(4)?,
            "spec": spec,
            "stats": stats,
            "output_dir": row.get::<_, String>(7)?,
            "active_proxy": row.get::<_, String>(8)?,
            "error": row.get::<_, String>(9)?,
            "created_at": row.get::<_, String>(10)?,
            "started_at": row.get::<_, Option<String>>(11)?,
            "ended_at": row.get::<_, Option<String>>(12)?,
            "updated_at": row.get::<_, String>(13)?,
        }))
    }

    pub fn set_task_status(&self, task_id: &str, status: &str, error: Option<&str>) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        if status == "running" {
            conn.execute(
                r#"
                UPDATE domain_tasks
                SET status = ?2,
                    started_at = COALESCE(started_at, ?3),
                    error = COALESCE(?4, error),
                    updated_at = ?3
                WHERE id = ?1
                "#,
                params![task_id, status, now, error],
            )?;
        } else {
            conn.execute(
                r#"
                UPDATE domain_tasks
                SET status = ?2,
                    error = COALESCE(?4, error),
                    updated_at = ?3
                WHERE id = ?1
                "#,
                params![task_id, status, now, error],
            )?;
        }
        Ok(())
    }

    pub fn update_task_progress(
        &self,
        task_id: &str,
        stats: Option<&Value>,
        active_proxy: Option<&str>,
    ) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let stats_json = stats.map(|s| serde_json::to_string(s).unwrap_or_else(|_| "{}".to_string()));
        conn.execute(
            r#"
            UPDATE domain_tasks
            SET stats_json = COALESCE(?2, stats_json),
                active_proxy = COALESCE(?3, active_proxy),
                updated_at = ?4
            WHERE id = ?1
            "#,
            params![task_id, stats_json, active_proxy, now],
        )?;
        Ok(())
    }

    pub fn finalize_task(
        &self,
        task_id: &str,
        status: &str,
        error: &str,
        stats: &Value,
    ) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let stats_json = serde_json::to_string(stats)?;
        conn.execute(
            r#"
            UPDATE domain_tasks
            SET status = ?2,
                error = ?3,
                stats_json = ?4,
                active_proxy = '',
                ended_at = ?5,
                updated_at = ?5
            WHERE id = ?1
            "#,
            params![task_id, status, error, stats_json, now],
        )?;
        Ok(())
    }

    pub fn archive_task(&self, task_id: &str, archived: bool) -> AppResult<bool> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let changed = conn.execute(
            "UPDATE domain_tasks SET archived = ?2, updated_at = ?3 WHERE id = ?1",
            params![task_id, if archived { 1 } else { 0 }, now],
        )?;
        Ok(changed > 0)
    }

    pub fn append_log(&self, task_id: &str, level: &str, message: &str) -> AppResult<Value> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        conn.execute(
            "INSERT INTO domain_task_logs (task_id, level, message, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![task_id, level, message, now],
        )?;
        let id = conn.last_insert_rowid();
        Ok(json!({
            "id": id,
            "task_id": task_id,
            "level": level,
            "message": message,
            "created_at": now,
        }))
    }

    pub fn logs(
        &self,
        task_id: &str,
        after: i64,
        limit: usize,
        tail: bool,
    ) -> AppResult<Vec<Value>> {
        let conn = self.connect()?;
        let mut out = Vec::new();
        if tail && after <= 0 {
            let mut stmt = conn.prepare(
                r#"
                SELECT id, level, message, created_at FROM (
                    SELECT id, level, message, created_at
                    FROM domain_task_logs
                    WHERE task_id = ?1
                    ORDER BY id DESC
                    LIMIT ?2
                ) ORDER BY id ASC
                "#,
            )?;
            let rows = stmt.query_map(params![task_id, limit as i64], |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "level": r.get::<_, String>(1)?,
                    "message": r.get::<_, String>(2)?,
                    "created_at": r.get::<_, String>(3)?,
                }))
            })?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                r#"
                SELECT id, level, message, created_at
                FROM domain_task_logs
                WHERE task_id = ?1 AND id > ?2
                ORDER BY id ASC
                LIMIT ?3
                "#,
            )?;
            let rows = stmt.query_map(params![task_id, after, limit as i64], |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "level": r.get::<_, String>(1)?,
                    "message": r.get::<_, String>(2)?,
                    "created_at": r.get::<_, String>(3)?,
                }))
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn record_resource(&self, task_id: &str, record: &ResourceRecord) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let raw_json = serde_json::to_string(&record.raw).unwrap_or_else(|_| "{}".to_string());
        conn.execute(
            r#"
            INSERT INTO domain_task_resources (
                task_id, resource_id, resource_name, subject, year, scene, rank,
                province, grade, term, price, page_count, image_count, status,
                error, local_dir, raw_json, created_at, updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18)
            ON CONFLICT(task_id, resource_id) DO UPDATE SET
                resource_name = excluded.resource_name,
                subject = CASE WHEN excluded.subject != '' THEN excluded.subject ELSE domain_task_resources.subject END,
                year = CASE WHEN excluded.year != '' THEN excluded.year ELSE domain_task_resources.year END,
                scene = CASE WHEN excluded.scene != '' THEN excluded.scene ELSE domain_task_resources.scene END,
                rank = CASE WHEN excluded.rank != '' THEN excluded.rank ELSE domain_task_resources.rank END,
                province = CASE WHEN excluded.province != '' THEN excluded.province ELSE domain_task_resources.province END,
                grade = CASE WHEN excluded.grade != '' THEN excluded.grade ELSE domain_task_resources.grade END,
                term = CASE WHEN excluded.term != '' THEN excluded.term ELSE domain_task_resources.term END,
                price = excluded.price,
                page_count = excluded.page_count,
                image_count = excluded.image_count,
                status = excluded.status,
                error = excluded.error,
                local_dir = CASE WHEN excluded.local_dir != '' THEN excluded.local_dir ELSE domain_task_resources.local_dir END,
                raw_json = excluded.raw_json,
                updated_at = excluded.updated_at
            "#,
            params![
                task_id,
                record.resource_id,
                record.resource_name,
                record.subject,
                record.year,
                record.scene,
                record.rank,
                record.province,
                record.grade,
                record.term,
                record.price,
                record.page_count as i64,
                record.image_count as i64,
                record.status.as_str(),
                record.error,
                record.local_dir,
                raw_json,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn completed_resource_ids(&self, task_id: &str) -> AppResult<HashSet<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT resource_id FROM domain_task_resources WHERE task_id = ?1 AND status = 'completed'",
        )?;
        let rows = stmt.query_map(params![task_id], |r| r.get::<_, String>(0))?;
        let mut set = HashSet::new();
        for row in rows {
            set.insert(row?);
        }
        Ok(set)
    }

    pub fn incomplete_resource_records(&self, task_id: &str) -> AppResult<Vec<ResourceRecord>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT resource_id, resource_name, subject, year, scene, rank, province,
                   grade, term, price, page_count, image_count, status, error, local_dir, raw_json
            FROM domain_task_resources
            WHERE task_id = ?1 AND status != 'completed'
            ORDER BY id ASC
            "#,
        )?;
        let rows = stmt.query_map(params![task_id], |r| {
            let raw_str: String = r.get(15)?;
            let status_str: String = r.get(12)?;
            Ok(ResourceRecord {
                resource_id: r.get(0)?,
                resource_name: r.get(1)?,
                subject: r.get(2)?,
                year: r.get(3)?,
                scene: r.get(4)?,
                rank: r.get(5)?,
                province: r.get(6)?,
                grade: r.get(7)?,
                term: r.get(8)?,
                price: r.get(9)?,
                page_count: r.get::<_, i64>(10)?.max(0) as usize,
                image_count: r.get::<_, i64>(11)?.max(0) as usize,
                status: ResourceStatus::from_str_lossy(&status_str),
                error: r.get(13)?,
                local_dir: r.get(14)?,
                raw: serde_json::from_str(&raw_str).unwrap_or_else(|_| json!({})),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn reset_downloading_resources_to_pending(&self, task_id: &str) -> AppResult<usize> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        let changed = conn.execute(
            r#"
            UPDATE domain_task_resources
            SET status = 'pending',
                error = '',
                updated_at = ?2
            WHERE task_id = ?1 AND status = 'downloading'
            "#,
            params![task_id, now],
        )?;
        Ok(changed)
    }

    pub fn resources(
        &self,
        task_id: &str,
        limit: usize,
        offset: usize,
        status: &str,
    ) -> AppResult<Vec<Value>> {
        let conn = self.connect()?;
        let sql = if status.trim().is_empty() {
            r#"
            SELECT id, resource_id, resource_name, subject, year, scene, rank, province,
                   grade, term, price, page_count, image_count, status, error, local_dir, updated_at
            FROM domain_task_resources
            WHERE task_id = ?1
            ORDER BY id DESC
            LIMIT ?2 OFFSET ?3
            "#
        } else {
            r#"
            SELECT id, resource_id, resource_name, subject, year, scene, rank, province,
                   grade, term, price, page_count, image_count, status, error, local_dir, updated_at
            FROM domain_task_resources
            WHERE task_id = ?1 AND status = ?4
            ORDER BY id DESC
            LIMIT ?2 OFFSET ?3
            "#
        };
        let mut stmt = conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
            Ok(json!({
                "id": r.get::<_, i64>(0)?.to_string(),
                "resource_id": r.get::<_, String>(1)?,
                "resource_name": r.get::<_, String>(2)?,
                "subject": r.get::<_, String>(3)?,
                "year": r.get::<_, String>(4)?,
                "scene": r.get::<_, String>(5)?,
                "rank": r.get::<_, String>(6)?,
                "province": r.get::<_, String>(7)?,
                "grade": r.get::<_, String>(8)?,
                "term": r.get::<_, String>(9)?,
                "price": r.get::<_, f64>(10)?,
                "page_count": r.get::<_, i64>(11)?,
                "image_count": r.get::<_, i64>(12)?,
                "status": r.get::<_, String>(13)?,
                "error": r.get::<_, String>(14)?,
                "local_dir": r.get::<_, String>(15)?,
                "updated_at": r.get::<_, String>(16)?,
            }))
        };
        let mut out = Vec::new();
        if status.trim().is_empty() {
            let rows = stmt.query_map(params![task_id, limit as i64, offset as i64], map_row)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let rows = stmt.query_map(
                params![task_id, limit as i64, offset as i64, status.trim()],
                map_row,
            )?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn resource_count(&self, task_id: &str, status: &str) -> AppResult<usize> {
        let conn = self.connect()?;
        let count: i64 = if status.trim().is_empty() {
            conn.query_row(
                "SELECT COUNT(*) FROM domain_task_resources WHERE task_id = ?1",
                params![task_id],
                |r| r.get(0),
            )?
        } else {
            conn.query_row(
                "SELECT COUNT(*) FROM domain_task_resources WHERE task_id = ?1 AND status = ?2",
                params![task_id, status.trim()],
                |r| r.get(0),
            )?
        };
        Ok(count.max(0) as usize)
    }

    pub fn resource_status_counts(&self, task_id: &str) -> AppResult<BTreeMap<String, usize>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT status, COUNT(*) FROM domain_task_resources WHERE task_id = ?1 GROUP BY status",
        )?;
        let rows = stmt.query_map(params![task_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as usize))
        })?;
        let mut map = BTreeMap::new();
        for row in rows {
            let (st, cnt) = row?;
            map.insert(st, cnt);
        }
        Ok(map)
    }

    pub fn is_combo_completed(
        &self,
        task_id: &str,
        combo: &CrawlCombo,
        subject_code: &str,
    ) -> AppResult<bool> {
        let conn = self.connect()?;
        let key = combo.state_key(subject_code);
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM combo_states WHERE task_id = ?1 AND combo_key = ?2",
                params![task_id, key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    pub fn mark_combo_completed(
        &self,
        task_id: &str,
        combo: &CrawlCombo,
        subject_code: &str,
    ) -> AppResult<()> {
        let conn = self.connect()?;
        let key = combo.state_key(subject_code);
        let now = now_iso_seconds();
        conn.execute(
            r#"
            INSERT INTO combo_states (task_id, combo_key, completed_at)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(task_id, combo_key) DO UPDATE SET completed_at = excluded.completed_at
            "#,
            params![task_id, key, now],
        )?;
        Ok(())
    }

    pub fn upsert_artifact(
        &self,
        id: &str,
        task_id: &str,
        resource_id: &str,
        kind: &str,
        path: &Path,
        display_name: &str,
        media_type: &str,
        size_bytes: u64,
        page_index: Option<usize>,
    ) -> AppResult<()> {
        let conn = self.connect()?;
        let now = now_iso_seconds();
        conn.execute(
            r#"
            INSERT INTO domain_artifacts (
                id, task_id, resource_id, kind, path, display_name,
                media_type, size_bytes, page_index, created_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(task_id, path) DO UPDATE SET
                id = excluded.id,
                resource_id = excluded.resource_id,
                kind = excluded.kind,
                display_name = excluded.display_name,
                media_type = excluded.media_type,
                size_bytes = excluded.size_bytes,
                page_index = excluded.page_index
            "#,
            params![
                id,
                task_id,
                resource_id,
                kind,
                path.to_string_lossy().to_string(),
                display_name,
                media_type,
                size_bytes as i64,
                page_index.map(|i| i as i64),
                now,
            ],
        )?;
        Ok(())
    }

    pub fn artifact(&self, artifact_id: &str) -> AppResult<Option<Value>> {
        let conn = self.connect()?;
        conn.query_row(
            r#"
            SELECT id, task_id, resource_id, kind, path, display_name,
                   media_type, size_bytes, page_index, created_at
            FROM domain_artifacts
            WHERE id = ?1
            "#,
            params![artifact_id],
            Self::map_artifact_row,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn artifacts(
        &self,
        task_id: Option<&str>,
        resource_id: Option<&str>,
        kind: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> AppResult<Vec<Value>> {
        let conn = self.connect()?;
        let tid = task_id.unwrap_or("").trim();
        let rid = resource_id.unwrap_or("").trim();
        let knd = kind.unwrap_or("").trim();
        let mut stmt = conn.prepare(
            r#"
            SELECT id, task_id, resource_id, kind, path, display_name,
                   media_type, size_bytes, page_index, created_at
            FROM domain_artifacts
            WHERE (?1 = '' OR task_id = ?1)
              AND (?2 = '' OR resource_id = ?2)
              AND (?3 = '' OR kind = ?3)
            ORDER BY created_at DESC, id DESC
            LIMIT ?4 OFFSET ?5
            "#,
        )?;
        let rows = stmt.query_map(
            params![tid, rid, knd, limit as i64, offset as i64],
            Self::map_artifact_row,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn map_artifact_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "task_id": row.get::<_, String>(1)?,
            "resource_id": row.get::<_, String>(2)?,
            "kind": row.get::<_, String>(3)?,
            "path": row.get::<_, String>(4)?,
            "display_name": row.get::<_, String>(5)?,
            "media_type": row.get::<_, String>(6)?,
            "size_bytes": row.get::<_, i64>(7)?,
            "page_index": row.get::<_, Option<i64>>(8)?,
            "created_at": row.get::<_, String>(9)?,
        }))
    }
}

fn clean_masked_fields(mut account: AccountCredential) -> AccountCredential {
    if account.cookie == "***" {
        account.cookie.clear();
    }
    if account.access_token == "***" {
        account.access_token.clear();
    }
    if account.refresh_token == "***" {
        account.refresh_token.clear();
    }
    if account.request_headers_json == "***" {
        account.request_headers_json.clear();
    }
    if account.login_password == "***" {
        account.login_password.clear();
    }
    account
}

fn keep_or_update_secret(current: &str, incoming: &str) -> String {
    if incoming.is_empty() || incoming == "***" {
        current.to_string()
    } else {
        incoming.to_string()
    }
}

fn merge_account(current: &AccountCredential, incoming: &AccountCredential) -> AccountCredential {
    let cookie = keep_or_update_secret(&current.cookie, &incoming.cookie);
    let access_token = keep_or_update_secret(&current.access_token, &incoming.access_token);
    let refresh_token = keep_or_update_secret(&current.refresh_token, &incoming.refresh_token);
    let request_headers_json =
        keep_or_update_secret(&current.request_headers_json, &incoming.request_headers_json);
    let login_password = keep_or_update_secret(&current.login_password, &incoming.login_password);
    let login_phone = if incoming.login_phone.is_empty() {
        current.login_phone.clone()
    } else {
        incoming.login_phone.clone()
    };
    let user_agent = if incoming.user_agent.is_empty() {
        current.user_agent.clone()
    } else {
        incoming.user_agent.clone()
    };

    let credentials_changed = cookie != current.cookie
        || access_token != current.access_token
        || refresh_token != current.refresh_token
        || user_agent != current.user_agent
        || request_headers_json != current.request_headers_json
        || login_phone != current.login_phone
        || login_password != current.login_password;

    let token_expires_at = if credentials_changed {
        incoming.token_expires_at.or_else(|| {
            let t = if !access_token.is_empty() {
                access_token.as_str()
            } else {
                ""
            };
            if t.is_empty() {
                None
            } else {
                crate::auth::token_expires_at(t).map(|f| f as i64)
            }
        })
    } else {
        incoming.token_expires_at.or(current.token_expires_at)
    };

    let auth_generation = if credentials_changed {
        current.auth_generation.saturating_add(1).max(1)
    } else if incoming.auth_generation > 0 {
        incoming.auth_generation
    } else {
        current.auth_generation
    };

    let auth_state = if credentials_changed {
        if incoming.auth_state != "unknown" && !incoming.auth_state.is_empty() {
            incoming.auth_state.clone()
        } else {
            "valid".to_string()
        }
    } else if incoming.auth_state != "unknown" && !incoming.auth_state.is_empty() {
        incoming.auth_state.clone()
    } else {
        current.auth_state.clone()
    };

    AccountCredential {
        name: incoming.name.clone(),
        cookie,
        access_token,
        refresh_token,
        token_expires_at,
        auth_state,
        auth_generation,
        last_refreshed_at: if !incoming.last_refreshed_at.is_empty() {
            incoming.last_refreshed_at.clone()
        } else {
            current.last_refreshed_at.clone()
        },
        consecutive_auth_failures: if credentials_changed {
            0
        } else if incoming.consecutive_auth_failures != 0 {
            incoming.consecutive_auth_failures
        } else {
            current.consecutive_auth_failures
        },
        relogin_cooldown_until: if credentials_changed {
            String::new()
        } else if !incoming.relogin_cooldown_until.is_empty() {
            incoming.relogin_cooldown_until.clone()
        } else {
            current.relogin_cooldown_until.clone()
        },
        user_uid: if !incoming.user_uid.is_empty() {
            incoming.user_uid.clone()
        } else {
            current.user_uid.clone()
        },
        user_agent,
        request_headers_json,
        import_method: if incoming.import_method.is_empty() {
            current.import_method.clone()
        } else {
            incoming.import_method.clone()
        },
        login_phone,
        login_password,
        enabled: incoming.enabled,
        user_type: incoming.user_type.or(current.user_type),
        rank: incoming.rank.or(current.rank),
        last_price: incoming.last_price.or(current.last_price),
        surplus_num: incoming.surplus_num.or(current.surplus_num),
        fail_count: if credentials_changed {
            0
        } else if incoming.fail_count != 0 {
            incoming.fail_count
        } else {
            current.fail_count
        },
        last_error: if credentials_changed {
            String::new()
        } else if !incoming.last_error.is_empty() {
            incoming.last_error.clone()
        } else {
            current.last_error.clone()
        },
        cooldown_until: if credentials_changed {
            String::new()
        } else if !incoming.cooldown_until.is_empty() {
            incoming.cooldown_until.clone()
        } else {
            current.cooldown_until.clone()
        },
        last_checked_at: if !incoming.last_checked_at.is_empty() {
            incoming.last_checked_at.clone()
        } else {
            current.last_checked_at.clone()
        },
    }
}

fn value_to_i64(val: &Value) -> Option<i64> {
    val.as_i64()
        .or_else(|| val.as_f64().map(|f| f as i64))
        .or_else(|| val.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn value_to_f64(val: &Value) -> Option<f64> {
    val.as_f64()
        .or_else(|| val.as_i64().map(|i| i as f64))
        .or_else(|| val.as_str().and_then(|s| s.parse::<f64>().ok()))
}

fn mask_token_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() >= 8 {
        let head: String = chars[..2].iter().collect();
        let tail: String = chars[chars.len() - 2..].iter().collect();
        format!("{head}*****{tail}")
    } else {
        "*****".to_string()
    }
}

fn is_sensitive_query_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "key", "sign", "secret", "token", "pwd", "pass", "auth", "order", "uid", "user", "app",
        "no", "id",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn mask_proxy_api_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let mut base = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or(""));
        if let Some(port) = parsed.port() {
            base.push_str(&format!(":{port}"));
        }
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if !pairs.is_empty() {
            base.push_str(parsed.path());
            let mut masked_any = false;
            let masked_pairs: Vec<String> = pairs
                .iter()
                .map(|(k, v)| {
                    if is_sensitive_query_key(k) || v.chars().count() >= 6 {
                        masked_any = true;
                        format!("{k}={}", mask_token_value(v))
                    } else {
                        format!("{k}={v}")
                    }
                })
                .collect();
            if !masked_any {
                if let Some((k, v)) = pairs.first() {
                    let mut fallback = masked_pairs;
                    fallback[0] = format!("{k}={}", mask_token_value(v));
                    return format!("{base}?{}", fallback.join("&"));
                }
            }
            return format!("{base}?{}", masked_pairs.join("&"));
        }

        let segments: Vec<&str> = parsed.path().split('/').collect();
        let mut masked_seg = false;
        let rebuilt: Vec<String> = segments
            .into_iter()
            .map(|seg| {
                if seg.chars().count() >= 8 {
                    masked_seg = true;
                    mask_token_value(seg)
                } else {
                    seg.to_string()
                }
            })
            .collect();
        if masked_seg {
            return format!("{base}{}", rebuilt.join("/"));
        }
        return format!("{base}{}?*****", parsed.path());
    }
    mask_token_value(trimmed)
}

fn mask_proxy_line(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        if let Some((_, host_part)) = rest.rsplit_once('@') {
            return format!("{scheme}://*****:*****@{host_part}");
        }
        if let Some((host, port)) = rest.rsplit_once(':') {
            return format!("{scheme}://{}*****:{port}", host.chars().take(3).collect::<String>());
        }
        return format!("{scheme}://*****");
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() >= 4 {
        return format!("{}:{}:*****:*****", parts[0], parts[1]);
    }
    if let Some((host, port)) = trimmed.rsplit_once(':') {
        return format!("{}*****:{port}", host.chars().take(3).collect::<String>());
    }
    mask_token_value(trimmed)
}

fn mask_secret_setting(key: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match key {
        "proxy_api_url" => mask_proxy_api_url(trimmed),
        "proxy_pool" => trimmed
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(mask_proxy_line)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => mask_token_value(trimmed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_redaction_and_account_encryption_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let mut base = AppSettings::default();
        base.data_dir = dir.path().to_path_buf();
        base.output_dir = dir.path().join("out");

        let public = store
            .update_settings(
                &base,
                &json!({
                    "proxy_mode": "api",
                    "proxy_pool": "socks5://u:p@127.0.0.1:1080",
                    "proxy_api_url": "https://api.example.com/getip?key=abcdef123456&num=1",
                    "shenlong_whitelist_key": "slkey987654",
                    "max_download_workers": 6
                }),
            )
            .unwrap();
        assert_eq!(public["proxy_pool"], "socks5://*****:*****@127.0.0.1:1080");
        assert_eq!(public["has_proxy_pool"], true);
        assert_eq!(public["proxy_pool_count"], 1);
        assert_eq!(
            public["proxy_api_url"],
            "https://api.example.com/getip?key=ab*****56&num=1"
        );
        assert_eq!(public["has_proxy_api_url"], true);
        assert_eq!(public["shenlong_whitelist_key"], "sl*****54");
        assert_eq!(public["has_shenlong_whitelist_key"], true);
        assert_eq!(public["max_download_workers"], 6);

        // Sending masked values or "***" back does not overwrite stored secrets
        let masked_api = public["proxy_api_url"].as_str().unwrap().to_string();
        let _ = store
            .update_settings(
                &base,
                &json!({
                    "proxy_pool": public["proxy_pool"],
                    "proxy_api_url": masked_api,
                    "shenlong_whitelist_key": "*****",
                    "concurrency": 3
                }),
            )
            .unwrap();
        let effective = store.effective_settings(&base).unwrap();
        assert_eq!(effective.proxy_pool, "socks5://u:p@127.0.0.1:1080");
        assert_eq!(
            effective.proxy_api_url,
            "https://api.example.com/getip?key=abcdef123456&num=1"
        );
        assert_eq!(effective.shenlong_whitelist_key, "slkey987654");
        assert_eq!(effective.concurrency, 3);

        // Explicitly clearing a secret sets it to empty
        let cleared = store
            .update_settings(&base, &json!({ "shenlong_whitelist_key": "" }))
            .unwrap();
        assert_eq!(cleared["shenlong_whitelist_key"], "");
        assert_eq!(cleared["has_shenlong_whitelist_key"], false);

        // Account roundtrip & secret masking
        let saved = store
            .upsert_account(AccountCredential {
                name: "vip-1".to_string(),
                access_token: "jwt.token.value".to_string(),
                login_phone: "13800138000".to_string(),
                login_password: "secret".to_string(),
                enabled: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.access_token, "jwt.token.value");
        assert_eq!(saved.to_public_json()["access_token"], "***");

        // Editing enabled with masked token preserves real token
        let updated = store
            .upsert_account(AccountCredential {
                name: "vip-1".to_string(),
                access_token: "***".to_string(),
                enabled: false,
                ..Default::default()
            })
            .unwrap();
        assert!(!updated.enabled);
        assert_eq!(updated.access_token, "jwt.token.value");
    }

    #[test]
    fn sqlite_migrates_legacy_accounts_schema_preserving_encrypted_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("stzy-desktop.db");
        let vault_path = crate::crypto::CredentialVault::default_key_path(dir.path());
        let vault = crate::crypto::CredentialVault::load_or_create(&vault_path).unwrap();

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE accounts (
                    name TEXT PRIMARY KEY,
                    cookie TEXT NOT NULL DEFAULT '',
                    access_token TEXT NOT NULL DEFAULT '',
                    user_agent TEXT NOT NULL DEFAULT '',
                    request_headers_json TEXT NOT NULL DEFAULT '',
                    import_method TEXT NOT NULL DEFAULT '',
                    login_phone TEXT NOT NULL DEFAULT '',
                    login_password TEXT NOT NULL DEFAULT '',
                    enabled INTEGER NOT NULL DEFAULT 1,
                    user_type INTEGER,
                    rank INTEGER,
                    last_price REAL,
                    surplus_num INTEGER,
                    fail_count INTEGER NOT NULL DEFAULT 0,
                    last_error TEXT NOT NULL DEFAULT '',
                    cooldown_until TEXT NOT NULL DEFAULT '',
                    last_checked_at TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                "#,
            )
            .unwrap();
            conn.execute(
                r#"
                INSERT INTO accounts (
                    name, cookie, access_token, login_phone, login_password, enabled,
                    created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, 1, '2026-01-01T00:00:00', '2026-01-01T00:00:00')
                "#,
                rusqlite::params![
                    "legacy-vip",
                    vault.encrypt("ACCESS_TOKEN=legacy.tok.sig").unwrap(),
                    vault.encrypt("legacy.tok.sig").unwrap(),
                    "13900139000",
                    vault.encrypt("139000").unwrap(),
                ],
            )
            .unwrap();
        }

        let store = SqliteStore::open(dir.path()).unwrap();
        let loaded = store.get_account("legacy-vip").unwrap().unwrap();
        assert_eq!(loaded.access_token, "legacy.tok.sig");
        assert_eq!(loaded.login_phone, "13900139000");
        assert_eq!(loaded.login_password, "139000");
        assert_eq!(loaded.auth_state, "unknown");
        assert!(loaded.can_auto_relogin());
    }
}
