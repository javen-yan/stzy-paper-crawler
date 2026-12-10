use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use rand::Rng;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::auth::{
    account_from_phone_login_response_with_context, build_account_headers,
    build_phone_login_payload, cookie_with_access_token, extract_user_type, extract_user_uid,
    format_expiry_error_if_expired, has_non_token_session_cookies, merge_cookie_pairs,
    recommended_refresh_lead_secs, token_expires_at, token_from_cookie_header,
};
use crate::error::{
    is_auth_expired_payload, is_deterministic_login_failure, AppError, AppResult,
};
use crate::models::{AccountCredential, AppSettings};
use crate::proxy::ProxyPool;
use crate::store::SqliteStore;

pub type AccountEventEmitter = Arc<dyn Fn(&str, Value) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum EnsureMode {
    /// Fast path: trust recent local verification (`<= 5m`) if token is not expiring/expired.
    Fast,
    /// Forces a live `user/detail` probe against the server (used by manual verify, keeper, wake).
    ForceProbe,
    /// Triggered by a runtime 401 / auth error; checks `auth_generation` / `failed_token` to deduplicate.
    OnAuthError {
        failed_generation: i64,
        failed_token: String,
    },
}

#[derive(Debug, Clone)]
pub enum EnsureOutcome {
    Ready(AccountCredential),
    TransientError(String),
    ReauthRequired(String),
}

struct RefreshingGuard {
    set: Arc<Mutex<HashSet<String>>>,
    name: String,
    manager: AccountCredentialManager,
}

impl Drop for RefreshingGuard {
    fn drop(&mut self) {
        self.set.lock().remove(&self.name);
        self.manager.emit_accounts_updated();
    }
}

#[derive(Clone)]
pub struct AccountCredentialManager {
    pub base_settings: AppSettings,
    pub store: SqliteStore,
    direct_client: reqwest::Client,
    refreshing: Arc<Mutex<HashSet<String>>>,
    emitter: Arc<Mutex<Option<AccountEventEmitter>>>,
    keeper_cancel: CancellationToken,
}

impl AccountCredentialManager {
    pub fn new(base_settings: AppSettings, store: SqliteStore) -> Self {
        let direct_client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(25))
            .pool_max_idle_per_host(4)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_settings,
            store,
            direct_client,
            refreshing: Arc::new(Mutex::new(HashSet::new())),
            emitter: Arc::new(Mutex::new(None)),
            keeper_cancel: CancellationToken::new(),
        }
    }

    pub fn set_event_emitter(&self, emitter: AccountEventEmitter) {
        *self.emitter.lock() = Some(emitter);
    }

    pub fn stop_keeper(&self) {
        self.keeper_cancel.cancel();
    }

    fn effective_settings(&self) -> AppSettings {
        let mut s = self
            .store
            .effective_settings(&self.base_settings)
            .unwrap_or_else(|_| self.base_settings.clone());
        s.data_dir = self.base_settings.data_dir.clone();
        s
    }

    pub fn is_refreshing(&self, name: &str) -> bool {
        self.refreshing.lock().contains(name)
    }

    pub fn account_health_summary(&self) -> (usize, usize, usize) {
        let Ok(accounts) = self.store.list_accounts() else {
            return (0, 0, 0);
        };
        let mut total_enabled = 0usize;
        let mut reauth_required = 0usize;
        let mut expiring_manual = 0usize;
        for acc in &accounts {
            if !acc.enabled {
                continue;
            }
            total_enabled += 1;
            let state = acc.computed_auth_state(self.is_refreshing(&acc.name));
            if matches!(state, "reauth_required" | "vault_error") {
                reauth_required += 1;
            } else if state == "expiring" && !acc.can_auto_relogin() {
                expiring_manual += 1;
            }
        }
        (total_enabled, reauth_required, expiring_manual)
    }

    pub fn public_accounts_json(&self) -> AppResult<Vec<Value>> {
        let accounts = self.store.list_accounts()?;
        let mut uid_counts: HashMap<String, usize> = HashMap::new();
        for acc in &accounts {
            if acc.enabled && !acc.user_uid.trim().is_empty() {
                *uid_counts.entry(acc.user_uid.trim().to_string()).or_insert(0) += 1;
            }
        }
        let refreshing_snapshot: HashSet<String> = self.refreshing.lock().clone();
        Ok(accounts
            .iter()
            .map(|acc| {
                let is_ref = refreshing_snapshot.contains(&acc.name);
                let dup = acc.enabled
                    && !acc.user_uid.trim().is_empty()
                    && uid_counts.get(acc.user_uid.trim()).copied().unwrap_or(0) > 1;
                acc.to_public_json_with_runtime(is_ref, dup)
            })
            .collect())
    }

    pub fn public_accounts_payload(&self) -> AppResult<Value> {
        let items = self.public_accounts_json()?;
        let (total_enabled, reauth_required, expiring_manual) = self.account_health_summary();
        let auth_expired_tasks = self.store.count_auth_expired_tasks().unwrap_or(0);
        Ok(json!({
            "items": items,
            "summary": {
                "total_enabled": total_enabled,
                "reauth_required": reauth_required,
                "expiring_manual": expiring_manual,
                "auth_expired_tasks": auth_expired_tasks,
            }
        }))
    }

    pub fn emit_accounts_updated(&self) {
        let payload = match self.public_accounts_payload() {
            Ok(p) => p,
            Err(_) => return,
        };
        let emitter_opt = self.emitter.lock().clone();
        if let Some(emit) = emitter_opt {
            emit("accounts:updated", payload);
        }
    }

    /// Core single-flight credential validation & renewal entry point.
    pub async fn ensure_ready(
        &self,
        account_name: &str,
        mode: EnsureMode,
        allow_proxy_fallback: bool,
    ) -> EnsureOutcome {
        if matches!(mode, EnsureMode::Fast) {
            if let Ok(Some(acc)) = self.store.get_account(account_name) {
                if !acc.enabled {
                    return EnsureOutcome::ReauthRequired("账号已停用".to_string());
                }
                if acc.auth_state == "vault_error" {
                    return EnsureOutcome::ReauthRequired(acc.last_error);
                }
                if is_fast_valid(&acc) {
                    return EnsureOutcome::Ready(acc);
                }
            }
        }

        let lock = self.store.auth_lock(account_name);
        let _auth_guard = lock.lock().await;

        let mut latest = match self.store.get_account(account_name) {
            Ok(Some(acc)) => acc,
            Ok(None) => return EnsureOutcome::ReauthRequired("账号不存在".to_string()),
            Err(err) => return EnsureOutcome::TransientError(err.user_message()),
        };

        if !latest.enabled {
            return EnsureOutcome::ReauthRequired("账号已停用".to_string());
        }
        if latest.auth_state == "vault_error" {
            return EnsureOutcome::ReauthRequired(latest.last_error);
        }

        // Single-flight deduplication: if another worker already refreshed this account, reuse it.
        if let EnsureMode::OnAuthError {
            failed_generation,
            ref failed_token,
        } = mode
        {
            let current_token = latest.effective_token();
            let generation_advanced = latest.auth_generation > failed_generation;
            let token_changed = !failed_token.is_empty()
                && !current_token.is_empty()
                && current_token != *failed_token;
            if (generation_advanced || token_changed)
                && latest.auth_state == "valid"
                && !latest.is_token_expired()
            {
                return EnsureOutcome::Ready(latest);
            }
        }

        if matches!(mode, EnsureMode::Fast) && is_fast_valid(&latest) {
            return EnsureOutcome::Ready(latest);
        }

        if latest.auth_state == "reauth_required" && !matches!(mode, EnsureMode::ForceProbe) {
            let reason = if latest.last_error.is_empty() {
                "登录凭证已失效，请重新登录".to_string()
            } else {
                latest.last_error.clone()
            };
            return EnsureOutcome::ReauthRequired(reason);
        }

        {
            self.refreshing.lock().insert(account_name.to_string());
        }
        self.emit_accounts_updated();
        let _refresh_guard = RefreshingGuard {
            set: self.refreshing.clone(),
            name: account_name.to_string(),
            manager: self.clone(),
        };

        let settings = self.effective_settings();

        // Step 1: Probe existing token if not forced to re-auth by a live 401 and not near expiry.
        let token_candidate = latest.effective_token();
        let can_probe_existing = !matches!(mode, EnsureMode::OnAuthError { .. })
            && !token_candidate.is_empty()
            && format_expiry_error_if_expired(&token_candidate).is_none()
            && !needs_pre_refresh(&latest);

        if can_probe_existing {
            match self
                .probe_account_direct(&settings, &latest, allow_proxy_fallback)
                .await
            {
                Ok((detail, set_cookies)) => {
                    if !set_cookies.is_empty() {
                        let _ = self.store.merge_account_cookies(&latest.name, &set_cookies);
                    }
                    let uid = extract_user_uid(&detail, &token_candidate);
                    let utype = extract_user_type(&detail);
                    if let Ok(saved) = self.store.mark_account_verified(
                        &latest.name,
                        if uid.is_empty() { None } else { Some(uid.as_str()) },
                        utype,
                    ) {
                        latest = saved;
                    }
                    return EnsureOutcome::Ready(latest);
                }
                Err(err) if err.requires_login() => {
                    tracing::info!("账号 {} 探活返回登录失效，准备自动续期", latest.name);
                }
                Err(err) => {
                    // Network/proxy transient errors must NOT trigger re-login or clear valid tokens.
                    return EnsureOutcome::TransientError(err.user_message());
                }
            }
        }

        // Step 2 (L1/L2): Attempt non-password cookie/session refresh if non-token session cookies exist.
        if has_non_token_session_cookies(&latest.cookie) {
            if let Some(refreshed) = self
                .try_refresh_from_cookie_direct(&settings, &latest, allow_proxy_fallback)
                .await
            {
                return EnsureOutcome::Ready(refreshed);
            }
        }

        // Step 3 (L3): Silent phone + password re-login when bound.
        if !latest.login_phone.trim().is_empty() {
            if latest.in_relogin_cooldown() && !matches!(mode, EnsureMode::ForceProbe) {
                return EnsureOutcome::TransientError(
                    "登录刷新冷却中，请稍后自动重试".to_string(),
                );
            }

            let pwd_opt = if latest.login_password.is_empty() {
                None
            } else {
                Some(latest.login_password.as_str())
            };

            match self
                .login_with_phone_password_direct(
                    &settings,
                    &latest.login_phone,
                    pwd_opt,
                    &latest.name,
                    &latest.cookie,
                    &latest.user_agent,
                    allow_proxy_fallback,
                )
                .await
            {
                Ok(fresh) => match self.store.save_refreshed_credential(&latest.name, &fresh) {
                    Ok(saved) => return EnsureOutcome::Ready(saved),
                    Err(e) => return EnsureOutcome::TransientError(e.user_message()),
                },
                Err(err) if err.is_transient_network() => {
                    return EnsureOutcome::TransientError(err.user_message());
                }
                Err(err) => {
                    let (code, msg) = match &err {
                        AppError::StzyApi { code, message } | AppError::AuthExpired { code, message } => {
                            (code.as_str(), message.clone())
                        }
                        other => ("", other.user_message()),
                    };
                    let deterministic = is_deterministic_login_failure(code, &msg);
                    let updated = self
                        .store
                        .mark_account_auth_failure(&latest.name, &msg, deterministic, true)
                        .ok();
                    let final_state = updated
                        .as_ref()
                        .map(|a| a.auth_state.as_str())
                        .unwrap_or("cooldown");
                    if final_state == "reauth_required" {
                        return EnsureOutcome::ReauthRequired(msg);
                    }
                    return EnsureOutcome::TransientError(msg);
                }
            }
        }

        // Step 4: Manual import account without auto-relogin capability.
        let reason = "登录凭证已过期，当前导入方式不支持自动续登，请重新导入或绑定手机号密码";
        let _ = self.store.mark_account_reauth_required(&latest.name, reason);
        EnsureOutcome::ReauthRequired(reason.to_string())
    }

    pub async fn probe_auth(
        &self,
        settings: &AppSettings,
        cookie_header: &str,
        access_token: &str,
        user_agent: &str,
        request_headers: &BTreeMap<String, String>,
        allow_proxy_fallback: bool,
    ) -> AppResult<(Value, Vec<(String, String)>)> {
        let probe_acc = AccountCredential {
            name: "probe".to_string(),
            cookie: cookie_header.to_string(),
            access_token: access_token.to_string(),
            user_agent: user_agent.to_string(),
            request_headers_json: serde_json::to_string(request_headers).unwrap_or_default(),
            ..Default::default()
        };
        self.probe_account_direct(settings, &probe_acc, allow_proxy_fallback)
            .await
    }

    async fn probe_account_direct(
        &self,
        settings: &AppSettings,
        account: &AccountCredential,
        allow_proxy_fallback: bool,
    ) -> AppResult<(Value, Vec<(String, String)>)> {
        let headers = build_account_headers(account);
        if !headers.contains_key("token") {
            return Err(AppError::AuthExpired {
                code: "-1".to_string(),
                message: "没有识别到 Token".to_string(),
            });
        }
        let url = resolve_api_url(settings, "/zw-zzw/api/v1/zzw/user/detail");
        self.send_auth_json_request(
            settings,
            reqwest::Method::GET,
            &url,
            None,
            &headers,
            allow_proxy_fallback,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn login_with_phone_password_direct(
        &self,
        settings: &AppSettings,
        phone: &str,
        password: Option<&str>,
        custom_name: &str,
        existing_cookie: &str,
        existing_ua: &str,
        allow_proxy_fallback: bool,
    ) -> AppResult<AccountCredential> {
        let (normalized_phone, login_password, payload) =
            build_phone_login_payload(phone, password)?;
        let mut headers = BTreeMap::new();
        if !existing_ua.trim().is_empty() {
            headers.insert("user-agent".to_string(), existing_ua.trim().to_string());
        }
        let login_url = resolve_api_url(settings, "/zw-auth/oauth/passwordLogin");
        let (response, set_cookies) = self
            .send_auth_json_request(
                settings,
                reqwest::Method::POST,
                &login_url,
                Some(&payload),
                &headers,
                allow_proxy_fallback,
            )
            .await?;
        let mut cred = account_from_phone_login_response_with_context(
            settings,
            &normalized_phone,
            &login_password,
            &response,
            custom_name,
            existing_cookie,
            existing_ua,
            &set_cookies,
        )?;
        if let Ok((detail, probe_cookies)) = self
            .probe_account_direct(settings, &cred, allow_proxy_fallback)
            .await
        {
            if !probe_cookies.is_empty() {
                let merged = merge_cookie_pairs(&cred.cookie, &probe_cookies);
                cred.cookie = cookie_with_access_token(&merged, &cred.access_token);
                cred.request_headers_json =
                    serde_json::to_string(&build_account_headers(&cred))
                        .unwrap_or_else(|_| cred.request_headers_json.clone());
            }
            let uid = extract_user_uid(&detail, &cred.access_token);
            if !uid.is_empty() {
                cred.user_uid = uid;
            }
            if let Some(ut) = extract_user_type(&detail) {
                cred.user_type = Some(ut);
            }
        }
        Ok(cred)
    }

    pub async fn try_refresh_from_cookie_direct(
        &self,
        settings: &AppSettings,
        account: &AccountCredential,
        allow_proxy_fallback: bool,
    ) -> Option<AccountCredential> {
        if account.cookie.trim().is_empty() {
            return None;
        }
        let mut headers = build_account_headers(account);
        headers.remove("token");
        headers.insert(
            "accept".to_string(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
        );
        headers.insert("referer".to_string(), settings.site_base_url.clone());

        let url = format!("{}/layout/paper-lib", settings.site_base_url);
        let resp = self
            .send_raw_with_optional_proxy(
                settings,
                reqwest::Method::GET,
                &url,
                None,
                &headers,
                allow_proxy_fallback,
            )
            .await
            .ok()?;

        if !resp.status().is_success() {
            return None;
        }
        let pairs = extract_response_cookies(&resp);
        if pairs.is_empty() {
            return None;
        }
        let refreshed_cookie = merge_cookie_pairs(&account.cookie, &pairs);
        let refreshed_token = token_from_cookie_header(&refreshed_cookie);
        if refreshed_token.is_empty() || refreshed_token == account.effective_token() {
            return None;
        }

        let mut candidate = account.clone();
        candidate.cookie = cookie_with_access_token(&refreshed_cookie, &refreshed_token);
        candidate.access_token = refreshed_token.clone();
        candidate.token_expires_at = token_expires_at(&refreshed_token).map(|f| f as i64);
        let updated_headers = build_account_headers(&candidate);
        candidate.request_headers_json =
            serde_json::to_string(&updated_headers).unwrap_or_default();

        let (detail, _) = self
            .probe_account_direct(settings, &candidate, allow_proxy_fallback)
            .await
            .ok()?;
        let uid = extract_user_uid(&detail, &refreshed_token);
        if !uid.is_empty() {
            candidate.user_uid = uid;
        }
        if let Some(ut) = extract_user_type(&detail) {
            candidate.user_type = Some(ut);
        }
        self.store
            .save_refreshed_credential(&account.name, &candidate)
            .ok()
    }

    async fn send_auth_json_request(
        &self,
        settings: &AppSettings,
        method: reqwest::Method,
        url: &str,
        json_body: Option<&Value>,
        extra_headers: &BTreeMap<String, String>,
        allow_proxy_fallback: bool,
    ) -> AppResult<(Value, Vec<(String, String)>)> {
        let resp = self
            .send_raw_with_optional_proxy(
                settings,
                method,
                url,
                json_body,
                extra_headers,
                allow_proxy_fallback,
            )
            .await?;

        let status = resp.status();
        let set_cookies = extract_response_cookies(&resp);
        let status_u16 = status.as_u16();
        let text = resp.text().await.map_err(AppError::Http)?;

        if status_u16 == 401 {
            let msg = extract_message_from_body(&text).unwrap_or_else(|| "HTTP 401 未授权".to_string());
            return Err(AppError::AuthExpired {
                code: "401".to_string(),
                message: msg,
            });
        }

        if let Ok(data) = serde_json::from_str::<Value>(&text) {
            let code = match data.get("code") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let message = data
                .get("message")
                .or_else(|| data.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("请求失败")
                .to_string();

            if status_u16 == 403 && is_auth_expired_payload(&code, &message) {
                return Err(AppError::AuthExpired {
                    code: if code.is_empty() { "403".to_string() } else { code },
                    message,
                });
            }
            if !status.is_success() {
                return Err(AppError::Runtime(format!("HTTP {status_u16}: {message}")));
            }
            if code != "200" && code != "0" {
                if is_auth_expired_payload(&code, &message) {
                    return Err(AppError::AuthExpired { code, message });
                }
                return Err(AppError::StzyApi { code, message });
            }
            return Ok((data, set_cookies));
        }

        if !status.is_success() {
            return Err(AppError::Runtime(format!("HTTP {status_u16}")));
        }
        Err(AppError::Runtime("接口未返回合法 JSON".to_string()))
    }

    async fn send_raw_with_optional_proxy(
        &self,
        settings: &AppSettings,
        method: reqwest::Method,
        url: &str,
        json_body: Option<&Value>,
        extra_headers: &BTreeMap<String, String>,
        allow_proxy_fallback: bool,
    ) -> AppResult<reqwest::Response> {
        let header_map = build_auth_header_map(settings, extra_headers);

        let direct_attempt = {
            let mut req = self
                .direct_client
                .request(method.clone(), url)
                .headers(header_map.clone());
            if let Some(body) = json_body {
                req = req.json(body);
            }
            req.send().await
        };

        let mut saved_resp: Option<reqwest::Response> = None;
        let mut saved_err: Option<reqwest::Error> = None;
        match direct_attempt {
            Ok(resp) => {
                let st = resp.status().as_u16();
                if allow_proxy_fallback
                    && settings.proxy_mode.trim().to_lowercase() != "off"
                    && matches!(st, 403 | 429)
                {
                    saved_resp = Some(resp);
                } else {
                    return Ok(resp);
                }
            }
            Err(err) => {
                if allow_proxy_fallback && settings.proxy_mode.trim().to_lowercase() != "off" {
                    saved_err = Some(err);
                } else {
                    return Err(AppError::Http(err));
                }
            }
        }

        let pool = ProxyPool::new(settings.clone(), None);
        if let Ok(mut lease) = pool.acquire_lease("auth").await {
            if let Ok(proxy) = reqwest::Proxy::all(lease.url()) {
                let proxied_client = reqwest::Client::builder()
                    .proxy(proxy)
                    .connect_timeout(Duration::from_secs_f64(settings.connect_timeout.max(3.0)))
                    .timeout(Duration::from_secs_f64(
                        (settings.connect_timeout + settings.read_timeout).max(15.0),
                    ))
                    .build()?;
                let mut req = proxied_client.request(method, url).headers(header_map);
                if let Some(body) = json_body {
                    req = req.json(body);
                }
                match req.send().await {
                    Ok(resp) => {
                        if resp.status().is_success() {
                            lease.mark_success();
                        } else if matches!(
                            resp.status().as_u16(),
                            403 | 407 | 429 | 500 | 502 | 503 | 504
                        ) {
                            lease.mark_failure();
                        }
                        return Ok(resp);
                    }
                    Err(e) => {
                        lease.mark_failure();
                        if let Some(resp) = saved_resp {
                            return Ok(resp);
                        }
                        return Err(AppError::Http(e));
                    }
                }
            }
        }

        if let Some(resp) = saved_resp {
            return Ok(resp);
        }
        if let Some(err) = saved_err {
            return Err(AppError::Http(err));
        }
        Err(AppError::Runtime("直连请求失败且无可用回退代理".to_string()))
    }

    pub async fn verify_all_accounts(&self) -> AppResult<Value> {
        let accounts = self.store.list_accounts()?;
        let sem = Arc::new(Semaphore::new(2));
        let mut handles = Vec::new();
        for acc in accounts {
            if !acc.enabled {
                continue;
            }
            let mgr = self.clone();
            let permit = sem.clone().acquire_owned().await;
            handles.push(tokio::spawn(async move {
                let _p = permit;
                mgr.ensure_ready(&acc.name, EnsureMode::ForceProbe, true).await;
            }));
        }
        for h in handles {
            let _ = h.await;
        }
        self.emit_accounts_updated();
        self.public_accounts_payload()
    }

    /// Starts the background CredentialKeeper task (startup check, 60s scan, wake-from-sleep detection).
    pub fn start_keeper(self: &Arc<Self>) {
        let mgr = self.clone();
        let cancel = self.keeper_cancel.clone();
        tauri::async_runtime::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            mgr.run_keeper_sweep(true).await;

            let mut last_mono = Instant::now();
            let mut last_wall = SystemTime::now();
            let mut prev_alerts: Option<(usize, usize)> = None;

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                }

                let now_mono = Instant::now();
                let now_wall = SystemTime::now();
                let mono_elapsed = now_mono.duration_since(last_mono).as_secs_f64();
                let wall_elapsed = now_wall
                    .duration_since(last_wall)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(mono_elapsed);
                last_mono = now_mono;
                last_wall = now_wall;

                if wall_elapsed - mono_elapsed > 120.0 {
                    tracing::info!(
                        "检测到系统休眠唤醒（墙钟跃迁 {:.0}s），3 秒后执行全量账号巡检",
                        wall_elapsed - mono_elapsed
                    );
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                    }
                    mgr.run_keeper_sweep(true).await;
                } else {
                    mgr.run_keeper_sweep(false).await;
                }

                let (_, reauth, expiring_manual) = mgr.account_health_summary();
                let cur_alerts = (reauth, expiring_manual);
                if prev_alerts != Some(cur_alerts) {
                    prev_alerts = Some(cur_alerts);
                    mgr.emit_accounts_updated();
                }
            }
        });
    }

    async fn run_keeper_sweep(&self, force_all: bool) {
        let Ok(accounts) = self.store.list_accounts() else {
            return;
        };
        let sem = Arc::new(Semaphore::new(2));
        let mut handles = Vec::new();
        let mut idx = 0usize;

        for acc in accounts {
            if self.keeper_cancel.is_cancelled() {
                break;
            }
            if !acc.enabled {
                continue;
            }
            if acc.auth_state == "vault_error" || acc.auth_state == "reauth_required" {
                continue;
            }

            let needs_check = if force_all {
                acc.is_token_expired()
                    || needs_pre_refresh(&acc)
                    || account_checked_age_secs(&acc).map(|a| a > 600).unwrap_or(true)
            } else {
                should_keeper_touch(&acc)
            };

            if !needs_check {
                continue;
            }

            let stagger_ms = (idx as u64).min(5) * 1200;
            idx += 1;
            let mgr = self.clone();
            let cancel = self.keeper_cancel.clone();
            let sem_clone = sem.clone();
            handles.push(tokio::spawn(async move {
                let _permit = tokio::select! {
                    _ = cancel.cancelled() => return,
                    p = sem_clone.acquire_owned() => match p {
                        Ok(p) => p,
                        Err(_) => return,
                    },
                };
                if stagger_ms > 0 {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = tokio::time::sleep(Duration::from_millis(stagger_ms)) => {}
                    }
                }
                // Background keeper NEVER uses paid dynamic proxy fallback.
                let _ = mgr
                    .ensure_ready(&acc.name, EnsureMode::ForceProbe, false)
                    .await;
            }));
        }

        for h in handles {
            let _ = h.await;
        }
    }
}

pub fn resolve_api_url(settings: &AppSettings, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else {
        format!("{}{}", settings.api_base_url, path)
    }
}

pub fn extract_response_cookies(response: &reqwest::Response) -> Vec<(String, String)> {
    response
        .cookies()
        .filter_map(|c| {
            let name = c.name().trim();
            if name.is_empty() {
                return None;
            }
            let expired = c.max_age() == Some(Duration::ZERO);
            let val = if expired {
                String::new()
            } else {
                c.value().trim().to_string()
            };
            Some((name.to_string(), val))
        })
        .collect()
}

fn build_auth_header_map(
    settings: &AppSettings,
    extra_headers: &BTreeMap<String, String>,
) -> HeaderMap {
    let mut merged = BTreeMap::from([
        (
            "accept".to_string(),
            "application/json, text/plain, */*".to_string(),
        ),
        ("content-type".to_string(), "application/json".to_string()),
        ("origin".to_string(), settings.site_base_url.clone()),
        (
            "referer".to_string(),
            format!("{}/layout/paper-lib", settings.site_base_url),
        ),
        ("user-agent".to_string(), settings.user_agent.clone()),
        ("x-plat-type".to_string(), "pt_stw".to_string()),
    ]);
    for (k, v) in extra_headers {
        if !v.is_empty() {
            merged.insert(k.to_lowercase(), v.clone());
        }
    }
    let mut map = HeaderMap::new();
    for (k, v) in merged {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            map.insert(name, val);
        }
    }
    map
}

fn extract_message_from_body(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("message")
        .or_else(|| v.get("msg"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn account_checked_age_secs(account: &AccountCredential) -> Option<i64> {
    let raw = account.last_checked_at.trim();
    if raw.is_empty() {
        return None;
    }
    chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|dt| (chrono::Local::now().naive_local() - dt).num_seconds())
}

fn needs_pre_refresh(account: &AccountCredential) -> bool {
    if !account.can_auto_relogin() {
        return false;
    }
    let Some(rem) = account.token_remaining_seconds() else {
        return account.effective_token().is_empty();
    };
    let lead = recommended_refresh_lead_secs(
        &account.effective_token(),
        account.effective_token_expires_at(),
    );
    rem <= lead
}

fn is_fast_valid(account: &AccountCredential) -> bool {
    if matches!(
        account.auth_state.as_str(),
        "reauth_required" | "vault_error" | "cooldown"
    ) || account.in_cooldown()
    {
        return false;
    }
    let token = account.effective_token();
    if token.is_empty() || format_expiry_error_if_expired(&token).is_some() {
        return false;
    }
    if needs_pre_refresh(account) {
        return false;
    }
    match account_checked_age_secs(account) {
        Some(age) => (0..=300).contains(&age),
        None => false,
    }
}

fn should_keeper_touch(account: &AccountCredential) -> bool {
    if account.auth_state == "cooldown" {
        return !account.in_cooldown();
    }
    if account.can_auto_relogin() && !account.in_relogin_cooldown() {
        let jitter: i64 = rand::thread_rng().gen_range(-60..=60);
        if let Some(rem) = account.token_remaining_seconds() {
            let lead = recommended_refresh_lead_secs(
                &account.effective_token(),
                account.effective_token_expires_at(),
            );
            if rem <= lead + jitter {
                return true;
            }
        } else if account.effective_token().is_empty() {
            return true;
        }
    }
    // Keepalive heartbeat at ~12min (+/- 2min jitter), suppressed by active business requests.
    let heartbeat_secs = 720 + rand::thread_rng().gen_range(-120..=120);
    match account_checked_age_secs(account) {
        Some(age) => age >= heartbeat_secs,
        None => true,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub fn make_jwt(payload: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        format!("{header}.{body}.sig")
    }

    #[allow(dead_code)]
    pub struct MockHttpRequest {
        pub method: String,
        pub path: String,
        pub headers: HashMap<String, String>,
        pub body: String,
    }

    pub struct MockHttpResponse {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl MockHttpResponse {
        pub fn json(status: u16, val: Value) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: val.to_string(),
            }
        }
    }

    pub async fn spawn_mock_server<F>(handler: F) -> (String, Arc<AtomicUsize>)
    where
        F: Fn(MockHttpRequest) -> MockHttpResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                let hits_bg = hits_bg.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;

                    loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let head_str = String::from_utf8_lossy(&buf[..pos]);
                                for line in head_str.lines().skip(1) {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if buf.len() >= end + content_len {
                                break;
                            }
                        }
                    }

                    let Some(end) = header_end else {
                        return;
                    };
                    let head_str = String::from_utf8_lossy(&buf[..end - 4]);
                    let mut lines = head_str.lines();
                    let req_line = lines.next().unwrap_or("");
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_string();
                    let path = parts.next().unwrap_or("/").to_string();
                    let mut headers = HashMap::new();
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
                        }
                    }
                    let body =
                        String::from_utf8_lossy(&buf[end..buf.len().min(end + content_len)])
                            .to_string();

                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    let resp = handler(MockHttpRequest {
                        method,
                        path,
                        headers,
                        body,
                    });
                    let reason = match resp.status {
                        200 => "OK",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        _ => "Error",
                    };
                    let mut raw = format!(
                        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status,
                        reason,
                        resp.body.len()
                    );
                    for (k, v) in resp.headers {
                        raw.push_str(&format!("{k}: {v}\r\n"));
                    }
                    raw.push_str("\r\n");
                    raw.push_str(&resp.body);
                    let _ = stream.write_all(raw.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("http://{addr}"), hits)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn test_settings(dir: &std::path::Path, api_base: &str) -> AppSettings {
        let mut s = AppSettings::default();
        s.data_dir = dir.to_path_buf();
        s.output_dir = dir.join("out");
        s.api_base_url = api_base.to_string();
        s.site_base_url = api_base.to_string();
        s.proxy_mode = "off".to_string();
        s
    }

    #[test]
    fn headers_for_account_keeps_cookie_access_token_in_sync() {
        let acc = AccountCredential {
            name: "sync".to_string(),
            cookie: "sid=xyz; ACCESS_TOKEN=old_tok".to_string(),
            access_token: "new_tok".to_string(),
            ..Default::default()
        };
        let headers = build_account_headers(&acc);
        assert_eq!(headers.get("token").map(String::as_str), Some("new_tok"));
        assert_eq!(
            headers.get("cookie").map(String::as_str),
            Some("sid=xyz; ACCESS_TOKEN=new_tok")
        );
    }

    #[tokio::test]
    async fn single_flight_refresh_deduplicates_concurrent_workers_and_prevents_login_kick_storm() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = crate::proxy::now_unix_secs() as i64;
        let old_tok = make_jwt(json!({ "exp": now + 3600, "iat": now - 60, "id": "u1" }));
        let fresh_tok = make_jwt(json!({ "exp": now + 7200, "iat": now, "id": "u1" }));

        let login_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let login_calls_srv = login_calls.clone();
        let fresh_srv = fresh_tok.clone();

        let (base_url, _) = spawn_mock_server(move |req| {
            if req.path.ends_with("/zw-auth/oauth/passwordLogin") {
                login_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(80));
                return MockHttpResponse::json(
                    200,
                    json!({ "code": 200, "data": { "access_token": fresh_srv } }),
                );
            }
            if req.path.ends_with("/zw-zzw/api/v1/zzw/user/detail") {
                return MockHttpResponse::json(
                    200,
                    json!({ "code": 200, "data": { "id": "u1", "userType": 3 } }),
                );
            }
            MockHttpResponse::json(404, json!({ "code": 404, "message": "not found" }))
        })
        .await;

        let saved = store
            .upsert_account(AccountCredential {
                name: "vip-1".to_string(),
                access_token: old_tok.clone(),
                cookie: format!("ACCESS_TOKEN={old_tok}"),
                login_phone: "13800138000".to_string(),
                login_password: "secret".to_string(),
                enabled: true,
                auth_state: "valid".to_string(),
                auth_generation: 1,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(saved.auth_generation, 1);

        let settings = test_settings(dir.path(), &base_url);
        let mgr = Arc::new(AccountCredentialManager::new(settings, store.clone()));

        let mut joins = Vec::new();
        for _ in 0..8 {
            let m = mgr.clone();
            let tok = old_tok.clone();
            joins.push(tokio::spawn(async move {
                m.ensure_ready(
                    "vip-1",
                    EnsureMode::OnAuthError {
                        failed_generation: 1,
                        failed_token: tok,
                    },
                    false,
                )
                .await
            }));
        }

        let mut results = Vec::new();
        for j in joins {
            results.push(j.await.unwrap());
        }

        assert_eq!(login_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        for outcome in results {
            match outcome {
                EnsureOutcome::Ready(acc) => {
                    assert_eq!(acc.access_token, fresh_tok);
                    assert_eq!(acc.auth_generation, 2);
                }
                other => panic!("expected Ready, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn transient_network_error_does_not_trigger_relogin_or_clear_valid_token() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = crate::proxy::now_unix_secs() as i64;
        let tok = make_jwt(json!({ "exp": now + 3600, "iat": now, "id": "u1" }));

        store
            .upsert_account(AccountCredential {
                name: "vip-net".to_string(),
                access_token: tok.clone(),
                cookie: format!("ACCESS_TOKEN={tok}"),
                login_phone: "13800138000".to_string(),
                login_password: "secret".to_string(),
                enabled: true,
                auth_state: "valid".to_string(),
                ..Default::default()
            })
            .unwrap();

        // Bind then drop listener to guarantee an unreachable local port.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let settings = test_settings(dir.path(), &format!("http://127.0.0.1:{closed_port}"));
        let mgr = AccountCredentialManager::new(settings, store.clone());

        let outcome = mgr.ensure_ready("vip-net", EnsureMode::ForceProbe, false).await;
        assert!(matches!(outcome, EnsureOutcome::TransientError(_)));

        let stored = store.get_account("vip-net").unwrap().unwrap();
        assert_eq!(stored.access_token, tok);
        assert_ne!(stored.auth_state, "reauth_required");
        assert_eq!(stored.consecutive_auth_failures, 0);
    }

    #[tokio::test]
    async fn deterministic_password_error_trips_circuit_breaker_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = crate::proxy::now_unix_secs() as i64;
        let expired_tok = make_jwt(json!({ "exp": now - 120, "id": "u2" }));

        let (base_url, _) = spawn_mock_server(move |req| {
            if req.path.ends_with("/zw-auth/oauth/passwordLogin") {
                return MockHttpResponse::json(
                    200,
                    json!({ "code": 400, "message": "手机号或密码错误" }),
                );
            }
            MockHttpResponse::json(401, json!({ "code": 401, "message": "未登录" }))
        })
        .await;

        store
            .upsert_account(AccountCredential {
                name: "vip-badpwd".to_string(),
                access_token: expired_tok.clone(),
                cookie: format!("ACCESS_TOKEN={expired_tok}"),
                login_phone: "13800138000".to_string(),
                login_password: "wrong".to_string(),
                enabled: true,
                ..Default::default()
            })
            .unwrap();

        let settings = test_settings(dir.path(), &base_url);
        let mgr = AccountCredentialManager::new(settings, store.clone());

        let outcome = mgr
            .ensure_ready("vip-badpwd", EnsureMode::ForceProbe, false)
            .await;
        assert!(matches!(outcome, EnsureOutcome::ReauthRequired(_)));

        let stored = store.get_account("vip-badpwd").unwrap().unwrap();
        assert_eq!(stored.auth_state, "reauth_required");
        assert_eq!(stored.consecutive_auth_failures, 1);
    }

    #[tokio::test]
    async fn verify_account_force_probe_clears_stale_error_and_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = crate::proxy::now_unix_secs() as i64;
        let valid_tok = make_jwt(json!({ "exp": now + 7200, "iat": now, "id": "u99" }));

        let (base_url, _) = spawn_mock_server(move |_req| {
            MockHttpResponse::json(
                200,
                json!({ "code": 200, "data": { "id": "uid-99", "userType": 3 } }),
            )
        })
        .await;

        let future = (chrono::Local::now() + chrono::Duration::seconds(180))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        store
            .upsert_account(AccountCredential {
                name: "vip-recover".to_string(),
                access_token: valid_tok.clone(),
                cookie: format!("ACCESS_TOKEN={valid_tok}"),
                enabled: true,
                auth_state: "cooldown".to_string(),
                fail_count: 2,
                last_error: "旧错误".to_string(),
                cooldown_until: future,
                ..Default::default()
            })
            .unwrap();

        let settings = test_settings(dir.path(), &base_url);
        let mgr = AccountCredentialManager::new(settings, store.clone());

        let outcome = mgr
            .ensure_ready("vip-recover", EnsureMode::ForceProbe, false)
            .await;
        match outcome {
            EnsureOutcome::Ready(acc) => {
                assert_eq!(acc.auth_state, "valid");
                assert_eq!(acc.fail_count, 0);
                assert_eq!(acc.last_error, "");
                assert_eq!(acc.cooldown_until, "");
                assert_eq!(acc.user_uid, "uid-99");
                assert_eq!(acc.user_type, Some(3));
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }
}
