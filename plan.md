# Lossless Audio Codec: Project Plan

Working name: `lacx`

## 1. Goal

Build a small, open-source lossless audio codec that is easy to understand, gives back **every sample exactly**, and can be frozen at v1.0.

**Not a goal:** beating every existing codec. FLAC, WavPack and others are mature. FLAC is your yardstick.

## 2. The big idea

```
audio -> split into blocks -> predict each sample -> keep only the error -> pack the error into few bits
```

**Analogy:** if a friend counts 100, 103, 106, you can guess 109. You only need to be told how wrong your guess was, and a small mistake takes less space to write than a big number.

The decoder makes the same guess, adds the error, and gets the original back.

## 3. Choices

- **Language: Rust.** One codebase for prototype, final codec and tools. No Python, no C.
- **Input:** WAV with integer PCM. Start with 16-bit, add 24-bit later.
- **Decoder uses integer math only**, so every computer gets identical results.
- **No outside crates.** Standard library only.

## 4. Versions

### v0.1: Read, write and verify
- **Build:** read a WAV file into samples and write it back. Make a test set: speech, music, silence, noise, very loud audio.
- **Understand:** sample rate, bit depth, channels.
- **Done when:** the output samples match the input for every test file.

### v0.2: Bit packing and Rice coding
- **Build:** a bit writer, a bit reader, and Rice coding. Map signed errors to unsigned (0, -1, 1, -2 becomes 0, 1, 2, 3).
- **Understand:** why small numbers can use fewer bits.
- **Done when:** any list of integers survives encode and decode unchanged.

### v0.3: Fixed prediction (first real compression)
- **Build:** split audio into blocks of 4096 samples. Try predictors of order 0 to 4 and keep the best for each block.
- **Example:** order 2 guesses `2 * previous - the one before`.
- **Done when:** ordinary music and speech come out smaller than WAV, with exact decoding.

### v0.4: Linear predictive coding (LPC)
- **Build:** calculate predictor weights per block (autocorrelation, then Levinson-Durbin). Round them to integers and store them.
- **Understand:** the predictor now learns the shape of each block.
- **Done when:** results beat v0.3 on most test files.

### v0.5: Stereo
- **Build:** try left/right, left/side, right/side and mid/side. Keep the smallest.
- **Understand:** left and right are often similar, so store one and the difference.
- **Done when:** stereo files shrink and mono still works.

### v0.6: Smarter coding
- **Build:** a separate Rice setting for parts of each block, a raw fallback for noise, and a shortcut for silence. Experiment with block size.
- **Done when:** no block grows by more than its small header.

### v0.7: Experiments (last chance to change the method)
- **Build:** try an adaptive predictor (NLMS) or better error coding.
- **Rule:** keep a change only if the size gain is worth the extra time and code.
- **Done when:** you have written down what you kept, what you dropped and why.

### v0.8: File format and specification
- **Build:** magic number, format version, sample details, block headers, CRC per block, checksum of the whole audio, seek points.
- **Write:** `SPEC.md`, precise enough for a stranger to write a decoder.
- **Done when:** a damaged file is detected and reported.

### v0.9: Hardening
- **Build:** 24-bit support, streaming block by block, fuzz testing.
- **Done when:** bad input never crashes the decoder, and output is exact on every test file.

### v1.0: Release and freeze
- **Build:** command line tool (`lacx encode`, `lacx decode`, `lacx verify`), a small library, README, licence (MIT is a simple choice), sample test files.
- **Done when:** a new user can build it and run it from the README alone.
- **Promise:** every future decoder can read v1.0 files.

## 5. Measure at every version from v0.3

| Measure | Meaning |
|---|---|
| Compression ratio | encoded size / WAV size (lower is better) |
| Encode speed | seconds of audio per second of work |
| Decode speed | same, for playback |
| Gap to FLAC | your size compared with `flac -5` and `flac -8` |
| Lossless check | must always pass |

## 6. Layout

```
Cargo.toml    crate
src/          encoder, decoder, CLI
tests/        test audio and round-trip tests
SPEC.md       file format
RESULTS.md    measurements for each version
plan.md
```

## 7. Questions to check your understanding

1. Why does random noise hardly compress at all?
2. Why must the decoder predict in exactly the same way as the encoder?
3. Why does a smaller prediction error mean a smaller file?
