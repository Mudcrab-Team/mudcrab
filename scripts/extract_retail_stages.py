#!/usr/bin/env python3
"""Extract V1 stage receipts and Open Gate measurements from a retail Skyrim SE RenderDoc capture.

Drives ``renderdoc-mcp`` over stdio JSON-RPC to inspect a retail Skyrim SE ``1.7.104.0`` ``.rdc``
capture without calling ``search_shaders`` (which stalls on multi-thousand-draw exterior captures).
Produces a schema-1 ``<shot>.stages.json`` receipt directly consumable by
``scripts/compare_stage_receipts.py``, plus optional pre-volumetric-lighting diagnostics and an Open
Gates report (Gate 1 ``DirLightColor``, Gate 2 ``DALC`` 3x4 matrix + world-rotation check, Gate 4
``fGamma``, live 2x2 adapted luminance ``P.xy``, tonemap ``cb2``, fog ``cb2``, inferred SAO factor,
and pixel-by-pixel Stage 3 -> Stage 4 tonemap closure).

Private capture files, exported PNGs, and intermediate evidence stay outside Git.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import selectors
import struct
import subprocess
import sys
import time
import zlib

DEFAULT_RENDERDOC_MCP = Path.home() / ".local/share/renderdoc-mcp/bin/renderdoc-mcp"

# Known Skyrim SE 1.7.104.0 DXVK SPIR-V fragment shader digests for fast tail-draw identification.
TONEMAP_DIGESTS = {
    "716590ec34046095c58617804cdff8cc": "group26_tonemap",
    "fdfcf2b11d504e811c554edbf4363aad": "group27_fade_tonemap",
}
ADAPT_DIGESTS = {
    "e60b2b1475688431053f488dd6875c44": "group34_adapt16",
    "07875551bed7d3d60be52b1574c49330": "group32_adapt4",
}
VL_DIGESTS = {
    "61eac670576f47fe1a78789449b1c0f8": "volumetric_lighting",
}
COMPOSITE_DIGESTS = {
    "ddcce9bcae4a908495b34c836b478ba2": "sao_fog_composite",
}

# Rec.709 luminance weights used by retail's ISHDRTonemapBlendCinematic shader.
REC709_LUM = (0.2125, 0.7154, 0.0721)
# Matches crates/engine/src/hdr_probe.rs::DEFAULT_PATCH_PX and docs/specs/engine/visual-profiles.md.
DEFAULT_PATCH_PX = 5
HDR_CLIP_REASON = "HDR patch clipped in 8-bit render-target export (peak >= 255)"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1 << 20):
            digest.update(chunk)
    return digest.hexdigest()


def load_png_rgb(path: Path) -> tuple[int, int, int, bytearray]:
    """Decode an 8-bit non-interlaced RGB or RGBA PNG using only the Python standard library."""
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path}: not a PNG file")
    offset = 8
    width = height = bit_depth = color_type = 0
    idat = bytearray()
    while offset < len(data):
        length, kind = struct.unpack_from(">I4s", data, offset)
        payload = data[offset + 8 : offset + 8 + length]
        offset += 12 + length
        if kind == b"IHDR":
            width, height, bit_depth, color_type, _, _, interlace = struct.unpack(
                ">IIBBBBB", payload
            )
            if bit_depth != 8 or interlace != 0 or color_type not in (2, 6):
                raise ValueError(
                    f"{path}: unsupported PNG format (bit_depth={bit_depth}, "
                    f"color_type={color_type}, interlace={interlace})"
                )
        elif kind == b"IDAT":
            idat.extend(payload)
        elif kind == b"IEND":
            break
    bpp = 3 if color_type == 2 else 4
    raw = zlib.decompress(bytes(idat))
    stride = width * bpp
    expected = height * (stride + 1)
    if len(raw) < expected:
        raise ValueError(f"{path}: truncated PNG image data ({len(raw)} < {expected})")
    image = bytearray(height * stride)
    pos = 0
    for y in range(height):
        filter_type = raw[pos]
        pos += 1
        row = bytearray(raw[pos : pos + stride])
        pos += stride
        prev = (y - 1) * stride
        cur = y * stride
        if filter_type == 0:
            pass
        elif filter_type == 1:
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 0xFF
        elif filter_type == 2:
            if y > 0:
                for i in range(stride):
                    row[i] = (row[i] + image[prev + i]) & 0xFF
        elif filter_type == 3:
            for i in range(stride):
                left = row[i - bpp] if i >= bpp else 0
                up = image[prev + i] if y > 0 else 0
                row[i] = (row[i] + ((left + up) >> 1)) & 0xFF
        elif filter_type == 4:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                b = image[prev + i] if y > 0 else 0
                c = image[prev + i - bpp] if (y > 0 and i >= bpp) else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                predictor = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                row[i] = (row[i] + predictor) & 0xFF
        else:
            raise ValueError(f"{path}: unsupported PNG filter {filter_type}")
        image[cur : cur + stride] = row
    return width, height, bpp, image


def scale_patch_px(patch_px: int, ref_height: int, target_height: int) -> int:
    """Scale an odd reference patch size to match the same angular footprint at target_height."""
    if ref_height <= 0 or target_height <= 0:
        raise ValueError("viewport heights must be positive")
    if ref_height == target_height:
        return patch_px
    scaled = max(1, int(round(patch_px * target_height / ref_height)))
    if scaled % 2 == 0:
        scaled += 1
    return scaled


def patch_rect(
    cx: float, cy: float, patch_px: int, width: int, height: int
) -> tuple[list[int], list[int]] | None:
    """Compute a clamped square patch matching crates/engine/src/hdr_probe.rs::patch_around."""
    if patch_px <= 0 or patch_px > width or patch_px > height:
        return None
    if not (0.0 <= cx < width and 0.0 <= cy < height):
        return None
    half = patch_px // 2
    x0 = max(0, min(width - patch_px, int(math.floor(cx)) - half))
    y0 = max(0, min(height - patch_px, int(math.floor(cy)) - half))
    return [x0, y0], [patch_px, patch_px]


def patch_mean_png(
    width: int,
    height: int,
    bpp: int,
    image: bytearray | bytes,
    rect: tuple[list[int], list[int]],
    *,
    normalize: bool = False,
) -> tuple[list[float], int]:
    """Average RGB over a patch in an 8-bit PNG buffer; also return the peak 8-bit channel."""
    (x0, y0), (pw, ph) = rect
    if x0 < 0 or y0 < 0 or x0 + pw > width or y0 + ph > height:
        raise ValueError(f"patch {rect} out of bounds for {width}x{height}")
    sums = [0.0, 0.0, 0.0]
    peak = 0
    stride = width * bpp
    for y in range(y0, y0 + ph):
        row_off = y * stride
        for x in range(x0, x0 + pw):
            o = row_off + x * bpp
            r, g, b = image[o], image[o + 1], image[o + 2]
            sums[0] += r
            sums[1] += g
            sums[2] += b
            m = max(r, g, b)
            if m > peak:
                peak = m
    denom = float(pw * ph) * (255.0 if normalize else 1.0)
    return [s / denom for s in sums], peak


def flatten_cbuffer(cb_resp: dict) -> list[tuple[str, list[float]]]:
    """Flatten renderdoc-mcp get_cbuffer_contents variables into (name, float_list) rows."""
    rows: list[tuple[str, list[float]]] = []

    def walk(node: object) -> None:
        if isinstance(node, dict):
            members = node.get("members")
            if members:
                for member in members:
                    walk(member)
            elif "floatValues" in node:
                rows.append(
                    (
                        str(node.get("name", "")),
                        [float(v) if v is not None else float("nan") for v in node["floatValues"]],
                    )
                )
            elif "uintValues" in node:
                floats = [
                    struct.unpack("<f", struct.pack("<I", int(u) & 0xFFFFFFFF))[0]
                    if u is not None
                    else float("nan")
                    for u in node["uintValues"]
                ]
                rows.append((str(node.get("name", "")), floats))
        elif isinstance(node, list):
            for item in node:
                walk(item)

    walk(cb_resp.get("variables", []))
    return rows


def flatten_cbuffer_vec4s(cb_resp: dict) -> list[list[float]]:
    """Pack flattened cbuffer values into 16-byte (4-float) HLSL register slots.

    DXVK/SPIR-V reflection frequently splits a single HLSL ``float4`` register into ``float3 +
    uint`` or ``float2 + float2`` variables depending on shader usage. Concatenating the reflected
    32-bit words in order and slicing every 4 words recovers stable register indices (e.g.
    ``cb12[40]`` = camera position, ``cb12[42].x`` = ``fGamma``) across every shader.
    """
    words: list[float] = []
    for _, vals in flatten_cbuffer(cb_resp):
        words.extend(vals)
    slots: list[list[float]] = []
    for i in range(0, len(words), 4):
        chunk = words[i : i + 4]
        if len(chunk) < 4:
            chunk = chunk + [0.0] * (4 - len(chunk))
        slots.append(chunk)
    return slots


def extract_cb12_camera(cb12_slots: list[list[float]]) -> dict:
    """Parse camera pose, unjittered ViewProj, near/far planes, and fGamma from Skyrim cb12."""
    if len(cb12_slots) < 43:
        raise ValueError(f"expected at least 43 cb12 vec4 slots, got {len(cb12_slots)}")
    view = [cb12_slots[i][:4] for i in range(4)]
    proj = [cb12_slots[i][:4] for i in range(4, 8)]
    view_proj_unjittered = [cb12_slots[i][:4] for i in range(12, 16)]
    cam_pos = cb12_slots[40][:3]
    f_gamma = cb12_slots[42][0]

    # Creation camera forward is view row 2 (fx, fy, fz); yaw 0 = +Y (north), 90 = +X (east).
    fx, fy, fz = view[2][0], view[2][1], view[2][2]
    yaw_deg = math.degrees(math.atan2(fx, fy)) % 360.0
    pitch_deg = -math.degrees(math.asin(max(-1.0, min(1.0, fz))))
    hfov_deg = math.degrees(2.0 * math.atan(1.0 / proj[0][0])) if proj[0][0] > 0 else 0.0
    vfov_deg = math.degrees(2.0 * math.atan(1.0 / proj[1][1])) if proj[1][1] > 0 else 0.0

    # Forward-Z perspective: p22 = far / (far - near), p23 = -far * near / (far - near).
    p22, p23 = proj[2][2], proj[2][3]
    near = -p23 / p22 if p22 != 0.0 else 0.0
    far = -p23 / (p22 - 1.0) if (p22 - 1.0) != 0.0 else 0.0

    return {
        "position": cam_pos,
        "yaw": round(yaw_deg, 4) % 360.0,
        "pitch": round(pitch_deg, 4),
        "hfov": round(hfov_deg, 4),
        "vfov": round(vfov_deg, 4),
        "near": near,
        "far": far,
        "f_gamma": f_gamma,
        "view": view,
        "proj": proj,
        "view_proj_unjittered": view_proj_unjittered,
    }


def project_world_point(
    view_proj: list[list[float]],
    cam_pos: list[float],
    world_pos: list[float],
    width: int,
    height: int,
) -> tuple[float, float, float] | None:
    """Project a Creation world point through retail's camera-relative ViewProj matrix."""
    rel = [world_pos[i] - cam_pos[i] for i in range(3)] + [1.0]
    clip = [sum(view_proj[r][c] * rel[c] for c in range(4)) for r in range(4)]
    w = clip[3]
    if not math.isfinite(w) or w <= 0.0:
        return None
    ndc_x = clip[0] / w
    ndc_y = clip[1] / w
    ndc_z = clip[2] / w
    if not (0.0 <= ndc_z <= 1.0):
        return None
    px = (ndc_x + 1.0) * 0.5 * width
    py = (1.0 - ndc_y) * 0.5 * height
    return px, py, ndc_z


def verify_dalc_matrix(
    dalc_rows: list[list[float]],
    world_rows: list[list[float]],
    faces_rgb_u8: list[list[int]],
) -> dict:
    """Compare retail ps.cb2[11..13] against expected DALC faces rotated by vs.cb2[0..2].

    ``faces_rgb_u8`` is the six DALC colours in file order (F0..F5). Retail encodes slopes as
    ``(F1 - F0)/2``, ``(F3 - F2)/2``, ``(F5 - F4)/2`` and mean as ``sum(F0..F5)/6``, then
    post-multiplies the 3x3 slope matrix by the object's unit rotation matrix ``R_obj``.
    """
    faces = [[c / 255.0 for c in f] for f in faces_rgb_u8]
    exp_mean = [sum(faces[i][c] for i in range(6)) / 6.0 for c in range(3)]
    sx = [(faces[1][c] - faces[0][c]) * 0.5 for c in range(3)]
    sy = [(faces[3][c] - faces[2][c]) * 0.5 for c in range(3)]
    sz = [(faces[5][c] - faces[4][c]) * 0.5 for c in range(3)]
    m_world = [[sx[c], sy[c], sz[c]] for c in range(3)]

    max_mean_err = max(abs(dalc_rows[c][3] - exp_mean[c]) for c in range(3))
    max_slope_err = 0.0
    for j in range(3):
        col_norm = math.sqrt(sum(world_rows[k][j] ** 2 for k in range(3))) or 1.0
        for c in range(3):
            expected = sum(m_world[c][k] * (world_rows[k][j] / col_norm) for k in range(3))
            max_slope_err = max(max_slope_err, abs(dalc_rows[c][j] - expected))
    return {
        "mean": [dalc_rows[c][3] for c in range(3)],
        "expected_mean": exp_mean,
        "max_mean_error": max_mean_err,
        "max_slope_error": max_slope_err,
    }


def bilerp_2x2_xy(texels: dict[str, list[float]], u: float, v: float) -> tuple[float, float]:
    """Bilinear sample of retail's 2x2 adapted luminance P.xy texture with clamp-to-edge."""
    tx = max(0.0, min(1.0, (u - 0.25) / 0.5))
    ty = max(0.0, min(1.0, (v - 0.25) / 0.5))
    a00 = texels["0,0"]
    a10 = texels["1,0"]
    a01 = texels["0,1"]
    a11 = texels["1,1"]
    px = (a00[0] * (1.0 - tx) + a10[0] * tx) * (1.0 - ty) + (a01[0] * (1.0 - tx) + a11[0] * tx) * ty
    py = (a00[1] * (1.0 - tx) + a10[1] * tx) * (1.0 - ty) + (a01[1] * (1.0 - tx) + a11[1] * tx) * ty
    return px, py


def retail_tonemap_pixel(
    rgb: list[float],
    adapted_x: float,
    cb2_params: dict,
    *,
    adapted_y: float | None = None,
) -> list[float]:
    """Evaluate retail group 26 Reinhard or filmic curve + cinematic grade with zero bloom."""
    a_y = adapted_x if adapted_y is None else adapted_y
    k = cb2_params["reinhard_w2"]
    curve_selector = cb2_params.get("curve_selector", 0.0)
    sat = cb2_params["saturation"]
    contrast = cb2_params["contrast"]
    bright = cb2_params["brightness"]
    tint = cb2_params["tint_rgb"]
    tint_amt = cb2_params["tint_amount"]
    # cb12[42].x is already the final power exponent applied after saturate(G).
    output_exp = cb2_params.get("output_exponent", cb2_params.get("f_gamma", 1.0))

    lum = max(sum(c * w for c, w in zip(rgb, REC709_LUM)), 1e-5)
    ls = lum * (a_y / adapted_x) if adapted_x > 1e-7 else lum
    if curve_selector > 0.5:
        x = max(ls - 0.004, 0.0)
        lt = k * ((x * (6.2 * x + 0.5)) / (x * (6.2 * x + 1.7) + 0.06)) ** 2.2
    else:
        lt = ls * (1.0 + ls * k) / (1.0 + ls)
    scale = lt / lum
    col = [c * scale for c in rgb]
    lum1 = sum(c * w for c, w in zip(col, REC709_LUM))
    col = [lum1 + sat * (c - lum1) for c in col]
    col = [c + tint_amt * (lum1 * t - c) for c, t in zip(col, tint)]
    col = [max(0.0, min(1.0, contrast * (bright * c - adapted_x) + adapted_x)) for c in col]
    if abs(output_exp - 1.0) > 1e-6:
        col = [c ** output_exp for c in col]
    return [c * 255.0 for c in col]


def check_tonemap_closure(
    hdr_png: tuple[int, int, int, bytearray],
    tm_png: tuple[int, int, int, bytearray],
    adapt_texels: dict[str, list[float]],
    cb2_params: dict,
    probe_rects: dict[str, tuple[list[int], list[int]]],
) -> dict[str, dict]:
    """Verify pixel-by-pixel Stage 3 -> Stage 4 tonemap closure across every probe patch."""
    hw, hh, hbpp, himg = hdr_png
    tw, th, tbpp, timg = tm_png
    if (hw, hh) != (tw, th):
        raise ValueError(f"HDR ({hw}x{hh}) and tonemap ({tw}x{th}) sizes differ")
    results: dict[str, dict] = {}
    for name, rect in probe_rects.items():
        (x0, y0), (pw, ph) = rect
        pred = [0.0, 0.0, 0.0]
        actual = [0.0, 0.0, 0.0]
        clipped = False
        for y in range(y0, y0 + ph):
            v = (y + 0.5) / hh
            for x in range(x0, x0 + pw):
                u = (x + 0.5) / hw
                ho = y * hw * hbpp + x * hbpp
                to = y * tw * tbpp + x * tbpp
                r, g, b = himg[ho], himg[ho + 1], himg[ho + 2]
                if r >= 255 or g >= 255 or b >= 255:
                    clipped = True
                    break
                rgb = [r / 255.0, g / 255.0, b / 255.0]
                px_val, py_val = bilerp_2x2_xy(adapt_texels, u, v)
                p = retail_tonemap_pixel(rgb, px_val, cb2_params, adapted_y=py_val)
                for c in range(3):
                    pred[c] += p[c]
                    actual[c] += timg[to + c]
            if clipped:
                break
        if clipped:
            results[name] = {"unavailable": HDR_CLIP_REASON}
            continue
        n = float(pw * ph)
        pred_mean = [s / n for s in pred]
        act_mean = [s / n for s in actual]
        residual = [a - p for a, p in zip(act_mean, pred_mean)]
        results[name] = {
            "predicted_no_bloom": pred_mean,
            "actual_tonemap": act_mean,
            "residual_bytes": residual,
        }
    return results


def solve_sao_factor(
    pre_rgb: list[float],
    post_rgb: list[float],
    hw_depth: float,
    fog_cb2: dict,
) -> dict:
    """Solve retail's opaque SAO factor A per channel from pre/post composite pixel history."""
    near_cam = fog_cb2["camera_near"]
    far_cam = fog_cb2["camera_far"]
    remapped = 1.01 * hw_depth - 0.01
    denom = far_cam - remapped * (far_cam - near_cam)
    z_view = (far_cam * near_cam) / denom if denom > 1e-9 else far_cam
    s = max(0.0, min(1.0, z_view * fog_cb2["inv_range"] - fog_cb2["near_scaled"]))
    fc = min(s ** fog_cb2["power"], fog_cb2["max"]) if s > 0.0 else 0.0
    k = fog_cb2["k"]
    a_rgb: list[float | None] = []
    for c in range(3):
        cfc = fog_cb2["near_rgb"][c] + fc * (fog_cb2["far_rgb"][c] - fog_cb2["near_rgb"][c])
        d = (1.0 - fc) * pre_rgb[c]
        a_rgb.append((post_rgb[c] / k - fc * cfc) / d if abs(d) > 1e-7 else None)
    return {"z_view": z_view, "fog_factor": fc, "sao_rgb": a_rgb}


def build_stage_receipt(
    *,
    build_id: str | None,
    capture_sha256: str,
    image_path: str,
    viewport: list[int],
    pose: dict,
    probes: list[dict],
    events: dict,
    gates: dict | None = None,
) -> dict:
    """Assemble a schema-1 stages.json document compatible with scripts/compare_stage_receipts.py."""
    doc = {
        "schema": 1,
        "side": "retail",
        "visual_profile": "skyrim",
        "build": build_id,
        "capture_sha256": capture_sha256,
        "image": image_path,
        "viewport": viewport,
        "pose": pose,
        "probes": probes,
        "retail_events": events,
    }
    if gates is not None:
        doc["gates"] = gates
    return doc


class RdocMcpClient:
    """Minimal stdio JSON-RPC client for renderdoc-mcp."""

    def __init__(self, binary: Path = DEFAULT_RENDERDOC_MCP) -> None:
        self._initialized = False
        self.proc = subprocess.Popen(
            [str(binary)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.sel = selectors.DefaultSelector()
        self.sel.register(self.proc.stdout, selectors.EVENT_READ)
        self.buf = bytearray()
        self.seq = 0
        try:
            self.request(
                "initialize",
                {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": "extract_retail_stages", "version": "1.0"},
                },
            )
            self.proc.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            self.proc.stdin.flush()
            self._initialized = True
        except BaseException:
            self.close()
            raise

    def request(self, method: str, params: dict | None = None, timeout: float = 180.0) -> dict:
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.seq += 1
        msg: dict = {"jsonrpc": "2.0", "id": self.seq, "method": method}
        if params is not None:
            msg["params"] = params
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()
        deadline = time.monotonic() + timeout
        while True:
            if b"\n" in self.buf:
                line, _, rest = self.buf.partition(b"\n")
                self.buf[:] = rest
                resp = json.loads(line)
                if resp.get("id") != self.seq:
                    continue
                if "error" in resp:
                    raise RuntimeError(f"renderdoc-mcp RPC error on {method}: {resp['error']}")
                result = resp["result"]
                if result.get("isError"):
                    raise RuntimeError(f"renderdoc-mcp tool error on {method}: {result}")
                return result
            rem = deadline - time.monotonic()
            if rem <= 0 or not self.sel.select(rem):
                raise TimeoutError(f"Timeout waiting for {method}")
            chunk = os.read(self.proc.stdout.fileno(), 65536)
            if not chunk:
                raise RuntimeError(f"renderdoc-mcp exited ({self.proc.poll()}) on {method}")
            self.buf.extend(chunk)

    def tool(self, name: str, args: dict | None = None, timeout: float = 180.0):
        res = self.request("tools/call", {"name": name, "arguments": args or {}}, timeout=timeout)
        text = res["content"][0]["text"]
        try:
            return json.loads(text)
        except json.JSONDecodeError:
            return text

    def close(self) -> None:
        if self._initialized:
            try:
                self.tool("close_capture", timeout=30.0)
            except Exception:
                pass
            self._initialized = False
        try:
            self.sel.close()
        except Exception:
            pass
        for stream in (self.proc.stdin, self.proc.stdout):
            if stream is not None:
                try:
                    stream.close()
                except Exception:
                    pass
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10.0)
            except Exception:
                self.proc.kill()
                self.proc.wait(timeout=5.0)
        else:
            self.proc.wait()


def _find_cbuffer_slots(client: RdocMcpClient, eid: int, stage: str, name: str) -> list[list[float]]:
    cbs = client.tool("list_cbuffers", {"eventId": eid, "stage": stage})
    for cb in cbs.get("cbuffers") or cbs.get("constantBuffers") or []:
        if cb.get("name") == name:
            resp = client.tool(
                "get_cbuffer_contents", {"eventId": eid, "stage": stage, "index": cb["index"]}
            )
            return flatten_cbuffer_vec4s(resp)
    return []


def extract_pick_float(resp: dict) -> list[float]:
    """Extract RGBA float values from a renderdoc-mcp pick_pixel response."""
    if "color" in resp and isinstance(resp["color"], dict) and "floatValue" in resp["color"]:
        return [float(v) for v in resp["color"]["floatValue"]]
    if "floatValue" in resp:
        return [float(v) for v in resp["floatValue"]]
    if "float" in resp:
        return [float(v) for v in resp["float"]]
    raise ValueError(f"unexpected pick_pixel response: {resp!r}")


def extract_capture(
    capture_path: Path,
    shot_spec: dict,
    *,
    renderdoc_mcp: Path = DEFAULT_RENDERDOC_MCP,
    exe_sha256: str | None = None,
    ref_height: int | None = None,
    tail_draws: int = 120,
    expected_dalc_faces: list[list[int]] | None = None,
) -> tuple[dict, dict | None, dict]:
    """Run live RenderDoc extraction and return (main_receipt, pre_vl_receipt, gates_report)."""
    if tail_draws <= 0:
        raise ValueError("tail_draws must be positive")
    capture_hash = sha256_file(capture_path)
    build_id = exe_sha256
    client = RdocMcpClient(renderdoc_mcp)
    try:
        client.tool("open_capture", {"path": str(capture_path)}, timeout=240.0)
        draws = client.tool("list_draws", {"limit": 10000}).get("draws", [])
        if not draws:
            raise RuntimeError("capture contains no draws")

        found: dict[str, int] = {}
        all_digests = {**TONEMAP_DIGESTS, **ADAPT_DIGESTS, **VL_DIGESTS, **COMPOSITE_DIGESTS}
        for draw in reversed(draws[-tail_draws:]):
            eid = draw["eventId"]
            try:
                disasm = client.tool(
                    "get_shader", {"eventId": eid, "stage": "ps", "mode": "disasm"}, timeout=30.0
                )
            except Exception:
                continue
            blob = disasm if isinstance(disasm, str) else json.dumps(disasm)
            for digest, label in all_digests.items():
                if digest in blob and label not in found:
                    found[label] = eid
            if (
                any(k in found for k in TONEMAP_DIGESTS.values())
                and any(k in found for k in ADAPT_DIGESTS.values())
                and any(k in found for k in VL_DIGESTS.values())
                and any(k in found for k in COMPOSITE_DIGESTS.values())
            ):
                break

        if "group26_tonemap" in found:
            tm_kind, tm_eid = "group26_tonemap", found["group26_tonemap"]
        elif "group27_fade_tonemap" in found:
            tm_kind, tm_eid = "group27_fade_tonemap", found["group27_fade_tonemap"]
        else:
            tm_kind, tm_eid = None, None
        adapt_eid = found.get("group34_adapt16") or found.get("group32_adapt4")
        if tm_eid is None or adapt_eid is None:
            raise RuntimeError(f"could not locate tonemap/adapt draws in tail: found={found}")

        # Export tonemap RT (Stage 4) and read its cb2 parameters + viewport size.
        client.tool("goto_event", {"eventId": tm_eid})
        tm_export = client.tool("export_render_target", {"index": 0})
        tm_png = load_png_rgb(Path(tm_export["path"]))
        width, height = tm_png[0], tm_png[1]
        tm_cb2 = _find_cbuffer_slots(client, tm_eid, "ps", "cb2")
        tm_cb12 = _find_cbuffer_slots(client, tm_eid, "ps", "cb12")
        tm_output_exp = tm_cb12[42][0] if len(tm_cb12) > 42 else 1.0
        tm_params = {
            "receive_bloom_threshold": tm_cb2[2][0],
            "reinhard_w2": tm_cb2[2][1],
            "curve_selector": tm_cb2[2][2],
            "saturation": tm_cb2[3][0],
            "contrast": tm_cb2[3][2],
            "brightness": tm_cb2[3][3],
            "tint_rgb": tm_cb2[4][:3],
            "tint_amount": tm_cb2[4][3],
            "output_exponent": tm_output_exp,
        }

        # Read live 2x2 adapted luminance P.xy at adapt_eid.
        client.tool("goto_event", {"eventId": adapt_eid})
        adapt_texels: dict[str, list[float]] = {}
        for y in range(2):
            for x in range(2):
                px = client.tool("pick_pixel", {"eventId": adapt_eid, "targetIndex": 0, "x": x, "y": y})
                fv = extract_pick_float(px)
                adapt_texels[f"{x},{y}"] = [fv[0], fv[1]]

        # Locate pre-tonemap Stage 3 (VL or last kMAIN draw) and pre-VL composite.
        stage3_eid = found.get("volumetric_lighting")
        comp_eid = found.get("sao_fog_composite")
        if stage3_eid is None:
            raise RuntimeError(f"could not locate pre-tonemap HDR event in tail: found={found}")

        client.tool("goto_event", {"eventId": stage3_eid})
        s3_pipe = client.tool("get_pipeline_state", {"eventId": stage3_eid})
        kmain_rid = s3_pipe["renderTargets"][0]["resourceId"]
        s3_export = client.tool("export_render_target", {"index": 0})
        s3_png = load_png_rgb(Path(s3_export["path"]))

        comp_png = None
        fog_cb2: dict | None = None
        scene_cb12: list[list[float]] = []
        if comp_eid is not None:
            client.tool("goto_event", {"eventId": comp_eid})
            comp_export = client.tool("export_render_target", {"index": 0})
            comp_png = load_png_rgb(Path(comp_export["path"]))
            scene_cb12 = _find_cbuffer_slots(client, comp_eid, "ps", "cb12")
            fcb = _find_cbuffer_slots(client, comp_eid, "ps", "cb2")
            if len(fcb) >= 4:
                fog_cb2 = {
                    "near_scaled": fcb[0][0],
                    "inv_range": fcb[0][1],
                    "power": fcb[0][2],
                    "max": fcb[0][3],
                    "near_rgb": fcb[1][:3],
                    "k": fcb[1][3],
                    "far_rgb": fcb[2][:3],
                    "camera_near": fcb[3][0],
                    "camera_far": fcb[3][1],
                }
        if not scene_cb12:
            scene_cb12 = _find_cbuffer_slots(client, stage3_eid, "ps", "cb12")
        camera = extract_cb12_camera(scene_cb12)

        # Project probes, average Stage 3 & Stage 4 full patches, and run pixel_history for Gates.
        probes_main: list[dict] = []
        probes_prevl: list[dict] = []
        probe_rects: dict[str, tuple[list[int], list[int]]] = {}
        lighting_gates: dict[str, dict] = {}
        sao_estimates: dict[str, dict] = {}
        seen_lighting_eids: dict[int, dict] = {}

        for spec_probe in shot_spec["probes"]:
            name = spec_probe["name"]
            world_pos = list(spec_probe["position"])
            spec_patch = int(spec_probe.get("patch_px", DEFAULT_PATCH_PX))
            scaled_patch = (
                scale_patch_px(spec_patch, ref_height, height)
                if ref_height is not None
                else spec_patch
            )
            proj_pt = project_world_point(
                camera["view_proj_unjittered"], camera["position"], world_pos, width, height
            )
            rect = patch_rect(proj_pt[0], proj_pt[1], scaled_patch, width, height) if proj_pt is not None else None
            if proj_pt is None or rect is None:
                entry = {
                    "name": name,
                    "world_position": world_pos,
                    "patch_px": spec_patch,
                    "stages": {"raw_albedo": None, "lit_pre_fog": None, "hdr_pre_tonemap": None, "output": None},
                    "unavailable": {
                        "raw_albedo": "not extracted from retail capture",
                        "lit_pre_fog": "off screen",
                        "hdr_pre_tonemap": "off screen",
                        "output": "off screen",
                    },
                }
                probes_main.append(entry)
                if comp_png is not None:
                    probes_prevl.append(entry)
                continue

            cx, cy, _ = proj_pt
            probe_rects[name] = rect

            s4_rgb, _ = patch_mean_png(*tm_png, rect, normalize=False)
            s3_rgb, s3_peak = patch_mean_png(*s3_png, rect, normalize=True)
            s3_stage = [*s3_rgb, 1.0] if s3_peak < 255 else None

            # Inspect kMAIN pixel history at projected pixel floor (matching patch_rect).
            icx, icy = math.floor(cx), math.floor(cy)
            hist = client.tool(
                "pixel_history", {"eventId": stage3_eid, "x": icx, "y": icy, "targetIndex": 0}, timeout=60.0
            )
            passed_mods = [m for m in hist.get("modifications", []) if m.get("passed")]
            opaque_mod = None
            comp_mod = None
            for mod in passed_mods:
                meid = mod["eventId"]
                if comp_eid is not None and meid < comp_eid and mod.get("depth") is not None:
                    opaque_mod = mod
                elif comp_eid is not None and meid == comp_eid:
                    comp_mod = mod

            lit_center = None
            if opaque_mod is not None:
                lit_center = opaque_mod["postMod"]["floatValue"][:3]
                le = opaque_mod["eventId"]
                if comp_mod is not None and fog_cb2 is not None and opaque_mod.get("depth") is not None:
                    sao_estimates[name] = solve_sao_factor(
                        lit_center, comp_mod["postMod"]["floatValue"][:3], opaque_mod["depth"], fog_cb2
                    )
                if le not in seen_lighting_eids:
                    client.tool("goto_event", {"eventId": le})
                    ps_cb2 = _find_cbuffer_slots(client, le, "ps", "cb2")
                    ps_cb12 = _find_cbuffer_slots(client, le, "ps", "cb12")
                    vs_cb2 = _find_cbuffer_slots(client, le, "vs", "cb2")
                    gate_info: dict = {"event_id": le}
                    if len(ps_cb2) >= 14:
                        gate_info["dir_light_dir"] = ps_cb2[0][:3]
                        gate_info["dir_light_color"] = ps_cb2[1][:3]
                        gate_info["dalc_rows"] = [ps_cb2[11][:4], ps_cb2[12][:4], ps_cb2[13][:4]]
                    if len(ps_cb12) >= 43:
                        gate_info["f_gamma"] = ps_cb12[42][0]
                    if len(vs_cb2) >= 3:
                        gate_info["world_3x3"] = [vs_cb2[i][:3] for i in range(3)]
                    if (
                        expected_dalc_faces is not None
                        and "dalc_rows" in gate_info
                        and "world_3x3" in gate_info
                    ):
                        gate_info["dalc_check"] = verify_dalc_matrix(
                            gate_info["dalc_rows"], gate_info["world_3x3"], expected_dalc_faces
                        )
                    else:
                        gate_info["dalc_check"] = {
                            "unavailable": (
                                "expected DALC faces not supplied"
                                if expected_dalc_faces is None
                                else "DALC or world matrix missing from draw"
                            )
                        }
                    seen_lighting_eids[le] = gate_info
                lighting_gates[name] = seen_lighting_eids[le]

            main_unavailable = {
                "raw_albedo": "not extracted from retail capture",
                "lit_pre_fog": "center-only in gates report (opaque pass before SAO+fog)",
            }
            if s3_stage is None:
                main_unavailable["hdr_pre_tonemap"] = HDR_CLIP_REASON
            probes_main.append(
                {
                    "name": name,
                    "world_position": world_pos,
                    "patch_px": spec_patch,
                    "patch_capture": rect,
                    "stages": {
                        "raw_albedo": None,
                        "lit_pre_fog": None,
                        "hdr_pre_tonemap": s3_stage,
                        "output": s4_rgb,
                    },
                    "unavailable": main_unavailable,
                }
            )

            if comp_png is not None and comp_eid is not None:
                c_rgb, c_peak = patch_mean_png(*comp_png, rect, normalize=True)
                c_stage = [*c_rgb, 1.0] if c_peak < 255 else None
                comp_unavailable = {
                    "raw_albedo": "not extracted from retail capture",
                    "lit_pre_fog": "center-only in gates report (opaque pass before SAO+fog)",
                }
                if c_stage is None:
                    comp_unavailable["hdr_pre_tonemap"] = HDR_CLIP_REASON
                probes_prevl.append(
                    {
                        "name": name,
                        "world_position": world_pos,
                        "patch_px": spec_patch,
                        "patch_capture": rect,
                        "stages": {
                            "raw_albedo": None,
                            "lit_pre_fog": None,
                            "hdr_pre_tonemap": c_stage,
                            "output": s4_rgb,
                        },
                        "unavailable": comp_unavailable,
                    }
                )

        pose_out = {
            "worldspace_id": shot_spec.get("worldspace_id"),
            "interior_cell_id": shot_spec.get("interior_cell_id"),
            "position": camera["position"],
            "yaw": camera["yaw"],
            "pitch": camera["pitch"],
            "hfov": camera["hfov"],
        }
        events = {
            "kmain_resource": kmain_rid,
            "sao_fog_composite": comp_eid,
            "hdr_pre_tonemap": stage3_eid,
            "adapt": adapt_eid,
            "tonemap": tm_eid,
        }
        if tm_kind == "group27_fade_tonemap":
            tonemap_closure: dict = {
                "unavailable": "group27_fade_tonemap applies post-exponent fade (not modeled)"
            }
        else:
            tonemap_closure = check_tonemap_closure(
                s3_png, tm_png, adapt_texels, tm_params, probe_rects
            )
        gates_report = {
            "capture_sha256": capture_hash,
            "build": build_id,
            "viewport": [width, height],
            "camera": {
                "position": camera["position"],
                "yaw": camera["yaw"],
                "pitch": camera["pitch"],
                "hfov": camera["hfov"],
                "vfov": camera["vfov"],
                "near": camera["near"],
                "far": camera["far"],
            },
            "events": events,
            "gate_4_f_gamma": camera["f_gamma"],
            "adapt_2x2": adapt_texels,
            "tonemap_cb2": tm_params,
            "fog_cb2": fog_cb2,
            "lighting_draws": lighting_gates,
            "inferred_sao_at_centers": sao_estimates,
            "tonemap_closure_no_bloom": tonemap_closure,
        }
        main_receipt = build_stage_receipt(
            build_id=build_id,
            capture_sha256=capture_hash,
            image_path=str(tm_export["path"]),
            viewport=[width, height],
            pose=pose_out,
            probes=probes_main,
            events=events,
        )
        prevl_receipt = (
            build_stage_receipt(
                build_id=build_id,
                capture_sha256=capture_hash,
                image_path=str(tm_export["path"]),
                viewport=[width, height],
                pose=pose_out,
                probes=probes_prevl,
                events={**events, "hdr_pre_tonemap": comp_eid},
            )
            if comp_png is not None
            else None
        )
        return main_receipt, prevl_receipt, gates_report
    finally:
        client.close()


def main() -> None:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("capture", type=Path, help="Path to retail Skyrim SE RenderDoc .rdc capture")
    parser.add_argument("shot_spec", type=Path, help="Path to V1 shot JSON with probe world positions")
    parser.add_argument("--out", type=Path, required=True, help="Output stages.json path (Stage 3 = pre-tonemap)")
    parser.add_argument("--pre-vl-out", type=Path, help="Optional output stages.json with Stage 3 = pre-VL composite")
    parser.add_argument("--gates-out", type=Path, help="Optional output JSON for Open Gates 1/2/4 and closure")
    parser.add_argument(
        "--exe-sha256",
        required=True,
        help="Pinned SkyrimSE.exe SHA-256 to record as the receipt build identity",
    )
    parser.add_argument("--renderdoc-mcp", type=Path, default=DEFAULT_RENDERDOC_MCP)
    parser.add_argument(
        "--ref-height",
        type=int,
        default=None,
        help="Optional reference viewport height (e.g. 720) to scale probe patch_px angularly",
    )
    parser.add_argument("--tail-draws", type=int, default=120, help="How many tail draws to scan backwards")
    parser.add_argument(
        "--dalc-faces",
        help="Optional JSON array of 6 [r,g,b] u8 DALC faces (F0..F5) for Gate 2 rotation check",
    )
    args = parser.parse_args()
    if args.tail_draws <= 0:
        parser.error("--tail-draws must be positive")
    if args.ref_height is not None and args.ref_height <= 0:
        parser.error("--ref-height must be positive")
    expected_dalc_faces = None
    if args.dalc_faces:
        try:
            parsed_faces = json.loads(args.dalc_faces)
        except json.JSONDecodeError as exc:
            parser.error(f"--dalc-faces is not valid JSON: {exc}")
        if not (
            isinstance(parsed_faces, list)
            and len(parsed_faces) == 6
            and all(
                isinstance(face, list)
                and len(face) == 3
                and all(
                    isinstance(ch, int) and not isinstance(ch, bool) and 0 <= ch <= 255
                    for ch in face
                )
                for face in parsed_faces
            )
        ):
            parser.error("--dalc-faces must be a JSON array of six [r, g, b] u8 triples (0..255)")
        expected_dalc_faces = parsed_faces

    spec_doc = json.loads(args.shot_spec.read_text())
    shot = spec_doc["shots"][0] if "shots" in spec_doc else spec_doc
    main_receipt, prevl_receipt, gates_report = extract_capture(
        args.capture,
        shot,
        renderdoc_mcp=args.renderdoc_mcp,
        exe_sha256=args.exe_sha256,
        ref_height=args.ref_height,
        tail_draws=args.tail_draws,
        expected_dalc_faces=expected_dalc_faces,
    )
    if args.pre_vl_out and prevl_receipt is None:
        sys.exit("error: --pre-vl-out requested, but no SAO+Fog composite draw was found in capture")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(main_receipt, indent=2) + "\n")
    if args.pre_vl_out and prevl_receipt is not None:
        args.pre_vl_out.parent.mkdir(parents=True, exist_ok=True)
        args.pre_vl_out.write_text(json.dumps(prevl_receipt, indent=2) + "\n")
    if args.gates_out:
        args.gates_out.parent.mkdir(parents=True, exist_ok=True)
        args.gates_out.write_text(json.dumps(gates_report, indent=2) + "\n")


if __name__ == "__main__":
    main()
