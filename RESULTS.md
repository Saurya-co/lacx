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
and shifts 10..15), and `best` (even orders 2..32 and shifts 9..16).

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
