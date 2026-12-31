# LACX file format, versions 1, 2 and 3

This document describes the `lacx` file format. A decoder written from this
document alone must give back the same samples as the encoder put in.
Version 1 is frozen at lacx v1.0. Version 2 uses the same rules as version 1
except for the changes in section 7. Version 3 is the current format; it uses
the same rules as version 2 except for the changes in section 8.

## 1. Conventions

- All multi-byte integers are **little-endian**.
- `u8`, `u16`, `u32`, `i16`, `i32`, `i64` have their usual sizes.
- All arithmetic in the decoder uses integers only. Shifts on signed values are
  arithmetic (`>>` fills with the sign bit, rounding toward minus infinity).
- `CRC32(data)` is the standard IEEE CRC-32: reflected polynomial `0xEDB88320`,
  initial value `0xFFFFFFFF`, final XOR `0xFFFFFFFF`. It is the same CRC as PNG
  and zlib use.
- A *frame* is one time step: one sample for mono, two samples (left, right)
  for stereo, `channels` samples in general.
- A *block group* covers `n` frames (1 to 65535) for all channels together.

## 2. File layout

```
offset  size                 field
0       4                    magic = "LACX" (4C 41 43 58)
4       1                    format version = 1
5       2                    channels (u16), 1 to 32
7       4                    sample rate in Hz (u32)
11      2                    bits per sample (u16), must be 16 or 24
13      4                    frame count (u32)
17      4                    audio checksum (u32)
21      4                    seek point count (u32)
25      ...                  seek table (see below)
...     4                    header checksum (u32)
...     ...                  block groups, back to back
```

The header checksum is `CRC32` of all bytes from offset 0 up to, but not
including, the header checksum field itself. It covers the fields above and the
whole seek table. A decoder must check it and reject the file if it does not
match.

The audio checksum is `CRC32` of the original PCM data: all samples in frame
order (left sample before right sample), each sample as a signed little-endian
integer of `bits / 8` bytes (2 bytes for 16-bit, 3 bytes for 24-bit), so
`frames * channels * (bits / 8)` bytes. A decoder must check it after decoding
and reject the file if it does not match.

A decoder must reject the file if:

- the magic is not `LACX`,
- the format version is not 1,
- `channels` is 0 or more than 32,
- `bits per sample` is not 16 or 24,
- the header checksum does not match,
- any block CRC does not match,
- any block is truncated or has bad fields,
- the block data does not end exactly at the end of the file,
- the audio checksum does not match.

## 3. Seek table

The seek table has `seek point count` entries. Each entry is:

```
size        field
4           start frame (u32)
4           byte offset (u32) of the first block group of this seek point, from file start
64*C        history snapshots, C = channels (see below)
```

`64*C` bytes are `C` snapshots of 64 bytes each. Each snapshot is the predictor
history of one channel slot as 8 signed 64-bit integers (`i64`), `h[0]` first.
A decoder that wants to start at a seek point sets the history from the snapshot
instead of zeros and starts reading block groups at the given byte offset.

Channel slots:

- If `channels == 2`, there are 2 slots: slot A is the first stored value of
  each stereo group (see section 5), slot B is the second.
- If `channels != 2`, there is one slot per channel, in file order.

There is one seek point per block group, in frame order: the first has start
frame 0 and offset = end of header, and each later one starts after the previous
group. A decoder must verify that the offset is inside the file. To seek to a
frame, pick the last seek point whose start frame is not after that frame, load
its history, and decode from its offset. Block CRCs are still checked; the audio
checksum can only be checked when the whole file is decoded.

## 4. Block record

A block record holds the coded samples of one channel slot for one block group.
It must not be split or reordered.

```
size        field
1           predictor kind: 0 = fixed, 1 = LPC
1           predictor order
0 or 4*order LPC weights, only if kind == 1, each i32
2           frame count n (u16), must be 1..=65535
1           coding: 0 = Rice, 1 = raw, 2 = zero residual
...         payload (depends on coding)
4           block CRC (u32) = CRC32 of all bytes of this record before the CRC
```

Rules:

- kind 0: order must be 0..=4. No weights.
- kind 1: order must be 1..=8. Then `order` weights follow, each `i32`.
- All block records in one block group must have the same frame count `n`.
- A decoder must check the block CRC before using the decoded samples.

### 4.1 Prediction

History `h[0..8]` is 8 signed 64-bit integers. `h[0]` is the most recent value
fed to the history, `h[1]` the one before, and so on. History starts at all
zeros at the start of the file, or is loaded from the seek table. History
continues from block to block and is never reset between blocks.

For each sample of a block, in order:

1. Compute the predicted value `p` (i64) from the current history.
2. Get the sample value `x = p + e`, where `e` is the residual from the payload.
3. Push `x` into the history: shift `h[1..8]` to `h[2..9]`, then `h[0] = x`.
4. Output `x` (in a valid file `x` is in -32768..=32767 for 16-bit, or
   -8388608..=8388607 for 24-bit).

Fixed predictor (kind 0), with `h[i]` as above:

```
order 0: p = 0
order 1: p = h[0]
order 2: p = 2*h[0] - h[1]
order 3: p = 3*h[0] - 3*h[1] + h[2]
order 4: p = 4*h[0] - 6*h[1] + 4*h[2] - h[3]
```

LPC predictor (kind 1), with weights `w[0..order]`:

```
p = (w[0]*h[0] + w[1]*h[1] + ... + w[order-1]*h[order-1]) >> 12
```

The sum is computed in i64. `>> 12` is an arithmetic shift (floor division by
4096).

The values pushed into the history are the values `x` decoded in step 2. For
stereo, these are the two stored (transformed) channels, not left and right.

### 4.2 Coding 0: Rice parts

The payload is a series of parts. Each part covers `min(1024, remaining)`
residuals, where `remaining` is the frame count not yet covered. For each part:

```
size    field
1       k (u8), must be 0..=30
4       byte length L of the part data (u32)
L       part data: Rice coded residuals, LSB-first bit packing
```

Bit packing: each byte holds 8 bits; the first bit written goes to bit 0
(least significant bit) of the byte, the next to bit 1, and so on. The part
data is zero-padded to a whole number of bytes; trailing padding bits are
ignored.

Each residual `e` is coded as:

1. Map signed to unsigned: `u = (e << 1) ^ (e >> 31)` using 32-bit arithmetic
   (so 0, -1, 1, -2 become 0, 1, 2, 3).
2. Quotient `q = u >> k`, remainder `r = u & ((1 << k) - 1)`.
3. Write `q` zero bits, then one `1` bit (unary).
4. Write `r` in `k` bits, LSB first (nothing if `k == 0`).

Decode in the same order: read unary `q`, read `k` bits `r`, `u = (q << k) | r`,
then `e = (u >> 1) ^ -(u & 1)`.

### 4.3 Coding 1: raw

The payload is `n` samples, each a signed little-endian integer of
`bits / 8` bytes (16-bit or 24-bit). Each sample is pushed into the history
and output directly (no predictor).

### 4.4 Coding 2: zero residual

The payload is empty. For each of the `n` frames, `x = p` (prediction only),
then push `x` into the history and output it. The encoder uses this when every
residual is zero (for example, silence).

## 5. Block groups

The data after the header is a series of block groups. They must cover exactly
the frame count of the header; the last group may be shorter than 65535 frames.

If `channels == 2`, each group is:

```
1 byte      stereo mode, 0..=3
1 block     slot A
1 block     slot B
```

Let `x` be the decoded value of slot A and `y` of slot B for a frame. The
mode gives the transform:

```
mode 0 (left/right): x = L,          y = R
mode 1 (left/side):  x = L,          y = L - R
mode 2 (right/side): x = R,          y = L - R
mode 3 (mid/side):   x = (L + R) >> 1, y = L - R
```

Inverse, with 32-bit signed arithmetic, `half = (y + (y & 1)) >> 1`:

```
mode 0: L = x,         R = y
mode 1: L = x,         R = x - y
mode 2: L = x + y,     R = x
mode 3: L = x + half,  R = x - (y >> 1)
```

`L` and `R` are output in that order (left sample, then right sample) and are
signed values of the file's bit depth in a valid file.

If `channels != 2`, each group is `channels` block records, channel 0 first.
The samples are output in frame order: frame 0 channel 0, frame 0 channel 1,
..., frame 1 channel 0, and so on.

In both cases the history of each slot (A and B for stereo, otherwise per
channel) continues to the next group.

## 6. Limits

- Format version 1 supports 16-bit and 24-bit PCM, 1 to 32 channels.
- Maximum block length is 65535 frames.
- Maximum LPC order is 8, maximum fixed order is 4.
- Rice parameter `k` is 0 to 30.

## 7. Version 2

Version 2 keeps the file layout, header fields, checksums, block groups,
stereo modes, raw coding and zero-residual coding of version 1. It changes
only these four things:

1. The version byte at offset 4 is `2`.
2. Seek history snapshots use 32 history values per channel slot, not 8.
3. LPC blocks may have order 1 to 32 and store their shift in the block
   header.
4. Rice blocks can choose a part size per block, encoded in the coding byte.

### 7.1 Seek table

The seek table entry layout is the same except for the snapshot width:

```
size        field
4           start frame (u32)
4           byte offset (u32)
128*C       history snapshots, C = channels
```

`128*C` bytes are `C` snapshots of 128 bytes each. Each snapshot is the
predictor history of one channel slot as 32 signed 32-bit integers (`i32`),
`h[0]` first. The entry length is `8 + 128*C` bytes. Channel slot rules and
the header checksum are the same as in section 3.

### 7.2 Block record and prediction

A version 2 block record starts like a version 1 record, but the order field
allows higher LPC orders and LPC blocks store a shift byte:

```
size        field
1           predictor kind: 0 = fixed, 1 = LPC
1           predictor order
0 or (1 + 4*order) bytes if kind == 1: shift (u8), then order weights (i32)
2           frame count n (u16), must be 1..=65535
1           coding: see section 7.3
...         payload
4           block CRC (u32)
```

Rules:

- kind 0: order must be 0..=4. No weights and no shift byte.
- kind 1: order must be 1..=32. The shift byte must be 1..=24. Then `order`
  weights follow, each `i32`.
- History is `h[0..32]` (32 signed 64-bit integers in the decoder), starting
  at all zeros or loaded from a seek snapshot. History continues block to
  block as in section 4.1.
- Prediction for LPC is
  `p = (w[0]*h[0] + ... + w[order-1]*h[order-1]) >> shift`, where the sum is
  computed in i64 and `>>` is an arithmetic shift. Fixed predictors and the
  residual update rules are the same as in section 4.1.

The encoder uses LPC orders 2, 4, 6, 8, 12, 16, 24 and 32 with shift 12 in
the `default` preset (the `best` preset tries more orders, shifts 11..13 and
weight precisions 11..13). Decoders must accept any LPC order 1..=32 and any
shift 1..=24.

Version 2 also defines two predictor kinds that carry a wasted-bits count:

```
size        field
1           predictor kind: 2 = fixed with wasted bits, 3 = LPC with wasted bits
1           predictor order
0 or 1 byte shift, only if kind == 3 (same rules as kind 1)
1           wasted bits w (u8), must be 0..=24
0 or 4*order weights, only if kind == 3
2           frame count n (u16)
1           coding
...         payload
4           block CRC (u32)
```

A wasted-bits count w means every sample of the block is a multiple of 2^w.
The decoder shifts its starting history right by w (arithmetic), predicts and
decodes in that shifted domain, then shifts each output sample left by w
(wrapping i32 shift) and updates the unshifted history with the output samples.
Raw blocks ignore the wasted-bits field.

### 7.3 Coding byte

For version 2 the coding byte is:

```
value   meaning
0       Rice parts, part size 1024 samples
1       raw, same as section 4.3
2       zero residual, same as section 4.4
3       Rice parts, part size 256 samples
4       Rice parts, part size 512 samples
5       Rice parts, part size 2048 samples
6       Rice parts, part size 4096 samples
7       Rice parts, part size 8192 samples
8       constant block (version 2)
```

Other coding values are invalid. For a Rice block, each part covers
`min(part_size, remaining)` samples and has the same 1-byte `k`, 4-byte length
and data as section 4.2, with these version 2 additions for the `k` byte:

- `k` 0..=30: Rice residuals as in section 4.2.
- `k` 31: raw samples. The part data is `n * (bits / 8)` bytes, each sample a
  signed little-endian integer of `bits / 8` bytes. Each sample is pushed into
  the history and output directly (no prediction). The length must match.
- `k` 32: escaped residuals. The part data is `n` signed 32-bit little-endian
  residuals. Each sample is predicted, added to the residual, pushed into the
  history and output. The length must match `4 * n`.

Part payloads of kinds 31 and 32 are aligned to whole bytes, left to right.
For raw and zero-residual blocks the payload and update rules are the same as
sections 4.3 and 4.4, using the 32-value history and the stored LPC shift.

A constant block has a payload of `bits / 8` bytes holding one signed
little-endian sample value. The decoder outputs that value `n` times and pushes
it into the history `n` times. The predictor fields are not used, but the
normal block header (kind, order, frame count) is still present.

Version 1 decoders and files use only `k` 0..=30 and coding values 0..=2;
kinds 2 and 3, coding 8 and part kinds 31 and 32 are version 2 only.

### 7.4 Limits and compatibility

- Version 2 supports 16-bit and 24-bit PCM, 1 to 32 channels, block length
  1 to 65535 frames, fixed order 0 to 4, LPC order 1 to 32, LPC shift 1 to
  24, Rice part sizes in section 7.3, and Rice parameter `k` 0 to 30.
- A decoder that implements versions 1 and 2 must reject any other version.
  A version 3 decoder must still read version 1 files with the version 1
  seek history width, implicit LPC shift 12, and fixed 1024-sample Rice
  parts, and version 2 files with everything in this section.

## 8. Version 3

Version 3 keeps the file layout, header fields, checksums, block groups,
stereo modes and predictor rules of version 2. It changes only the set of Rice
part sizes a block may declare:

1. The version byte at offset 4 is `3`.
2. The coding byte accepts two further values (section 8.1).

Everything else, including the 32-value seek history, the per-block LPC shift,
the wasted-bits byte, constant blocks and residual kinds 31 and 32, is
unchanged from version 2.

### 8.1 Coding byte

The version 2 coding byte keeps its meaning, and version 3 adds:

```
value   meaning
9       Rice parts, part size = the whole block (one part for all n frames)
10      Rice parts, part size 16384 samples
```

Coding value 8 stays the constant block, so 9 and 10 are the next free values.
For a block of `n` frames:

- coding 9 has exactly one part, which covers all `n` frames.
- coding 10 behaves like any other part size: each part covers
  `min(16384, remaining)` frames, and the part list continues until `n` frames
  are covered.

A part of either kind is byte-for-byte the same as a version 2 part: a 1-byte
`k` (0..=30 Rice, 31 raw samples, 32 escaped residuals), a 4-byte little-endian
payload length, then the payload. Coding values 3..=7 still mean part sizes
256, 512, 2048, 4096 and 8192, and 0 still means 1024.

Why: a whole-block part pays the 5-byte part header once instead of once per
1024 samples (a 65535-frame block with a stationary residual saves ~315 bytes),
and 16384-sample parts sit between 8192 and "the whole block" for signals whose
statistics drift. Nothing about decoding changes, which is why the version byte
is the only other difference.

### 8.2 Limits and compatibility

- Version 3 supports everything version 2 supports, with Rice part sizes
  256, 512, 1024, 2048, 4096, 8192, 16384 and the whole block.
- A version 1 or version 2 decoder must reject version 3 files. It will: the
  version byte is checked before the body is read (section 7.4).
- A version 3 decoder reads version 1 and version 2 files exactly as before.
  In a version 1 or version 2 file, coding values 9 and 10 remain invalid.
- Coding value 8 is not re-used for a part size in any version, because
  version 2 gave it to constant blocks.
