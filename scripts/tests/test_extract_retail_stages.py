import importlib.util
import math
import struct
import tempfile
import unittest
import zlib
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]


def _load(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / filename)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


EXTRACT = _load("extract_retail_stages", "extract_retail_stages.py")
COMPARE = _load("compare_stage_receipts", "compare_stage_receipts.py")


def _write_png(path: Path, width: int, height: int, pixels_rgb: list[tuple[int, int, int]], filter_type: int = 0) -> None:
    def chunk(kind: bytes, payload: bytes) -> bytes:
        crc = zlib.crc32(kind + payload) & 0xFFFFFFFF
        return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", crc)

    stride = width * 3
    raw = bytearray()
    prev = bytes(stride)
    for y in range(height):
        row = bytearray()
        for x in range(width):
            row.extend(pixels_rgb[y * width + x])
        filtered = bytearray(stride)
        if filter_type == 0:
            filtered[:] = row
        elif filter_type == 1:
            for i in range(stride):
                left = row[i - 3] if i >= 3 else 0
                filtered[i] = (row[i] - left) & 0xFF
        elif filter_type == 2:
            for i in range(stride):
                filtered[i] = (row[i] - prev[i]) & 0xFF
        elif filter_type == 3:
            for i in range(stride):
                left = row[i - 3] if i >= 3 else 0
                filtered[i] = (row[i] - ((left + prev[i]) >> 1)) & 0xFF
        elif filter_type == 4:
            for i in range(stride):
                a = row[i - 3] if i >= 3 else 0
                b = prev[i]
                c = prev[i - 3] if i >= 3 else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                filtered[i] = (row[i] - pr) & 0xFF
        raw.append(filter_type)
        raw.extend(filtered)
        prev = bytes(row)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(bytes(raw))) + chunk(b"IEND", b"")
    path.write_bytes(png)


class ExtractRetailStagesTests(unittest.TestCase):
    def test_png_decoder_handles_all_five_filters(self):
        pixels = [
            (10, 20, 30), (40, 50, 60), (70, 80, 90), (100, 110, 120),
            (15, 25, 35), (45, 55, 65), (75, 85, 95), (105, 115, 125),
            (200, 150, 100), (180, 130, 80), (160, 110, 60), (140, 90, 40),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            for ft in range(5):
                with self.subTest(filter_type=ft):
                    p = Path(tmp) / f"f{ft}.png"
                    _write_png(p, 4, 3, pixels, filter_type=ft)
                    w, h, bpp, buf = EXTRACT.load_png_rgb(p)
                    self.assertEqual((w, h, bpp), (4, 3, 3))
                    got = [(buf[i], buf[i + 1], buf[i + 2]) for i in range(0, len(buf), 3)]
                    self.assertEqual(got, pixels)

    def test_scale_patch_px_and_patch_rect_clamping(self):
        self.assertEqual(EXTRACT.scale_patch_px(15, 720, 720), 15)
        self.assertEqual(EXTRACT.scale_patch_px(15, 720, 1080), 23)
        self.assertEqual(EXTRACT.scale_patch_px(9, 720, 1080), 15)
        self.assertEqual(EXTRACT.patch_rect(100.4, 200.9, 15, 1280, 720), ([93, 193], [15, 15]))
        # Clamped to edge without shrinking
        self.assertEqual(EXTRACT.patch_rect(2.0, 718.0, 15, 1280, 720), ([0, 705], [15, 15]))
        self.assertIsNone(EXTRACT.patch_rect(-1.0, 100.0, 15, 1280, 720))

    def test_flatten_cbuffer_decodes_floats_and_uint32_bits(self):
        f_val = 21750.0
        u_val = struct.unpack("<I", struct.pack("<f", f_val))[0]
        resp = {
            "variables": [
                {
                    "name": "block",
                    "members": [
                        {"name": "m[0]", "floatValues": [1.0, 2.0, 3.0, 4.0]},
                        {"name": "m[1]", "uintValues": [u_val, 0, 0, 0]},
                    ],
                }
            ]
        }
        rows = EXTRACT.flatten_cbuffer(resp)
        self.assertEqual(rows[0], ("m[0]", [1.0, 2.0, 3.0, 4.0]))
        self.assertAlmostEqual(rows[1][1][0], 21750.0, places=4)

        split_resp = {
            "variables": [
                {"name": "near_rgb", "floatValues": [0.1, 0.2, 0.3]},
                {"name": "k", "floatValues": [0.8333]},
                {"name": "far_rgb", "floatValues": [0.4, 0.5, 0.6]},
                {"name": "pad", "uintValues": [0]},
                {"name": "unused", "floatValues": [None, 1.0, None, 2.0]},
            ]
        }
        slots = EXTRACT.flatten_cbuffer_vec4s(split_resp)
        self.assertEqual(len(slots), 3)
        self.assertEqual(slots[0], [0.1, 0.2, 0.3, 0.8333])
        self.assertEqual(slots[1], [0.4, 0.5, 0.6, 0.0])
        self.assertTrue(math.isnan(slots[2][0]))
        self.assertEqual(slots[2][1], 1.0)
        self.assertEqual(
            EXTRACT.extract_pick_float({"color": {"floatValue": [0.378, 0.378, 0.378, 0.0]}}),
            [0.378, 0.378, 0.378, 0.0],
        )

    def test_extract_cb12_camera_and_projection(self):
        # Construct exact Skyrim cb12 for pos=[21750, -44530, 136.5], yaw=90, pitch=-3, hfov=80, near=15, far=353840
        yaw = math.radians(90.0)
        pitch = math.radians(-3.0)
        fx = math.sin(yaw) * math.cos(pitch)
        fy = math.cos(yaw) * math.cos(pitch)
        fz = -math.sin(pitch)
        rx = math.cos(yaw)
        ry = -math.sin(yaw)
        rz = 0.0
        ux = ry * fz - rz * fy
        uy = rz * fx - rx * fz
        uz = rx * fy - ry * fx
        view = [
            [rx, ry, rz, 0.0],
            [ux, uy, uz, 0.0],
            [fx, fy, fz, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ]
        px = 1.0 / math.tan(math.radians(80.0) / 2.0)
        py = px * (16.0 / 9.0)
        near, far = 15.0, 353840.0
        p22 = far / (far - near)
        p23 = -far * near / (far - near)
        proj = [
            [px, 0.0, 0.0, 0.0],
            [0.0, py, 0.0, 0.0],
            [0.0, 0.0, p22, p23],
            [0.0, 0.0, 1.0, 0.0],
        ]
        vp = [[sum(proj[r][k] * view[k][c] for k in range(4)) for c in range(4)] for r in range(4)]

        slots = [[0.0, 0.0, 0.0, 0.0] for _ in range(47)]
        for i in range(4):
            slots[i] = view[i]
            slots[4 + i] = proj[i]
            slots[12 + i] = vp[i]
        slots[40] = [21750.0, -44530.0, 136.5, 0.0]
        slots[42] = [1.0, 1.0, 0.0, 0.0]

        cam = EXTRACT.extract_cb12_camera(slots)
        self.assertAlmostEqual(cam["yaw"], 90.0, places=3)
        self.assertAlmostEqual(cam["pitch"], -3.0, places=3)
        self.assertAlmostEqual(cam["hfov"], 80.0, places=3)
        self.assertAlmostEqual(cam["near"], 15.0, places=2)
        self.assertAlmostEqual(cam["far"], 353840.0, places=0)
        self.assertAlmostEqual(cam["f_gamma"], 1.0, places=6)

        # A point straight along the camera forward ray projects to the exact image center.
        center_world = [21750.0 + fx * 1000.0, -44530.0 + fy * 1000.0, 136.5 + fz * 1000.0]
        pt = EXTRACT.project_world_point(cam["view_proj_unjittered"], cam["position"], center_world, 1920, 1080)
        assert pt is not None
        self.assertAlmostEqual(pt[0], 960.0, places=2)
        self.assertAlmostEqual(pt[1], 540.0, places=2)

    def test_verify_dalc_matrix_matches_rotated_world_mesh(self):
        # SkyrimClear DAY DALC in file order F0..F5
        faces = [
            [108, 146, 164], [94, 134, 142],
            [101, 145, 154], [100, 135, 155],
            [77, 129, 136],  [191, 214, 221],
        ]
        # Actual rotated world matrix & ps.cb2[11..13] from live retail Sleeping Giant Inn draw
        world = [[-0.6691306, 0.7431448, 0.0], [-0.7431448, -0.6691306, 0.0], [0.0, 0.0, 1.0]]
        dalc = [
            [0.019825, -0.019088, 0.223529, 0.438562],
            [0.030316, -0.004366, 0.166667, 0.590196],
            [0.027407, -0.033369, 0.166667, 0.635294],
        ]
        result = EXTRACT.verify_dalc_matrix(dalc, world, faces)
        self.assertLess(result["max_mean_error"], 1e-5)
        self.assertLess(result["max_slope_error"], 1e-5)

    def test_tonemap_closure_and_sao_solver(self):
        cb2 = {
            "reinhard_w2": 1.0 / (1.1 ** 2),
            "curve_selector": 0.0,
            "saturation": 1.5,
            "contrast": 1.4,
            "brightness": 1.135,
            "tint_rgb": [0.894118, 0.839216, 0.772549],
            "tint_amount": 0.42,
            "output_exponent": 1.0,
        }
        out = EXTRACT.retail_tonemap_pixel([0.3934, 0.4295, 0.4107], 0.380, cb2)
        self.assertAlmostEqual(out[0], 106.3, delta=2.0)
        self.assertAlmostEqual(out[1], 114.6, delta=2.0)
        self.assertAlmostEqual(out[2], 103.8, delta=2.0)

        # cb12[42].x is applied directly as the output exponent (not its reciprocal).
        neutral = {
            "reinhard_w2": 1.0,
            "curve_selector": 0.0,
            "saturation": 1.0,
            "contrast": 1.0,
            "brightness": 1.0,
            "tint_rgb": [1.0, 1.0, 1.0],
            "tint_amount": 0.0,
            "output_exponent": 2.0,
        }
        # Reinhard with W2=1 maps L=0.5 -> 0.5; pow(0.5, 2.0) * 255 = 63.75 (not ~180).
        gamma2 = EXTRACT.retail_tonemap_pixel([0.5, 0.5, 0.5], 0.5, neutral)
        self.assertAlmostEqual(gamma2[0], 63.75, delta=0.1)

        # Filmic curve branch (cb2[2].z > 0.5).
        filmic = {**neutral, "curve_selector": 1.0, "output_exponent": 1.0}
        x = 0.5 - 0.004
        expected_q = ((x * (6.2 * x + 0.5)) / (x * (6.2 * x + 1.7) + 0.06)) ** 2.2
        filmic_out = EXTRACT.retail_tonemap_pixel([0.5, 0.5, 0.5], 0.5, filmic)
        self.assertAlmostEqual(filmic_out[0], expected_q * 255.0, delta=0.1)

        # Closure interpolates both P.x and P.y and marks clipped HDR patches unavailable.
        hdr_buf = bytearray([128, 128, 128, 128, 128, 128, 255, 128, 128, 128, 128, 128])
        adapt = {"0,0": [0.4, 0.8], "1,0": [0.4, 0.8], "0,1": [0.4, 0.8], "1,1": [0.4, 0.8]}
        unit_cb2 = {**neutral, "output_exponent": 1.0}
        expected_px = EXTRACT.retail_tonemap_pixel([128 / 255.0] * 3, 0.4, unit_cb2, adapted_y=0.8)
        tm_byte = round(expected_px[0])
        tm_buf = bytearray([tm_byte] * 12)
        closure = EXTRACT.check_tonemap_closure(
            (2, 2, 3, hdr_buf),
            (2, 2, 3, tm_buf),
            adapt,
            unit_cb2,
            {"clean": ([0, 0], [2, 1]), "clipped": ([0, 1], [2, 1])},
        )
        self.assertLess(max(abs(v) for v in closure["clean"]["residual_bytes"]), 0.6)
        self.assertIn("unavailable", closure["clipped"])

        # Default patch size matches V1 spec (5).
        self.assertEqual(EXTRACT.DEFAULT_PATCH_PX, 5)

        fog_cb2 = {
            "near_scaled": 0.0,
            "inv_range": 1.25e-5,
            "power": 0.4,
            "max": 0.85,
            "near_rgb": [35 / 255.0, 98 / 255.0, 124 / 255.0],
            "far_rgb": [116 / 255.0, 168 / 255.0, 203 / 255.0],
            "k": 1.0 / 1.2,
            "camera_near": 15.0,
            "camera_far": 353840.0,
        }
        # Synthesize a pixel with known A = 0.90 and verify exact recovery, plus None for zero channel.
        pre = [0.4, 0.0, 0.38]
        dep = 0.990
        remapped = 1.01 * dep - 0.01
        z = (15.0 * 353840.0) / (353840.0 - remapped * (353840.0 - 15.0))
        fc = min((z * 1.25e-5) ** 0.4, 0.85)
        post = [
            fog_cb2["k"] * ((1.0 - fc) * 0.90 * pre[c] + fc * (fog_cb2["near_rgb"][c] + fc * (fog_cb2["far_rgb"][c] - fog_cb2["near_rgb"][c])))
            for c in range(3)
        ]
        solved = EXTRACT.solve_sao_factor(pre, post, dep, fog_cb2)
        self.assertAlmostEqual(solved["sao_rgb"][0], 0.90, places=5)
        self.assertIsNone(solved["sao_rgb"][1])
        self.assertAlmostEqual(solved["sao_rgb"][2], 0.90, places=5)

    def test_built_receipt_is_accepted_by_compare_stage_receipts(self):
        pose = {
            "worldspace_id": 60,
            "interior_cell_id": None,
            "position": [21750.0, -44530.0, 136.49998474121094],
            "yaw": 90.0,
            "pitch": -3.0,
            "hfov": 80.0,
        }
        probe = {
            "name": "sunlit-thatch",
            "world_position": [23089.6, -44485.0, 301.2],
            "patch_px": 15,
            "stages": {
                "raw_albedo": None,
                "lit_pre_fog": None,
                "hdr_pre_tonemap": [0.3406, 0.3764, 0.3426, 1.0],
                "output": [102.0, 111.0, 96.0],
            },
            "unavailable": {"raw_albedo": "not extracted", "lit_pre_fog": "not extracted"},
        }
        retail = EXTRACT.build_stage_receipt(
            build_id="retail-sha",
            capture_sha256="cap-sha",
            image_path="/tmp/rt.png",
            viewport=[1920, 1080],
            pose=pose,
            probes=[probe],
            events={"tonemap": 17875},
        )
        mudcrab = {
            "schema": 1,
            "side": "mudcrab",
            "visual_profile": "skyrim",
            "build": "mc-sha",
            "pose": {**pose, "position": [21750.0, -44530.0, 136.5]},
            "probes": [{
                **probe,
                "world_position": [23089.599609375, -44485.0, 301.20001220703125],
                "stages": {
                    "raw_albedo": None,
                    "lit_pre_fog": None,
                    "hdr_pre_tonemap": [0.3457, 0.3821, 0.3476, 1.0],
                    "output": [102.6, 111.5, 96.0],
                },
            }],
        }
        failures, skipped, passed = COMPARE.compare(
            retail, mudcrab, COMPARE.STAGE3_RELATIVE, COMPARE.STAGE4_BYTES, COMPARE.STAGE3_ABSOLUTE
        )
        self.assertEqual(failures, [])
        self.assertEqual(skipped, [])
        self.assertEqual(passed, ["sunlit-thatch hdr_pre_tonemap", "sunlit-thatch output"])


if __name__ == "__main__":
    unittest.main()
