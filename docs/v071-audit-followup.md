# 0.7.1 original LARP audit follow-up

Maintained separately from the Vodka materialized branch; no release or main merge.

- Recovered the interrupted follow-up changes: optional compact mesh pipelines fail back to baseline; pool allocation attempts fewer slots (64/32/16/8) before reducing per-draw capacity.
- Three consecutive distinct-frame XeSS dispatch failures use the existing reset/fallback route; duplicate dispatches in the same frame do not count twice.
- Unsupported mono convolution block sizes and explicit reverb opt-out use a gain-ramped dry path. Invalid impulse responses and unsupported channel layouts are not falsely treated as supported.
- LARP_ADAPTER selects a matching adapter name or zero-based high-performance enumeration index. Explicit selection failure is reported instead of silently switching GPUs.
- Tests: 63 portable CPU checks and 4 standalone XeSS policy tests passed. The prior interrupted workspace also passed GPU/HLE Rust target checks for the six recovered files. The native Windows package still needs its own build and actual GPU verification.

Do not treat a smaller ring as a proof of correctness for indirect draws exceeding group capacity. Track their overflow and implement a validated geometry-preserving split before declaring that problem resolved. Do not impose a new hard queue watermark without proving the underlying cause of device removal.
