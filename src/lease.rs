//! Pure GPU group lease state, conflict detection, TTL expiry, and pending external `/free` tracking.
use crate::config::{validate_http_url, validate_id};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

pub const ALL_GROUP: &str = "all";
pub const DEFAULT_TTL_SECS: u64 = 300;
pub const MIN_TTL_SECS: u64 = 1;
pub const MAX_TTL_SECS: u64 = 3600;
pub const DEFAULT_WAIT_SECS: u64 = 60;
pub const MAX_WAIT_SECS: u64 = 600;
const MAX_HOLDER_LEN: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLeaseRequest {
    pub gpu_group: String,
    pub holder: String,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    #[serde(default)]
    pub wait_secs: Option<u64>,
    #[serde(default)]
    pub free_url: Option<String>,
    #[serde(default)]
    pub min_free_ram_gb: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawRenewRequest {
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LeaseRequest {
    pub gpu_group: String,
    pub holder: String,
    pub ttl: Duration,
    pub wait: Duration,
    pub free_url: Option<String>,
    pub min_free_ram_gb: f64,
}

impl LeaseRequest {
    /// Validates and normalizes an incoming lease request.
    ///
    /// # Errors
    /// Returns a descriptive error when any field is missing or out of bounds.
    pub fn validate(raw: RawLeaseRequest) -> Result<Self, String> {
        validate_id(&raw.gpu_group, "gpu_group")?;
        let holder = raw.holder.trim().to_owned();
        if holder.is_empty() || holder.chars().count() > MAX_HOLDER_LEN {
            return Err(format!(
                "holder must be 1..={MAX_HOLDER_LEN} non-whitespace characters"
            ));
        }
        let ttl =
            validate_ttl(raw.ttl_secs)?.unwrap_or_else(|| Duration::from_secs(DEFAULT_TTL_SECS));
        let wait_secs = raw.wait_secs.unwrap_or(DEFAULT_WAIT_SECS);
        if wait_secs > MAX_WAIT_SECS {
            return Err(format!("wait_secs must be 0..={MAX_WAIT_SECS}"));
        }
        let free_url = match raw.free_url.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(url) => Some(validate_http_url(url, "free_url")?),
        };
        let min_free_ram_gb = raw.min_free_ram_gb.unwrap_or(0.0);
        if !min_free_ram_gb.is_finite() || min_free_ram_gb < 0.0 {
            return Err("min_free_ram_gb must be a non-negative number".into());
        }
        Ok(Self {
            gpu_group: raw.gpu_group,
            holder,
            ttl,
            wait: Duration::from_secs(wait_secs),
            free_url,
            min_free_ram_gb,
        })
    }
}

/// Validates an optional renewal TTL in seconds.
///
/// # Errors
/// Returns a descriptive error when `ttl_secs` is outside `MIN_TTL_SECS..=MAX_TTL_SECS`.
pub fn validate_ttl(ttl_secs: Option<u64>) -> Result<Option<Duration>, String> {
    match ttl_secs {
        None => Ok(None),
        Some(secs) if (MIN_TTL_SECS..=MAX_TTL_SECS).contains(&secs) => {
            Ok(Some(Duration::from_secs(secs)))
        }
        Some(_) => Err(format!(
            "ttl_secs must be between {MIN_TTL_SECS} and {MAX_TTL_SECS}"
        )),
    }
}

fn groups_conflict(a: &str, b: &str) -> bool {
    a == b || a == ALL_GROUP || b == ALL_GROUP
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LeaseInfo {
    pub id: String,
    pub gpu_group: String,
    pub holder: String,
    pub ttl_secs: u64,
    pub expires_in_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_url: Option<String>,
}

#[derive(Debug, Clone)]
struct LeaseEntry {
    id: String,
    gpu_group: String,
    holder: String,
    free_url: Option<String>,
    ttl_secs: u64,
    expires_at: Instant,
}

impl LeaseEntry {
    fn info(&self, now: Instant) -> LeaseInfo {
        LeaseInfo {
            id: self.id.clone(),
            gpu_group: self.gpu_group.clone(),
            holder: self.holder.clone(),
            ttl_secs: self.ttl_secs,
            expires_in_secs: self.expires_at.saturating_duration_since(now).as_secs(),
            free_url: self.free_url.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub struct LeaseTable {
    entries: HashMap<String, LeaseEntry>,
    pending_free_urls: HashMap<String, Vec<String>>,
}

impl LeaseTable {
    fn record_pending_free(&mut self, group: &str, url: String) {
        let urls = self.pending_free_urls.entry(group.to_owned()).or_default();
        if !urls.iter().any(|existing| existing == &url) {
            urls.push(url);
        }
    }

    pub fn purge_expired(&mut self, now: Instant) -> usize {
        let expired_ids: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(id, _)| id.clone())
            .collect();
        let count = expired_ids.len();
        for id in expired_ids {
            if let Some(entry) = self.entries.remove(&id)
                && let Some(url) = entry.free_url
            {
                self.record_pending_free(&entry.gpu_group, url);
            }
        }
        count
    }

    #[must_use]
    pub fn conflicts_with(&self, group: &str, now: Instant) -> bool {
        self.entries
            .values()
            .any(|entry| entry.expires_at > now && groups_conflict(&entry.gpu_group, group))
    }

    #[must_use]
    pub fn earliest_conflict_expiry(&self, group: &str, now: Instant) -> Option<Instant> {
        self.entries
            .values()
            .filter(|entry| entry.expires_at > now && groups_conflict(&entry.gpu_group, group))
            .map(|entry| entry.expires_at)
            .min()
    }

    /// Inserts a new lease if no conflicting lease is currently active.
    ///
    /// # Errors
    /// Returns a conflict description when another lease holds `group` (or `"all"`).
    pub fn insert(
        &mut self,
        id: String,
        req: &LeaseRequest,
        now: Instant,
    ) -> Result<LeaseInfo, String> {
        self.purge_expired(now);
        if self.conflicts_with(&req.gpu_group, now) {
            return Err(format!("gpu_group {:?} is currently leased", req.gpu_group));
        }
        let ttl_secs = req.ttl.as_secs();
        let entry = LeaseEntry {
            id: id.clone(),
            gpu_group: req.gpu_group.clone(),
            holder: req.holder.clone(),
            free_url: req.free_url.clone(),
            ttl_secs,
            expires_at: now + req.ttl,
        };
        let info = entry.info(now);
        self.entries.insert(id, entry);
        Ok(info)
    }

    pub fn renew(&mut self, id: &str, ttl: Option<Duration>, now: Instant) -> Option<LeaseInfo> {
        self.purge_expired(now);
        let entry = self.entries.get_mut(id)?;
        let next_ttl = ttl.unwrap_or_else(|| Duration::from_secs(entry.ttl_secs));
        entry.ttl_secs = next_ttl.as_secs();
        entry.expires_at = now + next_ttl;
        Some(entry.info(now))
    }

    pub fn release(&mut self, id: &str, freed: bool, now: Instant) -> Option<LeaseInfo> {
        self.purge_expired(now);
        let entry = self.entries.remove(id)?;
        let info = entry.info(now);
        if let Some(url) = entry.free_url {
            if freed {
                for urls in self.pending_free_urls.values_mut() {
                    urls.retain(|existing| existing != &url);
                }
                self.pending_free_urls.retain(|_, urls| !urls.is_empty());
            } else {
                self.record_pending_free(&entry.gpu_group, url);
            }
        }
        Some(info)
    }

    pub fn take_pending_free_urls(
        &mut self,
        group: &str,
        exclude_url: Option<&str>,
    ) -> Vec<String> {
        let keys: Vec<String> = self
            .pending_free_urls
            .keys()
            .filter(|k| groups_conflict(k, group))
            .cloned()
            .collect();
        let mut out = Vec::new();
        for key in keys {
            if let Some(urls) = self.pending_free_urls.get_mut(&key) {
                let mut kept = Vec::new();
                for url in urls.drain(..) {
                    if exclude_url.is_some_and(|ex| ex == url) {
                        kept.push(url);
                    } else if !out.contains(&url) {
                        out.push(url);
                    }
                }
                *urls = kept;
            }
        }
        self.pending_free_urls.retain(|_, urls| !urls.is_empty());
        out
    }

    pub fn active_leases(&mut self, now: Instant) -> Vec<LeaseInfo> {
        self.purge_expired(now);
        let mut list: Vec<LeaseInfo> = self.entries.values().map(|e| e.info(now)).collect();
        list.sort_by(|a, b| a.gpu_group.cmp(&b.gpu_group).then_with(|| a.id.cmp(&b.id)));
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(group: &str, holder: &str, ttl_secs: u64, free_url: Option<&str>) -> LeaseRequest {
        LeaseRequest::validate(RawLeaseRequest {
            gpu_group: group.into(),
            holder: holder.into(),
            ttl_secs: Some(ttl_secs),
            wait_secs: Some(5),
            free_url: free_url.map(str::to_owned),
            min_free_ram_gb: Some(2.0),
        })
        .expect("valid request")
    }

    #[test]
    fn validates_lease_requests() {
        let valid = LeaseRequest::validate(RawLeaseRequest {
            gpu_group: "rtx3060".into(),
            holder: " irodori-engine ".into(),
            ttl_secs: None,
            wait_secs: None,
            free_url: Some("http://127.0.0.1:7861/unload/".into()),
            min_free_ram_gb: None,
        })
        .expect("defaults valid");
        assert_eq!(valid.holder, "irodori-engine", "holder trimmed");
        assert_eq!(
            valid.ttl,
            Duration::from_secs(DEFAULT_TTL_SECS),
            "default ttl"
        );
        assert_eq!(
            valid.wait,
            Duration::from_secs(DEFAULT_WAIT_SECS),
            "default wait"
        );
        assert_eq!(
            valid.free_url.as_deref(),
            Some("http://127.0.0.1:7861/unload"),
            "trailing slash stripped"
        );

        let all = LeaseRequest::validate(RawLeaseRequest {
            gpu_group: "all".into(),
            holder: "drama3".into(),
            ttl_secs: Some(60),
            wait_secs: Some(0),
            free_url: Some(String::new()),
            min_free_ram_gb: Some(0.0),
        })
        .expect("all group allowed");
        assert_eq!(all.gpu_group, "all", "all group preserved");
        assert!(all.free_url.is_none(), "blank free_url treated as none");
    }

    #[test]
    fn rejects_invalid_lease_requests() {
        let base = |group: &str, holder: &str| RawLeaseRequest {
            gpu_group: group.into(),
            holder: holder.into(),
            ttl_secs: None,
            wait_secs: None,
            free_url: None,
            min_free_ram_gb: None,
        };
        let cases = [
            ("bad group", base("RTX 3060", "h")),
            ("empty holder", base("rtx3060", "   ")),
            (
                "ttl too small",
                RawLeaseRequest {
                    ttl_secs: Some(0),
                    ..base("rtx3060", "h")
                },
            ),
            (
                "ttl too large",
                RawLeaseRequest {
                    ttl_secs: Some(MAX_TTL_SECS + 1),
                    ..base("rtx3060", "h")
                },
            ),
            (
                "wait too large",
                RawLeaseRequest {
                    wait_secs: Some(MAX_WAIT_SECS + 1),
                    ..base("rtx3060", "h")
                },
            ),
            (
                "bad free_url",
                RawLeaseRequest {
                    free_url: Some("ftp://127.0.0.1/unload".into()),
                    ..base("rtx3060", "h")
                },
            ),
            (
                "negative ram",
                RawLeaseRequest {
                    min_free_ram_gb: Some(-0.5),
                    ..base("rtx3060", "h")
                },
            ),
        ];
        for (case, bad) in cases {
            assert!(
                LeaseRequest::validate(bad).is_err(),
                "expected error for {case}"
            );
        }
    }

    #[test]
    fn enforces_group_and_all_conflicts_and_recovers_on_ttl_expiry() {
        let mut table = LeaseTable::default();
        let t0 = Instant::now();

        let l1 = table
            .insert(
                "l1".into(),
                &req(
                    "rtx3060",
                    "irodori",
                    10,
                    Some("http://127.0.0.1:7861/unload"),
                ),
                t0,
            )
            .expect("first lease");
        assert_eq!(l1.expires_in_secs, 10, "full ttl remaining");
        assert!(table.conflicts_with("rtx3060", t0), "same group conflicts");
        assert!(table.conflicts_with("all", t0), "all conflicts with any");
        assert!(
            !table.conflicts_with("rtx5060ti", t0),
            "other group is independent"
        );
        assert!(
            table
                .insert("l2".into(), &req("rtx3060", "other", 10, None), t0)
                .is_err(),
            "duplicate group rejected"
        );
        assert!(
            table
                .insert("l3".into(), &req("rtx5060ti", "other", 10, None), t0)
                .is_ok(),
            "other group succeeds"
        );

        let t_after = t0 + Duration::from_secs(11);
        assert!(
            !table.conflicts_with("rtx3060", t_after),
            "expired lease no longer conflicts"
        );
        assert_eq!(
            table.purge_expired(t_after),
            2,
            "both expired leases purged"
        );
        assert_eq!(
            table.take_pending_free_urls("rtx3060", None),
            vec!["http://127.0.0.1:7861/unload"],
            "expired lease free_url recorded for cleanup"
        );
    }

    #[test]
    fn release_tracks_pending_free_url_unless_already_freed() {
        let mut table = LeaseTable::default();
        let t0 = Instant::now();
        let url = "http://127.0.0.1:7861/unload";

        table
            .insert("l1".into(), &req("rtx3060", "irodori", 30, Some(url)), t0)
            .expect("insert");
        let renewed = table
            .renew(
                "l1",
                Some(Duration::from_mins(1)),
                t0 + Duration::from_secs(5),
            )
            .expect("renew");
        assert_eq!(renewed.ttl_secs, 60, "ttl updated");
        assert_eq!(renewed.expires_in_secs, 60, "expiry pushed forward");

        table
            .release("l1", false, t0 + Duration::from_secs(6))
            .expect("release");
        assert_eq!(
            table.take_pending_free_urls("rtx3060", Some(url)),
            Vec::<String>::new(),
            "same holder excludes its own free_url"
        );
        assert_eq!(
            table.take_pending_free_urls("rtx3060", None),
            vec![url],
            "comfy backend gets pending free_url"
        );
        assert!(
            table.take_pending_free_urls("rtx3060", None).is_empty(),
            "taken once and drained"
        );

        // When released with freed=true, no external free call is queued.
        table
            .insert("l2".into(), &req("rtx3060", "irodori", 30, Some(url)), t0)
            .expect("insert 2");
        table.release("l2", true, t0).expect("release freed");
        assert!(
            table.take_pending_free_urls("rtx3060", None).is_empty(),
            "already-freed release queues no free_url"
        );
    }
}
