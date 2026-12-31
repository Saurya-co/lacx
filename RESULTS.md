# Results

All numbers are encoded file size and ratio = encoded size / WAV file size.
Every version decodes back to the exact input samples on all 3 sample files.

| File | WAV bytes | v0.3 bytes | v0.3 ratio | v0.4 bytes | v0.4 ratio |
|---|---|---|---|---|---|
| sample-15s.wav (stereo) | 3382316 | 2286391 | 0.676 | 1994183 | 0.590 |
| sample-3s-stereo.wav (stereo) | 529244 | 393893 | 0.744 | 194413 | 0.367 |
| sample-speech-5m.wav (mono) | 26460238 | 17501505 | 0.661 | 14281127 | 0.540 |

- v0.3: fixed prediction orders 0 to 4, one Rice setting per block, stereo channels coded separately.
- v0.4: adds LPC orders 2, 4, 6, 8 with autocorrelation and Levinson-Durbin, weights stored in the block header.

## Current build (after v0.5 and v0.6 work)

Adds stereo decorrelation per block, one Rice setting per 1024-sample part, a raw fallback for noise, and a silence shortcut.

| File | Encoded bytes | Ratio |
|---|---|---|
| sample-15s.wav | 986578 | 0.292 |
| sample-3s-stereo.wav | 195242 | 0.369 |
| sample-speech-5m.wav | 13836865 | 0.523 |

Not measured yet: encode speed, decode speed, gap to `flac -5` and `flac -8`.

## v0.7: Experiments

Tested each change against the v0.6 build on the 3 sample files (ratio = encoded size / WAV size).

| File | v0.6 ratio | v0.7 bytes | v0.7 ratio |
|---|---|---|---|
| sample-15s.wav | 0.292 | 967400 | 0.286 |
| sample-3s-stereo.wav | 0.369 | 99164 | 0.187 |
| sample-speech-5m.wav | 0.523 | 12886984 | 0.487 |

Kept:

- **Block size 65535** (was 4096). Gain: -1.9% / -49% / -6.9%. It also writes fewer block headers, and the format is not frozen yet. 65535 is the largest block that fits the 2-byte frame count. Decode time did not grow (44 ms, 6 ms, 442 ms on the 3 files).
- **Rice k search per part**: try k-1, k and k+1 and keep the fewest bits. Gain: about 0.01% on every file. No decode change and only a few lines of code.

Dropped:

- **NLMS adaptive predictor** (integer, order 8, reset each block): with 4096-sample blocks it gave -0.0% / -7.5% / -0.7%. With 65535-sample blocks it gave -0.0% / +0.0% (a bit worse) / -0.8%. It costs about 20% more encode time, per-sample extra work in the decoder, and about 60 lines of code. Not worth it next to the block size change.
- **Smaller blocks** (1024, 2048, 8192): all were larger than 4096. Bigger blocks won on all files.

All 7 tests pass and every file decodes back to the exact input samples.

## v0.8: File format and specification

Format version 1 is defined in `SPEC.md`. It adds the header CRC, the audio
checksum, one CRC per block, and a seek table with one point per block group
(history snapshot + byte offset).

| File | v0.7 bytes | v0.8 bytes | v0.8 ratio | Seek points |
|---|---|---|---|---|
| sample-15s.wav | 967400 | 969284 | 0.287 | 13 |
| sample-3s-stereo.wav | 99164 | 99608 | 0.188 | 3 |
| sample-speech-5m.wav | 12886984 | 12902348 | 0.488 | 202 |

The extra bytes are headers, seek table entries (72 bytes each for mono,
136 bytes each for stereo) and 4 CRC bytes per block: about 0.1% of the size.
A damaged file is detected in every tested case (magic, version, header field,
seek data, block bytes, last byte, truncation) and reported with an error.
All 9 tests pass and every file decodes back to the exact input samples.

## v0.9: Hardening

- 24-bit PCM supported in WAV input/output and in format version 1 (`bits` = 16 or 24, raw blocks use 3 bytes per sample, audio checksum covers 3 bytes per sample).
- Streaming block-by-block encode (`StreamEncoder::push_block` / `finish`) and decode (`StreamDecoder::next_block`). The whole-file functions use the same paths.
- Fuzz test: random bytes, mutated valid 16-bit and 24-bit files, truncations and extensions all return an error or decode without panicking.
- 24-bit round-trip test covers mono and stereo extremes, silence and noise. All 12 tests pass and every sample file still decodes exactly.
- 16-bit file sizes are unchanged from v0.8. No sample 24-bit file is in the test set yet.

## Steps 7 and 8: format v2 extras, presets and release profile

Format v2 stays the current format. Added cheap coding features: constant block
coding (coding 8), wasted-bits removal for blocks whose samples share trailing
zero bits (predictor kinds 2 and 3), and per-part raw-sample (k=31) and escaped
residual (k=32) modes with bounded part sizes. `SPEC.md` is updated.

Presets: `fast` (fixed predictors only), `default` (LPC orders 2,4,6,8,12,16,24,32
with shift 12), and `best` (even orders 2..32, shifts 11..13, weight precisions
11..13).

Release profile: `lto = true`, `codegen-units = 1` (thin LTO was also measured;
full LTO was slightly faster on the large files).

Best-of-3 release timings on this machine (ms; sizes and ratios are unchanged
from the pre-step-7 build on these sample files):

| File | Encoded bytes | Ratio | Before enc/dec ms | After enc/dec ms |
|---|---|---|---|---|
| sample-3s-stereo.wav | 78410 | 0.1482 | 420 / 83 | 402 / 78 |
| sample-12s.wav | 626757 | 0.2780 | 1662 / 113 | 1431 / 110 |
| sample-15s.wav | 958591 | 0.2834 | 2510 / 137 | 2148 / 133 |
| sample-speech-5m.wav | 12418237 | 0.4693 | 8132 / 854 | 8038 / 827 |
| tests/sample-24bit.wav | 15997 | 0.6653 | 95 / 78 | 90 / 66 |

`best` preset: sample-3s-stereo.wav 74230 bytes (0.1403, 911 ms) and
sample-speech-5m.wav 12393983 bytes (0.4684, 16.8 s) on one run each.
The new constant, wasted-bit and per-part modes do not trigger on these sample
files (the existing whole-block raw/silence paths already covered them); they
are covered by the new round-trip, seek, mutation and pathological-input test.
All 22 tests pass, lossless on every sample file.

## Format v3: speed and robustness pass

`SPEC.md` section 8 defines format version 3: whole-block Rice parts
(coding 9) and 16384-sample parts (coding 10) on top of everything version 2
had. Version 1 and version 2 files still decode to the same samples.

Encoder changes (all encoder-side except the new coding values): a persistent
worker pool shared by the per-block candidate search and by cross-block
parallelism, one LPC weight shift per order with windowed autocorrelation
(tukey(0.5) and rectangular, ranked per block), prefix screening of predictor
candidates, a guarded runner-up record rebuild, and a bounds-check-free LPC
residual loop. The decoder got a trait-based residual source, an unrolled LPC
restore, and a reused per-block scratch.

Best-of-3 release timings on a 2 vCPU box, default preset, versus the build
before this pass (ratio = encoded size / WAV size). `flac` is FFmpeg 7.0.2
`-c:a flac -compression_level 5`; the last column is how much smaller the lacx
file is than the FLAC file.

| File | WAV bytes | Before enc | After enc | Speed | Before ratio | After ratio | FLAC-5 ratio | Smaller than FLAC |
|---|---|---|---|---|---|---|---|---|
| music3s-stereo.wav | 529244 | 139 ms | 52 ms | 2.67x | 0.5698 | 0.5695 | 0.5867 | 2.93% |
| music12s-mono.wav | 1058444 | 246 ms | 72 ms | 3.40x | 0.6141 | 0.6140 | 0.6232 | 1.48% |
| speech30s.wav | 1920044 | 500 ms | 185 ms | 2.70x | 0.5568 | 0.5568 | 0.5653 | 1.50% |
| quiet10s.wav | 1764044 | 462 ms | 175 ms | 2.65x | 0.2913 | 0.2910 | 0.3107 | 6.34% |
| noise10s.wav | 1764044 | 453 ms | 154 ms | 2.95x | 1.0011 | 1.0011 | 1.0113 | 1.01% |
| silence10s.wav | 1764044 | 44 ms | 51 ms | 0.85x | 0.0011 | 0.0011 | 0.0055 | 79.13% |
| music3s-stereo-24bit.wav | 864044 | 157 ms | 60 ms | 2.64x | 0.7124 | 0.7123 | 0.7229 | 1.48% |
| long120s-stereo.wav | 21168044 | 5517 ms | 2322 ms | 2.38x | 0.5502 | 0.5499 | 0.5542 | 0.77% |

Decode, after build: 9 / 17 / 29 / 30 / 15 / 13 / 10 / 339 ms for the same
files, so 120 s of audio decodes in 0.34 s. `silence10s.wav` is the one
regression (44 -> 51 ms): the file is 17 kB of digital silence, so the encode is
dominated by fixed per-run setup and the extra window candidates cost more than
they save. Its size is unchanged and it is still 79% smaller than FLAC.

Peak RSS for the 120 s file is 87 MB. An earlier revision of this pass used
`Vec::split_off` to queue block groups, which leaves the head of the vector
holding the whole original capacity: peak RSS reached 1 GB and the encode was
OOM-killed on a 2 GB machine. Groups are now copied into exact-capacity buffers
and the pending buffer is drained with a cursor.

These numbers come from the synthetic corpus in the audit bundle (additive
synthesis, glottal-pulse speech, noise, quiet tone, silence, 24-bit, 120 s
stereo). They are relative measurements, not a claim about real music.

## Audit fixes and FLAC benchmark (December 2026)

Fixes from the audit: SPEC.md and RESULTS.md now describe the real encoder
presets (default shift 12; best shifts 11..13 and precisions 11..13); tests
were added for 3-channel 24-bit files with seek, empty (0-frame) files, fixed
v2/v3 part-code files (codes 5, 6, 7, 9, 10), streaming `finish()` checks and
bad sample rates; `read_wav`/`try_write_wav` reject sample rates that overflow
the WAV header and outputs over 4 GiB; the duplicated 16/24-bit sample decoder
became one helper; weights are stored as i64 (no per-call conversion); and the
unused legacy Rice decoder in `bits.rs` was removed. All 30 tests pass.

Benchmark on this Windows machine, release build with
`cargo +stable-x86_64-pc-windows-gnu build --release`, `lacx encode --preset
default` against FLAC 1.5.0 (`flac-1.5.0-win`, `-5` and `-8`). Best of 3 runs.
Corpus generated by `audio/gen.py` (the 120 s file is `music(120)`). "Smaller"
is how much smaller the lacx file is than the FLAC file; negative means larger.
All lacx decodes are lossless (`verify` passes and decoded PCM matches).

| File | WAV bytes | lacx bytes | lacx ratio | FLAC-5 ratio | Smaller than FLAC-5 | FLAC-8 ratio | Smaller than FLAC-8 | lacx enc/dec ms | FLAC-5 enc ms |
|---|---|---|---|---|---|---|---|---|---|
| music3s-stereo.wav | 529244 | 301414 | 0.5695 | 0.5866 | 2.91% | 0.5860 | 2.82% | 206/57 | 77 |
| music12s-mono.wav | 1058444 | 649848 | 0.6140 | 0.6213 | 1.19% | 0.6208 | 1.09% | 329/88 | 81 |
| speech30s.wav | 1920044 | 1069077 | 0.5568 | 0.5651 | 1.47% | 0.5631 | 1.12% | 605/111 | 114 |
| quiet10s.wav | 1764044 | 513349 | 0.2910 | 0.3107 | 6.33% | 0.3074 | 5.34% | 556/134 | 109 |
| noise10s.wav | 1764044 | 1766010 | 1.0011 | 1.0053 | 0.42% | 1.0053 | 0.42% | 518/83 | 127 |
| silence10s.wav | 1764044 | 2010 | 0.0011 | 0.0056 | 79.53% | 0.0056 | 79.53% | 175/69 | 86 |
| music3s-stereo-24bit.wav | 864044 | 615418 | 0.7123 | 0.7231 | 1.50% | 0.7227 | 1.44% | 236/76 | 85 |
| long120s-stereo.wav | 21168044 | 13242670 | 0.6256 | 0.6237 | -0.31% | 0.6221 | -0.56% | 6122/988 | 716 |

lacx is smaller than FLAC on 7 of the 8 files, but on the 120 s file it is
0.31% larger than FLAC-5 and 0.56% larger than FLAC-8, and its encode is
about 8.5x slower than FLAC-5. The 120 s file here is harder than the
synthetic 120 s file in the section above (0.6256 vs 0.5499), so the two rows
are not directly comparable. `audio/flacbench.py` now uses relative paths and
FLAC's own CLI, so the benchmark can be re-run from the repo.
