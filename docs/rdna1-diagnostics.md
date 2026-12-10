# RDNA1 diagnostics follow-up (#20, #21)

The report on v0.4.0 contains three distinct symptoms. The null write at
`larp-image-b99f876b74d4a77f.dll+0x23cf683` matches the known title watchdog
trap in the 1.0.2.1 executable; it is not evidence that the DRED module
itself crashed. DRED may be absent if the watchdog ends the title before
the device reports removal.

This branch polls for removal on stalls with DRED enabled, prints the
first available evidence before further enrichment, bounds and validates
driver-provided breadcrumb reads, and captures stacks at the first stall
report rather than waiting past the title watchdog. It does not disable
the title watchdog or change Windows TDR.

Frame-generation work is not retired on the device-removal fence sentinel
or a failed fence signal, and old contexts are recreated after invalid
runtime state or a swap chain change. Incompatible HUD-less inputs are
discarded. These fixes do not prove the exact FidelityFX DLL null write
is solved.

On native Windows AMD Navi 10 (PCI 1002:731f, RX 5600 XT / 5700 XT), the
existing mode-1 write-combined heap mirror fallback is the default,
preserving readback buffers. An earlier user experiment eliminated the
ownership warnings but not the hang; this is a conservative compatibility
change, not a proven solution to the GPU timeout. It can increase copy
work; set `LARP_WCHEAP_MIRROR=0` to compare the original ownership policy.

Retest in the same save, scene and resolution:
1. Default settings, frame generation off, fresh matching pipeline cache.
2. Repeat with DRED and the debug layer (`-DebugDred`).
3. If stable, repeat with frame generation 2x; record whether toggling in
   mid-session differs from enabling before play.
4. A/B the mirror policy alone if ownership warnings persist or performance
   falls. Include device, driver, log and time to failure.

A matching hardware reproduction is still required.
