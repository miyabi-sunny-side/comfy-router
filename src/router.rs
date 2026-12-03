//! Stateful multi-backend `ComfyUI` proxy, model-swap manager, and post-job releaser.
use crate::{
    config::{BackendConfig, Config},
    lease::{
        ALL_GROUP, LeaseInfo, LeaseRequest, LeaseTable, RawLeaseRequest, RawRenewRequest,
        validate_ttl,
    },
    route,
};
use axum::http::StatusCode;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tracing::{info, warn};
use uuid::Uuid;

const OWNER_CAPACITY: usize = 4096;
const POLL_STEP: Duration = Duration::from_millis(250);
const FREE_DEADLINE: Duration = Duration::from_secs(15);
const FREE_RIPPLE_BYTES: u64 = 512 << 20;
const RESIDUAL_VRAM_THRESHOLD_BYTES: u64 = 256 << 20;

pub struct BackendSlot {
    pub config: BackendConfig,
    last_signature: Mutex<Option<Vec<String>>>,
    latest_prompt: Mutex<Option<String>>,
    needs_free: AtomicBool,
    dispatched: AtomicU64,
}

impl BackendSlot {
    fn new(config: BackendConfig) -> Self {
        Self {
            config,
            last_signature: Mutex::new(None),
            latest_prompt: Mutex::new(None),
            needs_free: AtomicBool::new(false),
            dispatched: AtomicU64::new(0),
        }
    }
}

enum GroupGuard<'a> {
    Single {
        _all_read: RwLockReadGuard<'a, ()>,
        _group: OwnedMutexGuard<()>,
    },
    All {
        _all_write: RwLockWriteGuard<'a, ()>,
    },
}

struct OwnerIndex {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

impl OwnerIndex {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, prompt_id: String, backend_id: String) {
        if self.map.insert(prompt_id.clone(), backend_id).is_none() {
            self.order.push_back(prompt_id);
            while self.order.len() > OWNER_CAPACITY {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
        }
    }

    fn get(&self, prompt_id: &str) -> Option<&str> {
        self.map.get(prompt_id).map(String::as_str)
    }
}

pub struct RouterState {
    pub config: Config,
    pub backends: Vec<Arc<BackendSlot>>,
    http: reqwest::Client,
    owners: RwLock<OwnerIndex>,
    all_gate: RwLock<()>,
    group_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    leases: Mutex<LeaseTable>,
    lease_notify: Notify,
}

#[derive(Debug, Clone)]
pub struct ProxyReply {
    pub status: StatusCode,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Serialize)]
pub struct RouterStatus {
    pub status: &'static str,
    pub version: &'static str,
    pub default_backend: String,
    pub ram_available_gb: Option<f64>,
    pub backends: Vec<BackendStatus>,
    pub leases: Vec<LeaseInfo>,
}

#[derive(Debug, Serialize)]
pub struct BackendStatus {
    pub id: String,
    pub url: String,
    pub gpu_group: String,
    pub reachable: bool,
    pub running: usize,
    pub pending: usize,
    pub dispatched: u64,
    pub loaded_models: Option<Vec<String>>,
    pub free_after_job: bool,
    pub vram_free_gb: Option<f64>,
    pub vram_total_gb: Option<f64>,
}

impl RouterState {
    /// Builds a new [`RouterState`] from a validated [`Config`].
    ///
    /// # Panics
    /// Panics only if the TLS/HTTP client backend cannot be initialized.
    #[must_use]
    pub fn new(config: Config) -> Self {
        let timeout = Duration::from_millis(config.timeout_ms);
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .expect("HTTP client initialization");
        let backends = config
            .backends
            .iter()
            .cloned()
            .map(|b| Arc::new(BackendSlot::new(b)))
            .collect();
        Self {
            config,
            backends,
            http,
            owners: RwLock::new(OwnerIndex::new()),
            all_gate: RwLock::new(()),
            group_locks: Mutex::new(HashMap::new()),
            leases: Mutex::new(LeaseTable::default()),
            lease_notify: Notify::new(),
        }
    }

    async fn lock_group(&self, group: &str) -> GroupGuard<'_> {
        if group == ALL_GROUP {
            GroupGuard::All {
                _all_write: self.all_gate.write().await,
            }
        } else {
            let all_read = self.all_gate.read().await;
            let lock = {
                let mut map = self.group_locks.lock().await;
                map.entry(group.to_owned())
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone()
            };
            let group_guard = lock.lock_owned().await;
            GroupGuard::Single {
                _all_read: all_read,
                _group: group_guard,
            }
        }
    }

    fn slots_in_group(&self, group: &str) -> Vec<Arc<BackendSlot>> {
        if group == ALL_GROUP {
            self.backends.clone()
        } else {
            self.backends
                .iter()
                .filter(|b| b.config.effective_gpu_group() == group)
                .cloned()
                .collect()
        }
    }

    fn slot(&self, id: &str) -> Option<Arc<BackendSlot>> {
        self.backends.iter().find(|b| b.config.id == id).cloned()
    }

    fn default_slot(&self) -> Arc<BackendSlot> {
        self.slot(&self.config.default_backend)
            .expect("validated config always has default backend")
    }

    async fn record_owner(&self, prompt_id: &str, backend_id: &str) {
        self.owners
            .write()
            .await
            .insert(prompt_id.to_owned(), backend_id.to_owned());
    }

    async fn owner_of(&self, prompt_id: &str) -> Option<Arc<BackendSlot>> {
        let id = self.owners.read().await.get(prompt_id).map(str::to_owned)?;
        self.slot(&id)
    }

    /// Routes and submits `POST /prompt` to the selected backend.
    pub async fn submit_prompt(self: &Arc<Self>, mut payload: Value) -> ProxyReply {
        let Some(obj) = payload.as_object_mut() else {
            return json_error(StatusCode::BAD_REQUEST, "prompt body must be a JSON object");
        };
        let prompt_graph = obj.get("prompt").cloned().unwrap_or(Value::Null);
        let (target_cfg, matched_rule) = route::select_backend(&self.config, &prompt_graph);
        let target_id = target_cfg.id.clone();
        let Some(slot) = self.slot(&target_id) else {
            return json_error(StatusCode::BAD_GATEWAY, "selected backend missing");
        };

        let existing_id = obj
            .get("prompt_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let prompt_id = if let Some(id) = existing_id {
            id
        } else {
            let id = Uuid::new_v4().to_string();
            obj.insert("prompt_id".into(), Value::String(id.clone()));
            id
        };

        self.record_owner(&prompt_id, &slot.config.id).await;
        let signature = route::model_signature(&prompt_graph);
        info!(
            prompt_id = %prompt_id,
            backend = %slot.config.id,
            rule = matched_rule.unwrap_or("default"),
            "routing prompt"
        );

        let group = slot.config.effective_gpu_group().to_owned();
        let lease_deadline =
            Instant::now() + Duration::from_secs(self.config.ram_wait_seconds.max(1));
        let Some(guard) = self.acquire_group_for_prompt(&group, lease_deadline).await else {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("gpu_group {group:?} is busy with an active lease"),
            );
        };

        self.free_pending_external(&group, None).await;
        self.free_sibling_backends(&group, &slot.config.id).await;
        self.wait_for_ram_if_needed(&slot).await;
        if slot.config.manage_models {
            self.maybe_swap_model(&slot, &signature).await;
        }

        let url = format!("{}/prompt", slot.config.url);
        let response = match self.http.post(&url).json(&payload).send().await {
            Ok(resp) => resp,
            Err(err) => {
                warn!(backend = %slot.config.id, error = %err, "backend /prompt failed");
                return json_error(
                    StatusCode::BAD_GATEWAY,
                    &format!("backend {} unreachable: {err}", slot.config.id),
                );
            }
        };

        let status = StatusCode::from_u16(response.status().as_u16())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = response.bytes().await.unwrap_or_default().to_vec();

        if status.is_success() {
            let final_id = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|v| {
                    v.get("prompt_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| prompt_id.clone());
            if final_id != prompt_id {
                self.record_owner(&final_id, &slot.config.id).await;
            }
            slot.dispatched.fetch_add(1, Ordering::Relaxed);
            slot.needs_free.store(true, Ordering::Release);
            *slot.last_signature.lock().await = Some(signature);
            *slot.latest_prompt.lock().await = Some(final_id.clone());
            drop(guard);

            if slot.config.free_after_job {
                let state = Arc::clone(self);
                let slot_bg = Arc::clone(&slot);
                tokio::spawn(async move {
                    state.watch_and_free(slot_bg, final_id).await;
                });
            }
        }

        ProxyReply {
            status,
            content_type,
            body,
        }
    }

    async fn acquire_group_for_prompt<'a>(
        &'a self,
        group: &str,
        deadline: Instant,
    ) -> Option<GroupGuard<'a>> {
        loop {
            let guard = self.lock_group(group).await;
            let notified = self.lease_notify.notified();
            tokio::pin!(notified);
            let wait_until = {
                let mut table = self.leases.lock().await;
                let now = Instant::now();
                table.purge_expired(now);
                if table.conflicts_with(group, now) {
                    notified.as_mut().enable();
                    table.earliest_conflict_expiry(group, now)
                } else {
                    None
                }
            };
            let Some(exp) = wait_until else {
                return Some(guard);
            };
            drop(guard);
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let sleep_for = exp.min(deadline).saturating_duration_since(now);
            let _ = tokio::time::timeout(sleep_for, notified).await;
        }
    }

    async fn free_pending_external(&self, group: &str, exclude_url: Option<&str>) {
        let urls = self
            .leases
            .lock()
            .await
            .take_pending_free_urls(group, exclude_url);
        for url in urls {
            info!(gpu_group = %group, free_url = %url, "releasing previous external lease holder");
            if let Err(err) = self
                .http
                .post(&url)
                .json(&json!({"unload_models": true, "free_memory": true}))
                .send()
                .await
            {
                warn!(gpu_group = %group, free_url = %url, error = %err, "external free_url request failed");
            }
        }
    }

    async fn free_sibling_backends(&self, group: &str, active_id: &str) {
        for other in self.slots_in_group(group) {
            if other.config.id == active_id {
                continue;
            }
            if !other.needs_free.load(Ordering::Acquire)
                && !self.backend_holds_residual_vram(&other).await
            {
                continue;
            }
            let _ = self
                .wait_backend_idle(&other, Instant::now() + Duration::from_mins(1))
                .await;
            info!(
                gpu_group = %group,
                previous_backend = %other.config.id,
                next_backend = %active_id,
                "switching backend within gpu_group; freeing previous backend"
            );
            self.free_backend_and_wait(&other).await;
            *other.last_signature.lock().await = None;
        }
    }

    async fn backend_holds_residual_vram(&self, slot: &BackendSlot) -> bool {
        let Some(stats) = self
            .fetch_json(&format!("{}/system_stats", slot.config.url))
            .await
        else {
            return false;
        };
        let torch_vram: u64 = stats
            .get("devices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|d| d.get("torch_vram_total").and_then(Value::as_u64))
            .sum();
        torch_vram >= RESIDUAL_VRAM_THRESHOLD_BYTES
    }

    async fn wait_backend_idle(&self, slot: &BackendSlot, deadline: Instant) -> bool {
        while Instant::now() < deadline {
            let Some(queue) = self.fetch_json(&format!("{}/queue", slot.config.url)).await else {
                return true;
            };
            if route::queue_len(&queue) == 0 {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::time::sleep(POLL_STEP.min(remaining)).await;
        }
        self.fetch_json(&format!("{}/queue", slot.config.url))
            .await
            .is_none_or(|queue| route::queue_len(&queue) == 0)
    }

    async fn first_busy_backend(&self, slots: &[Arc<BackendSlot>]) -> Option<String> {
        for slot in slots {
            if let Some(queue) = self.fetch_json(&format!("{}/queue", slot.config.url)).await
                && route::queue_len(&queue) > 0
            {
                return Some(slot.config.id.clone());
            }
        }
        None
    }

    async fn free_slots_for_lease(&self, group: &str, holder: &str, slots: &[Arc<BackendSlot>]) {
        for slot in slots {
            let has_sig = slot.last_signature.lock().await.is_some();
            if slot.needs_free.load(Ordering::Acquire)
                || has_sig
                || self.backend_holds_residual_vram(slot).await
            {
                info!(
                    gpu_group = %group,
                    backend = %slot.config.id,
                    holder = %holder,
                    "freeing ComfyUI backend before granting external lease"
                );
                self.free_backend_and_wait(slot).await;
                *slot.last_signature.lock().await = None;
            }
        }
    }

    /// Acquires an exclusive GPU group lease for an external inference process.
    pub async fn acquire_lease(&self, raw: RawLeaseRequest) -> ProxyReply {
        let req = match LeaseRequest::validate(raw) {
            Ok(req) => req,
            Err(msg) => return json_error(StatusCode::BAD_REQUEST, &msg),
        };
        let deadline = Instant::now() + req.wait;
        let need_ram_gb = self
            .config
            .group_min_free_ram_gb(&req.gpu_group)
            .max(req.min_free_ram_gb);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let need_ram_bytes = (need_ram_gb * 1024.0 * 1024.0 * 1024.0) as u64;

        loop {
            let guard = self.lock_group(&req.gpu_group).await;
            let notified = self.lease_notify.notified();
            tokio::pin!(notified);
            let conflict_expiry = {
                let mut table = self.leases.lock().await;
                let now = Instant::now();
                table.purge_expired(now);
                if table.conflicts_with(&req.gpu_group, now) {
                    notified.as_mut().enable();
                    table.earliest_conflict_expiry(&req.gpu_group, now)
                } else {
                    None
                }
            };
            if let Some(exp) = conflict_expiry {
                drop(guard);
                let now = Instant::now();
                if now >= deadline {
                    return json_error(
                        StatusCode::CONFLICT,
                        &format!("gpu_group {:?} is currently leased", req.gpu_group),
                    );
                }
                let sleep_for = exp.min(deadline).saturating_duration_since(now);
                let _ = tokio::time::timeout(sleep_for, notified).await;
                continue;
            }

            let group_slots = self.slots_in_group(&req.gpu_group);
            if let Some(id) = self.first_busy_backend(&group_slots).await {
                drop(guard);
                let now = Instant::now();
                if now >= deadline {
                    return json_error(
                        StatusCode::CONFLICT,
                        &format!("backend {id:?} in gpu_group {:?} is busy", req.gpu_group),
                    );
                }
                tokio::time::sleep(POLL_STEP.min(deadline.saturating_duration_since(now))).await;
                continue;
            }

            self.free_slots_for_lease(&req.gpu_group, &req.holder, &group_slots)
                .await;
            self.free_pending_external(&req.gpu_group, req.free_url.as_deref())
                .await;

            if need_ram_bytes > 0
                && let Some(avail) = host_ram_available_bytes()
                && avail < need_ram_bytes
            {
                drop(guard);
                let now = Instant::now();
                if now >= deadline {
                    return json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &format!(
                            "insufficient host RAM for gpu_group {:?} (need {need_ram_gb:.1} GiB)",
                            req.gpu_group
                        ),
                    );
                }
                tokio::time::sleep(
                    Duration::from_millis(500).min(deadline.saturating_duration_since(now)),
                )
                .await;
                continue;
            }

            let id = Uuid::new_v4().to_string();
            let inserted = self.leases.lock().await.insert(id, &req, Instant::now());
            drop(guard);
            return match inserted {
                Ok(info) => {
                    info!(
                        lease_id = %info.id,
                        gpu_group = %info.gpu_group,
                        holder = %info.holder,
                        ttl_secs = info.ttl_secs,
                        "granted GPU group lease"
                    );
                    json_ok(&json!(info))
                }
                Err(msg) => json_error(StatusCode::CONFLICT, &msg),
            };
        }
    }

    /// Extends an active GPU group lease TTL.
    pub async fn renew_lease(&self, id: &str, raw: RawRenewRequest) -> ProxyReply {
        let ttl = match validate_ttl(raw.ttl_secs) {
            Ok(ttl) => ttl,
            Err(msg) => return json_error(StatusCode::BAD_REQUEST, &msg),
        };
        let renewed = self.leases.lock().await.renew(id, ttl, Instant::now());
        match renewed {
            Some(info) => json_ok(&json!(info)),
            None => json_error(StatusCode::NOT_FOUND, "lease not found or expired"),
        }
    }

    /// Releases an active GPU group lease and wakes any waiting callers.
    pub async fn release_lease(&self, id: &str, freed: bool) -> ProxyReply {
        let released = self.leases.lock().await.release(id, freed, Instant::now());
        match released {
            Some(info) => {
                self.lease_notify.notify_waiters();
                info!(
                    lease_id = %info.id,
                    gpu_group = %info.gpu_group,
                    holder = %info.holder,
                    freed,
                    "released GPU group lease"
                );
                json_ok(&json!({"released": true, "lease": info}))
            }
            None => json_error(StatusCode::NOT_FOUND, "lease not found or already released"),
        }
    }

    /// Lists all active GPU group leases.
    pub async fn list_leases(&self) -> ProxyReply {
        let leases = self.leases.lock().await.active_leases(Instant::now());
        json_ok(&json!({"leases": leases}))
    }

    async fn wait_for_ram_if_needed(&self, slot: &BackendSlot) {
        if slot.config.min_free_ram_gb <= 0.0 {
            return;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let min_bytes = (slot.config.min_free_ram_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        let deadline = Instant::now() + Duration::from_secs(self.config.ram_wait_seconds);
        let mut logged = false;
        while Instant::now() < deadline {
            let Some(avail) = host_ram_available_bytes() else {
                return;
            };
            if avail >= min_bytes {
                return;
            }
            if !logged {
                info!(
                    backend = %slot.config.id,
                    avail_mb = avail / (1024 * 1024),
                    need_mb = min_bytes / (1024 * 1024),
                    "waiting for host RAM before dispatch"
                );
                logged = true;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn maybe_swap_model(&self, slot: &BackendSlot, next_sig: &[String]) {
        if next_sig.is_empty() {
            return;
        }
        let prev = slot.last_signature.lock().await.clone();
        if prev.as_deref() == Some(next_sig) || prev.is_none() {
            return;
        }

        // Wait until this backend's queue drains before freeing its loaded models.
        let _ = self
            .wait_backend_idle(slot, Instant::now() + Duration::from_mins(1))
            .await;

        info!(backend = %slot.config.id, "swapping model; requesting backend /free");
        self.free_backend_and_wait(slot).await;
        *slot.last_signature.lock().await = None;
    }

    async fn watch_and_free(self: Arc<Self>, slot: Arc<BackendSlot>, prompt_id: String) {
        let deadline = Instant::now() + Duration::from_hours(1);
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let Some(queue) = self.fetch_json(&format!("{}/queue", slot.config.url)).await else {
                return;
            };
            if !route::queue_contains(&queue, &prompt_id) {
                break;
            }
        }

        let _guard = self.lock_group(slot.config.effective_gpu_group()).await;
        if slot.latest_prompt.lock().await.as_deref() != Some(prompt_id.as_str()) {
            return;
        }
        if !slot.needs_free.load(Ordering::Acquire) {
            return;
        }
        if let Some(queue) = self.fetch_json(&format!("{}/queue", slot.config.url)).await
            && route::queue_len(&queue) > 0
        {
            return;
        }
        info!(backend = %slot.config.id, prompt_id = %prompt_id, "releasing idle backend memory after job");
        let _ = self.send_free(&slot).await;
        *slot.last_signature.lock().await = None;
    }

    async fn free_backend_and_wait(&self, slot: &BackendSlot) {
        let before = self.backend_free_mem(slot).await;
        if !self.send_free(slot).await {
            return;
        }
        let deadline = Instant::now() + FREE_DEADLINE;
        let mut last = before;
        let mut grew = false;
        let mut calm: u32 = 0;
        while Instant::now() < deadline {
            tokio::time::sleep(POLL_STEP).await;
            let now = self.backend_free_mem(slot).await;
            if let (Some(prev), Some(curr)) = (last, now)
                && curr > prev.saturating_add(FREE_RIPPLE_BYTES)
            {
                grew = true;
                calm = 0;
                last = Some(curr);
                continue;
            }
            last = now.or(last);
            calm += 1;
            let needed = if grew { 2 } else { 4 };
            if calm >= needed {
                return;
            }
            if !grew {
                let _ = self.send_free(slot).await;
            }
        }
    }

    async fn backend_free_mem(&self, slot: &BackendSlot) -> Option<u64> {
        let stats = self
            .fetch_json(&format!("{}/system_stats", slot.config.url))
            .await?;
        let ram = stats.pointer("/system/ram_free").and_then(Value::as_u64)?;
        let vram: u64 = stats
            .get("devices")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(|d| d.get("vram_free").and_then(Value::as_u64))
            .sum();
        Some(ram.saturating_add(vram))
    }

    async fn send_free(&self, slot: &BackendSlot) -> bool {
        let url = format!("{}/free", slot.config.url);
        let ok = self
            .http
            .post(&url)
            .json(&json!({"unload_models": true, "free_memory": true}))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if ok {
            slot.needs_free.store(false, Ordering::Release);
        }
        ok
    }

    /// Replicates an upload (`POST /upload/image` or `/upload/mask`) to all backends with
    /// `receive_uploads: true`, preserving the original multipart boundary and headers.
    pub async fn upload(
        &self,
        path: &str,
        content_type: Option<String>,
        body: Vec<u8>,
    ) -> ProxyReply {
        let targets: Vec<Arc<BackendSlot>> = self
            .backends
            .iter()
            .filter(|b| b.config.receive_uploads)
            .cloned()
            .collect();
        let mut handles = Vec::with_capacity(targets.len());
        for slot in targets {
            let http = self.http.clone();
            let url = format!("{}{path}", slot.config.url);
            let ct = content_type.clone();
            let data = body.clone();
            let id = slot.config.id.clone();
            handles.push(tokio::spawn(async move {
                let mut req = http.post(&url).body(data);
                if let Some(ct) = ct {
                    req = req.header(reqwest::header::CONTENT_TYPE, ct);
                }
                match req.send().await {
                    Ok(resp) => {
                        let status = StatusCode::from_u16(resp.status().as_u16())
                            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                        let rct = resp
                            .headers()
                            .get(reqwest::header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let bytes = resp.bytes().await.unwrap_or_default().to_vec();
                        Ok(ProxyReply {
                            status,
                            content_type: rct,
                            body: bytes,
                        })
                    }
                    Err(err) => Err(format!("backend {id} upload failed: {err}")),
                }
            }));
        }

        let mut primary: Option<ProxyReply> = None;
        let mut first_err: Option<String> = None;
        for handle in handles {
            match handle.await {
                Ok(Ok(reply)) => {
                    if primary.is_none()
                        || (reply.status.is_success()
                            && !primary.as_ref().is_some_and(|p| p.status.is_success()))
                    {
                        primary = Some(reply);
                    }
                }
                Ok(Err(err)) => {
                    warn!("{err}");
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(err) => warn!("upload join error: {err}"),
            }
        }
        primary.unwrap_or_else(|| {
            json_error(
                StatusCode::BAD_GATEWAY,
                first_err.as_deref().unwrap_or("upload failed"),
            )
        })
    }

    /// Looks up `GET /history/{id}` on the owning backend, falling back to scanning all backends.
    pub async fn history_by_id(&self, prompt_id: &str) -> ProxyReply {
        if let Some(slot) = self.owner_of(prompt_id).await
            && let Some(val) = self
                .fetch_json(&format!("{}/history/{prompt_id}", slot.config.url))
                .await
            && val.get(prompt_id).is_some()
        {
            return json_ok(&val);
        }

        for slot in &self.backends {
            if let Some(val) = self
                .fetch_json(&format!("{}/history/{prompt_id}", slot.config.url))
                .await
                && val.get(prompt_id).is_some()
            {
                self.record_owner(prompt_id, &slot.config.id).await;
                return json_ok(&val);
            }
        }
        json_ok(&Value::Object(Map::new()))
    }

    /// Merges `GET /history` across all backends, honoring `max_items`.
    pub async fn history_all(&self, query: Option<&str>, max_items: Option<usize>) -> ProxyReply {
        let suffix = query.map_or_else(String::new, |q| format!("?{q}"));
        let values = self.fetch_all_json(&format!("/history{suffix}")).await;
        if values.is_empty() {
            return json_error(StatusCode::BAD_GATEWAY, "no backend reachable");
        }
        let merged = route::merge_history(&values, max_items);
        json_ok(&merged)
    }

    /// Routes `POST /history` deletes to owning backends (or fans out for `clear` / unknown ids).
    pub async fn mutate_history(&self, body: Value) -> ProxyReply {
        self.route_delete_or_clear("/history", body).await
    }

    /// Merges `GET /queue` across all backends.
    pub async fn queue_all(&self) -> ProxyReply {
        let values = self.fetch_all_json("/queue").await;
        if values.is_empty() {
            return json_error(StatusCode::BAD_GATEWAY, "no backend reachable");
        }
        json_ok(&route::merge_queues(&values))
    }

    /// Routes `POST /queue` deletes to owning backends (or fans out for `clear` / unknown ids).
    pub async fn mutate_queue(&self, body: Value) -> ProxyReply {
        self.route_delete_or_clear("/queue", body).await
    }

    async fn route_delete_or_clear(&self, path: &str, body: Value) -> ProxyReply {
        let clear = body.get("clear").and_then(Value::as_bool).unwrap_or(false);
        let deletes: Vec<String> = body
            .get("delete")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        if clear || deletes.is_empty() {
            let mut any_ok = false;
            for slot in &self.backends {
                if self
                    .http
                    .post(format!("{}{path}", slot.config.url))
                    .json(&body)
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    any_ok = true;
                }
            }
            return if any_ok {
                ProxyReply {
                    status: StatusCode::OK,
                    content_type: None,
                    body: Vec::new(),
                }
            } else {
                json_error(StatusCode::BAD_GATEWAY, "no backend accepted mutation")
            };
        }

        let mut per_backend: HashMap<String, Vec<String>> = HashMap::new();
        let mut unknown = Vec::new();
        for id in deletes {
            if let Some(slot) = self.owner_of(&id).await {
                per_backend
                    .entry(slot.config.id.clone())
                    .or_default()
                    .push(id);
            } else {
                unknown.push(id);
            }
        }
        if !unknown.is_empty() {
            for slot in &self.backends {
                per_backend
                    .entry(slot.config.id.clone())
                    .or_default()
                    .extend(unknown.iter().cloned());
            }
        }

        let mut any_ok = false;
        for (backend_id, ids) in per_backend {
            if let Some(slot) = self.slot(&backend_id)
                && self
                    .http
                    .post(format!("{}{path}", slot.config.url))
                    .json(&json!({"delete": ids}))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
            {
                any_ok = true;
            }
        }
        if any_ok {
            ProxyReply {
                status: StatusCode::OK,
                content_type: None,
                body: Vec::new(),
            }
        } else {
            json_error(StatusCode::BAD_GATEWAY, "no backend accepted mutation")
        }
    }

    /// Routes `POST /interrupt` to the owning backend when `prompt_id` is provided, or fans out.
    pub async fn interrupt(&self, body: Option<Value>) -> ProxyReply {
        let prompt_id = body
            .as_ref()
            .and_then(|v| v.get("prompt_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);

        let targets = if let Some(id) = &prompt_id
            && let Some(slot) = self.owner_of(id).await
        {
            vec![slot]
        } else {
            self.backends.clone()
        };

        let mut any_ok = false;
        for slot in targets {
            let mut req = self.http.post(format!("{}/interrupt", slot.config.url));
            if let Some(payload) = &body {
                req = req.json(payload);
            }
            if req.send().await.is_ok_and(|r| r.status().is_success()) {
                any_ok = true;
            }
        }
        if any_ok {
            ProxyReply {
                status: StatusCode::OK,
                content_type: None,
                body: Vec::new(),
            }
        } else {
            json_error(StatusCode::BAD_GATEWAY, "interrupt failed on backends")
        }
    }

    /// Downloads an output file via `GET /view?...`, trying backends in order until one serves 2xx.
    pub async fn view(&self, query: Option<&str>) -> ProxyReply {
        let suffix = query.map_or_else(String::new, |q| format!("?{q}"));
        for slot in &self.backends {
            let url = format!("{}/view{suffix}", slot.config.url);
            if let Ok(resp) = self.http.get(&url).send().await
                && resp.status().is_success()
            {
                let content_type = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let body = resp.bytes().await.unwrap_or_default().to_vec();
                return ProxyReply {
                    status: StatusCode::OK,
                    content_type,
                    body,
                };
            }
        }
        ProxyReply {
            status: StatusCode::NOT_FOUND,
            content_type: Some("text/plain".into()),
            body: b"file not found on any backend\n".to_vec(),
        }
    }

    /// Merges `GET /system_stats` from all reachable backends.
    pub async fn system_stats(&self) -> ProxyReply {
        let mut handles = Vec::with_capacity(self.backends.len());
        for slot in &self.backends {
            let http = self.http.clone();
            let id = slot.config.id.clone();
            let url = format!("{}/system_stats", slot.config.url);
            handles.push(tokio::spawn(async move {
                let resp = http.get(&url).send().await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let val = resp.json::<Value>().await.ok()?;
                Some((id, val))
            }));
        }
        let mut results = Vec::new();
        for handle in handles {
            if let Ok(Some(item)) = handle.await {
                results.push(item);
            }
        }
        if results.is_empty() {
            return json_error(StatusCode::BAD_GATEWAY, "no backend reachable");
        }
        let borrowed: Vec<(&str, Value)> = results
            .iter()
            .map(|(id, v)| (id.as_str(), v.clone()))
            .collect();
        json_ok(&route::merge_system_stats(&borrowed))
    }

    /// Forwards `POST /free` to one named backend (`?backend=<id>`) or all backends.
    pub async fn free(&self, backend_filter: Option<&str>, body: Value) -> ProxyReply {
        let targets: Vec<Arc<BackendSlot>> = if let Some(id) = backend_filter {
            let Some(slot) = self.slot(id) else {
                return json_error(StatusCode::NOT_FOUND, "backend not found");
            };
            vec![slot]
        } else {
            self.backends.clone()
        };

        let mut any_ok = false;
        for slot in targets {
            if self
                .http
                .post(format!("{}/free", slot.config.url))
                .json(&body)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                slot.needs_free.store(false, Ordering::Release);
                *slot.last_signature.lock().await = None;
                any_ok = true;
            }
        }
        if any_ok {
            ProxyReply {
                status: StatusCode::OK,
                content_type: None,
                body: Vec::new(),
            }
        } else {
            json_error(StatusCode::BAD_GATEWAY, "no backend accepted /free")
        }
    }

    /// Proxies `GET /internal/logs/raw` to the default backend.
    pub async fn raw_logs(&self) -> ProxyReply {
        self.proxy_get_default("/internal/logs/raw").await
    }

    /// Proxies `GET /object_info` or `GET /object_info/{node}` to the default backend.
    pub async fn object_info(&self, node: Option<&str>) -> ProxyReply {
        let path = match node {
            Some(name) if !name.is_empty() => format!("/object_info/{name}"),
            _ => "/object_info".to_owned(),
        };
        self.proxy_get_default(&path).await
    }

    pub async fn refmods_library(&self) -> ProxyReply {
        self.proxy_get_default("/refmods/library").await
    }

    async fn proxy_get_default(&self, path: &str) -> ProxyReply {
        let slot = self.default_slot();
        match self
            .http
            .get(format!("{}{path}", slot.config.url))
            .send()
            .await
        {
            Ok(resp) => {
                let status = StatusCode::from_u16(resp.status().as_u16())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                let ct = resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let body = resp.bytes().await.unwrap_or_default().to_vec();
                ProxyReply {
                    status,
                    content_type: ct,
                    body,
                }
            }
            Err(err) => json_error(StatusCode::BAD_GATEWAY, &err.to_string()),
        }
    }

    /// Builds live status JSON for `GET /api/router/status` (consumed by `home-dock`).
    pub async fn router_status(&self) -> RouterStatus {
        let mut backends = Vec::with_capacity(self.backends.len());
        for slot in &self.backends {
            let queue = self.fetch_json(&format!("{}/queue", slot.config.url)).await;
            let stats = self
                .fetch_json(&format!("{}/system_stats", slot.config.url))
                .await;
            let reachable = queue.is_some() || stats.is_some();
            let running = queue
                .as_ref()
                .and_then(|q| {
                    q.get("queue_running")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                })
                .unwrap_or(0);
            let pending = queue
                .as_ref()
                .and_then(|q| {
                    q.get("queue_pending")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                })
                .unwrap_or(0);
            let vram_free_gb = stats
                .as_ref()
                .and_then(|s| s.pointer("/devices/0/vram_free").and_then(Value::as_f64))
                .map(bytes_to_gb);
            let vram_total_gb = stats
                .as_ref()
                .and_then(|s| s.pointer("/devices/0/vram_total").and_then(Value::as_f64))
                .map(bytes_to_gb);
            let loaded_models = slot.last_signature.lock().await.clone();
            backends.push(BackendStatus {
                id: slot.config.id.clone(),
                url: slot.config.url.clone(),
                gpu_group: slot.config.effective_gpu_group().to_owned(),
                reachable,
                running,
                pending,
                dispatched: slot.dispatched.load(Ordering::Relaxed),
                loaded_models,
                free_after_job: slot.config.free_after_job,
                vram_free_gb,
                vram_total_gb,
            });
        }
        #[allow(clippy::cast_precision_loss)]
        let ram_available_gb = host_ram_available_bytes().map(|b| bytes_to_gb(b as f64));
        let leases = self.leases.lock().await.active_leases(Instant::now());
        RouterStatus {
            status: "ok",
            version: env!("CARGO_PKG_VERSION"),
            default_backend: self.config.default_backend.clone(),
            ram_available_gb,
            backends,
            leases,
        }
    }

    async fn fetch_json(&self, url: &str) -> Option<Value> {
        let resp = self.http.get(url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<Value>().await.ok()
    }

    async fn fetch_all_json(&self, path: &str) -> Vec<Value> {
        let mut handles = Vec::with_capacity(self.backends.len());
        for slot in &self.backends {
            let http = self.http.clone();
            let url = format!("{}{path}", slot.config.url);
            handles.push(tokio::spawn(async move {
                let resp = http.get(&url).send().await.ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                resp.json::<Value>().await.ok()
            }));
        }
        let mut out = Vec::new();
        for handle in handles {
            if let Ok(Some(val)) = handle.await {
                out.push(val);
            }
        }
        out
    }
}

fn host_ram_available_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    route::parse_ram_available_bytes(&text)
}

fn bytes_to_gb(bytes: f64) -> f64 {
    ((bytes / (1024.0 * 1024.0 * 1024.0)) * 10.0).round() / 10.0
}

fn json_ok(value: &Value) -> ProxyReply {
    ProxyReply {
        status: StatusCode::OK,
        content_type: Some("application/json".into()),
        body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
    }
}

fn json_error(status: StatusCode, message: &str) -> ProxyReply {
    ProxyReply {
        status,
        content_type: Some("application/json".into()),
        body: serde_json::to_vec(&json!({"error": {"message": message}}))
            .unwrap_or_else(|_| b"{}".to_vec()),
    }
}
