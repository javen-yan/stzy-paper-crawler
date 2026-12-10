use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::auth::manager::{
    extract_response_cookies, AccountCredentialManager, EnsureMode, EnsureOutcome,
};
use crate::auth::{
    account_label_from_auth, build_account_headers, cookie_with_access_token, extract_user_type,
    extract_user_uid, format_expiry_error_if_expired, parse_auth_import, token_expires_at,
    token_from_cookie_header,
};
use crate::error::{is_auth_expired_payload, AppError, AppResult};
use crate::models::{now_iso_seconds, AccountCredential, AppSettings};
use crate::proxy::{ProxyLeaseGuard, ProxyPool};
use crate::store::SqliteStore;

#[derive(Clone)]
pub struct StzyHttpClient {
    pub settings: AppSettings,
    pub store: SqliteStore,
    pub credential_manager: Arc<AccountCredentialManager>,
    pub proxy_pool: Arc<ProxyPool>,
    pub cancel: CancellationToken,
    clients: Arc<Mutex<HashMap<String, reqwest::Client>>>,
    download_clients: Arc<Mutex<HashMap<String, reqwest::Client>>>,
    on_proxy: Arc<dyn Fn(String) + Send + Sync>,
}

impl StzyHttpClient {
    pub fn new(
        settings: AppSettings,
        store: SqliteStore,
        proxy_pool: Option<Arc<ProxyPool>>,
        cancel: Option<CancellationToken>,
        on_proxy: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Self {
        let credential_manager =
            Arc::new(AccountCredentialManager::new(settings.clone(), store.clone()));
        Self::with_credential_manager(
            settings,
            store,
            credential_manager,
            proxy_pool,
            cancel,
            on_proxy,
        )
    }

    pub fn with_credential_manager(
        settings: AppSettings,
        store: SqliteStore,
        credential_manager: Arc<AccountCredentialManager>,
        proxy_pool: Option<Arc<ProxyPool>>,
        cancel: Option<CancellationToken>,
        on_proxy: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Self {
        let pool = proxy_pool.unwrap_or_else(|| ProxyPool::new(settings.clone(), None));
        Self {
            settings,
            store,
            credential_manager,
            proxy_pool: pool,
            cancel: cancel.unwrap_or_default(),
            clients: Arc::new(Mutex::new(HashMap::new())),
            download_clients: Arc::new(Mutex::new(HashMap::new())),
            on_proxy: on_proxy.unwrap_or_else(|| Arc::new(|_| {})),
        }
    }

    fn download_client_for_proxy(&self, proxy_url: &str) -> AppResult<reqwest::Client> {
        {
            let map = self.download_clients.lock();
            if let Some(existing) = map.get(proxy_url) {
                return Ok(existing.clone());
            }
        }
        let connect_dur = Duration::from_secs_f64(self.settings.connect_timeout.max(5.0));
        // Binary file downloads (.zip / .pdf / .docx) must NOT carry a fixed 35s total wall-clock cap,
        // otherwise large ZIP bundles hit reqwest's body deadline and fail with `error decoding response body`.
        // Per-chunk idle timeouts are enforced in `download()` instead.
        let mut builder = reqwest::Client::builder()
            .connect_timeout(connect_dur)
            .tcp_keepalive(Duration::from_secs(30))
            .no_gzip()
            .pool_max_idle_per_host(8);
        if proxy_url.is_empty() {
            builder = builder.no_proxy();
        } else {
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|e| AppError::Validation(format!("代理地址格式不合法 ({proxy_url}): {e}")))?;
            builder = builder.proxy(proxy);
        }
        let client = builder.build()?;
        self.download_clients
            .lock()
            .insert(proxy_url.to_string(), client.clone());
        Ok(client)
    }

    fn client_for_proxy(&self, proxy_url: &str) -> AppResult<reqwest::Client> {
        {
            let map = self.clients.lock();
            if let Some(existing) = map.get(proxy_url) {
                return Ok(existing.clone());
            }
        }
        let connect_dur = Duration::from_secs_f64(self.settings.connect_timeout.max(1.0));
        let total_dur =
            Duration::from_secs_f64((self.settings.connect_timeout + self.settings.read_timeout).max(3.0));
        let mut builder = reqwest::Client::builder()
            .connect_timeout(connect_dur)
            .timeout(total_dur)
            .pool_max_idle_per_host(8);
        if proxy_url.is_empty() {
            builder = builder.no_proxy();
        } else {
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|e| AppError::Validation(format!("代理地址格式不合法 ({proxy_url}): {e}")))?;
            builder = builder.proxy(proxy);
        }
        let client = builder.build()?;
        self.clients
            .lock()
            .insert(proxy_url.to_string(), client.clone());
        Ok(client)
    }

    pub fn base_headers(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                "accept".to_string(),
                "application/json, text/plain, */*".to_string(),
            ),
            ("content-type".to_string(), "application/json".to_string()),
            ("origin".to_string(), self.settings.site_base_url.clone()),
            (
                "referer".to_string(),
                format!("{}/layout/paper-lib", self.settings.site_base_url),
            ),
            ("user-agent".to_string(), self.settings.user_agent.clone()),
            ("x-plat-type".to_string(), "pt_stw".to_string()),
        ])
    }

    pub fn headers_for_account(&self, account: &AccountCredential) -> BTreeMap<String, String> {
        build_account_headers(account)
    }

    pub async fn default_auth_headers(&self) -> AppResult<BTreeMap<String, String>> {
        let schedulable = self.store.schedulable_accounts()?;
        if !schedulable.is_empty() {
            if let Some(acc) = self.store.next_round_robin_account(|_| true)? {
                if let Some(valid_acc) = self.ensure_account_valid(acc).await {
                    return Ok(self.headers_for_account(&valid_acc));
                }
            }
            for acc in schedulable {
                if let Some(valid_acc) = self.ensure_account_valid(acc).await {
                    return Ok(self.headers_for_account(&valid_acc));
                }
            }
        }
        Ok(BTreeMap::new())
    }

    pub fn enabled_account_names(&self) -> Vec<String> {
        self.store
            .schedulable_accounts()
            .map(|list| list.into_iter().map(|a| a.name).collect())
            .unwrap_or_default()
    }

    pub async fn enabled_valid_accounts(&self) -> AppResult<Vec<AccountCredential>> {
        let candidates = self.store.schedulable_accounts()?;
        let mut out = Vec::new();
        for acc in candidates {
            if let Some(valid) = self.ensure_account_valid(acc).await {
                out.push(valid);
            }
        }
        Ok(out)
    }

    pub async fn ensure_account_valid(
        &self,
        account: AccountCredential,
    ) -> Option<AccountCredential> {
        match self
            .credential_manager
            .ensure_ready(&account.name, EnsureMode::Fast, false)
            .await
        {
            EnsureOutcome::Ready(acc) => Some(acc),
            EnsureOutcome::TransientError(_) => {
                // Keep existing unexpired token on transient network error.
                if !account.effective_token().is_empty() && !account.is_token_expired() {
                    Some(account)
                } else {
                    None
                }
            }
            EnsureOutcome::ReauthRequired(_) => None,
        }
    }

    pub async fn probe_auth(
        &self,
        cookie_header: &str,
        access_token: &str,
        user_agent: &str,
        request_headers: &BTreeMap<String, String>,
    ) -> AppResult<Value> {
        let (val, _) = self
            .credential_manager
            .probe_auth(
                &self.settings,
                cookie_header,
                access_token,
                user_agent,
                request_headers,
                true,
            )
            .await?;
        Ok(val)
    }

    pub async fn refresh_account_from_cookie(
        &self,
        account: &mut AccountCredential,
        persist: bool,
    ) -> bool {
        if persist {
            if let Some(refreshed) = self
                .credential_manager
                .try_refresh_from_cookie_direct(&self.settings, account, true)
                .await
            {
                *account = refreshed;
                return true;
            }
            return false;
        }
        // Non-persisted probe used during import
        if account.cookie.is_empty() {
            return false;
        }
        let mut headers = self.headers_for_account(account);
        headers.remove("token");
        headers.insert(
            "accept".to_string(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
        );
        headers.insert("referer".to_string(), self.settings.site_base_url.clone());

        let url = format!("{}/layout/paper-lib", self.settings.site_base_url);
        let Ok((resp, mut lease)) = self
            .send_once(reqwest::Method::GET, &url, None, &headers, "")
            .await
        else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        let pairs = extract_response_cookies(&resp);
        if pairs.is_empty() {
            return false;
        }
        let refreshed_cookie = crate::auth::merge_cookie_pairs(&account.cookie, &pairs);
        if !lease.is_empty() {
            let p_url = lease.url().to_string();
            lease.mark_success();
            (self.on_proxy)(p_url);
        }
        let refreshed_token = token_from_cookie_header(&refreshed_cookie);
        if refreshed_token.is_empty() {
            return false;
        }
        if self
            .probe_auth(
                &refreshed_cookie,
                &refreshed_token,
                &account.user_agent,
                &account.request_headers(),
            )
            .await
            .is_err()
        {
            return false;
        }
        account.cookie = cookie_with_access_token(&refreshed_cookie, &refreshed_token);
        account.access_token = refreshed_token;
        let updated_headers = self.headers_for_account(account);
        account.request_headers_json =
            serde_json::to_string(&updated_headers).unwrap_or_default();
        account.last_checked_at = now_iso_seconds();
        true
    }

    pub async fn login_with_phone_password(
        &self,
        phone: &str,
        password: Option<&str>,
        custom_name: &str,
    ) -> AppResult<AccountCredential> {
        self.credential_manager
            .login_with_phone_password_direct(
                &self.settings,
                phone,
                password,
                custom_name,
                "",
                "",
                true,
            )
            .await
    }

    pub async fn credential_from_import(
        &self,
        raw_value: &str,
        custom_name: &str,
    ) -> AppResult<AccountCredential> {
        let mut parsed = parse_auth_import(raw_value)?;
        if !parsed.cookie.is_empty() && parsed.access_token.is_empty() {
            let mut probe = AccountCredential {
                name: "probe".to_string(),
                cookie: parsed.cookie.clone(),
                user_agent: parsed.user_agent.clone(),
                request_headers_json: serde_json::to_string(&parsed.request_headers)?,
                ..Default::default()
            };
            if self.refresh_account_from_cookie(&mut probe, false).await {
                parsed.cookie = probe.cookie.clone();
                parsed.access_token = probe.access_token.clone();
                parsed.request_headers = probe.request_headers();
            }
        }
        let token = if !parsed.access_token.is_empty() {
            parsed.access_token.clone()
        } else {
            token_from_cookie_header(&parsed.cookie)
        };
        if token.is_empty() {
            return Err(AppError::Validation(
                "没有识别到 Token，请重新复制网页 Console 脚本输出或 cURL".to_string(),
            ));
        }
        let expired_text = format_expiry_error_if_expired(&token);
        let detail = match self
            .probe_auth(
                &parsed.cookie,
                &parsed.access_token,
                &parsed.user_agent,
                &parsed.request_headers,
            )
            .await
        {
            Ok(d) => d,
            Err(err) => {
                if let Some(exp_str) = expired_text {
                    return Err(AppError::Validation(format!(
                        "Token 已于 {exp_str} 过期，官网用户信息接口也验证失败；请重新登录网页后再复制"
                    )));
                }
                return Err(AppError::Validation(format!(
                    "官网用户信息接口验证失败：{}",
                    err.user_message()
                )));
            }
        };

        let label = if !custom_name.trim().is_empty() {
            custom_name.trim().to_string()
        } else {
            let auto = account_label_from_auth(&parsed.cookie, &parsed.access_token);
            if auto.is_empty() {
                "手动导入账号".to_string()
            } else {
                auto
            }
        };

        let now = now_iso_seconds();
        let uid = extract_user_uid(&detail, &token);
        let user_type = extract_user_type(&detail);
        let exp = token_expires_at(&token).map(|f| f as i64);

        Ok(AccountCredential {
            name: label,
            cookie: parsed.cookie,
            access_token: parsed.access_token,
            token_expires_at: exp,
            auth_state: "valid".to_string(),
            auth_generation: 1,
            last_refreshed_at: now.clone(),
            user_uid: uid,
            user_type,
            user_agent: parsed.user_agent,
            request_headers_json: serde_json::to_string(&parsed.request_headers)?,
            import_method: parsed.import_method,
            enabled: true,
            last_checked_at: now,
            ..Default::default()
        })
    }

    pub fn resolve_url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{}{}", self.settings.api_base_url, path)
        }
    }

    async fn send_once(
        &self,
        method: reqwest::Method,
        url: &str,
        json_body: Option<&Value>,
        extra_headers: &BTreeMap<String, String>,
        resource_name: &str,
    ) -> AppResult<(reqwest::Response, ProxyLeaseGuard)> {
        if self.cancel.is_cancelled() {
            return Err(AppError::RequestStopped);
        }
        let mut lease = tokio::select! {
            _ = self.cancel.cancelled() => return Err(AppError::RequestStopped),
            res = self.proxy_pool.acquire_lease(resource_name) => res?,
        };
        let client = match self.client_for_proxy(lease.url()) {
            Ok(c) => c,
            Err(e) => {
                lease.mark_failure();
                return Err(e);
            }
        };

        let mut merged_headers = self.base_headers();
        for (k, v) in extra_headers {
            merged_headers.insert(k.to_lowercase(), v.clone());
        }
        let header_map = to_header_map(&merged_headers);

        let mut req = client.request(method, url).headers(header_map);
        if let Some(body) = json_body {
            req = req.json(body);
        }

        let send_res = tokio::select! {
            _ = self.cancel.cancelled() => {
                return Err(AppError::RequestStopped);
            }
            r = req.send() => r,
        };

        let resp = match send_res {
            Ok(r) => r,
            Err(e) => {
                lease.mark_failure();
                return Err(AppError::Http(e));
            }
        };

        let status = resp.status().as_u16();
        // Do NOT penalize proxy on HTTP 401 (auth expiry is an account issue, not a proxy failure).
        if matches!(status, 403 | 407 | 429 | 500 | 502 | 503 | 504) {
            lease.mark_failure();
        }
        Ok((resp, lease))
    }

    async fn send_with_retries(
        &self,
        method: reqwest::Method,
        url: &str,
        json_body: Option<&Value>,
        headers: Option<&BTreeMap<String, String>>,
        resource_name: &str,
    ) -> AppResult<Value> {
        if let Some(h) = headers {
            return self
                .send_with_explicit_headers(method, url, json_body, h, resource_name)
                .await;
        }

        let schedulable = self.store.schedulable_accounts()?;
        if schedulable.is_empty() {
            let empty = BTreeMap::new();
            return self
                .send_with_explicit_headers(method, url, json_body, &empty, resource_name)
                .await;
        }

        let mut ordered: Vec<AccountCredential> = Vec::with_capacity(schedulable.len());
        if let Some(first) = self.store.next_round_robin_account(|_| true)? {
            ordered.push(first.clone());
            for acc in schedulable {
                if acc.name != first.name {
                    ordered.push(acc);
                }
            }
        } else {
            ordered = schedulable;
        }

        let mut last_auth_err: Option<AppError> = None;
        for acc in ordered {
            if self.cancel.is_cancelled() {
                return Err(AppError::RequestStopped);
            }
            let ready = match self
                .credential_manager
                .ensure_ready(&acc.name, EnsureMode::Fast, false)
                .await
            {
                EnsureOutcome::Ready(ready_acc) => ready_acc,
                EnsureOutcome::ReauthRequired(reason) => {
                    last_auth_err = Some(AppError::AuthExpired {
                        code: "401".to_string(),
                        message: reason,
                    });
                    continue;
                }
                EnsureOutcome::TransientError(reason) => {
                    if !acc.effective_token().is_empty() && !acc.is_token_expired() {
                        acc
                    } else {
                        last_auth_err = Some(AppError::Runtime(reason));
                        continue;
                    }
                }
            };

            match self
                .send_for_account_url(&ready, method.clone(), url, json_body, resource_name)
                .await
            {
                Ok((val, _)) => return Ok(val),
                Err(err) if err.is_cancelled() => return Err(err),
                Err(err) if err.requires_login() => {
                    last_auth_err = Some(err);
                    continue;
                }
                Err(err) => return Err(err),
            }
        }

        Err(last_auth_err.unwrap_or_else(|| AppError::AuthExpired {
            code: "401".to_string(),
            message: "所有可用账号登录态均已失效，请重新登录或补充可用账号".to_string(),
        }))
    }

    pub async fn send_for_account(
        &self,
        account: &AccountCredential,
        method: reqwest::Method,
        path: &str,
        json_body: Option<&Value>,
        resource_name: &str,
    ) -> AppResult<(Value, AccountCredential)> {
        let url = self.resolve_url(path);
        self.send_for_account_url(account, method, &url, json_body, resource_name)
            .await
    }

    async fn send_for_account_url(
        &self,
        account: &AccountCredential,
        method: reqwest::Method,
        url: &str,
        json_body: Option<&Value>,
        resource_name: &str,
    ) -> AppResult<(Value, AccountCredential)> {
        let headers = self.headers_for_account(account);
        match self
            .send_with_explicit_headers_with_cookies(
                method.clone(),
                url,
                json_body,
                &headers,
                resource_name,
            )
            .await
        {
            Ok((val, set_cookies)) => {
                if !set_cookies.is_empty() {
                    let _ = self.store.merge_account_cookies(&account.name, &set_cookies);
                }
                let _ = self.store.mark_account_activity(&account.name);
                let latest = self
                    .store
                    .get_account(&account.name)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| account.clone());
                Ok((val, latest))
            }
            Err(err) if err.requires_login() => {
                let outcome = self
                    .credential_manager
                    .ensure_ready(
                        &account.name,
                        EnsureMode::OnAuthError {
                            failed_generation: account.auth_generation,
                            failed_token: account.effective_token(),
                        },
                        false,
                    )
                    .await;
                match outcome {
                    EnsureOutcome::Ready(refreshed) => {
                        let retry_headers = self.headers_for_account(&refreshed);
                        let (val, set_cookies) = self
                            .send_with_explicit_headers_with_cookies(
                                method,
                                url,
                                json_body,
                                &retry_headers,
                                resource_name,
                            )
                            .await?;
                        if !set_cookies.is_empty() {
                            let _ = self
                                .store
                                .merge_account_cookies(&refreshed.name, &set_cookies);
                        }
                        let _ = self.store.mark_account_activity(&refreshed.name);
                        let latest = self
                            .store
                            .get_account(&refreshed.name)
                            .ok()
                            .flatten()
                            .unwrap_or(refreshed);
                        Ok((val, latest))
                    }
                    EnsureOutcome::ReauthRequired(reason) => Err(AppError::AuthExpired {
                        code: "401".to_string(),
                        message: reason,
                    }),
                    EnsureOutcome::TransientError(reason) => Err(AppError::Runtime(reason)),
                }
            }
            Err(err) => Err(err),
        }
    }

    async fn send_with_explicit_headers(
        &self,
        method: reqwest::Method,
        url: &str,
        json_body: Option<&Value>,
        resolved_headers: &BTreeMap<String, String>,
        resource_name: &str,
    ) -> AppResult<Value> {
        let (val, _) = self
            .send_with_explicit_headers_with_cookies(
                method,
                url,
                json_body,
                resolved_headers,
                resource_name,
            )
            .await?;
        Ok(val)
    }

    async fn send_with_explicit_headers_with_cookies(
        &self,
        method: reqwest::Method,
        url: &str,
        json_body: Option<&Value>,
        resolved_headers: &BTreeMap<String, String>,
        resource_name: &str,
    ) -> AppResult<(Value, Vec<(String, String)>)> {
        let max_attempts = self.settings.max_retries.max(1);
        let mut last_err: Option<AppError> = None;

        for attempt in 0..max_attempts {
            if self.cancel.is_cancelled() {
                return Err(AppError::RequestStopped);
            }
            match self
                .send_once(
                    method.clone(),
                    url,
                    json_body,
                    resolved_headers,
                    resource_name,
                )
                .await
            {
                Ok((resp, mut lease)) => {
                    let status = resp.status();
                    let status_u16 = status.as_u16();
                    if matches!(status_u16, 429 | 500 | 502 | 503 | 504)
                        && attempt + 1 < max_attempts
                    {
                        lease.mark_failure();
                        last_err = Some(AppError::Runtime(format!("HTTP {status_u16}")));
                        self.backoff_sleep(attempt).await?;
                        continue;
                    }
                    if status_u16 == 401 {
                        // Do NOT penalize proxy on 401; drop lease neutrally and return AuthExpired.
                        drop(lease);
                        let text = resp.text().await.unwrap_or_default();
                        let message = serde_json::from_str::<Value>(&text)
                            .ok()
                            .and_then(|v| {
                                v.get("message")
                                    .or_else(|| v.get("msg"))
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string)
                            })
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "HTTP 401 登录态已失效".to_string());
                        return Err(AppError::AuthExpired {
                            code: "401".to_string(),
                            message,
                        });
                    }
                    if status_u16 == 403 {
                        let text = resp.text().await.unwrap_or_default();
                        if let Ok(v) = serde_json::from_str::<Value>(&text) {
                            let code = match v.get("code") {
                                Some(Value::String(s)) => s.clone(),
                                Some(Value::Number(n)) => n.to_string(),
                                _ => String::new(),
                            };
                            let msg = v
                                .get("message")
                                .or_else(|| v.get("msg"))
                                .and_then(Value::as_str)
                                .unwrap_or("HTTP 403")
                                .to_string();
                            if is_auth_expired_payload(&code, &msg) {
                                drop(lease);
                                return Err(AppError::AuthExpired {
                                    code: if code.is_empty() { "403".into() } else { code },
                                    message: msg,
                                });
                            }
                        }
                        lease.mark_failure();
                        return Err(AppError::Runtime("HTTP 403 访问被拒绝".to_string()));
                    }
                    let resp = match resp.error_for_status() {
                        Ok(r) => r,
                        Err(e) => {
                            lease.mark_failure();
                            return Err(AppError::Http(e));
                        }
                    };
                    let set_cookies = extract_response_cookies(&resp);
                    let data: Value = tokio::select! {
                        _ = self.cancel.cancelled() => return Err(AppError::RequestStopped),
                        r = resp.json() => match r {
                            Ok(v) => v,
                            Err(e) => {
                                lease.mark_failure();
                                return Err(AppError::Http(e));
                            }
                        },
                    };
                    if !lease.is_empty() {
                        let p_url = lease.url().to_string();
                        lease.mark_success();
                        (self.on_proxy)(p_url);
                    }
                    let code = match data.get("code") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        _ => String::new(),
                    };
                    if code != "200" && code != "0" {
                        let message = data
                            .get("message")
                            .or_else(|| data.get("msg"))
                            .and_then(Value::as_str)
                            .unwrap_or("请求失败")
                            .to_string();
                        if is_auth_expired_payload(&code, &message) {
                            return Err(AppError::AuthExpired { code, message });
                        }
                        return Err(AppError::StzyApi { code, message });
                    }
                    return Ok((data, set_cookies));
                }
                Err(err) if err.is_cancelled() => return Err(AppError::RequestStopped),
                Err(err) => {
                    last_err = Some(err);
                    if attempt + 1 < max_attempts {
                        self.backoff_sleep(attempt).await?;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| AppError::Runtime("请求失败".to_string())))
    }

    async fn backoff_sleep(&self, attempt: usize) -> AppResult<()> {
        let delay_ms = (600u64.saturating_mul(1u64 << attempt.min(4))).min(5000);
        tokio::select! {
            _ = self.cancel.cancelled() => Err(AppError::RequestStopped),
            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => Ok(()),
        }
    }

    pub async fn post_json(
        &self,
        path: &str,
        payload: &Value,
        headers: Option<&BTreeMap<String, String>>,
        resource_name: &str,
    ) -> AppResult<Value> {
        let url = self.resolve_url(path);
        self.send_with_retries(
            reqwest::Method::POST,
            &url,
            Some(payload),
            headers,
            resource_name,
        )
        .await
    }

    pub async fn get_json(
        &self,
        path: &str,
        headers: Option<&BTreeMap<String, String>>,
        resource_name: &str,
    ) -> AppResult<Value> {
        let url = self.resolve_url(path);
        self.send_with_retries(reqwest::Method::GET, &url, None, headers, resource_name)
            .await
    }

    async fn send_download_once(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        resource_name: &str,
    ) -> AppResult<(reqwest::Response, ProxyLeaseGuard)> {
        if self.cancel.is_cancelled() {
            return Err(AppError::RequestStopped);
        }
        let mut lease = tokio::select! {
            _ = self.cancel.cancelled() => return Err(AppError::RequestStopped),
            res = self.proxy_pool.acquire_lease(resource_name) => res?,
        };
        let client = match self.download_client_for_proxy(lease.url()) {
            Ok(c) => c,
            Err(e) => {
                lease.mark_failure();
                return Err(e);
            }
        };

        let mut merged_headers = BTreeMap::from([
            ("accept".to_string(), "*/*".to_string()),
            ("accept-encoding".to_string(), "identity".to_string()),
            ("origin".to_string(), self.settings.site_base_url.clone()),
            (
                "referer".to_string(),
                format!("{}/layout/paper-lib", self.settings.site_base_url),
            ),
            ("user-agent".to_string(), self.settings.user_agent.clone()),
        ]);
        for (k, v) in extra_headers {
            merged_headers.insert(k.to_lowercase(), v.clone());
        }
        let header_map = to_header_map(&merged_headers);
        let header_timeout = Duration::from_secs_f64(
            (self.settings.connect_timeout + self.settings.read_timeout).max(20.0),
        );

        let send_res = tokio::select! {
            _ = self.cancel.cancelled() => {
                return Err(AppError::RequestStopped);
            }
            r = tokio::time::timeout(header_timeout, client.get(url).headers(header_map).send()) => r,
        };

        let resp = match send_res {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                lease.mark_failure();
                return Err(AppError::Http(e));
            }
            Err(_) => {
                lease.mark_failure();
                return Err(AppError::InvalidDownloadContent(
                    "连接下载源响应超时".to_string(),
                ));
            }
        };

        let status = resp.status().as_u16();
        if matches!(status, 403 | 407 | 429 | 500 | 502 | 503 | 504) {
            lease.mark_failure();
        }
        Ok((resp, lease))
    }

    pub async fn download(
        &self,
        url: &str,
        target: &Path,
        headers: Option<&BTreeMap<String, String>>,
        resource_name: &str,
    ) -> AppResult<u64> {
        let resolved_headers = match headers {
            Some(h) => h.clone(),
            None => BTreeMap::new(),
        };
        let attempts = if self.proxy_pool.proxy_mode() == "off" {
            self.settings.max_retries.max(3)
        } else {
            (self.settings.proxy_max_failures + 1)
                .max(self.settings.max_retries)
                .max(4)
        };
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let partial = target.with_file_name(format!(
            ".{}.part",
            target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("temp")
        ));
        let chunk_idle_timeout = Duration::from_secs_f64(self.settings.read_timeout.max(45.0));

        let mut last_err: Option<AppError> = None;
        for attempt in 0..attempts {
            if self.cancel.is_cancelled() {
                return Err(AppError::RequestStopped);
            }
            let _ = tokio::fs::remove_file(&partial).await;

            let (resp, mut lease) = match self
                .send_download_once(url, &resolved_headers, resource_name)
                .await
            {
                Ok(pair) => pair,
                Err(AppError::RequestStopped) | Err(AppError::Cancelled) => {
                    return Err(AppError::RequestStopped)
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt + 1 < attempts {
                        self.backoff_sleep(attempt).await?;
                        continue;
                    }
                    break;
                }
            };

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_lowercase();
            let expected_len = resp.content_length().unwrap_or(0);

            let stream_res: AppResult<u64> = async {
                let resp = resp.error_for_status()?;
                let mut file = tokio::fs::File::create(&partial).await?;
                let mut written = 0u64;
                let mut stream = resp.bytes_stream();
                loop {
                    let next_item = tokio::select! {
                        _ = self.cancel.cancelled() => return Err(AppError::RequestStopped),
                        timed = tokio::time::timeout(chunk_idle_timeout, stream.next()) => {
                            timed.map_err(|_| AppError::InvalidDownloadContent("文件数据流读取超时".to_string()))?
                        }
                    };
                    let Some(chunk_res) = next_item else {
                        break;
                    };
                    let chunk = chunk_res.map_err(|e| {
                        AppError::InvalidDownloadContent(format!("文件传输流中断（{e}）"))
                    })?;
                    file.write_all(&chunk).await?;
                    written += chunk.len() as u64;
                }
                file.flush().await?;
                drop(file);
                if expected_len > 0 && written != expected_len {
                    return Err(AppError::InvalidDownloadContent(format!(
                        "文件下载未完整结束（已收 {written}/{expected_len} 字节）"
                    )));
                }
                validate_downloaded_file(&partial, target, url, &content_type).await?;
                Ok(written)
            }
            .await;

            match stream_res {
                Ok(written) => {
                    let partial_clone = partial.clone();
                    let target_buf = target.to_path_buf();
                    tokio::task::spawn_blocking(move || {
                        crate::models::replace_file_atomic(&partial_clone, &target_buf)
                    })
                    .await
                    .map_err(|e| AppError::Runtime(format!("落盘任务异常：{e}")))??;
                    if !lease.is_empty() {
                        let p_url = lease.url().to_string();
                        lease.mark_success();
                        (self.on_proxy)(p_url);
                    }
                    return Ok(written);
                }
                Err(AppError::RequestStopped) | Err(AppError::Cancelled) => {
                    drop(lease);
                    let _ = tokio::fs::remove_file(&partial).await;
                    return Err(AppError::RequestStopped);
                }
                Err(err) => {
                    lease.mark_failure();
                    let _ = tokio::fs::remove_file(&partial).await;
                    last_err = Some(err);
                    if attempt + 1 < attempts {
                        self.backoff_sleep(attempt).await?;
                        continue;
                    }
                }
            }
        }
        Err(last_err
            .unwrap_or_else(|| AppError::InvalidDownloadContent("下载内容异常".to_string())))
    }
}

fn effective_download_suffix(target: &Path, url: &str) -> String {
    let target_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .trim_start_matches('.')
        .trim_end_matches(".part")
        .trim_end_matches(".download");
    if let Some(ext) = Path::new(target_name).extension().and_then(|e| e.to_str()) {
        if !ext.is_empty() {
            return format!(".{}", ext.to_lowercase());
        }
    }
    let clean = url.split('?').next().unwrap_or(url);
    Path::new(clean)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default()
}

async fn validate_downloaded_file(
    partial: &Path,
    target: &Path,
    url: &str,
    content_type: &str,
) -> AppResult<()> {
    let meta = tokio::fs::metadata(partial).await?;
    let total_len = meta.len();
    if total_len == 0 {
        return Err(AppError::InvalidDownloadContent("下载内容为空".to_string()));
    }
    let head_len = (total_len as usize).min(4096);
    let mut file = tokio::fs::File::open(partial).await?;
    let mut head = vec![0u8; head_len];
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let n = file.read(&mut head).await?;
    head.truncate(n);

    let lower_ascii: Vec<u8> = head.iter().map(|b| b.to_ascii_lowercase()).collect();
    if contains_subslice(&lower_ascii, b"<html")
        || contains_subslice(&lower_ascii, b"<!doctype html")
    {
        return Err(AppError::InvalidDownloadContent(
            "下载内容不是试卷文件，可能是代理或登录返回页".to_string(),
        ));
    }
    if content_type.contains("application/json")
        || (head.first() == Some(&b'{') && contains_subslice(&lower_ascii, b"\"code\""))
    {
        return Err(AppError::InvalidDownloadContent(
            "下载接口返回了错误 JSON 而非文件流".to_string(),
        ));
    }

    let suffix = effective_download_suffix(target, url);

    if suffix == ".pdf" || content_type.contains("application/pdf") {
        if !head.starts_with(b"%PDF") {
            return Err(AppError::InvalidDownloadContent(
                "PDF 下载内容异常，已尝试切换代理".to_string(),
            ));
        }
        let tail_len = (total_len as usize).min(2048);
        let tail_start = total_len.saturating_sub(tail_len as u64);
        let mut tail = vec![0u8; tail_len];
        file.seek(std::io::SeekFrom::Start(tail_start)).await?;
        let tn = file.read(&mut tail).await?;
        tail.truncate(tn);
        if !contains_subslice(&tail, b"%%EOF") {
            return Err(AppError::InvalidDownloadContent(
                "PDF 文件尾部不完整（缺少 %%EOF），正在重试".to_string(),
            ));
        }
    } else if matches!(suffix.as_str(), ".zip" | ".docx")
        || content_type.contains("application/zip")
    {
        if !(head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06")) {
            return Err(AppError::InvalidDownloadContent(
                "压缩包或文档头不完整，已尝试切换代理重试".to_string(),
            ));
        }
        let check_path = partial.to_path_buf();
        let archive_ok = tokio::task::spawn_blocking(move || {
            std::fs::File::open(&check_path)
                .ok()
                .and_then(|f| zip::ZipArchive::new(f).ok())
                .is_some()
        })
        .await
        .unwrap_or(false);
        if !archive_ok {
            return Err(AppError::InvalidDownloadContent(
                "压缩包尾目录不完整（可能传输中断），正在重试".to_string(),
            ));
        }
    } else if suffix == ".rar" && !head.starts_with(b"Rar!\x1a\x07") {
        return Err(AppError::InvalidDownloadContent(
            "RAR 压缩包头异常，正在重试".to_string(),
        ));
    } else if suffix == ".7z" && !head.starts_with(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]) {
        return Err(AppError::InvalidDownloadContent(
            "7z 压缩包头异常，正在重试".to_string(),
        ));
    } else if suffix == ".png" && !head.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Err(AppError::InvalidDownloadContent(
            "PNG 图片头异常，正在重试".to_string(),
        ));
    } else if matches!(suffix.as_str(), ".jpg" | ".jpeg") && !head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Err(AppError::InvalidDownloadContent(
            "JPEG 图片头异常，正在重试".to_string(),
        ));
    } else if (suffix == ".svg" || content_type.contains("image/svg"))
        && !contains_subslice(&lower_ascii, b"<svg")
    {
        return Err(AppError::InvalidDownloadContent(
            "预览图下载内容异常，已尝试切换代理".to_string(),
        ));
    }
    Ok(())
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn to_header_map(headers: &BTreeMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            map.insert(name, val);
        }
    }
    map
}
