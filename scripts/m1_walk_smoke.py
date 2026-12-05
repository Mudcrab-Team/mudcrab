#!/usr/bin/env python3
"""Exercise the interactive player on a generated exterior under Xvfb."""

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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("engine", type=Path)
    parser.add_argument("pack", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True)
    pose = args.output / "start.json"
    trace = args.output / "walk.csv"
    pose.write_text(json.dumps({
        "width": 640,
        "height": 480,
        "shots": [{"name": "boundary", "worldspace_id": 1,
                   "position": [4020, 2048, 110], "yaw": 90, "pitch": 0, "hfov": 90}],
    }), encoding="utf-8")
    drivers = Path("/usr/share/vulkan/icd.d")
    driver = next(drivers.glob("lvp_icd*x86_64.json"), drivers / "lvp_icd.json")
    if not driver.is_file():
        raise SystemExit("No lavapipe Vulkan ICD found")
    env = dict(
        os.environ, VK_DRIVER_FILES=str(driver), WGPU_BACKEND="vulkan",
        WGPU_FORCE_FALLBACK_ADAPTER="1", XDG_CONFIG_HOME=str(args.output / "config"),
    )
    with (args.output / "engine.log").open("wb") as log:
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
            start = wait_until(process, "a grounded player in the starting cell", lambda: next(
                ((frame, x) for frame, x in grounded_walk_rows(trace) if 3900 <= x < CELL_SIZE),
                None,
            ))

            def cross(key, after, condition):
                xdotool("keydown", key)
                try:
                    return wait_until(process, f"a grounded cell crossing with {key}", lambda: next(
                        ((frame, x) for frame, x in grounded_walk_rows(trace)
                         if frame > after and condition(x)), None,
                    ))
                finally:
                    xdotool("keyup", key)

            adjacent = cross("w", start[0], lambda x: CELL_SIZE + 32 <= x < 2 * CELL_SIZE)
            returned = cross("s", adjacent[0], lambda x: 0 <= x <= CELL_SIZE - 32)
            report = {"start": start, "adjacent": adjacent, "returned": returned}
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
