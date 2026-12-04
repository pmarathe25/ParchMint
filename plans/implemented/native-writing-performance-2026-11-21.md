# Windows native writing measurements, 2026-11-21

Sharing one GPU glyph atlas across the visible lines of an editor reduced peak private committed memory by 43.2 MiB in a 50,000-word novel. The previously observed increase in dedicated GPU memory after scrolling disappeared. The timing differences were too small to establish a change in typing responsiveness.

| Measurement | Before | After |
| --- | ---: | ---: |
| Resident working set after opening | 195.6 MiB | 194.4 MiB |
| Peak sampled resident working set during writing and review | 207.3 MiB | 204.2 MiB |
| Private committed memory after opening | 265.0 MiB | 255.1 MiB |
| Peak sampled private committed memory during writing and review | 306.8 MiB | 263.6 MiB |
| Dedicated GPU memory after opening | 95.0 MiB | 90.8 MiB |
| Dedicated GPU memory after writing and review | 127.1 MiB | 90.8 MiB |
| OS input to first composed frame with the new letter, median | 11.7 ms | 12.2 ms |
| OS input to first composed frame with the new letter, 95th percentile | 15.3 ms | 15.4 ms |

Values are medians of three fresh-process runs per build. Private commit, resident pages and GPU memory are different accounting measures and should be read separately. Peak resident memory varied from 205.5 to 207.5 MiB before and 203.9 to 211.8 MiB after. The private-commit and dedicated-GPU differences were reproducible across every run.

## Workload and environment

Windows 11 build 26300, NVIDIA GeForce RTX 4070, driver 32.0.16.2124, 144 Hz output, 1282 × 752 window. Both binaries used the locked default Windows release build of `parchmint-desktop`. The baseline included the preceding editor, spellcheck and persistence improvements. The native processes ran with fresh local and roaming application data and a new copy of the same synthetic manuscript each time.

The existing `seed_novel_benchmark` fixture used the `chapters` layout with ten 5,000-word chapters and paragraphs of roughly 80 words. Each session opened the novel, typed into three chapters one key at a time, corrected one character per chapter, saved each edit, scrolled in the third chapter and returned to the first. The manuscript grew from 50,000 to 50,035 words. All ten final chapter files had identical SHA-256 hashes across runs. Only the three edited chapters differed from the seed.

## Timing and memory sampling

An external observer polled the Windows last-input timestamp while the benchmark window was foreground. Each of the three chapters used the same timed phrase, ` the harbor lamps glowed`. The driver dispatched separate keypresses with a 165 ms pause after each. Spaces were typed and excluded from the letter-latency measurement. A second thread used DXGI Desktop Duplication to measure new text pixels in a fixed 290 × 22 strip of the first line. The sample ended at the compositor's high-resolution presentation timestamp for the first frame containing the new letter. Hardware key travel, monitor scanout and panel response fall outside this interval.

The analysis required one observed input transition during dispatch and a visible increase of at least five ink pixels before the next key. It used the midpoint between the input polls. It matched 177 of 180 baseline letters and 178 of 180 optimized letters. The raw files record the five excluded samples and their reasons. Every accepted frame had a DXGI accumulated-frame count of one. Typical 95th-percentile input-poll intervals were about 2.4 ms. Differences below that scale should be interpreted cautiously.

The observer sampled ParchMint's working set and private commitment about every 100 ms. Reported peaks cover the interval from the start of typing through the return to the first chapter. Windows GPU process counters supplied the dedicated-memory readings before typing and after the review. Process checks at both points found no ParchMint child processes. Shared GPU memory was about 62 MiB for both builds.

## Individual runs

| Run order | Matched letters | Median / p95 (ms) | Peak resident (MiB) | Peak private (MiB) | End dedicated GPU (MiB) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Optimized 1 | 60 | 12.21 / 15.05 | 211.8 | 264.5 | 87.0 |
| Baseline 1 | 59 | 12.29 / 15.35 | 205.5 | 306.1 | 127.1 |
| Baseline 2 | 59 | 11.29 / 15.67 | 207.5 | 306.8 | 127.1 |
| Optimized 2 | 60 | 12.64 / 15.97 | 203.9 | 263.4 | 90.8 |
| Optimized 3 | 58 | 11.67 / 15.42 | 204.2 | 263.6 | 90.8 |
| Baseline 3 | 59 | 11.65 / 15.17 | 207.3 | 307.4 | 130.9 |

The earlier baseline calibration overlapped compilation and was excluded from the comparison. The six reported runs took place after both binaries were built. The release executable SHA-256 values were `E54AF8A9D5D914402FF3132CD1CCC8963E723878D91994E2C93FDE07BC4CB395` before and `D542E825820B0B5E68BB80256A2E95601563FB673DB66923A93A1EF8A19F0646` after.

## Renderer change

Iced's GPU backend allocates a glyph atlas per canvas cache group. Each line previously received a unique group. The editor now gives the line caches in one mounted surface the same group, while keeping their geometry and invalidation independent. The draw path also skips paint comparisons when it receives the same scalar slice and omits an empty overlay layer.
