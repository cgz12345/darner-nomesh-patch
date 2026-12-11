# v0.7.1 stability follow-up (unreleased)

Base: `fd650bb970f16ac4f08de8f9e99a187ee6c4d6b9 (v071-view-light)`. This branch is independent of the full Vodka port. No rendering defaults, mesh algorithm, shader-cache format or user switches are changed.

## Evidence and scope

- #44 (GTX 1080, v0.7.0): device hang after roughly an hour, also reported by the frame-generation fence. The fence reports device removal; it does not establish that frame generation caused it.
- #31 (GTX 1070), #35 (GTX 1080), #36 (Radeon VII): the attached logs end with device removal. They lack a causal DRED breadcrumb; they do not establish an out-of-memory failure.
- #19 previously identified invalid barrier scopes in the debug layer. #34 is a separate title prestream assertion; the existing bounded prestream reserve remains unchanged.

## Backports

| Upstream LARP commit | Change |
|---|---|
| [f93a07e9](https://github.com/larpcity/larp/commit/f93a07e9) | Retain owned textures and depth twins until the command list is reset. |
| [9e856bac](https://github.com/larpcity/larp/commit/9e856bac) | Normalize illegal global barrier access pairs. |
| [c9aa30a6](https://github.com/larpcity/larp/commit/c9aa30a6) | Saturate subresource ranges and avoid invalid layout-vector expansions. |
| [17ee07f4](https://github.com/larpcity/larp/commit/17ee07f4) | Bound the indices used for depth-twin copies. |
| [2447376c](https://github.com/larpcity/larp/commit/2447376c) | Bracket readbacks with copy barriers, including a Legacy Barrier adaptation for common layout; retain the exact resource and reject invalid subresources. |
| [a06698e2](https://github.com/larpcity/larp/commit/a06698e2) | Find contiguous descriptor allocations crossing the ring's search cursor; preserve the existing allocator and refusal handling. |
| [9344c6e9](https://github.com/larpcity/larp/commit/9344c6e9) | Reject past-EOF DirectStorage reads before allocating scratch. |

The existing v0.7.1 branch already has frame-generation command-allocator backpressure, a heap allocation cooldown and a bounded prestream reserve; do not replace either with an overlapping upstream implementation. The existing v0.7.1 patch series already includes #43's DXC include fix.

## Verification

- Portable Rust regression harness: 63 passed (including 16 backported/adapted tests).
- Full patch series applied from upstream `f2d29fea`; changed runtime sources matched byte-for-byte.
- Windows CI includes the new backport tests and existing D3D12/WARP compatibility and mesh-emulation tests.
- Real Pascal, RDNA1 and Wave64-only hardware testing is still required. Keep FG off for one baseline run, then test each FG backend independently; collect Debug Layer and DRED from the same scene. No hardware crash is claimed resolved solely from this backport.
