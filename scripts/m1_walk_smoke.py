#!/usr/bin/env python3
"""Exercise exterior walking or reciprocal load doors under Xvfb."""

import argparse
import csv
import json
import os
from pathlib import Path
import subprocess
import time


CELL_SIZE = 4096


def xdotool(*arguments, check=True):
    return subprocess.run(
        ["xdotool", *arguments], check=check, capture_output=True, text=True, timeout=5
    )


def grounded_walk_rows(trace):
    if not trace.exists():
        return []
    # Discard a line that might still be getting written.
    lines = trace.read_text(encoding="utf-8").split("\n")[:-1]
    return [
        (int(row["frame"]), float(row["body_x"]) + CELL_SIZE * int(row["origin_x"]))
        for row in csv.DictReader(lines)
        if row["mode"] == "walk" and row["grounded"] == "1"
    ]


def wait_until(process, description, observe, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise SystemExit(f"Engine exited before {description} ({process.returncode})")
        observation = observe()
        if observation is not None:
            return observation
        time.sleep(0.1)
    raise SystemExit(f"Timed out waiting for {description}")


def wait_for_ground(process, trace, after, description, contains):
    return wait_until(process, description, lambda: next(
        ((frame, x) for frame, x in grounded_walk_rows(trace) if frame > after and contains(x)),
        None,
    ))


def walk_exterior(process, trace):
    start = wait_for_ground(process, trace, -1, "the initial terrain", lambda x: 3900 <= x < CELL_SIZE)

    def cross(key, after, contains):
        xdotool("keydown", key)
        try:
            return wait_for_ground(process, trace, after, f"a cell crossing with {key}", contains)
        finally:
            xdotool("keyup", key)

    adjacent = cross("w", start[0], lambda x: CELL_SIZE + 32 <= x < 2 * CELL_SIZE)
    returned = cross("s", adjacent[0], lambda x: 0 <= x <= CELL_SIZE - 32)
    return {"start": start, "adjacent": adjacent, "returned": returned}


def walk_doors(process, trace, log_path):
    def arrival(destination):
        def observe():
            return next((line for line in log_path.read_text(encoding="utf-8").splitlines()
                         if "door crossing: arrived;" in line and destination in line), None)

        return wait_until(process, f"a successful door landing at {destination}", observe)

    start = wait_for_ground(process, trace, -1, "the exterior entrance", lambda x: 2020 <= x <= 2076)
    xdotool("keydown", "w")
    try:
        entrance = arrival("interior cell 65536")
    finally:
        xdotool("keyup", "w")
    inside = wait_for_ground(process, trace, start[0], "the interior floor", lambda x: 116 <= x <= 140)
    # The landing is in range of the prompt door and faces it. Wait for the fade-in before E.
    time.sleep(0.6)
    xdotool("keydown", "e", "sleep", "0.3", "keyup", "e")
    exit_door = arrival("worldspace 1 grid (0, 0)")
    returned = wait_for_ground(process, trace, inside[0], "the exterior landing", lambda x: 2020 <= x <= 2076)
    return {"start": start, "inside": inside, "returned": returned,
            "entrance": entrance, "exit": exit_door}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("engine", type=Path)
    parser.add_argument("pack", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--doors", action="store_true", help="run the walkable-interior fixture")
    args = parser.parse_args()
    args.output.mkdir(parents=True)
    pose = args.output / "start.json"
    trace = args.output / "walk.csv"
    log_path = args.output / "engine.log"
    pose.write_text(json.dumps({
        "width": 640,
        "height": 480,
        "shots": [{"name": "start", "worldspace_id": 1,
                   "position": [2050, 1160, 190] if args.doors else [4020, 2048, 110],
                   "yaw": 180 if args.doors else 90, "pitch": 0, "hfov": 90}],
    }), encoding="utf-8")
    drivers = Path("/usr/share/vulkan/icd.d")
    driver = next(drivers.glob("lvp_icd*x86_64.json"), drivers / "lvp_icd.json")
    if not driver.is_file():
        raise SystemExit("No lavapipe Vulkan ICD found")
    env = dict(
        os.environ, VK_DRIVER_FILES=str(driver), WGPU_BACKEND="vulkan",
        WGPU_FORCE_FALLBACK_ADAPTER="1", XDG_CONFIG_HOME=str(args.output / "config"),
    )
    with log_path.open("wb") as log:
        process = subprocess.Popen([
            str(args.engine.resolve()), "--assets", str(args.pack), "--worldspace", "1",
            "--start-shot", str(pose), "--stream-radius", "1", "--no-grass", "--always-active",
            "--run-label", "M1 walk", "--walk-camera-trace", str(trace),
        ], stdout=log, stderr=subprocess.STDOUT, env=env)
        try:
            window = wait_until(process, "the engine window", lambda: (
                xdotool("search", "--onlyvisible", "--name", "^Mudcrab - M1 walk$",
                        check=False).stdout.strip() or None
            ))
            xdotool("windowfocus", "--sync", window)
            xdotool("mousemove", "--window", window, "320", "240")
            xdotool("mousedown", "1", "sleep", "0.3", "mouseup", "1")
            report = walk_doors(process, trace, log_path) if args.doors else walk_exterior(process, trace)
            (args.output / "summary.json").write_text(json.dumps(report), encoding="utf-8")
            print(json.dumps(report))
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


if __name__ == "__main__":
    main()
