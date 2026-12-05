#!/usr/bin/env bash
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
if [[ $# -eq 0 ]]; then
    set -- "$repo/.mudcrab-local/m1/linux-4bfb8146-binaries/engine" \
        "$repo/.mudcrab-local/m1/local-conversion-smoke/exterior-pack"
elif [[ $# -ne 2 ]]; then
    printf 'Usage: %s [ENGINE ORIGINAL_EXTERIOR_PACK]\n' "$0" >&2
    exit 2
fi
engine=$1
pack=$2
if [[ ! -x "$engine" || ! -f "$pack/conversion-manifest.json" ]]; then
    printf 'Supply the built engine and the generated exterior pack\n' >&2
    exit 2
fi

drv=/usr/share/vulkan/icd.d/nvidia_icd.x86_64.json
if [[ ! -c /dev/nvidia0 ]]; then
    printf 'The NVIDIA device /dev/nvidia0 is unavailable in this terminal\n' >&2
    exit 1
fi
if [[ ! -f "$drv" ]]; then
    printf 'The NVIDIA Vulkan driver manifest is missing at %s\n' "$drv" >&2
    exit 1
fi

mkdir -p "$repo/.mudcrab-local/m1"
out=$(mktemp -d "$repo/.mudcrab-local/m1/reference-vulkan.XXXXXXXX")
export XDG_CONFIG_HOME="$out/config"
export VK_DRIVER_FILES="$drv"
export WGPU_BACKEND=vulkan
unset WGPU_FORCE_FALLBACK_ADAPTER
printf 'Reference output is in %s\n' "$out"
sha256sum "$engine" "$pack/conversion-manifest.json" "$repo/Cargo.lock" > "$out/inputs.sha256"
nvidia-smi --query-gpu=timestamp,name,driver_version,pstate,memory.total,memory.used \
    --format=csv,nounits --loop-ms=250 > "$out/nvidia.csv" &
telemetry=$!
stop_telemetry() {
    kill "$telemetry" 2>/dev/null || true
    wait "$telemetry" 2>/dev/null || true
}
trap stop_telemetry EXIT

for sample in 1 2 3; do
    timeout 120s "$engine" --assets "$pack" --worldspace 1 --grid-x 0 --grid-y 0 \
        --stream-radius 0 --no-grass --always-active --benchmark-duration 20 \
        --benchmark-warmup-frames 60 --benchmark-jump 1,0 \
        --benchmark-output "$out/sample-$sample.json" --benchmark-frame-times "$out/sample-$sample.csv" \
        --accept-min-fps 0 --accept-p95-ms 100000 --accept-max-memory-growth-gib 1000 \
        > "$out/sample-$sample.log" 2>&1
done
stop_telemetry
trap - EXIT
python3 - "$out" <<'PY'
import csv
import json
from pathlib import Path
from statistics import median
import sys

output = Path(sys.argv[1])
reports = [json.loads((output / f"sample-{sample}.json").read_text()) for sample in (1, 2, 3)]
fingerprint = reports[0]["fingerprint"]
adapter = fingerprint["renderer"]
resolution = fingerprint["resolution"]
for report in reports:
    if (not report["passed"] or not report["world_ready_reached"]
            or not report["jump_issued"] or report["time_to_world_ready_after_jump_ms"] is None
            or not resolution or report["fingerprint"] != fingerprint
            or adapter["backend"] != "Vulkan" or "NVIDIA" not in adapter["adapter"].upper()):
        raise SystemExit(f"Unexpected reference run. Check {output} for the full receipts.")
summary = {key: median(report[key] for report in reports) for key in (
    "average_fps", "frame_ms_p95", "frame_ms_worst", "time_to_world_ready_ms",
    "time_to_world_ready_after_jump_ms", "peak_process_memory_gib",
)}
summary["renderer"] = adapter
summary["resolution"] = resolution
summary["main_world_p95_ms"] = median(report["render_world"]["main_world"]["p95"] for report in reports)
summary["render_thread_p95_ms"] = median(report["render_world"]["render_thread"]["p95"] for report in reports)
summary["jump_load_worst_ms"] = median(report["jump_load_window"]["worst_ms"] for report in reports)
gpu_passes = [report["gpu_passes"]["passes"] for report in reports]
summary["gpu_pass_p95_ms"] = {
    name: median(passes[name]["p95"] for passes in gpu_passes)
    for name in sorted(gpu_passes[0]) if all(name in passes for passes in gpu_passes)
}
with (output / "nvidia.csv").open(newline="", encoding="utf-8") as stream:
    vram = [int(row["memory.used [MiB]"]) for row in csv.DictReader(stream, skipinitialspace=True)
            if row["name"] == adapter["adapter"] and row["memory.used [MiB]"].isdigit()]
if not vram or not summary["gpu_pass_p95_ms"]:
    raise SystemExit(f"Incomplete GPU telemetry. Check {output} for the raw receipts.")
summary["device_vram_start_mib"] = vram[0]
summary["device_vram_peak_mib"] = max(vram)
(output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
print(json.dumps(summary, indent=2))
print(f"Reference measurements saved in {output}")
PY
