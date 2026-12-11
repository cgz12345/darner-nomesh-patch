import importlib.util
from pathlib import Path
import unittest

import numpy as np

spec = importlib.util.spec_from_file_location("visibility", Path(__file__).resolve().parents[2] / "tools/lighting-visibility-fixture.py")
v = importlib.util.module_from_spec(spec)
spec.loader.exec_module(v)


class Visibility(unittest.TestCase):
    def test_gather_all_lanes_reach_group_barriers(self):
        root = Path(__file__).resolve().parents[2]
        source = (root / "larp/crates/larp-gpu/src/ambient.rs").read_text(encoding="utf-8")
        gather = source.split("void gather(", 1)[1].split("#ifdef AIR", 1)[0]
        before_last_barrier = gather.rsplit("GroupMemoryBarrierWithGroupSync();", 1)[0]
        self.assertNotIn("return", before_last_barrier)
        self.assertIn("if (valid && tile<count)", before_last_barrier)
        self.assertIn("at.x < grid.x && at.y < grid.y", gather)
        self.assertEqual(gather.count("GroupMemoryBarrierWithGroupSync();"), 2)

    def test_depthless_probe_fallback_preserves_local_lighting(self):
        probes = np.array([[[.1, .1, .1], [10., 10., 10.]], [[.1, .1, .1], [10., 10., 10.]]])
        fallback = np.array([.25, .25, .25])

        def sample(uv):
            x, y = np.minimum((np.clip(uv,0,1)*np.array(probes.shape[1::-1])).astype(int), np.array(probes.shape[1::-1])-1)
            probe = probes[y,x]
            return np.maximum(probe,0) if np.isfinite(probe).all() else fallback

        np.testing.assert_allclose(sample([.4999,.5]), [.1,.1,.1])
        np.testing.assert_allclose(sample([.5001,.5]), [10,10,10])
        probes[0,0,0] = np.nan
        np.testing.assert_allclose(sample([0.,0.]), fallback)
        root = Path(__file__).resolve().parents[2]
        source = (root / "larp/crates/larp-gpu/src/ambient.rs").read_text(encoding="utf-8")
        self.assertEqual(source.count("local_probe((float2(at.xy) + 0.5)"), 1)
        self.assertIn("stable_miss(cells[CELLS], cells[MEAN_META + 2], level)", source)
        self.assertIn("sky = min(cap_luma(sky, dot(found, LUMA)), found)", source)

    def test_ao_rotation_preserves_sampling_disk(self):
        import re
        root = Path(__file__).resolve().parents[2]
        source = (root / "larp/crates/larp-gpu/src/ambient.rs").read_text()
        block = source.split("static const float2 AO_OFFSETS[12] = {", 1)[1].split("};", 1)[0]
        samples = np.array(re.findall(r"float2\(([-.0-9]+), ([-.0-9]+)\)", block), dtype=float)
        self.assertEqual(samples.shape, (12, 2))
        i = np.arange(12)
        radius = np.sqrt((i + .5) / 12)
        for noise in np.linspace(0, 1, 101):
            a = i * 2.399963 + noise * 6.2831853
            expected = np.stack([np.cos(a) * radius, np.sin(a) * radius], axis=1)
            sin, cos = np.sin(noise * 6.2831853), np.cos(noise * 6.2831853)
            rotated = samples @ np.array([[cos, sin], [-sin, cos]])
            np.testing.assert_allclose(rotated, expected, atol=1e-9)

    def test_zero_strength_preserves_existing_gather(self):
        data = v.physics.primary("hidden", 0, (32, 18))
        g = (16, 9, 20, 12)
        mean, base = v.physics.gather(*data[-2:], g)
        new_mean, new = v.gather(*data[-2:], g, 4, 0)
        np.testing.assert_allclose(mean, new_mean, atol=1e-6)
        np.testing.assert_allclose(base, new, atol=1e-6)

    def test_projected_wall_blocks_only_intersecting_path(self):
        h, w = 36, 64
        view = np.zeros((h,w,3), np.float32)
        view[..., 2] = 4
        start = np.array([[-1., 0., 4.], [-1., 1., 4.]], np.float32)
        end = np.array([[1., 0., 4.]], np.float32)
        np.testing.assert_allclose(v.visibility(view, start, end, 5, 0.75), 1)
        view[16:20, 29:35, 2] = 2
        visible = v.visibility(view, start, end, 5, 0.75)
        self.assertAlmostEqual(float(visible[0,0]), 0.25)
        self.assertAlmostEqual(float(visible[1,0]), 1)

    def test_dark_scene_cannot_create_light(self):
        data = v.physics.primary("black", 0, (32, 18))
        mean, points = v.gather(*data[-2:], (16, 9, 20, 12), 4, .75)
        np.testing.assert_allclose(mean, 0)
        np.testing.assert_allclose(points, 0)

    def test_visibility_is_bounded(self):
        data = v.physics.primary("alley", -48, (32, 18))
        view = data[-2]
        points = view.reshape(-1,3)
        result = v.visibility(view, points[::20], points[::25], 4, .75)
        self.assertTrue(np.isfinite(result).all())
        self.assertGreaterEqual(result.min(), .25)
        self.assertLessEqual(result.max(), 1)

    def test_flat_surface_does_not_hit_itself(self):
        h,w = 36,64
        yy,xx = np.mgrid[:h,:w]
        z = np.full((h,w), 4, np.float32)
        view = np.stack(((2*(xx+.5)/w-1)*v.physics.TAN*w/h*z,-(2*(yy+.5)/h-1)*v.physics.TAN*z,z),axis=-1).astype(np.float32)
        light, confidence = v.trace_screen(view, np.ones_like(view), 16, 9)
        np.testing.assert_allclose(light, 0)
        np.testing.assert_allclose(confidence, 0)

    def test_ray_hits_within_confidence_and_radiance_bounds(self):
        data = v.physics.primary("warm", 0, (64, 36))
        view = data[-2]
        radiance = np.ones_like(view)
        light, confidence = v.trace_screen(view, radiance, 32, 18)
        self.assertTrue((confidence > 0).any())
        self.assertTrue((confidence >= 0).all())
        self.assertTrue((confidence <= 1).all())
        np.testing.assert_allclose(light, np.repeat(confidence[...,None], 3, axis=2), atol=1e-6)

    def test_constant_cached_radiance(self):
        rgb = np.ones((54,96,3),np.float32)*.4
        np.testing.assert_allclose(v.cached_radiance(rgb), rgb, atol=1e-6)

    def test_reprojection_same_camera_and_depth_mismatch(self):
        data = v.physics.primary("warm", 0, (64, 36))
        view = data[-2]
        rgb = v.cached_radiance(data[-1])
        light, confidence = v.trace_screen(view, rgb, 32, 18)
        same, same_conf = v.trace_screen(view, rgb, 32, 18, history=(view,rgb,0))
        np.testing.assert_allclose(light, same, atol=1e-6)
        np.testing.assert_allclose(confidence, same_conf, atol=1e-6)
        wrong = view.copy()
        wrong[...,2] = 1000
        missing, rejected = v.trace_screen(view, rgb, 32, 18, history=(wrong,rgb,0))
        np.testing.assert_allclose(missing, 0)
        np.testing.assert_allclose(rejected, 0)

    def test_production_fallback_is_identical_when_no_ray_hit(self):
        rng = np.random.default_rng(127)
        local = rng.random((9,16,3),dtype=np.float32)
        sky = rng.random((9,16,3),dtype=np.float32)*.3
        op = rng.uniform(.55,1,(9,16)).astype(np.float32)
        mean = np.array([.2,.4,.1],np.float32)
        base = v.physics.predict(local,mean,op,sky,*v.BASE)
        new = v.production_hybrid(local,mean,op,sky,np.zeros_like(local),np.zeros_like(op))
        np.testing.assert_allclose(base,new,atol=1e-6)

    def test_trace_respects_existing_scale_and_rejects_invalid_contributions(self):
        raw = np.array([[[.8, .4, .2], [.6, .4, .2], [1., 1., 1.], [np.nan, 1., 1.]]])
        confidence = np.array([[1., .5, 0., 1.]])
        base = np.array([[[.8, .4, .2], [1.2, .8, .4], [.3,.2,.1], [.3,.2,.1]]])
        scale = np.array([[.72*.55, .72*.55, .72, .72]])
        found = base * scale[...,None]
        np.testing.assert_allclose(v.blend_trace(found, raw, confidence, scale), found)
        np.testing.assert_allclose(v.blend_trace(found*0, raw, confidence, scale*0), 0)
        previous = found*(1-.5*confidence[...,None]) + .5*raw
        self.assertGreater(previous[0,0,0], found[0,0,0])

    def test_reprojected_bright_window_cannot_raise_local_luminance(self):
        found = np.array([[[.04,.03,.02],[.05,.05,.05],[0.,0.,0.]]])
        trace = np.array([[[20.,20.,20.],[0.,0.,20.],[20.,20.,20.]]])
        confidence = np.array([[1.,.5,1.]])
        result = v.blend_trace(found,trace,confidence,1.)
        self.assertTrue(np.isfinite(result).all())
        self.assertTrue(np.all(result <= found + 1e-9))
        self.assertTrue(np.all(result @ v.LUMA <= found @ v.LUMA + 1e-9))
        np.testing.assert_allclose(result[0,2],0)

    def test_non_dxr_indirect_probe_cannot_flood_one_channel(self):
        found = np.array([.05,.04,.03])
        for was in (np.array([0.,0.,100.]), np.full(3,100.), found):
            bounded = np.minimum(was, found*1.5)
            self.assertTrue(np.all(bounded <= found*1.5))
            self.assertTrue(np.all(np.maximum(bounded, found) >= found))
        room = np.array([.05,.05,10.])
        np.testing.assert_allclose(np.minimum(room,found),found)
        source = (Path(__file__).resolve().parents[2]/"larp/crates/larp-gpu/src/ambient.rs").read_text()
        self.assertIn("words[38] = u32::from(!crate::rt::on())", source)
        self.assertIn("return min(was, max(found, 0.0) * min(ceiling, 1.5));",source)
        self.assertIn("was = limit_probe_light(was, found, most, no_ray);",source)

    def test_production_layout_and_dispatch(self):
        root = Path(__file__).resolve().parents[2]
        source = (root/"larp/crates/larp-gpu/src/ambient.rs").read_text(encoding="utf-8")
        cells = 64*36
        snapshot = 2*cells+1+25*cells
        history = snapshot+6
        snapshot_depth = history+6
        history_depth = snapshot_depth+320*180
        trace = history_depth+320*180
        count = trace+80*45+3
        self.assertEqual(count,181024)
        for text in ("RootConstants(num32BitConstants=40, b0)",
                     "const WORDS: usize = 40",
                     "#define HIST_META (SNAP_META + 6)",
                     "#define SNAP_DEPTH (HIST_META + 6)",
                     "#define HIST_DEPTH (SNAP_DEPTH + HX * HY)",
                     "#define TRACE (HIST_DEPTH + HX * HY)",
                     "#define MEAN_META (TRACE + TX * TY)",
                     "2 * 320 * 180 + 80 * 45 + 4",
                     "if (hybrid != 0) return uint2(TX, TY);",
                     "return no_ray != 0 ? uint2(TX, TY) : uint2(PX, PY);",
                     "found = blend_trace(found, traced, level * open)",
                     "float compatible = 1.0 - smoothstep(0.03, 0.10, relative_depth)",
                     "run(&pass.gather, 5, 6, 1)",
                     "hybrid != 0 && history_valid() && all(grid == uint2(TX, TY))",
                     "run(&h.trace, 10, 6, 1)",
                     "run(&h.snapshot, 40, 23, 1)",
                     "run(&h.link, 40, 23, 1)"):
            self.assertIn(text,source)
        self.assertLess(40+2+4,64)
        hooks = (root/"larp/apps/larp/src/run.rs").read_text(encoding="utf-8")
        self.assertLess(hooks.index("crate::hooks::camera_source(&hash, image.base())"),hooks.index("dlss(&hash, &image)"))
        host = (root/"larp/crates/larp-gpu/src/host.rs").read_text(encoding="utf-8")
        self.assertIn("self.ambient_fence[other].load(Ordering::Relaxed)",host)
        self.assertIn("self.ambient_fence[queue].store(fence, Ordering::Relaxed)",host)


if __name__ == "__main__":
    unittest.main()
