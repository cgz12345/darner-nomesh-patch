# v0.7.0 release preparation

The repository name, main branch, stable/preview releases and existing tags remain unchanged during preparation.

The candidate branch `v070-release-prep` derives from the green `vodka-perf` commit `2457bdc57d0ef43aad55dd5f0029e516dfa6ec56`, which contains all changes of the v0.6.3 development head `62d6abae1865e1ec42ac605dea312ab18fc824e0`. The initial preparation branch changes release notes, notices and packaging only. The independent v070-low-fps follow-up additionally changes the shared frame-generation cadence policy in response to reports of sub-10 FPS native gameplay.

## Gates before publication

- [ ] Confirm owner approval and compare native FPS, p99 frame time/1% low, visual output, load times, and extended-session stability on the exact candidate build.
- [ ] Compare 0.6.1 and the low-FPS candidate with FG off, then each available FG backend at stable 5–15 native FPS. Check generated/presented/skipped counters, frame spacing, camera cuts, HUD, crash logs, and motion artifacts; include 500 ms and longer stalls and resolution changes. Do not infer hardware FG quality from cadence eligibility.
- [ ] Test issue #11 on a 6 GiB adapter with automatic and explicitly requested stream budgets; verify pause menu, map, phone, mission overlays, and the first mission without allocating beyond physical capacity. Test #16/#17/#18 skin highlights, reflection noise, mirrors, window exposure with native/TAA and FG off, comparing v0.4.0, v0.6.1 and candidate.
- [ ] Confirm no additional v0.6.3 fixes have landed since the baseline; integrate and re-run gates if needed.
- [ ] Confirm the candidate head is unchanged, no v0.7.0 tag/release exists, and main can fast-forward without discarding concurrent changes.
- [ ] Require successful push runs of `d3d12-barrier-scope.yml`, `nomesh-benchmark.yml` and `build-test.yml` for the exact candidate SHA.
- [ ] Download only the exact candidate build's `larp-nomesh-v0.7.0-candidate` artifact. Verify the two ZIP files, embedded build revision, source archive commit comment, and SHA-256 manifest:

      python tools/verify-v070-package.py --directory <artifact-folder> --commit <approved-sha>

- [ ] After explicit owner approval, fast-forward main, create the v0.7.0 tag on the approved commit and publish the Windows ZIP, source ZIP and SHA256SUMS.txt with the release notes. Retain v0.6.0 as stable if publishing a preview; do not automatically promote stability. Verify assets and links.
- [ ] Do not close issues solely on synthetic test results.

The preparation branch runs only read-only CI/build jobs; it does not contain an automatic release or main-update workflow. A later publication must use the exact tested binary and source, not rebuild from a moving branch. If the owner chooses a project rename, do that separately after validating redirects and package links.
