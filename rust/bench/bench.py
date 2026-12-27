#!/usr/bin/env python3
"""Side-by-side benchmark of the Python and Rust services.

Needs: a running mediamtx on 127.0.0.1:8554, ffmpeg, `uv sync` done in the
repository root, and `cargo build --release` done in rust/.

    python3 rust/bench/bench.py <rust|python-dispatcher|python-subprocess> [cameras]

BENCH_VIDEO is the clip to upload (default $BENCH_DIR/sample.mp4). Prints one
JSON object. FFmpeg processes are excluded from memory and CPU figures: they
are identical in both implementations.
"""
import json, os, shutil, signal, subprocess, sys, time, urllib.request, http.client
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
# Scratch directory for each variant's data/ and logs/
S = Path(os.environ.get("BENCH_DIR", "/tmp/mock-onvif-bench"))
N = int(sys.argv[2]) if len(sys.argv) > 2 else 50
PORT = 9999
SAMPLE = Path(os.environ.get("BENCH_VIDEO", S / "sample.mp4"))

def get(path):
    return json.loads(urllib.request.urlopen(f"http://127.0.0.1:{PORT}{path}", timeout=30).read())

def wait_health(want=None, timeout=300):
    t0 = time.time()
    while time.time() - t0 < timeout:
        try:
            h = get("/health")
            if want is None or h["cameras"] == want:
                return time.time() - t0
        except Exception:
            pass
        time.sleep(0.02)
    raise RuntimeError("service did not come up")

def tree(pid):
    """pid plus all descendants that are not ffmpeg."""
    out = []
    kids = {}
    for p in Path("/proc").iterdir():
        if p.name.isdigit():
            try:
                st = (p / "stat").read_text()
                comm = st[st.index("(") + 1: st.rindex(")")]
                ppid = int(st[st.rindex(")") + 2:].split()[1])
                kids.setdefault(ppid, []).append((int(p.name), comm))
            except Exception:
                pass
    stack = [(pid, "svc")]
    while stack:
        p, comm = stack.pop()
        if comm != "ffmpeg":
            out.append(p)
        stack.extend(kids.get(p, []))
    return out

def mem(pids):
    pss = rss = threads = 0
    for p in pids:
        try:
            for line in Path(f"/proc/{p}/smaps_rollup").read_text().splitlines():
                if line.startswith("Pss:"): pss += int(line.split()[1])
                if line.startswith("Rss:"): rss += int(line.split()[1])
            for line in Path(f"/proc/{p}/status").read_text().splitlines():
                if line.startswith("Threads:"): threads += int(line.split()[1])
        except Exception:
            pass
    return pss / 1024, rss / 1024, threads

def cpu_ticks(pids):
    t = 0
    for p in pids:
        try:
            f = Path(f"/proc/{p}/stat").read_text()
            f = f[f.rindex(")") + 2:].split()
            t += int(f[11]) + int(f[12])
        except Exception:
            pass
    return t

def upload(count):
    out = subprocess.run(
        ["curl", "-s", "-o", "/dev/null", "-w", "%{http_code} %{time_total}",
         "-F", f"file=@{SAMPLE}", "-F", "width=640", "-F", "height=360", "-F", "fps=25",
         "-F", "video_bitrate=1M", "-F", f"camera_count={count}", f"http://127.0.0.1:{PORT}/upload"],
        capture_output=True, text=True).stdout.split()
    return int(out[0]), float(out[1])

SOAP = ('<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>'
        '<GetProfiles xmlns="http://www.onvif.org/ver10/media/wsdl"/></s:Body></s:Envelope>')

def onvif_latency(port, n=300):
    lat = []
    for _ in range(n):
        t0 = time.perf_counter()
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        c.request("POST", "/onvif/media_service", SOAP)
        r = c.getresponse(); body = r.read(); c.close()
        assert r.status == 200 and b"GetProfilesResponse" in body
        lat.append((time.perf_counter() - t0) * 1000)
    lat.sort()
    return lat[len(lat) // 2], lat[int(len(lat) * 0.99)]

def start(variant, workdir):
    env = dict(os.environ, EXTERNAL_IP="127.0.0.1", SERVER_PORT=str(PORT))
    if variant == "rust":
        cmd = [str(REPO / "rust/target/release/mock-onvif")]
    else:
        cmd = [str(REPO / ".venv/bin/python3"), "run.py"]
        env["ONVIF_DISPATCHER_ENABLED"] = "true" if variant == "python-dispatcher" else "false"
    log = open(workdir / "svc.log", "a")
    t0 = time.time()
    p = subprocess.Popen(cmd, cwd=workdir, env=env, stdout=log, stderr=log)
    return p, t0

def stop(p):
    t0 = time.time()
    p.send_signal(signal.SIGTERM)
    p.wait(timeout=120)
    return time.time() - t0

def run(variant):
    workdir = S / variant
    shutil.rmtree(workdir, ignore_errors=True)
    workdir.mkdir(parents=True)
    if variant != "rust":
        for name in ["app", "onvif_server.py", "run.py", "static", ".venv"]:
            os.symlink(REPO / name, workdir / name)
    r = {"variant": variant, "cameras": N}
    p, t0 = start(variant, workdir)
    wait_health(); r["cold_start_s"] = time.time() - t0
    time.sleep(1)
    r["idle_pss_mb"], _, r["idle_threads"] = mem(tree(p.pid))

    code, r["create_1_s"] = upload(1); assert code == 201, code
    code, r["create_batch_s"] = upload(N - 1); assert code == 201, code
    assert get("/health")["cameras"] == N
    time.sleep(3)
    pids = tree(p.pid)
    r["procs"] = len(pids)
    r["pss_mb"], r["rss_mb"], r["threads"] = mem(pids)
    r["pss_per_camera_mb"] = (r["pss_mb"] - r["idle_pss_mb"]) / N

    ports = sorted(c["onvif_port"] for c in get("/cameras")["cameras"])
    r["onvif_p50_ms"], r["onvif_p99_ms"] = onvif_latency(ports[0])
    t0 = time.perf_counter()
    for _ in range(20): get("/cameras")
    r["list_cameras_ms"] = (time.perf_counter() - t0) / 20 * 1000

    hz = os.sysconf("SC_CLK_TCK")
    c0 = cpu_ticks(tree(p.pid)); time.sleep(20); c1 = cpu_ticks(tree(p.pid))
    r["steady_cpu_pct"] = (c1 - c0) / hz / 20 * 100

    r["shutdown_s"] = stop(p)
    time.sleep(1)
    r["leftover_ffmpeg"] = int(subprocess.run(["pgrep", "-c", "ffmpeg"], capture_output=True, text=True).stdout or 0)
    p, t0 = start(variant, workdir)
    wait_health(N); r["restore_s"] = time.time() - t0
    stop(p)
    time.sleep(1)
    return r

if __name__ == "__main__":
    print(json.dumps(run(sys.argv[1])))
