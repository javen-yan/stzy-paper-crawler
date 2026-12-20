use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rand::Rng;
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::auth::manager::AccountCredentialManager;
use crate::crawler::api::{build_record, StzyCrawlerApi};
use crate::crawler::client::StzyHttpClient;
use crate::crawler::tags::TagCatalog;
use crate::error::{AppError, AppResult};
use crate::models::{
    AppSettings, CrawlCombo, CrawlFilters, CrawlStats, DynamicLimiter, ResourceRecord,
    ResourceStatus,
};
use crate::proxy::ProxyPool;
use crate::store::SqliteStore;
use crate::task_engine::download_service::DownloadService;

#[derive(Clone)]
pub struct CrawlRunner {
    pub settings: AppSettings,
    pub filters: CrawlFilters,
    pub store: SqliteStore,
    pub credential_manager: Arc<AccountCredentialManager>,
    pub cancel: CancellationToken,
    worker_cancel: CancellationToken,
    auth_expired_error: Arc<Mutex<Option<String>>>,
    pub proxy_pool: Arc<ProxyPool>,
    pub client: StzyHttpClient,
    pub api: StzyCrawlerApi,
    pub download_semaphore: DynamicLimiter,
    pub convert_semaphore: DynamicLimiter,
    pub completed_resource_ids: Arc<HashSet<String>>,
    pub stats: Arc<Mutex<CrawlStats>>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
    on_record: Arc<dyn Fn(ResourceRecord) + Send + Sync>,
    on_progress: Arc<dyn Fn(CrawlStats) + Send + Sync>,
    on_proxy: Arc<dyn Fn(String) + Send + Sync>,
}

impl CrawlRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        settings: AppSettings,
        filters: CrawlFilters,
        store: SqliteStore,
        credential_manager: Arc<AccountCredentialManager>,
        cancel: CancellationToken,
        download_semaphore: DynamicLimiter,
        convert_semaphore: DynamicLimiter,
        completed_resource_ids: HashSet<String>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
        on_record: Arc<dyn Fn(ResourceRecord) + Send + Sync>,
        on_progress: Arc<dyn Fn(CrawlStats) + Send + Sync>,
        on_proxy: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        let log_for_proxy = on_log.clone();
        let worker_cancel = cancel.child_token();
        let proxy_pool = ProxyPool::new(settings.clone(), Some(log_for_proxy));
        let client = StzyHttpClient::with_credential_manager(
            settings.clone(),
            store.clone(),
            credential_manager.clone(),
            Some(proxy_pool.clone()),
            Some(worker_cancel.clone()),
            Some(on_proxy.clone()),
        );
        let api = StzyCrawlerApi::new(client.clone());
        Self {
            settings,
            filters,
            store,
            credential_manager,
            cancel,
            worker_cancel,
            auth_expired_error: Arc::new(Mutex::new(None)),
            proxy_pool,
            client,
            api,
            download_semaphore,
            convert_semaphore,
            completed_resource_ids: Arc::new(completed_resource_ids),
            stats: Arc::new(Mutex::new(CrawlStats::default())),
            on_log,
            on_record,
            on_progress,
            on_proxy,
        }
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }

    pub async fn download_workers(&self) -> usize {
        let configured = self.download_semaphore.limit().clamp(1, 32);
        if self.proxy_pool.proxy_mode() == "off" {
            return configured;
        }
        let cap = self.proxy_pool.available_capacity().await;
        let effective_cap = if cap > 0 {
            cap
        } else {
            self.proxy_pool.target_size().max(1)
        };
        configured.min(effective_cap).max(1)
    }

    pub async fn run(&self) -> AppResult<CrawlStats> {
        {
            let mut st = self.stats.lock();
            st.task_mode = "crawl".to_string();
            st.phase = "running".to_string();
            st.outcome.clear();
            st.running = true;
        }
        self.emit_progress();

        let run_res = self.run_inner().await;

        {
            let mut st = self.stats.lock();
            st.running = false;
            st.phase = "finished".to_string();
            if st.paused {
                st.outcome = "paused".to_string();
            } else if st.aborted {
                st.outcome = "failed".to_string();
            } else if st.failed > 0 || st.paid_skipped > 0 || st.preview_limited > 0 {
                st.outcome = "partial".to_string();
            } else {
                st.outcome = "completed".to_string();
            }
        }
        self.emit_progress();

        run_res?;
        let final_stats = self.stats.lock().clone();
        Ok(final_stats)
    }

    async fn run_inner(&self) -> AppResult<()> {
        let catalog = match TagCatalog::fetch(&self.client, &self.settings.study_phase_code).await {
            Ok(c) => c,
            Err(err) if err.is_cancelled() => {
                self.stats.lock().paused = true;
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let combos = catalog.combos(&self.filters)?;
        {
            let mut st = self.stats.lock();
            st.total_combos = combos.len();
        }
        (self.on_log)(format!("已生成 {} 个筛选组合", combos.len()));

        let workers = self.download_workers().await;
        if workers > 1 {
            (self.on_log)(format!(
                "试卷并发数：{workers}，单个试卷内部按页串行处理"
            ));
        }
        if self.proxy_pool.proxy_mode() != "off" {
            let avail = self.proxy_pool.available_capacity().await;
            (self.on_log)(format!(
                "代理严格租约：一个 IP 同时只处理一条下载链路；代理可用 {avail} 个，本轮下载并发上限 {workers}"
            ));
        }
        let account_names = self.client.enabled_account_names();
        if !account_names.is_empty() {
            (self.on_log)(format!("账号轮询顺序：{}", account_names.join(" -> ")));
        }

        let mut consecutive_failures = 0usize;
        let combo_failure_limit = self.settings.combo_failure_limit;
        let scope = &self.settings.task_scope;

        for combo in combos {
            if self.cancel.is_cancelled() {
                self.stats.lock().paused = true;
                (self.on_log)("任务已暂停".to_string());
                break;
            }
            if !scope.is_empty()
                && self
                    .store
                    .is_combo_completed(scope, &combo, &self.settings.subject_code)
                    .unwrap_or(false)
            {
                let names = combo.names();
                (self.on_log)(format!(
                    "续跑跳过已完成组合：{} / {} / {}",
                    names.get("province").map(String::as_str).unwrap_or(""),
                    names.get("grade").map(String::as_str).unwrap_or(""),
                    names.get("scene").map(String::as_str).unwrap_or(""),
                ));
                self.stats.lock().completed_combos += 1;
                self.emit_progress();
                continue;
            }

            match self.crawl_combo(&combo).await? {
                ComboOutcome::Stopped => {
                    self.stats.lock().paused = true;
                    (self.on_log)("任务已暂停".to_string());
                    break;
                }
                ComboOutcome::Completed => {
                    consecutive_failures = 0;
                    if !scope.is_empty() {
                        let _ = self.store.mark_combo_completed(
                            scope,
                            &combo,
                            &self.settings.subject_code,
                        );
                    }
                    self.stats.lock().completed_combos += 1;
                    self.emit_progress();
                }
                ComboOutcome::Failed => {
                    consecutive_failures += 1;
                    if combo_failure_limit > 0 && consecutive_failures >= combo_failure_limit {
                        let msg = format!(
                            "连续 {consecutive_failures} 个筛选组合失败，已停止任务"
                        );
                        {
                            let mut st = self.stats.lock();
                            st.aborted = true;
                            st.error = msg.clone();
                        }
                        (self.on_log)(msg);
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn run_records(&self, records: Vec<ResourceRecord>) -> AppResult<CrawlStats> {
        {
            let mut st = self.stats.lock();
            *st = CrawlStats {
                task_mode: "crawl".to_string(),
                phase: "running".to_string(),
                resources_total: records.len(),
                running: true,
                ..CrawlStats::default()
            };
        }
        self.emit_progress();

        (self.on_log)(format!(
            "继续下载：仅处理未完成资源 {} 份，不重新扫描已完成资源",
            records.len()
        ));
        let workers = self.download_workers().await;
        if workers > 1 {
            (self.on_log)(format!(
                "试卷并发数：{workers}，单个试卷内部按页串行处理"
            ));
        }

        let batch_res = self.handle_resources(records).await;
        if self.cancel.is_cancelled() {
            self.stats.lock().paused = true;
            (self.on_log)("任务已暂停".to_string());
        }

        let mut st = self.stats.lock();
        st.running = false;
        st.phase = "finished".to_string();
        if batch_res.is_err() {
            st.outcome = "failed".to_string();
        } else if st.paused {
            st.outcome = "paused".to_string();
        } else if st.failed > 0 || st.paid_skipped > 0 || st.preview_limited > 0 {
            st.outcome = "partial".to_string();
        } else {
            st.outcome = "completed".to_string();
        }
        let snapshot = st.clone();
        drop(st);
        (self.on_progress)(snapshot.clone());
        batch_res?;
        Ok(snapshot)
    }

    pub async fn estimate(&self) -> AppResult<CrawlStats> {
        let catalog = TagCatalog::fetch(&self.client, &self.settings.study_phase_code).await?;
        let combos = catalog.combos(&self.filters)?;
        let mut stats = CrawlStats {
            task_mode: "estimate".to_string(),
            phase: "running".to_string(),
            total_combos: combos.len(),
            running: true,
            ..CrawlStats::default()
        };
        (self.on_log)(format!("开始预估 {} 个组合", combos.len()));

        for combo in combos {
            if self.cancel.is_cancelled() {
                stats.paused = true;
                break;
            }
            match self.estimate_combo_resources(&combo).await {
                Ok((matched, filtered)) => {
                    stats.resources_seen += matched;
                    stats.resources_total += matched;
                    stats.filtered_skipped += filtered;
                }
                Err(err) if err.is_cancelled() => {
                    stats.paused = true;
                    break;
                }
                Err(err) if err.requires_login() => {
                    stats.running = false;
                    stats.phase = "finished".to_string();
                    stats.outcome = "failed".to_string();
                    (self.on_progress)(stats);
                    return Err(err);
                }
                Err(exc) => {
                    stats.failed += 1;
                    (self.on_log)(format!("预估失败：{:?} - {exc}", combo.names()));
                }
            }
            stats.completed_combos += 1;
            (self.on_progress)(stats.clone());
            if self.sleep_jitter(self.settings.list_delay_seconds).await.is_err() {
                stats.paused = true;
                break;
            }
        }

        stats.running = false;
        stats.phase = if stats.paused {
            "finished".to_string()
        } else {
            "preview".to_string()
        };
        stats.outcome = if stats.paused {
            "paused".to_string()
        } else {
            "estimated".to_string()
        };
        (self.on_progress)(stats.clone());
        Ok(stats)
    }

    async fn estimate_combo_resources(&self, combo: &CrawlCombo) -> AppResult<(usize, usize)> {
        let mut page_num = 1usize;
        let mut matched = 0usize;
        let mut filtered = 0usize;
        let mut total_reported = 0usize;

        let max_pages = self
            .filters
            .max_pages_per_combo
            .or(self.settings.max_pages_per_combo)
            .unwrap_or(0);

        while !self.cancel.is_cancelled() {
            if max_pages > 0 && page_num > max_pages {
                break;
            }
            let data = self.list_resources_with_retry(combo, page_num).await?;
            if page_num == 1 {
                total_reported = data
                    .get("total")
                    .and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                    })
                    .unwrap_or(0) as usize;
                if combo.province.code.is_empty() {
                    return Ok((total_reported, 0));
                }
            }
            let items = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                break;
            }
            for item in &items {
                if Self::matches_selected_province(item, combo) {
                    matched += 1;
                } else {
                    filtered += 1;
                }
            }
            let total_page = data
                .get("totalPage")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                })
                .unwrap_or(0) as usize;
            if page_num >= total_page {
                break;
            }
            page_num += 1;
            self.sleep_jitter(self.settings.list_delay_seconds).await?;
        }

        if filtered > 0 {
            let names = combo.names();
            let prov = names.get("province").cloned().unwrap_or_default();
            (self.on_log)(format!(
                "预估地区过滤：已选 {prov}，过滤 {filtered}/{total_reported} 份"
            ));
        }
        Ok((matched, filtered))
    }

    async fn crawl_combo(&self, combo: &CrawlCombo) -> AppResult<ComboOutcome> {
        let mut page_num = 1usize;
        let names = combo.names();
        let prov_label = names.get("province").cloned().unwrap_or_default();
        (self.on_log)(format!(
            "抓取组合：{} / {} / {} / {} / {} / {}",
            names.get("year").map(String::as_str).unwrap_or(""),
            names.get("scene").map(String::as_str).unwrap_or(""),
            names.get("rank").map(String::as_str).unwrap_or(""),
            prov_label,
            names.get("grade").map(String::as_str).unwrap_or(""),
            names.get("term").map(String::as_str).unwrap_or(""),
        ));

        let max_pages = self
            .filters
            .max_pages_per_combo
            .or(self.settings.max_pages_per_combo)
            .unwrap_or(0);

        while !self.cancel.is_cancelled() {
            if max_pages > 0 && page_num > max_pages {
                return Ok(ComboOutcome::Completed);
            }

            let data = match self.list_resources_with_retry(combo, page_num).await {
                Ok(d) => d,
                Err(err) if err.is_cancelled() => return Ok(ComboOutcome::Stopped),
                Err(err @ AppError::StzyApi { .. } | err @ AppError::AuthExpired { .. }) => {
                    return Err(err)
                }
                Err(exc) => {
                    self.stats.lock().failed += 1;
                    self.emit_progress();
                    (self.on_log)(format!(
                        "组合列表连续失败，跳过当前组合：{prov_label} / 第 {page_num} 页 - {exc}"
                    ));
                    return Ok(ComboOutcome::Failed);
                }
            };

            if page_num == 1 {
                let total = data
                    .get("total")
                    .and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                    })
                    .unwrap_or(0) as usize;
                self.stats.lock().resources_total += total;
                self.emit_progress();
            }

            let items = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                return Ok(ComboOutcome::Completed);
            }

            let mut page_records = Vec::new();
            for item in &items {
                if self.cancel.is_cancelled() {
                    return Ok(ComboOutcome::Stopped);
                }
                if !Self::matches_selected_province(item, combo) {
                    let actual_prov = item
                        .get("provinceName")
                        .and_then(Value::as_str)
                        .unwrap_or("未知地区");
                    let res_name = item
                        .get("resourceName")
                        .or_else(|| item.get("resourceId"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    (self.on_log)(format!(
                        "接口返回非目标地区，已过滤：已选 {prov_label}，返回 {actual_prov} - {res_name}"
                    ));
                    self.skip_filtered_resource(res_name);
                    continue;
                }

                let record = build_record(item, combo, &self.settings.subject_name);
                if self.completed_resource_ids.contains(&record.resource_id) {
                    self.skip_completed_resource(&record);
                    continue;
                }
                page_records.push(record);
            }

            self.handle_resources(page_records).await?;
            if self.cancel.is_cancelled() {
                return Ok(ComboOutcome::Stopped);
            }

            let total_page = data
                .get("totalPage")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                })
                .unwrap_or(0) as usize;
            if page_num >= total_page {
                return Ok(ComboOutcome::Completed);
            }
            page_num += 1;
            if self.sleep_jitter(self.settings.list_delay_seconds).await.is_err() {
                return Ok(ComboOutcome::Stopped);
            }
        }
        Ok(ComboOutcome::Stopped)
    }

    async fn list_resources_with_retry(
        &self,
        combo: &CrawlCombo,
        page_num: usize,
    ) -> AppResult<Value> {
        let attempts = self.settings.list_max_retries.max(1);
        let prov = combo.names().get("province").cloned().unwrap_or_default();
        let mut last_err: Option<AppError> = None;

        for attempt in 1..=attempts {
            if self.cancel.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            match self
                .api
                .list_resources(combo, &self.filters, page_num)
                .await
            {
                Ok(data) => return Ok(data),
                Err(err) if err.is_cancelled() => return Err(AppError::Cancelled),
                Err(err @ AppError::StzyApi { .. } | err @ AppError::AuthExpired { .. }) => {
                    if err.requires_login() {
                        return Err(err);
                    }
                    (self.on_log)(format!(
                        "列表请求失败：{prov} / 第 {page_num} 页（{attempt}/{attempts}）- {err}"
                    ));
                    last_err = Some(err);
                }
                Err(err) => {
                    (self.on_log)(format!(
                        "列表请求失败：{prov} / 第 {page_num} 页（{attempt}/{attempts}）- {err}"
                    ));
                    last_err = Some(err);
                }
            }
            if attempt < attempts {
                self.sleep_jitter(self.settings.list_delay_seconds).await?;
            }
        }
        Err(last_err.unwrap_or_else(|| AppError::Message("列表请求失败".to_string())))
    }

    fn record_auth_expired(&self, message: String) {
        let mut guard = self.auth_expired_error.lock();
        if guard.is_none() {
            *guard = Some(message);
        }
        drop(guard);
        self.worker_cancel.cancel();
    }

    fn take_auth_expired_error(&self) -> Option<AppError> {
        self.auth_expired_error
            .lock()
            .clone()
            .map(|message| AppError::AuthExpired {
                code: "401".to_string(),
                message,
            })
    }

    async fn handle_resources(&self, records: Vec<ResourceRecord>) -> AppResult<()> {
        if records.is_empty() {
            return Ok(());
        }
        let workers = self.download_workers().await;
        if workers == 1 || records.len() <= 1 {
            (self.on_log)(format!(
                "本页待下载 {} 份，按顺序处理",
                records.len()
            ));
            for record in records {
                if self.worker_cancel.is_cancelled() {
                    break;
                }
                self.handle_single_resource(record).await;
            }
            if let Some(err) = self.take_auth_expired_error() {
                return Err(err);
            }
            return Ok(());
        }

        let concurrency = workers.min(records.len());
        (self.on_log)(format!(
            "本页待下载 {} 份，启动 {concurrency} 个下载协程",
            records.len()
        ));
        let page_sem = Arc::new(Semaphore::new(concurrency));
        let mut join_set = JoinSet::new();

        for record in records {
            if self.worker_cancel.is_cancelled() {
                break;
            }
            let runner = self.clone();
            let sem = page_sem.clone();
            join_set.spawn(async move {
                let permit = tokio::select! {
                    _ = runner.worker_cancel.cancelled() => return,
                    p = sem.acquire() => match p {
                        Ok(p) => p,
                        Err(_) => return,
                    },
                };
                if runner.worker_cancel.is_cancelled() {
                    drop(permit);
                    return;
                }
                runner.handle_single_resource(record).await;
                drop(permit);
            });
        }

        loop {
            if join_set.is_empty() {
                break;
            }
            tokio::select! {
                _ = self.worker_cancel.cancelled() => {
                    let _ = tokio::time::timeout(Duration::from_secs(3), async {
                        while join_set.join_next().await.is_some() {}
                    }).await;
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    break;
                }
                res = join_set.join_next() => {
                    if res.is_none() {
                        break;
                    }
                }
            }
        }
        if let Some(err) = self.take_auth_expired_error() {
            return Err(err);
        }
        Ok(())
    }

    async fn handle_single_resource(&self, mut record: ResourceRecord) {
        if self.worker_cancel.is_cancelled() {
            return;
        }
        {
            let mut st = self.stats.lock();
            st.resources_seen += 1;
            st.current_resource_name = record.resource_name.clone();
        }
        self.emit_progress();

        record.status = ResourceStatus::Downloading;
        record.error.clear();
        (self.on_record)(record.clone());
        (self.on_log)(format!(
            "开始下载：{} - {}",
            record.resource_id, record.resource_name
        ));

        let downloader = self.build_downloader();
        let global_permit = tokio::select! {
            _ = self.worker_cancel.cancelled() => Err(AppError::Cancelled),
            p = self.download_semaphore.acquire() => p.map_err(|_| AppError::Cancelled),
        };

        let mut interrupted = false;
        match global_permit {
            Ok(_permit) => match downloader.handle_resource(&mut record).await {
                Ok(result) => {
                    record.local_dir = result.local_dir;
                    record.image_count = result.saved_pages;
                    record.status = result.status.clone();
                    record.error = result.error;
                    {
                        let mut st = self.stats.lock();
                        st.images_downloaded += result.images_added;
                        st.paid_skipped += result.paid_unavailable;
                        if result.status == ResourceStatus::Completed {
                            st.resources_completed += 1;
                        } else if !matches!(
                            result.status,
                            ResourceStatus::PaidUnavailable | ResourceStatus::SkippedPaid
                        ) {
                            st.preview_limited += 1;
                        }
                    }
                }
                Err(err) if err.requires_login() => {
                    record.status = ResourceStatus::Pending;
                    record.error.clear();
                    interrupted = true;
                    self.record_auth_expired(err.user_message());
                }
                Err(err) if err.is_cancelled() || self.worker_cancel.is_cancelled() => {
                    record.status = ResourceStatus::Pending;
                    record.error.clear();
                    if self.cancel.is_cancelled() {
                        self.stats.lock().paused = true;
                    }
                    interrupted = true;
                }
                Err(exc) => {
                    record.status = ResourceStatus::Failed;
                    record.error = humanize_resource_error(&exc.to_string());
                    self.stats.lock().failed += 1;
                    (self.on_log)(format!("资源失败：{} - {exc}", record.resource_id));
                }
            },
            Err(_) => {
                record.status = ResourceStatus::Pending;
                record.error.clear();
                if self.cancel.is_cancelled() {
                    self.stats.lock().paused = true;
                }
                interrupted = true;
            }
        }

        if !interrupted {
            self.stats.lock().resources_processed += 1;
        }
        (self.on_record)(record.clone());
        if record.status == ResourceStatus::Completed {
            (self.on_log)(format!(
                "下载完成：{} - {}",
                record.resource_id, record.resource_name
            ));
        }
        self.emit_progress();
    }

    fn build_downloader(&self) -> DownloadService {
        let client = StzyHttpClient::with_credential_manager(
            self.settings.clone(),
            self.store.clone(),
            self.credential_manager.clone(),
            Some(self.proxy_pool.clone()),
            Some(self.worker_cancel.clone()),
            Some(self.on_proxy.clone()),
        );
        let api = StzyCrawlerApi::new(client.clone());
        DownloadService::new_with_paid_policy(
            self.settings.clone(),
            self.filters.download_paid,
            client,
            api,
            Some(self.convert_semaphore.clone()),
            Some(self.on_log.clone()),
        )
    }

    fn skip_completed_resource(&self, record: &ResourceRecord) {
        {
            let mut st = self.stats.lock();
            st.resources_seen += 1;
            st.resources_processed += 1;
            st.resources_completed += 1;
            st.current_resource_name = record.resource_name.clone();
        }
        self.emit_progress();
        (self.on_log)(format!(
            "续跑跳过已完成资源：{} - {}",
            record.resource_id, record.resource_name
        ));
    }

    fn skip_filtered_resource(&self, resource_name: &str) {
        {
            let mut st = self.stats.lock();
            st.resources_seen += 1;
            st.resources_processed += 1;
            st.filtered_skipped += 1;
            st.current_resource_name = resource_name.to_string();
        }
        self.emit_progress();
    }

    fn matches_selected_province(item: &Value, combo: &CrawlCombo) -> bool {
        if combo.province.code.is_empty() {
            return true;
        }
        if let Some(code) = item
            .get("provinceCode")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return code == combo.province.code.trim();
        }
        let norm = |s: &str| -> String {
            let mut t = s.trim().to_string();
            for suffix in [
                "壮族自治区",
                "回族自治区",
                "维吾尔自治区",
                "特别行政区",
                "自治区",
                "省",
                "市",
            ] {
                if let Some(stripped) = t.strip_suffix(suffix) {
                    if !stripped.is_empty() {
                        t = stripped.to_string();
                        break;
                    }
                }
            }
            t
        };
        let actual = item
            .get("provinceName")
            .and_then(Value::as_str)
            .unwrap_or("");
        norm(actual) == norm(&combo.province.name)
    }

    fn emit_progress(&self) {
        let snapshot = self.stats.lock().clone();
        (self.on_progress)(snapshot);
    }

    async fn sleep_jitter(&self, base_secs: f64) -> AppResult<()> {
        let jitter: f64 = rand::thread_rng().gen_range(0.0..0.2);
        let delay = base_secs.max(0.0) + jitter;
        if delay <= 0.001 {
            return Ok(());
        }
        tokio::select! {
            _ = self.cancel.cancelled() => Err(AppError::Cancelled),
            _ = tokio::time::sleep(Duration::from_secs_f64(delay)) => Ok(()),
        }
    }
}

enum ComboOutcome {
    Completed,
    Stopped,
    Failed,
}

fn humanize_resource_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "处理失败，请重试".to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("407") || lower.contains("proxy authentication") {
        return "代理节点鉴权失败（407），请检查代理提取链接或账号密码配置".to_string();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "网络或短效代理连接超时，点击「继续任务」可自动换节点重试".to_string();
    }
    if lower.contains("decoding response body") || lower.contains("传输流中断") {
        return "大文件下载流被代理节点中断，点击「继续任务」可自动换节点重试".to_string();
    }
    if lower.contains("error sending request for url")
        || lower.contains("connection closed")
        || lower.contains("connection reset")
        || lower.contains("connect error")
        || lower.contains("broken pipe")
        || lower.contains("eof")
        || lower.contains("dns error")
        || lower.contains("hyper::error")
    {
        return "网络或短效代理节点连接中断，点击「继续任务」可自动换节点重试".to_string();
    }
    if lower.contains("no cdhash") || lower.contains("loadlibraryerror") {
        return "PDF 渲染组件签名校验未通过，请在软件内点击「检查更新」升级至最新版".to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn run_records_aborts_immediately_on_auth_expired_without_marking_failed() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let mut settings = AppSettings::default();
        settings.data_dir = dir.path().to_path_buf();
        settings.output_dir = dir.path().join("out");
        settings.proxy_mode = "off".to_string();

        let mgr = Arc::new(AccountCredentialManager::new(settings.clone(), store.clone()));
        let seen_records: Arc<Mutex<Vec<ResourceRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = seen_records.clone();

        let runner = CrawlRunner::new(
            settings,
            CrawlFilters::default(),
            store,
            mgr,
            CancellationToken::new(),
            DynamicLimiter::new(1),
            DynamicLimiter::new(1),
            HashSet::new(),
            Arc::new(|_| {}),
            Arc::new(move |rec| seen_ref.lock().push(rec)),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        );

        let make_rec = |id: &str| ResourceRecord {
            resource_id: id.to_string(),
            resource_name: format!("测试试卷-{id}"),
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

        let err = runner
            .run_records(vec![make_rec("r1"), make_rec("r2"), make_rec("r3")])
            .await
            .expect_err("expected AuthExpired");
        assert!(err.requires_login(), "got unexpected error: {err}");

        let updates = seen_records.lock();
        // Only r1 should have been touched; r2 and r3 must not be attempted.
        assert!(updates.iter().all(|r| r.resource_id == "r1"));
        assert_eq!(
            updates.last().map(|r| r.status.clone()),
            Some(ResourceStatus::Pending)
        );
    }

    #[tokio::test]
    async fn estimate_aborts_immediately_on_auth_expired_instead_of_looping_combos() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use crate::auth::manager::test_support::{spawn_mock_server, MockHttpResponse};

        let list_hits = Arc::new(AtomicUsize::new(0));
        let list_srv = list_hits.clone();
        let (base_url, _) = spawn_mock_server(move |req| {
            if req.path.ends_with("/queryQuestionFixedTag") {
                return MockHttpResponse::json(
                    200,
                    json!({
                        "code": 200,
                        "data": [
                            {
                                "relField": "yearCode",
                                "children": [
                                    { "tagCode": "2025", "tagName": "2025" },
                                    { "tagCode": "2026", "tagName": "2026" }
                                ]
                            }
                        ]
                    }),
                );
            }
            list_srv.fetch_add(1, Ordering::SeqCst);
            MockHttpResponse::json(401, json!({ "code": 401, "message": "请登录后再试！" }))
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path()).unwrap();
        let mut settings = AppSettings::default();
        settings.data_dir = dir.path().to_path_buf();
        settings.output_dir = dir.path().join("out");
        settings.api_base_url = base_url.clone();
        settings.site_base_url = base_url;
        settings.proxy_mode = "off".to_string();
        settings.list_delay_seconds = 0.0;

        let mgr = Arc::new(AccountCredentialManager::new(settings.clone(), store.clone()));
        let mut filters = CrawlFilters::default();
        filters.years = vec!["2025".to_string(), "2026".to_string()];

        let runner = CrawlRunner::new(
            settings,
            filters,
            store,
            mgr,
            CancellationToken::new(),
            DynamicLimiter::new(1),
            DynamicLimiter::new(1),
            HashSet::new(),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        );

        let err = runner.estimate().await.expect_err("expected AuthExpired");
        assert!(err.requires_login(), "unexpected err: {err}");
        assert_eq!(list_hits.load(Ordering::SeqCst), 1);
    }
}
