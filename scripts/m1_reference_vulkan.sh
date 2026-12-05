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
mkdir -p "$XDG_CONFIG_HOME/Mudcrab"
printf '{"window_size":2}\n' > "$XDG_CONFIG_HOME/Mudcrab/settings.json"
export VK_DRIVER_FILES="$drv"
export WGPU_BACKEND=vulkan
unset WGPU_FORCE_FALLBACK_ADAPTER
printf 'Reference output is in %s\n' "$out"
sha256sum "$engine" "$pack/conversion-manifest.json" "$repo/Cargo.lock" > "$out/inputs.sha256"
nvidia-smi --query-gpu=timestamp,name,driver_version,pstate,memory.total,memory.used \
    --format=csv,nounits --loop-ms=250 > "$out/nvidia.csv" &
telemetry=$!
trap 'kill "$telemetry" 2>/dev/null || true' EXIT

for sample in 1 2 3; do
    timeout 120s "$engine" --assets "$pack" --worldspace 1 --grid-x 0 --grid-y 0 \
        --stream-radius 0 --no-grass --always-active --benchmark-duration 20 \
        --benchmark-warmup-frames 60 --benchmark-jump 1,0 \
        --benchmark-output "$out/sample-$sample.json" --benchmark-frame-times "$out/sample-$sample.csv" \
        --accept-min-fps 0 --accept-p95-ms 100000 --accept-max-memory-growth-gib 1000 \
        > "$out/sample-$sample.log" 2>&1
done
python3 - "$out" <<'PY'
import json
from pathlib import Path
from statistics import median
import sys

output = Path(sys.argv[1])
reports = [json.loads((output / f"sample-{sample}.json").read_text()) for sample in (1, 2, 3)]
for report in reports:
    fingerprint = report["fingerprint"]
    adapter = fingerprint["renderer"]
    if (not report["passed"] or not report["world_ready_reached"]
            or not report["jump_issued"] or report["time_to_world_ready_after_jump_ms"] is None
            or fingerprint["resolution"] != [1920, 1080]
            or adapter["backend"] != "Vulkan" or "NVIDIA" not in adapter["adapter"].upper()):
        raise SystemExit(f"Unexpected reference run. Check {output} for the full receipts.")
summary = {key: median(report[key] for report in reports) for key in (
    "average_fps", "frame_ms_p95", "frame_ms_worst", "time_to_world_ready_ms",
    "time_to_world_ready_after_jump_ms", "peak_process_memory_gib",
)}
(output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
print(json.dumps(summary, indent=2))
print(f"Reference measurements saved in {output}")
PY
