# D-02 DMA fixes report

## Scope and files

Changed four code files, within the five-file limit. No commit was created.

- `kernel/src/arch/aarch64/cpu.rs` — added range-based PoC invalidate and clean-invalidate operations. All cache operations use `CTR_EL0.DminLine`; invalidate and clean-invalidate finish with `dsb sy`.
- `kernel/src/drivers/apple/dart.rs` — fixed T7000/T7001 DART parameters (4 KiB pages, no bypass), resolved PCIe requester IDs through `iommu-map`, retained and logged the legacy fallback, and added a built-DTB ktest.
- `kernel/src/drivers/apple/sio.rs` — clean-invalidates descriptor cache-line spans and maintains RX endpoint buffers before DMA and after completion.
- `kernel/src/drivers/apple/mca.rs` — selects an enabled MCA, discovers TX through `dma-names`, snapshots SIO error counts, marks preparation only after successful setup, starts BCLK before enabling requested amps, avoids waiting for sticky v1 `RESET_TX`, and keeps the DMA ring owned until endpoint stop and completion drain finish.

## Findings from REPORT-DEEP.md §1.3

- **Fixed — T7000/T7001 DART parameter reads.** The `apple,s5l8960x-dart` path no longer reads M1 `PARAMS1/PARAMS2`; it reports shift 12 and bypass disabled. The t8020 path remains unchanged.
- **Fixed — PCIe DART discovery.** The new requester-ID resolver parses `iommu-map`, returns the DART node and five stream cells, and the initialization path uses it before the logged legacy fallback.
- **Fixed — missing cache operations.** Added `dcache_invalidate_poc` and `dcache_clean_invalidate_poc`; `dcache_clean_poc` already used the shared `dcache_line_size()` helper.
- **Fixed — SIO descriptor cache-line sharing and RX coherency.** Descriptor maintenance spans whole cache lines; RX endpoints `0x29`/`0x2f` are clean-invalidated before submission and invalidated upon completion.
- **Not fixed — DART translation-table programming and fault/configuration registers.** The brief requests the DART parameters and DT resolution only; it does not assign page-table, TTBR/TCR/TLB, reflector, fetch/diagnostic configuration, or fault-IRQ work.
- **Not fixed — USB DMA and simple-framebuffer coherency findings.** These are outside the assigned files and explicitly excluded from this brief.

## Findings from REPORT-DEEP.md §1.4, items 1–6

1. **Fixed — enabled MCA selection.** The first enabled `apple,t7001-mca` node is selected, accepting `okay`, `ok`, or a missing status.
2. **Fixed — DMA ring lifetime and completion cleanup.** `Stream` owns the ring; its drop path stops SIO and drains completions before ring storage is released. MCA/SIO teardown then proceeds.
3. **Fixed — premature `prepared`.** The flag is set only after `prepare()` succeeds.
4. **Fixed — sticky v1 `RESET_TX`.** `stop_tx` issues the reset but does not poll for self-clear; v1 requires Flush for that behavior.
5. **Fixed — amplifier clock ordering.** Amplifiers remain off by default and are enabled only after `start_tx()` starts the frame clock.
6. **Fixed — TX channel and stale errors.** The TX endpoint is selected from `dma-names`; audio checks errors against the SIO count captured at stream start.

Items 7–9 of §1.4 were not part of the requested MCA findings and were not changed.

## Verification

WSL was accessible. Commands ran through the requested wrapper:

- `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat` — passed (final code).
- `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat --release` — passed (final code).
- `cargo xtask test --tcg --timeout 900` — passed in 393.15 s; `VIBEOS-KTEST: PASS (192/192)`, `VIBEOS-UTEST: PASS (295/295)`. The new `apple_dart_iommu_map_resolves_requester_and_stream` ktest passed.
- `git diff --check` — passed. `cargo fmt --all -- --check` was attempted but reports pre-existing formatting differences across unrelated workspace files; only the four changed Rust files were formatted directly.

## Open risks

- No physical iPad J81 validation was performed; audio timing, RX DMA coherency, and actual DART behavior remain hardware-unverified.
- `resolve_pcie_iommu` provides the DART and stream cells for later PCIe callers; this brief explicitly leaves `pcie.rs` unchanged and does not install DART translation tables.
- The first suite invocation stopped at ktest compilation because its test used the kernel's static FDT alias for a local blob. The test was corrected to use a borrowed `vibe_fdt::Fdt`; the subsequent full suite passed. No flaky-test retry occurred.
