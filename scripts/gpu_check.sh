#!/usr/bin/env bash
# Continuously monitor Intel GPU engine + per-client utilization while
# Shuttercast is running. Requires root for intel_gpu_top's perf PMU.
#
# Usage:   scripts/gpu_check.sh [interval_ms] [seconds]
#   interval_ms  intel_gpu_top sampling period (default 500)
#   seconds      stop after this many seconds (default 0 = until Ctrl-C)
#
# Prompts for your sudo password once, streams raw JSON to
# $GPU_LOG (default /tmp/shuttercast-gpu-monitor.jsonl), and prints a compact
# line per sample showing engine busy% and Shuttercast's client busy%.

set -euo pipefail

INTERVAL_MS="${1:-500}"
DURATION_SECS="${2:-0}"
RAW_LOG="${GPU_LOG:-/tmp/shuttercast-gpu-monitor.jsonl}"

command -v sudo >/dev/null || { echo "sudo not found" >&2; exit 1; }
command -v intel_gpu_top >/dev/null || { echo "intel_gpu_top not found (apt install intel-gpu-tools)" >&2; exit 1; }
command -v jq >/dev/null || { echo "jq not found" >&2; exit 1; }
command -v python3 >/dev/null || { echo "python3 not found" >&2; exit 1; }

echo "Requesting sudo permission for intel_gpu_top..."
sudo -v || { echo "sudo authentication failed" >&2; exit 1; }

cleanup() {
    if [[ -n "${TOOL_PID:-}" ]] && kill -0 "$TOOL_PID" 2>/dev/null; then
        sudo kill "$TOOL_PID" 2>/dev/null || kill "$TOOL_PID" 2>/dev/null || true
    fi
}
trap cleanup EXIT INT TERM

echo "Monitoring Intel GPU every ${INTERVAL_MS}ms (Ctrl-C to stop). Raw stream -> ${RAW_LOG}"

sudo intel_gpu_top -J -s "$INTERVAL_MS" -n 0 2>/dev/null |
    tee "$RAW_LOG" |
    jq -c --unbuffered 'select(type == "object")' |
    python3 -u -c '
import json, sys, time

duration = float(sys.argv[1]) if len(sys.argv) > 1 else 0.0
start = time.time()
samples = 0
seen_shuttercast = 0
peak = 0.0
sum_peak = 0.0

def num(value):
    return float(value) if isinstance(value, (int, float)) else None

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        doc = json.loads(line)
    except json.JSONDecodeError:
        continue
    samples += 1
    period = doc.get("period", {}) if isinstance(doc.get("period"), dict) else {}
    freq = doc.get("frequency", {}) if isinstance(doc.get("frequency"), dict) else {}
    engines = doc.get("engines", {}) if isinstance(doc.get("engines"), dict) else {}
    busy_engines = {}
    for name, stats in engines.items():
        if isinstance(stats, dict):
            busy = num(stats.get("busy"))
            if busy is not None:
                busy_engines[name] = busy
    # Only surface the engine classes with non-negligible load to keep it terse.
    top = sorted(busy_engines.items(), key=lambda kv: kv[1], reverse=True)
    engine_text = " ".join(f"{k}={v:.1f}%" for k, v in top[:4])

    client_text = ""
    current_peak = 0.0
    clients = doc.get("clients")
    entries = []
    if isinstance(clients, dict):
        # Real schema: {"<client-id>": {"name": ..., "pid": ..., "engine-classes": {...}}}
        for key, stats in clients.items():
            if isinstance(stats, dict):
                name = str(stats.get("name", key))
                entries.append((name, stats))
    elif isinstance(clients, list):
        for stats in clients:
            if isinstance(stats, dict):
                entries.append((str(stats.get("name", "?")), stats))

    matches = [(name, stats) for name, stats in entries if "shuttercast" in name.lower()]
    if matches:
        seen_shuttercast += 1
        parts = []
        for name, stats in matches:
            busies = []
            classes = stats.get("engine-classes")
            if isinstance(classes, dict):
                for engine, values in classes.items():
                    busy = num(values.get("busy")) if isinstance(values, dict) else num(values)
                    if busy is None:
                        continue
                    # Some kernel/i915 fdinfo builds report nonsensical client
                    # totals (e.g. 6e11%); flag instead of printing garbage.
                    if busy > 10000.0:
                        busies.append(f"{engine}=?")
                    else:
                        busies.append(f"{engine}={busy:.1f}%")
                        current_peak = max(current_peak, busy)
            pid = stats.get("pid")
            pid_text = f" pid={pid}" if pid is not None else ""
            client_text += f" | {name}{pid_text}[" + " ".join(busies) + "]"
    else:
        client_text = " | shuttercast: (not in client list)"

    peak = max(peak, current_peak)
    sum_peak += current_peak
    stamp = time.strftime("%H:%M:%S")
    print(f"{stamp} engines[{engine_text}]{client_text}", flush=True)

    if duration > 0 and time.time() - start >= duration:
        break

print(
    f"SUMMARY samples={samples} shuttercast_samples={seen_shuttercast} "
    f"peak_client_engine_busy={peak:.1f}% avg={sum_peak / max(samples, 1):.1f}%",
    flush=True,
)
' "$DURATION_SECS" || true
