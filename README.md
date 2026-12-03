# comfy-router

A lightweight, standard ComfyUI HTTP API-compatible reverse proxy for routing workflows across multiple ComfyUI instances (such as multiple GPUs on one host or across machines).

Clients such as `video-desk` or any standard ComfyUI API caller talk to `comfy-router` as if it were a single ComfyUI server. `comfy-router` inspects each incoming `POST /prompt` graph, routes it to the configured backend, tracks `prompt_id` ownership, isolates per-backend model swaps and `/interrupt` calls, and merges `/queue`, `/history`, `/system_stats`, and `/view` transparently.

## Features

- **Standard ComfyUI HTTP API**: `POST /prompt`, `GET/POST /queue`, `GET/POST /history`, `GET /history/{id}`, `POST /interrupt`, `GET /view`, `POST /upload/image`, `POST /upload/mask`, `GET /system_stats`, `POST /free`, `GET /internal/logs/raw` (plus `/api/*` aliases).
- **Declarative YAML routing**: match workflows by node `class_type` and/or case-insensitive substrings in node `inputs` (first match wins, falling back to `default_backend`).
- **Per-backend parallelism & memory control**:
  - Backends submit and run independently in parallel.
  - `gpu_group` groups backends sharing one physical GPU so backend switches and external leases free the previous holder first.
  - `manage_models: true` tracks the loaded model signature per backend and calls `POST /free` on that backend only when its model changes.
  - `free_after_job: true` automatically calls `POST /free` once a secondary backend finishes its prompt and becomes idle.
  - `min_free_ram_gb` guards against OOM on swapless hosts by waiting for available host RAM before dispatching to a secondary backend or granting a lease.
  - `receive_uploads: false` avoids duplicate writes when two local ComfyUI processes share `--input-directory`.
- **External GPU group leases**: `POST /api/lease`, `POST /api/lease/{id}/renew`, `DELETE /api/lease/{id}[?freed=true]`, and `GET /api/leases` coordinate non-ComfyUI inference engines sharing a GPU group, with TTL auto-expiry and optional `free_url` callbacks.
- **Observability**: `GET /healthz`, `GET /api/health`, `GET /api/router/status`, and `GET /api/leases`.

## Configuration (`router.yaml`)

```yaml
backends:
  - id: gpu0
    url: http://127.0.0.1:8188
    gpu_group: rtx5060ti
    manage_models: true
    free_after_job: false
    receive_uploads: true
  - id: gpu1
    url: http://127.0.0.1:8189
    gpu_group: rtx3060
    manage_models: true
    free_after_job: true
    receive_uploads: false
    min_free_ram_gb: 6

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
```

## Quick start

```sh
cargo build --locked --release
target/release/comfy-router --check router.yaml
ROUTER_CONFIG=./router.yaml PORT=8187 target/release/comfy-router
```

## Verification

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

[MIT](LICENSE)
