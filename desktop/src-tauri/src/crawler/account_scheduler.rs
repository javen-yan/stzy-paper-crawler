use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::crawler::api::StzyCrawlerApi;
use crate::crawler::client::StzyHttpClient;
use crate::models::{AccountCredential, ResourceRecord, ResourceStatus};

#[derive(Debug, Clone)]
pub struct DownloadUrlResult {
    pub url: String,
    pub status: Option<ResourceStatus>,
    pub error: String,
    pub paid_unavailable: usize,
    pub auth_expired: bool,
}

#[derive(Debug, Clone)]
struct DownloadAttempt {
    name: String,
    headers: BTreeMap<String, String>,
    account: Option<AccountCredential>,
    diagnosis: Value,
}

#[derive(Clone)]
pub struct AccountScheduler {
    client: StzyHttpClient,
    api: StzyCrawlerApi,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
}

impl AccountScheduler {
    pub fn new(
        client: StzyHttpClient,
        api: StzyCrawlerApi,
        on_log: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Self {
        Self {
            client,
            api,
            on_log: on_log.unwrap_or_else(|| Arc::new(|_| {})),
        }
    }

    pub async fn download_pdf_url(&self, record: &ResourceRecord) -> DownloadUrlResult {
        if self.client.cancel.is_cancelled() {
            return DownloadUrlResult {
                url: String::new(),
                status: None,
                error: "任务已停止".to_string(),
                paid_unavailable: 0,
                auth_expired: false,
            };
        }
        let mut attempts = self.scheduled_attempts(record).await;
        if self.client.cancel.is_cancelled() {
            return DownloadUrlResult {
                url: String::new(),
                status: None,
                error: "任务已停止".to_string(),
                paid_unavailable: 0,
                auth_expired: false,
            };
        }
        if attempts.is_empty() {
            let default_headers = self
                .client
                .default_auth_headers()
                .await
                .unwrap_or_default();
            if default_headers.is_empty() {
                return DownloadUrlResult {
                    url: String::new(),
                    status: None,
                    error: Self::final_error("登录态已失效"),
                    paid_unavailable: 0,
                    auth_expired: true,
                };
            }
            attempts.push(DownloadAttempt {
                name: "当前登录".to_string(),
                headers: default_headers,
                account: None,
                diagnosis: json!({}),
            });
        }

        let mut last_error = "没有可用账号".to_string();
        let mut diagnostics = Vec::new();
        let mut all_auth_failed = true;
        let total_attempts = attempts.len();

        for (idx, mut attempt) in attempts.into_iter().enumerate() {
            if self.client.cancel.is_cancelled() {
                return DownloadUrlResult {
                    url: String::new(),
                    status: None,
                    error: "任务已停止".to_string(),
                    paid_unavailable: 0,
                    auth_expired: false,
                };
            }
            let download_res = if let Some(ref acc) = attempt.account {
                let prev_gen = acc.auth_generation;
                match self
                    .api
                    .download_resource_url_for_account(
                        &record.resource_id,
                        acc,
                        &record.resource_name,
                    )
                    .await
                {
                    Ok((url, updated)) => {
                        if updated.auth_generation > prev_gen {
                            (self.on_log)(format!(
                                "账号 {} 登录态已自动续期，继续下载：{}",
                                attempt.name, record.resource_id
                            ));
                        }
                        attempt.headers = self.client.headers_for_account(&updated);
                        attempt.account = Some(updated);
                        Ok(url)
                    }
                    Err(e) => Err(e),
                }
            } else {
                self.api
                    .download_resource_url(
                        &record.resource_id,
                        &attempt.headers,
                        &record.resource_name,
                    )
                    .await
            };

            let mut auth_failed = false;
            match download_res {
                Ok(url) if !url.is_empty() => {
                    if let Some(ref acc) = attempt.account {
                        let _ = self.client.store.mark_account_activity(&acc.name);
                    }
                    (self.on_log)(format!(
                        "账号 {} 下载成功：{}",
                        attempt.name, record.resource_id
                    ));
                    return DownloadUrlResult {
                        url,
                        status: None,
                        error: String::new(),
                        paid_unavailable: 0,
                        auth_expired: false,
                    };
                }
                Ok(_) => {
                    last_error = "接口未返回 PDF 地址".to_string();
                }
                Err(err) if err.is_cancelled() => {
                    return DownloadUrlResult {
                        url: String::new(),
                        status: None,
                        error: "任务已停止".to_string(),
                        paid_unavailable: 0,
                        auth_expired: false,
                    };
                }
                Err(err) => {
                    auth_failed = err.requires_login();
                    last_error = Self::user_facing_error(&err.user_message());
                }
            }

            if self.client.cancel.is_cancelled() {
                return DownloadUrlResult {
                    url: String::new(),
                    status: None,
                    error: "任务已停止".to_string(),
                    paid_unavailable: 0,
                    auth_expired: false,
                };
            }

            // Skip paid diagnosis if the account already failed authentication.
            if !auth_failed {
                let diag = if attempt
                    .diagnosis
                    .as_object()
                    .map(|m| !m.is_empty())
                    .unwrap_or(false)
                {
                    attempt.diagnosis.clone()
                } else {
                    self.download_diagnosis(
                        &record.resource_id,
                        attempt.account.as_ref(),
                        &attempt.headers,
                        &record.resource_name,
                    )
                    .await
                };
                if diag.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
                    let diag_text = Self::format_download_diagnosis(&diag);
                    if !diag_text.is_empty() && !last_error.contains(&diag_text) {
                        last_error = format!("{last_error}；{diag_text}");
                    }
                    diagnostics.push(diag);
                }
            }

            let should_penalize_account = auth_failed
                || last_error.contains("登录态已失效")
                || last_error.contains("未登录")
                || last_error.contains("过期");
            if !should_penalize_account {
                all_auth_failed = false;
            }
            if should_penalize_account {
                if let Some(ref acc) = attempt.account {
                    // If `ensure_ready` didn't already mark `reauth_required`, record the auth failure.
                    let latest_state = self
                        .client
                        .store
                        .get_account(&acc.name)
                        .ok()
                        .flatten()
                        .map(|a| a.auth_state)
                        .unwrap_or_default();
                    if latest_state != "reauth_required" && latest_state != "cooldown" {
                        let _ = self
                            .client
                            .store
                            .mark_account_auth_failure(&acc.name, &last_error, false, false);
                    }
                }
            }
            if idx + 1 < total_attempts {
                (self.on_log)(format!(
                    "账号 {} 下载失败，尝试下一个账号：{last_error}",
                    attempt.name
                ));
            } else {
                (self.on_log)(format!("账号 {} 下载失败：{last_error}", attempt.name));
            }
        }

        if all_auth_failed {
            return DownloadUrlResult {
                url: String::new(),
                status: None,
                error: Self::final_error(&last_error),
                paid_unavailable: 0,
                auth_expired: true,
            };
        }

        let has_zero_price_account = diagnostics
            .iter()
            .any(|d| d.get("price").and_then(val_f64) == Some(0.0));
        if record.price > 0.0 && !has_zero_price_account {
            return DownloadUrlResult {
                url: String::new(),
                status: Some(ResourceStatus::PaidUnavailable),
                error: Self::final_error(&last_error),
                paid_unavailable: 1,
                auth_expired: false,
            };
        }

        DownloadUrlResult {
            url: String::new(),
            status: None,
            error: Self::final_error(&last_error),
            paid_unavailable: 0,
            auth_expired: false,
        }
    }

    async fn scheduled_attempts(&self, record: &ResourceRecord) -> Vec<DownloadAttempt> {
        let accounts = self.client.enabled_valid_accounts().await.unwrap_or_default();
        let mut indexed = Vec::with_capacity(accounts.len());
        for (idx, mut acc) in accounts.into_iter().enumerate() {
            if self.client.cancel.is_cancelled() {
                break;
            }
            let mut headers = self.client.headers_for_account(&acc);
            let mut diagnosis = json!({});
            if record.price > 0.0 {
                let (diag, updated_acc, diag_auth_failed) = self
                    .download_diagnosis_for_account(
                        &record.resource_id,
                        &acc,
                        &record.resource_name,
                    )
                    .await;
                if diag_auth_failed {
                    (self.on_log)(format!(
                        "账号 {} 资格校验登录态已失效，跳过下载尝试",
                        acc.name
                    ));
                    continue;
                }
                diagnosis = diag;
                if let Some(u) = updated_acc {
                    headers = self.client.headers_for_account(&u);
                    acc = u;
                }
                if diagnosis.get("check_error").is_none()
                    && diagnosis.as_object().map(|m| !m.is_empty()).unwrap_or(false)
                {
                    let _ = self
                        .client
                        .store
                        .update_account_download_profile(&acc.name, &diagnosis);
                }
            }
            indexed.push((
                DownloadAttempt {
                    name: acc.name.clone(),
                    headers,
                    account: Some(acc),
                    diagnosis,
                },
                idx,
            ));
        }

        indexed.sort_by(|(a, ia), (b, ib)| {
            account_schedule_key(a.account.as_ref(), &a.diagnosis, *ia)
                .partial_cmp(&account_schedule_key(b.account.as_ref(), &b.diagnosis, *ib))
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let sorted: Vec<DownloadAttempt> = indexed.into_iter().map(|(a, _)| a).collect();
        if record.price > 0.0 && !sorted.is_empty() {
            let order = sorted
                .iter()
                .map(|a| {
                    if a.diagnosis
                        .as_object()
                        .map(|m| !m.is_empty())
                        .unwrap_or(false)
                    {
                        format!("{}({})", a.name, Self::format_download_diagnosis(&a.diagnosis))
                    } else {
                        a.name.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" -> ");
            (self.on_log)(format!("付费资源账号调度：{order}"));
        }
        sorted
    }

    async fn download_diagnosis_for_account(
        &self,
        resource_id: &str,
        account: &AccountCredential,
        resource_name: &str,
    ) -> (Value, Option<AccountCredential>, bool) {
        match self
            .api
            .check_download_info_for_account(resource_id, account, resource_name)
            .await
        {
            Ok((info, updated)) => (extract_diagnosis_fields(&info), Some(updated), false),
            Err(err) => {
                let auth_failed = err.requires_login();
                (json!({ "check_error": err.user_message() }), None, auth_failed)
            }
        }
    }

    async fn download_diagnosis(
        &self,
        resource_id: &str,
        account: Option<&AccountCredential>,
        headers: &BTreeMap<String, String>,
        resource_name: &str,
    ) -> Value {
        if let Some(acc) = account {
            return self
                .download_diagnosis_for_account(resource_id, acc, resource_name)
                .await
                .0;
        }
        match self
            .api
            .check_download_info(resource_id, headers, resource_name)
            .await
        {
            Ok(info) => extract_diagnosis_fields(&info),
            Err(err) => json!({ "check_error": err.user_message() }),
        }
    }

    pub fn format_download_diagnosis(info: &Value) -> String {
        if let Some(err) = info.get("check_error").and_then(Value::as_str) {
            return Self::user_facing_error(err);
        }
        let mut parts = Vec::new();
        if let Some(p) = info.get("price") {
            parts.push(format!("实付 {}", val_display(p)));
        }
        if let Some(s) = info.get("surplusNum") {
            parts.push(format!("剩余额度 {}", val_display(s)));
        }
        if let Some(u) = info.get("userType") {
            parts.push(format!("用户类型 {}", val_display(u)));
        }
        if let Some(r) = info.get("rank") {
            parts.push(format!("资源等级 {}", val_display(r)));
        }
        if parts.is_empty() {
            "无下载资格明细".to_string()
        } else {
            parts.join("，")
        }
    }

    pub fn user_facing_error(message: &str) -> String {
        if message.contains("暂未登录")
            || message.contains("token已经过期")
            || message.contains("请登录")
        {
            "登录态已失效".to_string()
        } else if message.contains("额度不足") || message.contains('豆') {
            "账号额度不足".to_string()
        } else if message.contains("无权限") {
            "账号无下载权限".to_string()
        } else {
            message.to_string()
        }
    }

    pub fn final_error(last_error: &str) -> String {
        let compact = Self::user_facing_error(last_error);
        if compact == "登录态已失效" {
            "登录态已失效，请重新登录或换一个可用账号".to_string()
        } else if compact.contains("账号额度不足") || compact.contains("账号无下载权限") {
            format!("无账号支持，请补充 VIP 账号后恢复任务（{compact}）")
        } else {
            format!("所有账号均不可用或额度不足：{compact}")
        }
    }
}

pub fn account_schedule_key(
    account: Option<&AccountCredential>,
    diagnosis: &Value,
    index: usize,
) -> (i64, f64, i64, i64, usize) {
    let effective_price = diagnosis.get("price").and_then(val_f64);
    let surplus_num = diagnosis
        .get("surplusNum")
        .and_then(val_i64)
        .unwrap_or(-1);
    let user_type = diagnosis
        .get("userType")
        .and_then(val_i64)
        .or_else(|| account.and_then(|a| a.user_type));
    let rank = diagnosis
        .get("rank")
        .and_then(val_i64)
        .or_else(|| account.and_then(|a| a.rank));
    let vip_score = if user_type == Some(3) || rank == Some(3) || effective_price == Some(0.0) {
        1
    } else {
        0
    };
    let fail_count = account.map(|a| a.fail_count).unwrap_or(0);
    let price_score = effective_price.unwrap_or(9999.0);
    (-vip_score, price_score, -surplus_num, fail_count, index)
}

fn extract_diagnosis_fields(info: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in [
        "price",
        "economizePrice",
        "surplusNum",
        "dayLimit",
        "weekLimit",
        "rank",
        "userType",
    ] {
        if let Some(v) = info.get(key) {
            out.insert(key.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

fn val_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|i| i as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
}

fn val_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn val_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vip_zero_price_high_surplus_account_ranks_first() {
        let normal = AccountCredential {
            name: "normal".to_string(),
            user_type: Some(1),
            ..Default::default()
        };
        let vip = AccountCredential {
            name: "vip".to_string(),
            user_type: Some(3),
            ..Default::default()
        };
        let k_normal = account_schedule_key(
            Some(&normal),
            &json!({"price": 5.0, "surplusNum": 0, "userType": 1}),
            0,
        );
        let k_vip = account_schedule_key(
            Some(&vip),
            &json!({"price": 0.0, "surplusNum": 20, "userType": 3}),
            1,
        );
        assert!(k_vip < k_normal);
    }

    #[tokio::test]
    async fn account_scheduler_refreshes_expired_token_in_place_and_retries_download() {
        use crate::auth::manager::test_support::{make_jwt, spawn_mock_server, MockHttpResponse};
        use crate::auth::manager::AccountCredentialManager;
        use crate::crypto::stzy_encrypt_text;
        use crate::models::AppSettings;
        use crate::store::SqliteStore;

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = crate::proxy::now_unix_secs() as i64;
        let stale_tok = make_jwt(json!({ "exp": now + 3600, "iat": now, "id": "u1" }));
        let fresh_tok = make_jwt(json!({ "exp": now + 7200, "iat": now, "id": "u1" }));
        let encrypted_res = stzy_encrypt_text("https://cdn.example.com/paper.pdf");
        let fresh_srv = fresh_tok.clone();

        let (base_url, _) = spawn_mock_server(move |req| {
            if req.path.ends_with("/zw-auth/oauth/passwordLogin") {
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
            if req.path.ends_with("/zw-resource/api/v1/tkResource/download") {
                if req.headers.get("token").map(String::as_str) == Some(fresh_srv.as_str()) {
                    return MockHttpResponse::json(
                        200,
                        json!({ "code": 200, "data": { "resUrl": encrypted_res } }),
                    );
                }
                return MockHttpResponse::json(
                    401,
                    json!({ "code": 401, "message": "token已经过期" }),
                );
            }
            MockHttpResponse::json(404, json!({ "code": 404, "message": "not found" }))
        })
        .await;

        store
            .upsert_account(AccountCredential {
                name: "vip-auto".to_string(),
                access_token: stale_tok.clone(),
                cookie: format!("ACCESS_TOKEN={stale_tok}"),
                login_phone: "13800138000".to_string(),
                login_password: "secret".to_string(),
                enabled: true,
                auth_state: "valid".to_string(),
                last_checked_at: crate::models::now_iso_seconds(),
                ..Default::default()
            })
            .unwrap();

        let mut settings = AppSettings::default();
        settings.data_dir = dir.path().to_path_buf();
        settings.output_dir = dir.path().join("out");
        settings.api_base_url = base_url.clone();
        settings.site_base_url = base_url;
        settings.proxy_mode = "off".to_string();

        let mgr = Arc::new(AccountCredentialManager::new(settings.clone(), store.clone()));
        let client = StzyHttpClient::with_credential_manager(
            settings,
            store.clone(),
            mgr,
            None,
            None,
            None,
        );
        let api = StzyCrawlerApi::new(client.clone());
        let scheduler = AccountScheduler::new(client, api, None);

        let rec = ResourceRecord {
            resource_id: "res_1".to_string(),
            resource_name: "测试试卷".to_string(),
            subject: String::new(),
            year: String::new(),
            scene: String::new(),
            rank: String::new(),
            province: String::new(),
            grade: String::new(),
            term: String::new(),
            price: 0.0,
            page_count: 10,
            image_count: 0,
            status: ResourceStatus::Pending,
            error: String::new(),
            local_dir: String::new(),
            raw: json!({}),
        };
        let result = scheduler.download_pdf_url(&rec).await;
        assert_eq!(result.url, "https://cdn.example.com/paper.pdf");
        assert!(result.error.is_empty());

        let updated = store.get_account("vip-auto").unwrap().unwrap();
        assert_eq!(updated.access_token, fresh_tok);
        assert_eq!(updated.auth_state, "valid");
        assert_eq!(updated.fail_count, 0);
    }

    #[tokio::test]
    async fn client_failover_switches_to_healthy_account_when_manual_account_expires() {
        use crate::auth::manager::test_support::{make_jwt, spawn_mock_server, MockHttpResponse};
        use crate::auth::manager::AccountCredentialManager;
        use crate::models::AppSettings;
        use crate::store::SqliteStore;

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = crate::proxy::now_unix_secs() as i64;
        let dead_tok = make_jwt(json!({ "exp": now + 3600, "iat": now, "id": "u_dead" }));
        let good_tok = make_jwt(json!({ "exp": now + 7200, "iat": now, "id": "u_good" }));

        let good_srv = good_tok.clone();
        let (base_url, _) = spawn_mock_server(move |req| {
            if req.headers.get("token").map(String::as_str) == Some(good_srv.as_str()) {
                return MockHttpResponse::json(200, json!({ "code": 200, "data": { "ok": true } }));
            }
            MockHttpResponse::json(401, json!({ "code": 401, "message": "token已经过期" }))
        })
        .await;

        store
            .upsert_account(AccountCredential {
                name: "manual-dead".to_string(),
                access_token: dead_tok.clone(),
                cookie: format!("ACCESS_TOKEN={dead_tok}"),
                enabled: true,
                auth_state: "valid".to_string(),
                last_checked_at: crate::models::now_iso_seconds(),
                ..Default::default()
            })
            .unwrap();
        store
            .upsert_account(AccountCredential {
                name: "vip-good".to_string(),
                access_token: good_tok.clone(),
                cookie: format!("ACCESS_TOKEN={good_tok}"),
                enabled: true,
                auth_state: "valid".to_string(),
                last_checked_at: crate::models::now_iso_seconds(),
                ..Default::default()
            })
            .unwrap();

        let mut settings = AppSettings::default();
        settings.data_dir = dir.path().to_path_buf();
        settings.output_dir = dir.path().join("out");
        settings.api_base_url = base_url.clone();
        settings.site_base_url = base_url;
        settings.proxy_mode = "off".to_string();

        let mgr = Arc::new(AccountCredentialManager::new(settings.clone(), store.clone()));
        let client = StzyHttpClient::with_credential_manager(
            settings,
            store.clone(),
            mgr,
            None,
            None,
            None,
        );

        let resp = client
            .post_json("/zw-search/api/v1/test", &json!({}), None, "")
            .await
            .unwrap();
        assert_eq!(resp["data"]["ok"], true);

        let dead = store.get_account("manual-dead").unwrap().unwrap();
        assert_eq!(dead.auth_state, "reauth_required");
    }

    #[tokio::test]
    async fn account_scheduler_returns_auth_expired_immediately_when_no_valid_accounts_exist() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use crate::auth::manager::test_support::{spawn_mock_server, MockHttpResponse};
        use crate::auth::manager::AccountCredentialManager;
        use crate::models::AppSettings;
        use crate::store::SqliteStore;

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let (base_url, _) = spawn_mock_server(move |_| {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            MockHttpResponse::json(401, json!({ "code": 401, "message": "请登录后再试！" }))
        })
        .await;

        let mut settings = AppSettings::default();
        settings.data_dir = dir.path().to_path_buf();
        settings.output_dir = dir.path().join("out");
        settings.api_base_url = base_url.clone();
        settings.site_base_url = base_url;
        settings.proxy_mode = "off".to_string();

        let mgr = Arc::new(AccountCredentialManager::new(settings.clone(), store.clone()));
        let client = StzyHttpClient::with_credential_manager(
            settings,
            store,
            mgr,
            None,
            None,
            None,
        );
        let api = StzyCrawlerApi::new(client.clone());
        let scheduler = AccountScheduler::new(client, api, None);

        let paid_rec = ResourceRecord {
            resource_id: "res_paid_1".to_string(),
            resource_name: "付费测试试卷".to_string(),
            subject: String::new(),
            year: String::new(),
            scene: String::new(),
            rank: String::new(),
            province: String::new(),
            grade: String::new(),
            term: String::new(),
            price: 5.0,
            page_count: 18,
            image_count: 0,
            status: ResourceStatus::Pending,
            error: String::new(),
            local_dir: String::new(),
            raw: json!({ "resourceSuffix": "docx" }),
        };

        let result = scheduler.download_pdf_url(&paid_rec).await;
        assert!(result.auth_expired);
        assert_eq!(result.status, None);
        assert_eq!(result.paid_unavailable, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn paid_resource_diagnosis_auth_failure_skips_redundant_download_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use crate::auth::manager::test_support::{make_jwt, spawn_mock_server, MockHttpResponse};
        use crate::auth::manager::AccountCredentialManager;
        use crate::models::AppSettings;
        use crate::store::SqliteStore;

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let now = crate::proxy::now_unix_secs() as i64;
        let dead_tok = make_jwt(json!({ "exp": now + 3600, "iat": now, "id": "u_dead" }));

        let diag_hits = Arc::new(AtomicUsize::new(0));
        let dl_hits = Arc::new(AtomicUsize::new(0));
        let diag_srv = diag_hits.clone();
        let dl_srv = dl_hits.clone();
        let (base_url, _) = spawn_mock_server(move |req| {
            if req.path.contains("/tkResource/checkDownloadNum/") {
                diag_srv.fetch_add(1, Ordering::SeqCst);
                return MockHttpResponse::json(
                    401,
                    json!({ "code": 401, "message": "token已经过期" }),
                );
            }
            if req.path.ends_with("/tkResource/download") {
                dl_srv.fetch_add(1, Ordering::SeqCst);
                return MockHttpResponse::json(
                    401,
                    json!({ "code": 401, "message": "请登录后再试！" }),
                );
            }
            MockHttpResponse::json(401, json!({ "code": 401, "message": "请登录后再试！" }))
        })
        .await;

        store
            .upsert_account(AccountCredential {
                name: "manual-expired".to_string(),
                access_token: dead_tok.clone(),
                cookie: format!("ACCESS_TOKEN={dead_tok}"),
                enabled: true,
                auth_state: "valid".to_string(),
                last_checked_at: crate::models::now_iso_seconds(),
                ..Default::default()
            })
            .unwrap();

        let mut settings = AppSettings::default();
        settings.data_dir = dir.path().to_path_buf();
        settings.output_dir = dir.path().join("out");
        settings.api_base_url = base_url.clone();
        settings.site_base_url = base_url;
        settings.proxy_mode = "off".to_string();

        let mgr = Arc::new(AccountCredentialManager::new(settings.clone(), store.clone()));
        let client = StzyHttpClient::with_credential_manager(
            settings,
            store.clone(),
            mgr,
            None,
            None,
            None,
        );
        let api = StzyCrawlerApi::new(client.clone());
        let scheduler = AccountScheduler::new(client, api, None);

        let paid_rec = ResourceRecord {
            resource_id: "res_paid_diag".to_string(),
            resource_name: "付费测试试卷".to_string(),
            subject: String::new(),
            year: String::new(),
            scene: String::new(),
            rank: String::new(),
            province: String::new(),
            grade: String::new(),
            term: String::new(),
            price: 3.0,
            page_count: 18,
            image_count: 0,
            status: ResourceStatus::Pending,
            error: String::new(),
            local_dir: String::new(),
            raw: json!({ "resourceSuffix": "docx" }),
        };

        let result = scheduler.download_pdf_url(&paid_rec).await;
        assert!(result.auth_expired);
        assert_eq!(result.status, None);
        assert_eq!(diag_hits.load(Ordering::SeqCst), 1);
        assert_eq!(dl_hits.load(Ordering::SeqCst), 0);
        let acc = store.get_account("manual-expired").unwrap().unwrap();
        assert_eq!(acc.auth_state, "reauth_required");
    }
}
