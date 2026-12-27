# mock-onvif (Rust)

A Rust rewrite of the Mock ONVIF Camera Service: one small binary instead of a
Python interpreter per camera. It reads the same `data/service.db`, serves the
same REST API and Web UI, and returns the same ONVIF SOAP responses as the
Python service in the repository root.

```
HTTP (axum, port 9999)         ←── Web UI (compiled in) / REST
     │
     ▼
lifecycle::create_cameras()        Rollback stack: every step registers its undo
     ├─► transcoder::transcode()         ←── ffmpeg.rs builds the command
     ├─► transcoder::generate_snapshot()
     ├─► ports / ipnet                    ←── port, own IP, or group IP
     └─► start_runtime()                  ←── shared tail: create / batch / restore
           ├─► db::CameraRepository::upsert()   SQLite: data/service.db
           ├─► supervisor::start_ffmpeg()       child process → mediamtx
           ├─► onvif::OnvifServers::start()     in-process listener per camera
           └─► registry.put(RuntimeState)

Background tasks: watchdog (15 s), orphan scan of ./data (1 h), log sweep (24 h)
```

## What changed compared with the Python service

| | Python | Rust |
|---|---|---|
| ONVIF endpoints | one `onvif_server.py` process per camera (~25 MB each), or the opt-in dispatcher | always in-process: one listener per camera in the same binary |
| Service memory | see [Benchmark](#benchmark) | see [Benchmark](#benchmark) |
| Per-camera LAN IP | macvlan only | macvlan **or** IP alias, selectable per upload, plus one IP per batch |
| ONVIF start failure | detected after a 1 s sleep | detected immediately (the bind fails) |
| Install | Python 3.13 + uv + venv | one binary (Web UI included) |
| `onvif_pid` in the API | subprocess PID | always `null` |
| `logs/onvif/` | per-camera request log | not written (requests are logged at `LOG_LEVEL=debug`) |
| Legacy `data/cameras/*.yaml` | imported on boot | not imported: start the Python service once to migrate |
| Batch where no camera starts | `201` with an empty list | the first error, and the shared files are removed |

`ONVIF_DISPATCHER_ENABLED` is ignored: the in-process model is the only one.

## Benchmark

50 cameras from one upload (batch), 4 vCPU Linux VM, one run per variant.
FFmpeg processes are excluded: they are the same in every variant and dominate
total resource use. Reproduce with `bench/bench.py`.

| | Python, subprocess mode (default) | Python, dispatcher mode | Rust |
|---|---|---|---|
| Service memory, 50 cameras (PSS) | 1108 MB | 48 MB | 6 MB |
| Service memory, idle | 37 MB | 43 MB | 4.5 MB |
| Service processes / threads | 51 / 354 | 1 / 104 | 1 / 7 |
| Create 49 cameras (after the shared transcode) | 4.3 s | 1.6 s | 1.3 s |
| Restart: all 50 cameras back | 3.5 s | 0.8 s | 0.3 s |
| Shutdown (SIGTERM to exit) | 2.1 s | 7.7 s | 0.1 s |
| ONVIF `GetProfiles` latency, p50 / p99 | 0.8 / 1.1 ms | 1.0 / 1.6 ms | 0.13 / 0.33 ms |
| Service CPU at steady state | 1.4 % of a core | 1.4 % | 0.35 % |
| Install footprint (without FFmpeg) | 52 MB venv (with dev tools) + Python 3.13 | same | 4.8 MB binary |

What this does not show: transcoding speed and stream quality are FFmpeg's and
do not change, and Docker image sizes were not measured.

## Build and run

Requirements: a Rust toolchain to build; `ffmpeg` and a
[mediamtx](https://github.com/bluenviron/mediamtx) RTSP server to run.

```bash
cd rust
cargo build --release              # → target/release/mock-onvif (~5 MB)

mediamtx ../mediamtx.yml &         # RTSP server on 8554
cd .. && rust/target/release/mock-onvif   # run from the directory that holds data/
```

The service reads `.env` from the working directory and stores `data/` and
`logs/` there (override with `DATA_DIR` / `LOGS_DIR`). Open
`http://<host>:9999`.

```bash
mock-onvif healthcheck   # exit 0 when the local service answers /health
mock-onvif --version
```

## Network modes

Every camera is served on one `(IP, port)` pair. Three ways to hand those out:

| Mode (`network_mode`) | Camera address | Needs |
|---|---|---|
| `port` | host IP, one port each from `ONVIF_PORT_MIN..MAX` | nothing (default) |
| `ip` | its own LAN IP, port `CAMERA_IP_ONVIF_PORT` (80) | an IP source |
| `group_ip` | one LAN IP for the whole upload, one port each | an IP source |

The mode is chosen per upload (the Web UI shows a picker when an IP source is
configured; the REST field is `network_mode`). Without the field, uploads use
`ip` when an IP source is configured and `port` otherwise. Modes can be mixed
freely on one host.

### IP sources (`CAMERA_IP_SOURCE`)

| | `alias` | `macvlan` |
|---|---|---|
| How | `ip addr add` on an existing NIC | one `cam_<id8>` sub-interface per IP |
| MAC address | shared with the host | unique per IP |
| DHCP | no, static range only | optional (`CAMERA_IP_DHCP=true`, needs `dhclient`) |
| Works on | any NIC, any VM, Wi-Fi | wired NICs; on a VM the virtual switch must allow promiscuous mode / forged MACs |
| Host can reach the camera IPs | yes | not by default (macvlan isolation) |

Use `alias` unless the NVR must see a distinct MAC per camera. Both need Linux,
the `ip` command and `CAP_NET_ADMIN`; port 80 also needs
`CAP_NET_BIND_SERVICE` (or set `CAMERA_IP_ONVIF_PORT` above 1024).

Keep `CAMERA_IP_START..END` outside the router's DHCP pool: the service does
not check whether another device already uses an address. Addresses the
service adds are removed on shutdown and added back on the next start.

`RTSP_USE_CAMERA_IP=true` makes the advertised RTSP URL use the camera's own IP
instead of the host IP. Turn it on when mediamtx runs on the same host or with
host networking (it then answers on every address); leave it off when mediamtx
is in a separate bridge-network container.

## Configuration

All variables of the Python service keep their names and defaults (see
`../.env.example`). Added by this version:

| Variable | Default | Meaning |
|---|---|---|
| `CAMERA_IP_SOURCE` | `none` | `none`, `alias` or `macvlan` |
| `CAMERA_IP_IFACE` | auto | Parent NIC. alias: the default-route NIC; macvlan: `eth1`, else auto-detected |
| `CAMERA_IP_SUBNET` | `192.168.0.0/24` | Only the prefix length is used |
| `CAMERA_IP_START` / `CAMERA_IP_END` | `192.168.0.201` / `.250` | Static range |
| `CAMERA_IP_DHCP` | `false` | macvlan only |
| `CAMERA_IP_ONVIF_PORT` | `80` | ONVIF port of cameras in `ip` mode |
| `RTSP_USE_CAMERA_IP` | `false` | Advertise RTSP on the camera's IP |
| `DATA_DIR` / `LOGS_DIR` | `./data` / `./logs` | Storage locations |
| `LOG_LEVEL` | `info` | `debug` also logs every ONVIF request |

The old names still work as fallbacks: `MACVLAN_ENABLED=true` selects
`macvlan`, and `MACVLAN_PARENT_IFACE`, `MACVLAN_DHCP`, `MACVLAN_SUBNET`,
`MACVLAN_IP_START`, `MACVLAN_IP_END` fill the matching `CAMERA_IP_*` value.

## Deployment

### Docker, bridge network (port mode)

```bash
EXTERNAL_IP=192.168.1.100 docker compose -f rust/docker-compose.yml up -d
```

### Docker, host network (per-camera IPs on a Linux VM)

```bash
# .env: CAMERA_IP_START / CAMERA_IP_END / CAMERA_IP_SUBNET for your LAN
docker compose -f rust/docker-compose.hostnet.yml up -d
```

Both containers use the host's network stack, so camera IPs appear directly on
the host NIC and RTSP is reachable on each of them.

### systemd (no Docker)

See `deploy/mock-onvif.service`: copy the binary to `/usr/local/bin`, put the
settings in `/etc/mock-onvif.env`, and enable the unit. mediamtx must run as
its own service.

## Tests

```bash
cd rust
cargo test                 # 88 unit tests + 17 end-to-end tests
cargo clippy --all-targets
```

- `src/onvif/soap.rs` → `golden_cases_match_python` compares 54 SOAP responses
  byte for byte with the Python handlers. Regenerate the fixture with
  `python3 rust/tests/golden/generate.py` if the Python handlers change.
- `tests/service.rs` drives the REST API through real FFmpeg transcodes:
  create, batch, delete, restart/restore, rollback on failure, all three
  network modes (the `ip` commands are faked and loopback addresses stand in
  for LAN IPs), and the watchdog. These tests print `SKIPPED` when FFmpeg is
  not installed.

Not covered by the tests: pairing with a real NVR, and the real `ip` /
`dhclient` commands on a real interface.

## Module map

| Module | Responsibility |
|---|---|
| `main.rs` | Entry point, signals, graceful shutdown, `healthcheck` |
| `app.rs` | `App`: shared state passed around as `Arc<App>` (no globals) |
| `config.rs` | Every env var |
| `error.rs` | `ServiceError`, one HTTP status per variant |
| `schemas.rs` | Upload validation, validation ranges, `NetMode` |
| `db.rs` | SQLite repository (same schema as Python + `net_mode` column) |
| `lifecycle.rs` | Create / batch / delete / restore / shutdown orchestration |
| `rollback.rs` | Undo stack used by every multi-step flow |
| `registry.rs` | In-memory runtime state (process handles are never persisted) |
| `ffmpeg.rs` | Pure functions returning FFmpeg argv lists |
| `transcoder.rs` | Runs transcode, sub-stream and snapshot commands |
| `supervisor.rs` | FFmpeg child processes: spawn, log capture, stop + reap |
| `rotlog.rs` | Rotating log file (3 MB × 4) |
| `ports.rs` | ONVIF port allocator |
| `ipnet.rs` | Per-camera IPs: alias and macvlan |
| `onvif/soap.rs` | Pure SOAP response builders |
| `onvif/server.rs` | One HTTP listener per camera |
| `watchdog.rs` | Restart dead streams / listeners, with backoff and parking |
| `cleaner.rs` | Orphan scan of `data/`, age sweep of `logs/` |
| `api.rs` | REST routes, upload handling, embedded Web UI |
