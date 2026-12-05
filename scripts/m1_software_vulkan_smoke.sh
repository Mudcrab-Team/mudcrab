#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 3 ]]; then
    printf 'Usage: %s ENGINE ORIGINAL_PACK REPORT_PREFIX\n' "$0" >&2
    exit 2
fi
engine=$1
pack=$2
report=$3

shopt -s nullglob
drivers=(/usr/share/vulkan/icd.d/lvp_icd*.json)
if [[ ${#drivers[@]} -eq 0 ]]; then
    printf 'No lavapipe Vulkan ICD found\n' >&2
    exit 1
fi
export VK_DRIVER_FILES="${drivers[0]}"
export WGPU_BACKEND=vulkan
export WGPU_FORCE_FALLBACK_ADAPTER=1

timeout 90s xvfb-run -a "$engine" \
    --assets "$pack" --worldspace 1 --grid-x 0 --grid-y 0 \
    --stream-radius 0 --no-grass --benchmark-duration 15 --benchmark-warmup-frames 0 \
    --benchmark-jump 1,0 --benchmark-output "$report.json" \
    --accept-min-fps 0 --accept-p95-ms 100000 --accept-max-memory-growth-gib 1000 \
    2>&1 | tee "$report.log"

python3 - "$report.json" <<'PY'
import json
from pathlib import Path
import sys

report = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
observed = {key: report.get(key) for key in (
    "passed", "world_ready_reached", "jump_issued",
    "time_to_world_ready_ms", "time_to_world_ready_after_jump_ms",
)}
print(json.dumps(observed, sort_keys=True))
if not (
    observed["passed"]
    and observed["world_ready_reached"]
    and observed["jump_issued"]
    and observed["time_to_world_ready_after_jump_ms"] is not None
):
    raise SystemExit("The software Vulkan run did not finish both load checks")
PY
