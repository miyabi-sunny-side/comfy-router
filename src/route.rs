//! Pure workflow routing, model signature extraction, and multi-backend response merging.
use crate::config::{BackendConfig, Config, RouteRule};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

const MODEL_INPUT_KEYS: &[&str] = &[
    "unet_name",
    "ckpt_name",
    "clip_name",
    "clip_name1",
    "clip_name2",
    "model_name",
    "lora_name",
];

/// Chooses the target backend for a `ComfyUI` `prompt` graph.
/// Returns `(backend, matched_rule_name)`.
#[must_use]
pub fn select_backend<'a>(cfg: &'a Config, prompt: &Value) -> (&'a BackendConfig, Option<&'a str>) {
    let Some(nodes) = prompt.as_object() else {
        return (cfg.default_backend_config(), None);
    };
    for rule in &cfg.routes {
        if rule_matches(rule, nodes)
            && let Some(backend) = cfg.backend(&rule.backend)
        {
            return (backend, Some(rule.name.as_str()));
        }
    }
    (cfg.default_backend_config(), None)
}

fn rule_matches(rule: &RouteRule, nodes: &Map<String, Value>) -> bool {
    let class_ok = rule.class_types.is_empty()
        || nodes.values().any(|node| {
            node.get("class_type")
                .and_then(Value::as_str)
                .is_some_and(|ct| rule.class_types.iter().any(|want| want == ct))
        });
    if !class_ok {
        return false;
    }

    if rule.inputs_contain.is_empty() {
        return true;
    }

    let needles: Vec<String> = rule
        .inputs_contain
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    nodes.values().any(|node| {
        node.get("inputs")
            .is_some_and(|inputs| value_contains_any(inputs, &needles))
    })
}

fn value_contains_any(value: &Value, needles_lower: &[String]) -> bool {
    match value {
        Value::String(s) => {
            let hay = s.to_ascii_lowercase();
            needles_lower.iter().any(|needle| hay.contains(needle))
        }
        Value::Array(items) => items.iter().any(|v| value_contains_any(v, needles_lower)),
        Value::Object(map) => map.values().any(|v| value_contains_any(v, needles_lower)),
        _ => false,
    }
}

/// Extracts a deterministic, sorted signature of loaded model names from a prompt graph.
/// Used per backend to detect when a model swap requires `POST /free`.
#[must_use]
pub fn model_signature(prompt: &Value) -> Vec<String> {
    let Some(nodes) = prompt.as_object() else {
        return Vec::new();
    };
    let mut models = BTreeSet::new();
    for node in nodes.values() {
        let Some(inputs) = node.get("inputs").and_then(Value::as_object) else {
            continue;
        };
        for key in MODEL_INPUT_KEYS {
            if let Some(name) = inputs.get(*key).and_then(Value::as_str)
                && !name.is_empty()
            {
                models.insert(format!("{key}={name}"));
            }
        }
    }
    models.into_iter().collect()
}

/// Merges `GET /queue` responses from multiple backends into one standard `ComfyUI` payload.
#[must_use]
pub fn merge_queues(responses: &[Value]) -> Value {
    let mut running = Vec::new();
    let mut pending = Vec::new();
    for resp in responses {
        if let Some(items) = resp.get("queue_running").and_then(Value::as_array) {
            running.extend(items.iter().cloned());
        }
        if let Some(items) = resp.get("queue_pending").and_then(Value::as_array) {
            pending.extend(items.iter().cloned());
        }
    }
    json!({
        "queue_running": running,
        "queue_pending": pending,
    })
}

/// Returns a sortable recency key `(last_message_timestamp_ms, queue_number)` for a history entry.
fn entry_recency(entry: &Value) -> (u64, u64) {
    let ts = entry
        .pointer("/status/messages")
        .and_then(Value::as_array)
        .and_then(|msgs| {
            msgs.iter()
                .filter_map(|m| m.get(1)?.get("timestamp")?.as_u64())
                .max()
        })
        .unwrap_or(0);
    let num = entry
        .pointer("/prompt/0")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    (ts, num)
}

/// Merges `GET /history` responses from multiple backends, optionally keeping only the newest
/// `max_items` entries (critical for `GET /history?max_items=1`).
#[must_use]
pub fn merge_history(responses: &[Value], max_items: Option<usize>) -> Value {
    let mut merged: Vec<(String, Value)> = Vec::new();
    for resp in responses {
        let Some(obj) = resp.as_object() else {
            continue;
        };
        for (id, entry) in obj {
            merged.push((id.clone(), entry.clone()));
        }
    }
    if let Some(limit) = max_items {
        merged.sort_by_key(|entry| std::cmp::Reverse(entry_recency(&entry.1)));
        merged.truncate(limit);
    }
    let mut out = Map::new();
    for (id, entry) in merged {
        out.insert(id, entry);
    }
    Value::Object(out)
}

/// Merges `GET /system_stats` responses from multiple backends while keeping standard `ComfyUI`
/// fields (`system` from the first healthy backend, `devices` concatenated across all backends).
#[must_use]
pub fn merge_system_stats(responses: &[(&str, Value)]) -> Value {
    let mut system = Value::Object(Map::new());
    let mut has_system = false;
    let mut devices = Vec::new();
    for (backend_id, stats) in responses {
        if !has_system && let Some(sys) = stats.get("system").filter(|v| v.is_object()) {
            system = sys.clone();
            has_system = true;
        }
        if let Some(devs) = stats.get("devices").and_then(Value::as_array) {
            for dev in devs {
                let mut entry = dev.clone();
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("router_backend".into(), Value::String((*backend_id).into()));
                }
                devices.push(entry);
            }
        }
    }
    json!({
        "system": system,
        "devices": devices,
    })
}

/// Parses `MemAvailable` from Linux `/proc/meminfo` in bytes.
#[must_use]
pub fn parse_ram_available_bytes(meminfo: &str) -> Option<u64> {
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return kib.checked_mul(1024);
        }
    }
    None
}

/// Checks whether a `ComfyUI` `GET /queue` JSON contains `prompt_id`.
#[must_use]
pub fn queue_contains(queue: &Value, prompt_id: &str) -> bool {
    ["queue_running", "queue_pending"]
        .into_iter()
        .flat_map(|k| queue.get(k).and_then(Value::as_array).into_iter().flatten())
        .any(|entry| entry.get(1).and_then(Value::as_str) == Some(prompt_id))
}

/// Returns total number of running + pending prompts in a `ComfyUI` `GET /queue` JSON.
#[must_use]
pub fn queue_len(queue: &Value) -> usize {
    ["queue_running", "queue_pending"]
        .into_iter()
        .filter_map(|k| queue.get(k).and_then(Value::as_array).map(Vec::len))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    fn sample_cfg() -> Config {
        parse(
            r"
backends:
  - id: gpu0
    url: http://127.0.0.1:8188
  - id: gpu1
    url: http://127.0.0.1:8189
    free_after_job: true
    receive_uploads: false
routes:
  - name: anime-sr
    class_types: [UpscaleModelLoader, ImageUpscaleWithModel]
    backend: gpu1
  - name: relayvsr
    class_types: [RelayVSRConditioning]
    backend: gpu1
  - name: seedvr2-3b
    class_types: [SeedVR2Conditioning]
    inputs_contain: [seedvr2_3b]
    backend: gpu1
default_backend: gpu0
",
        )
        .expect("valid sample config")
    }

    #[test]
    fn routes_upscalers_to_gpu1_and_heavy_video_and_7b_to_gpu0() {
        let cfg = sample_cfg();

        let sr_graph = json!({
            "3": {"class_type": "UpscaleModelLoader", "inputs": {"model_name": "2x_ModernSpanimationV2.pth"}},
            "4": {"class_type": "ImageUpscaleWithModel", "inputs": {"upscale_model": ["3", 0]}}
        });
        let (b, rule) = select_backend(&cfg, &sr_graph);
        assert_eq!(b.id, "gpu1", "ModernSpanimation goes to gpu1");
        assert_eq!(rule, Some("anime-sr"), "matched anime-sr rule");

        let relay_graph = json!({
            "8": {"class_type": "UNETLoader", "inputs": {"unet_name": "relayvsr_x2_lightx2v_int8_convrot.safetensors"}},
            "9": {"class_type": "RelayVSRConditioning", "inputs": {"model": ["8", 0]}}
        });
        let (b, rule) = select_backend(&cfg, &relay_graph);
        assert_eq!(b.id, "gpu1", "RelayVSR goes to gpu1");
        assert_eq!(rule, Some("relayvsr"), "matched relayvsr rule");

        let seed3b = json!({
            "8": {"class_type": "UNETLoader", "inputs": {"unet_name": "seedvr2_3b_int8_convrot.safetensors"}},
            "9": {"class_type": "SeedVR2Conditioning", "inputs": {"model": ["8", 0]}}
        });
        let (b, rule) = select_backend(&cfg, &seed3b);
        assert_eq!(b.id, "gpu1", "SeedVR2 3B goes to gpu1");
        assert_eq!(rule, Some("seedvr2-3b"), "matched seedvr2-3b rule");

        let seed7b = json!({
            "8": {"class_type": "UNETLoader", "inputs": {"unet_name": "seedvr2_7b_int8_convrot.safetensors"}},
            "9": {"class_type": "SeedVR2Conditioning", "inputs": {"model": ["8", 0]}}
        });
        let (b, rule) = select_backend(&cfg, &seed7b);
        assert_eq!(b.id, "gpu0", "SeedVR2 7B stays on gpu0");
        assert_eq!(rule, None, "falls through to default");

        let h3_video = json!({
            "1": {"class_type": "UNETLoader", "inputs": {"unet_name": "Sulphur3_10ErosMax.safetensors"}},
            "2": {"class_type": "MiniMaxH3ImageToVideo", "inputs": {}}
        });
        let (b, rule) = select_backend(&cfg, &h3_video);
        assert_eq!(b.id, "gpu0", "H3 video stays on gpu0");
        assert_eq!(rule, None, "default backend");
    }

    #[test]
    fn extracts_deterministic_model_signature() {
        let g1 = json!({
            "10": {"class_type": "CLIPLoader", "inputs": {"clip_name": "qwen3vl.safetensors"}},
            "2": {"class_type": "UNETLoader", "inputs": {"unet_name": "tri_prism.safetensors"}}
        });
        let g2 = json!({
            "99": {"class_type": "UNETLoader", "inputs": {"unet_name": "tri_prism.safetensors"}},
            "1": {"class_type": "CLIPLoader", "inputs": {"clip_name": "qwen3vl.safetensors"}}
        });
        assert_eq!(
            model_signature(&g1),
            model_signature(&g2),
            "signature is independent of node id ordering"
        );
        assert_eq!(
            model_signature(&g1),
            vec![
                "clip_name=qwen3vl.safetensors",
                "unet_name=tri_prism.safetensors"
            ],
            "sorted key=value pairs"
        );
    }

    #[test]
    fn merges_queues_histories_and_system_stats() {
        let q = merge_queues(&[
            json!({"queue_running": [[1, "p1"]], "queue_pending": [[2, "p2"]]}),
            json!({"queue_running": [[1, "p3"]], "queue_pending": []}),
        ]);
        assert_eq!(
            q["queue_running"].as_array().expect("running").len(),
            2,
            "both backends running entries merged"
        );
        assert_eq!(
            q["queue_pending"].as_array().expect("pending").len(),
            1,
            "pending entries merged"
        );
        assert!(queue_contains(&q, "p3"), "finds gpu1 prompt");
        assert_eq!(queue_len(&q), 3, "total queue length");

        let h = merge_history(
            &[
                json!({"old": {"prompt": [5, "old"], "status": {"messages": [["execution_success", {"timestamp": 1000}]]}}}),
                json!({"new": {"prompt": [1, "new"], "status": {"messages": [["execution_success", {"timestamp": 2000}]]}}}),
            ],
            Some(1),
        );
        let keys: Vec<&String> = h.as_object().expect("obj").keys().collect();
        assert_eq!(keys, vec!["new"], "max_items=1 picks newest timestamp");

        let stats = merge_system_stats(&[
            (
                "gpu0",
                json!({"system": {"ram_free": 100, "comfyui_version": "0.45.4"}, "devices": [{"name": "5060Ti", "vram_free": 50}]}),
            ),
            (
                "gpu1",
                json!({"system": {"ram_free": 99}, "devices": [{"name": "3060", "vram_free": 80}]}),
            ),
        ]);
        assert_eq!(stats["system"]["ram_free"], 100, "primary system preserved");
        let devs = stats["devices"].as_array().expect("devices");
        assert_eq!(devs.len(), 2, "both GPUs listed");
        assert_eq!(devs[0]["router_backend"], "gpu0", "tagged gpu0");
        assert_eq!(devs[1]["router_backend"], "gpu1", "tagged gpu1");
    }

    #[test]
    fn parses_meminfo_available_ram() {
        let sample = "MemTotal:       65190100 kB\nMemFree:        1048576 kB\nMemAvailable:   16777216 kB\n";
        assert_eq!(
            parse_ram_available_bytes(sample),
            Some(16 * 1024 * 1024 * 1024),
            "16 GiB in bytes"
        );
        assert_eq!(
            parse_ram_available_bytes("MemTotal: 1 kB\n"),
            None,
            "missing"
        );
    }
}
