# lacx

A small lossless audio codec in Rust. It reads PCM WAV (16-bit or 24-bit),
compresses it, and gives back every sample exactly. It uses only the Rust
standard library.

## Build

You need Rust 1.70 or newer.

```
cargo build --release
```

The tool is `target/release/lacx`. On Windows, if the MSVC linker is not
installed, use the GNU toolchain:

```
cargo +stable-x86_64-pc-windows-gnu build --release
```

## Use

```
lacx encode [--preset fast|default|best] <in.wav> <out.lacx>
lacx decode <in.lacx> <out.wav>
lacx verify <in.lacx>
```

- `encode` reads a 16-bit or 24-bit PCM WAV file and writes a `.lacx` file.
- `--preset fast` uses fixed predictors only, `default` is the normal LPC search,
  and `--preset best` searches more LPC orders and shifts (slower, slightly smaller).
- `decode` reads a `.lacx` file and writes a WAV file with the same samples.
- `verify` decodes the file and checks all checksums, without writing a file.

Example with the sample files in this folder:

```
lacx encode sample-3s-stereo.wav music.lacx
lacx verify music.lacx
lacx decode music.lacx music.wav
```

## Library

```rust
use lacx::codec;

fn main() -> Result<(), String> {
    let wav_bytes = std::fs::read("sample-3s-stereo.wav").map_err(|e| e.to_string())?;
    let wav = codec::read_wav(&wav_bytes)?;
    let encoded = codec::encode(&wav);
    let decoded = codec::decode(&encoded)?;
    assert_eq!(decoded.samples, wav.samples);
    Ok(())
}
```

Block-by-block streaming is available with `codec::StreamEncoder` and
`codec::StreamDecoder`.

## Test

```
cargo test
```

The suite generates its own audio fixtures in memory (a deterministic
synthetic signal plus the version 1 and version 2 reference files), so it runs
on a clean clone with no sample WAVs present. Tests check that every fixture
decodes back to the exact input samples, that version 1 and version 2 files
still decode, and that damaged or random input returns an error and never
crashes the decoder.

## Files

- `SPEC.md`: the LACX file format, versions 1, 2 and 3. Version 1 is frozen;
  version 3 is current.
- `RESULTS.md`: size measurements for each version.
- `plan.md`: the project plan.

## Licence

MIT. See `LICENSE`.
