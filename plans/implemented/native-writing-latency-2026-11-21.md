# Windows writing latency on a 50,000-word manuscript

With low-latency GPU presentation, a newly typed letter reached the Windows desktop in 9.0 ms at the median and 12.6 ms at the 95th percentile. The previous Windows release took 12.5 ms and 15.6 ms. Every optimized run improved both percentiles compared with every baseline run.

| Native release measurement | Before | After |
| --- | ---: | ---: |
| Median input to visible glyph | 12.53 ms | 8.99 ms |
| 95th-percentile input to visible glyph | 15.60 ms | 12.63 ms |
| Peak sampled resident working set | 204.4 MiB | 151.8 MiB |
| Peak sampled private committed memory | 264.4 MiB | 185.8 MiB |
| Dedicated GPU memory after writing and scrolling | 87.0 MiB | 71.6 MiB |
| Letters matched to visible glyphs | 178 / 180 | 179 / 180 |

Each build ran three times in a fresh process. The table uses the median of the three per-run measurements, following the [previous native benchmark](native-writing-performance-2026-11-21.md). Pooling individual keys instead gives 12.44 and 15.65 ms before, and 9.44 and 13.40 ms after. The working set and private commit use different Windows accounting rules and overlap. GPU counters were recorded separately. The application had no child processes at either GPU snapshot.

## Workload and timing boundary

The fixture contained ten 5,000-word chapters. Each session typed the same phrase and continuation in each of the first three chapters, corrected one character, saved, scrolled in the third chapter and returned to the first. The same driver sent individual keys with the original pauses. All six runs finished at 50,035 words with byte-identical contents in all ten chapters. The seven unedited chapters matched the seed.

The hardware was the same Windows 11 workstation with an RTX 4070, a 144 Hz output and a 1282 × 752 window. An external observer measured the midpoint of the Windows input-poll bracket through DXGI's composition timestamp for the first frame containing the new letter. The endpoint excludes physical keyboard travel, monitor scanout and panel response. The observer sampled process memory roughly every 100 ms.

| Execution order | Matched letters | Median | p95 | p95 input-poll interval | Peak resident | Peak private |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Before 1 | 60 | 12.53 ms | 15.60 ms | 2.16 ms | 212.1 MiB | 265.4 MiB |
| Before 2 | 58 | 12.11 ms | 15.26 ms | 2.15 ms | 204.4 MiB | 264.4 MiB |
| After 1 | 60 | 8.99 ms | 12.63 ms | 3.25 ms | 194.5 MiB | 206.5 MiB |
| Before 3 | 60 | 13.15 ms | 16.01 ms | 2.51 ms | 203.8 MiB | 263.4 MiB |
| After 2 | 59 | 10.47 ms | 13.88 ms | 13.04 ms | 151.5 MiB | 185.8 MiB |
| After 3 | 60 | 8.75 ms | 12.54 ms | 4.24 ms | 151.8 MiB | 185.8 MiB |

Background builds shared this workstation. Input polling was particularly noisy during After 2. A sensitivity check restricted both groups to single-frame captures with input-poll intervals at most 3 ms. It retained 175 baseline and 144 optimized letters. The median and p95 remained 12.53 and 15.60 ms before, and reached 8.95 and 13.08 ms after. The headline figures include all matched letters.

## Where a keystroke spent its time

Two additional sessions replayed the full workload using one instrumented release executable. Only the presentation mode changed between them. The trace matched the Windows input and first composed glyph to timestamps in the editor and GPU backend for 59 of 60 baseline letters and 57 of 60 optimized letters.

| Measured interval | Before median | Before p95 | After median | After p95 |
| --- | ---: | ---: | ---: | ---: |
| Windows input to editor keyboard event | 2.54 ms | 5.73 ms | 1.68 ms | 3.66 ms |
| Keyboard event to start of insertion | 0.17 ms | 0.21 ms | 0.17 ms | 0.25 ms |
| Insert text into the editor | 0.03 ms | 0.05 ms | 0.03 ms | 0.06 ms |
| End of insertion to start of editor drawing | 2.89 ms | 3.22 ms | 2.81 ms | 3.24 ms |
| Draw the editor canvas | 0.10 ms | 0.22 ms | 0.09 ms | 0.15 ms |
| End of editor draw to surface acquisition request | 0.02 ms | 0.03 ms | 0.02 ms | 0.03 ms |
| Acquire the surface texture | 0.05 ms | 0.08 ms | 0.05 ms | 0.06 ms |
| Surface acquired to GPU presentation call | 1.17 ms | 1.42 ms | 1.12 ms | 1.48 ms |
| **Presentation call to first composed glyph** | **6.04 ms** | **8.99 ms** | **2.89 ms** | **6.44 ms** |
| End to end, complete trace samples | 13.24 ms | 16.87 ms | 9.01 ms | 12.50 ms |

The final interval was the largest baseline delay. It fell by 3.15 ms at the median and 2.55 ms at p95. It includes outstanding GPU work, driver scheduling and desktop composition. The probes measure their combined elapsed time. The next-largest baseline interval ran from the completed edit to the start of the canvas draw. Its median changed by 0.08 ms.

Each row gives percentiles for that interval independently. The end-to-end row uses individual key totals. Input polling was noisier in the traced baseline session, which adds uncertainty to the first row. The final interval uses the application's presentation timestamp and the desktop composition timestamp directly. The headline comparison above uses release executables with tracing disabled.

## Presentation change

The Windows desktop now asks Iced to use WGPU's automatic low-latency presentation mode. WGPU selects the first supported mode from immediate, mailbox and FIFO. The Windows compositor still controls when a composed frame reaches the desktop. Immediate presentation can allow tearing on some configurations. Setting `ICED_PRESENT_MODE=vsync` restores synchronized presentation. Other platforms use synchronized presentation.

As a control, running the **original executable** with only `ICED_PRESENT_MODE=no_vsync` changed its full-session result to 9.59 ms median and 12.90 ms p95. A separate full-session software-renderer trial reached 8.50 and 11.50 ms, but showed stale text along the upper editor edge after scrolling. The production change retains GPU rendering.

The release binaries used the locked default desktop feature set. Their SHA-256 hashes were `D542E825820B0B5E68BB80256A2E95601563FB673DB66923A93A1EF8A19F0646` before and `B78CBDE320B97BEC7B2213EAE747B07E0EBDD14ABC609198A05E8198839DEBDA` after. All 56 editor library tests and all 12 native project-repository tests passed.
