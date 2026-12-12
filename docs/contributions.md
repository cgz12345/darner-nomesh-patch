# Code contribution provenance

This record preserves selected source patch material supplied or authored by community contributors whose work was incorporated into the project. It corrects historical attribution without rewriting the published Git history. The excerpts are historical reference material, **not patches to apply to the current source tree**. See [source license](../larp/LICENSE) and [third-party notices](../THIRD-PARTY-NOTICES.md).

## [itszzshotz](https://github.com/itszzshotz) — direct contributions

- [Issue #25](https://github.com/cgz12345/larp-nomesh-patch/issues/25): Pascal compatibility and optimization patch sets.
- Integrations: [control-flow/PHI optimization](https://github.com/cgz12345/larp-nomesh-patch/commit/5c169246815ce2558c654fa1739e921113cfeb18), [fast mesh translation cache](https://github.com/cgz12345/larp-nomesh-patch/commit/ef7ec81d09ca4fea839d857a7c02a1c29af4c73b); [integration audit](contributor-gtx-audit.md).
- [Pull request #43](https://github.com/cgz12345/larp-nomesh-patch/pull/43): FidelityFX frame-interpolation build include path, merged into main at [cfc7055](https://github.com/cgz12345/larp-nomesh-patch/commit/cfc70552099cfe51a5b50497cdfe246e5cfbe093). The original PR was submitted by itszzshotz; earlier integration commits were recorded under the maintainer's account.

Original patch from PR #43, `larp/crates/larp-gpu/build.rs`:

```diff
@@ -316,6 +316,8 @@ fn compile(
     let run = command
         .arg("-I")
         .arg(fsr3.join("include/gpu"))
+        .arg("-I")
+        .arg(fsr3.join("../../api/internal/gpu"))
         .arg("-Fo")
         .arg(to)
         .arg(fsr3.join(format!(
```

## [cicicitroen](https://github.com/cicicitroen) — external source contribution

The GPL-3.0 Pascal project [pascal-gtx10](https://github.com/cicicitroen/pascal-gtx10) provided the clean non-DXR ray-query miss approach adapted into NoMesh, including replacement compatibility handling. Original source: [1aa406e](https://github.com/cicicitroen/pascal-gtx10/commit/1aa406e6c59537a58e9a02d97c6b8f1d7f906f53), authored by cicicitroen. These excerpts preserve the author's original implementation for provenance; NoMesh's current implementation has been adapted and is not necessarily identical.

Original ray-query lowering patch, `larp/crates/larp-shader/src/emit/rayquery.rs`:

```diff
@@ -71,6 +71,9 @@ impl<'a> Lower<'a> {
     /// A synthetic instruction of [`sites`].
     pub(super) fn synthetic(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic) -> Result<(), Why> {
         let site = sites::site(s.site).ok_or("a ray-query site not in the table")?;
+        if sites::missed() && s.kind != Kind::Init {
+            return self.synthetic_missed(inst, b, i, s, site);
+        }
         match s.kind {
             Kind::Init => {
                 let zero = self.s.m.i32(0);
@@ -96,6 +99,63 @@ impl<'a> Lower<'a> {
         }
     }
 
+    /// [`Lower::synthetic`] with `LARP_RT_MISS=1` ([`sites::missed`]): every query misses.
+    /// No structure is bound and no ray query is emitted (so the program needs no
+    /// ray-tracing tier and the host does not drop it); the outputs are a miss's, as the
+    /// query gives them where it did not trace, and the proceed flag is 0, so the loop
+    /// around a candidate body leaves at once and its body never runs.
+    fn synthetic_missed(&mut self, inst: &Inst, b: usize, i: usize, s: Synthetic, site: &sites::Site) -> Result<(), Why> {
+        let zero = self.s.m.i32(0);
+        let (mut regs, mut vals) = (Vec::new(), Vec::new());
+        let guard = match s.kind {
+            Kind::Init | Kind::Trace | Kind::Commit => return Ok(()),
+            Kind::Proceed => {
+                self.write_placed(inst, s.proceed(), zero, None);
+                return Ok(());
+            }
+            Kind::Query | Kind::Committed => {
+                let guard = self.guard(b, i)?;
+                for &(reg, meaning) in site.outputs {
+                    let v = match meaning {
+                        Meaning::Hit | Meaning::Instance | Meaning::Zero => zero,
+                        // The register's value at E.
+                        Meaning::CommittedTOrEntry | Meaning::HitKind | Meaning::BaryI | Meaning::BaryJ => {
+                            let v = inst.read(Reg::V(reg)).ok_or("an unread output register")?;
+                            self.i32_of(v)?
+                        }
+                        Meaning::T => return Err("an output a missed query cannot give"),
+                    };
+                    regs.push(Reg::V(reg));
+                    vals.push(v);
+                }
+                if s.kind == Kind::Committed {
+                    for reg in s.committed_fields() {
+                        regs.push(reg);
+                        vals.push(zero);
+                    }
+                }
+                guard
+            }
+            Kind::Candidate => {
+                let body = site.body.as_ref().ok_or("a candidate at a site without a body")?;
+                let guard = self.guard(b, i)?;
+                for &(reg, _) in body.candidates {
+                    regs.push(Reg::V(reg));
+                    vals.push(zero);
+                }
+                for reg in s.candidate_fields() {
+                    regs.push(reg);
+                    vals.push(zero);
+                }
+                guard
+            }
+        };
+        for (reg, v) in regs.into_iter().zip(vals) {
+            self.write_placed(inst, reg, v, guard);
+        }
+        Ok(())
+    }
+
     /// The value of output `reg` with this meaning after the query: `hit` and the committed
     /// t (when the site gives it), the register's value at E read from `inst`.
     fn output(&mut self, inst: &Inst, reg: u8, meaning: Meaning, hit: V, t: Option<V>) -> Result<V, Why> {
```

Original replacement guard patch, `larp/crates/larp-gpu/src/shader_replace.rs`:

```diff
@@ -918,6 +918,13 @@ pub fn apply(hash: &str, stage: &str, host: &mut HostShader) -> Option<&'static
     } else {
         o3_variant?
     };
+    // `LARP_RT_MISS=1` (cards below ray-tracing tier 1.1): a replacement that
+    // traces structures would be refused by the host and its dispatches
+    // dropped; the translation, whose queries all miss, is used instead.
+    if larp_shader::emit::sites::missed() && (!file.views.is_empty() || file.heap) {
+        tracing::info!(hash, stage, "shader replacement passed over: it traces structures, LARP_RT_MISS=1 (the translation's queries miss)");
+        return None;
+    }
     let with = match with_views(host, &file.views) {
         Ok(with) => with,
         Err(why) => {
```

Thank you to both contributors and to the community members who provided physical-GPU tests, crash reports and performance measurements.

The co-author trailers on the archival commit acknowledge the original patch material reproduced here, not review, testing, or endorsement of this documentation or any subsequent NoMesh changes.
