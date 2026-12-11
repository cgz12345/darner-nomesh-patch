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
        gather = source.split("void gather(", 1)[1].split("#endif", 1)[0]
        before_last_barrier = gather.rsplit("GroupMemoryBarrierWithGroupSync();", 1)[0]
        self.assertNotIn("return", before_last_barrier)
        self.assertIn("if (valid)", before_last_barrier)
        self.assertIn("at.x < grid.x && at.y < grid.y", gather)
        self.assertEqual(gather.count("GroupMemoryBarrierWithGroupSync();"), 2)

    def test_depthless_probe_fallback_is_continuous_and_finite(self):
        probes = np.array([[[1., .5, 0.], [0., .5, 1.]], [[1., .5, 0.], [0., .5, 1.]]])
        fallback = np.array([.25, .25, .25])

        def sample(uv):
            p = np.asarray(uv) * np.array(probes.shape[1::-1]) - .5
            lo = np.floor(p).astype(int)
            f = p - lo
            value = np.zeros(3)
            for dx, dy in ((0, 0), (1, 0), (0, 1), (1, 1)):
                x, y = np.clip(lo + [dx, dy], 0, np.array(probes.shape[1::-1]) - 1)
                probe = probes[y, x]
                if not np.isfinite(probe).all():
                    probe = fallback
                weight = (f[0] if dx else 1-f[0]) * (f[1] if dy else 1-f[1])
                value += np.maximum(probe, 0) * weight
            return value

        np.testing.assert_allclose(sample([0., .5]), probes[0, 0])
        np.testing.assert_allclose(sample([1., .5]), probes[0, 1])
        np.testing.assert_allclose(sample([.5, .5]), [.5, .5, .5])
        self.assertLess(np.max(np.abs(sample([.4999, .5]) - sample([.5001, .5]))), .001)
        probes[0, 0, 0] = np.nan
        np.testing.assert_allclose(sample([0., 0.]), fallback)
        self.assertTrue(np.isfinite(sample([.5, .5])).all())
        root = Path(__file__).resolve().parents[2]
        source = (root / "larp/crates/larp-gpu/src/ambient.rs").read_text(encoding="utf-8")
        self.assertEqual(source.count("smooth_probe((float2(at.xy) + 0.5)"), 2)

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

    def test_production_layout_and_dispatch(self):
        root = Path(__file__).resolve().parents[2]
        source = (root/"larp/crates/larp-gpu/src/ambient.rs").read_text(encoding="utf-8")
        cells = 64*36
        snapshot = 2*cells+1+25*cells
        history = snapshot+6
        snapshot_depth = history+6
        history_depth = snapshot_depth+320*180
        trace = history_depth+320*180
        count = trace+80*45+2
        self.assertEqual(count,181023)
        for text in ("RootConstants(num32BitConstants=40, b0)",
                     "const WORDS: usize = 40",
                     "#define HIST_META (SNAP_META + 6)",
                     "#define SNAP_DEPTH (HIST_META + 6)",
                     "#define HIST_DEPTH (SNAP_DEPTH + HX * HY)",
                     "#define TRACE (HIST_DEPTH + HX * HY)",
                     "#define MEAN_META (TRACE + TX * TY)",
                     "2 * 320 * 180 + 80 * 45 + 2",
                     "hybrid != 0 && history_valid() ? uint2(TX, TY) : uint2(PX, PY)",
                     "found = blend_trace(found, traced, level * open)",
                     "float compatible = 1.0 - smoothstep(0.03, 0.10, relative_depth)",
                     "run(&pass.gather, 10, 12, 1)",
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
