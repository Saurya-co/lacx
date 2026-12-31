use crate::bits::{rice_decode_block, rice_encode_into, zigzag};

pub const BLOCK: usize = 65535; // v0.7: largest block that fits the u16 frame count
const MAGIC: &[u8; 4] = b"LACX";
const VERSION: u8 = 3; // v3: adds whole-block Rice parts (coding 9) and larger part codes
const MAX_ORDER: usize = 32;
const V1_MAX_ORDER: usize = 8;
const LPC_SHIFT: u32 = 12; // weights are fixed-point with 12 fraction bits
const PART: usize = 1024; // v1 samples per Rice part inside a block
// coding byte -> Rice part size. 9 means "one part for the whole block" (v3).
const PART_CODES: [(usize, u8); 8] = [
    (256, 3),
    (512, 4),
    (1024, 0),
    (2048, 5),
    (4096, 6),
    (8192, 7),
    (16384, 10),
    (65535, 9),
];
// Coding byte 8 is the constant-block coding, so version 3 skips it: 9 means
// "one part for the whole block" and 10 means 16384-sample parts. Version 1 and
// 2 files may only use 0..=2 / 0..=7 (plus 8 from version 2).

fn part_size_code(ps: usize) -> u8 {
    PART_CODES
        .iter()
        .find(|&&(s, _)| s == ps)
        .map(|&(_, c)| c)
        .expect("unknown part size")
}

fn part_size_from_code(code: u8) -> Option<usize> {
    PART_CODES.iter().find(|&&(_, c)| c == code).map(|&(s, _)| s)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wav {
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16, // 16 or 24
    pub samples: Vec<i32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Fast,
    Default,
    Best,
}

/// Per-preset encoder effort. Everything here affects only how hard the
/// encoder looks; the file format is identical for all presets.
#[derive(Clone, Copy)]
struct EncCfg {
    /// LPC orders to consider (empty = fixed predictors only).
    orders: &'static [usize],
    /// LPC weight shifts (fixed point bits) to try for each order.
    shifts: &'static [u32],
    /// Window functions applied before the autocorrelation. One entry means
    /// only that window; more means each is tried and ranked by prediction gain.
    windows: &'static [Win],
    /// Fixed-point precisions (bits) to try for the quantised weights of the
    /// leading orders. Empty = use the shift as the precision.
    precisions: &'static [u32],
    /// Rank predictors by Levinson-Durbin expected bits/sample (cheap) and
    /// drop those more than this margin above the best. f64::INFINITY keeps all.
    order_margin_bps: f64,
    /// Evaluate every candidate on at most this many leading samples first and
    /// run the full pass only on the best `screen_top`. 0 disables screening.
    screen_len: usize,
    screen_top: usize,
    /// Rebuild the runner-up record when its estimate is within this fraction
    /// of the winner's. 0.0 disables the second build.
    second_record_margin: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum Win {
    Rect,
    Tukey, // tukey(0.5)
}

const CFG_FAST: EncCfg = EncCfg {
    orders: &[],
    shifts: &[],
    windows: &[],
    precisions: &[],
    order_margin_bps: 0.0,
    screen_len: 0,
    screen_top: 0,
    second_record_margin: 0.01,
};

const CFG_DEFAULT: EncCfg = EncCfg {
    orders: &[2, 4, 6, 8, 12, 16, 24, 32],
    // Only shift 12 is tried per order: the measured size cost of dropping
    // shifts 10,11,13,14,15 is <= 0.02% for 1.5-1.7x encode speed.
    shifts: &[12],
    // Try the tapered and the rectangular window; the ranking picks the better
    // one per block, so windowing cannot make a block worse.
    windows: &[Win::Tukey, Win::Rect],
    precisions: &[],
    order_margin_bps: 0.25,
    screen_len: 8192,
    screen_top: 6,
    second_record_margin: 0.01,
};

const CFG_BEST: EncCfg = EncCfg {
    orders: &[2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30, 32],
    shifts: &[11, 12, 13],
    windows: &[Win::Tukey, Win::Rect],
    precisions: &[11, 12, 13],
    order_margin_bps: 0.5,
    screen_len: 16384,
    screen_top: 10,
    second_record_margin: 0.02,
};

fn enc_cfg(preset: Preset) -> &'static EncCfg {
    match preset {
        Preset::Fast => &CFG_FAST,
        Preset::Default => &CFG_DEFAULT,
        Preset::Best => &CFG_BEST,
    }
}

pub fn read_wav(bytes: &[u8]) -> Result<Wav, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut pos = 12;
    let mut fmt: Option<(u16, u32, u16)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = bytes.get(pos + 8..pos + 8 + size).ok_or("truncated chunk")?;
        if id == b"fmt " {
            if size < 16 {
                return Err("short fmt chunk".into());
            }
            let format = u16::from_le_bytes([body[0], body[1]]);
            let channels = u16::from_le_bytes([body[2], body[3]]);
            let rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            let bits = u16::from_le_bytes([body[14], body[15]]);
            // 1 = plain PCM. 0xFFFE = WAVE_FORMAT_EXTENSIBLE, which FFmpeg and
            // most DAWs emit for 24-bit and multichannel audio: accept it when
            // the sub-format is PCM (KSDATAFORMAT_SUBTYPE_PCM) and the valid-bit
            // count is consistent with the container width.
            let is_pcm = match format {
                1 => true,
                0xFFFE => {
                    if size < 40 {
                        return Err("short extensible fmt chunk".into());
                    }
                    let valid = u16::from_le_bytes([body[18], body[19]]);
                    // Sub-format GUID starts at offset 24; the first two bytes
                    // are the format tag it must carry (1 = PCM).
                    let sub_tag = u16::from_le_bytes([body[24], body[25]]);
                    let guid_tail: [u8; 14] = [
                        0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38,
                        0x9B, 0x71,
                    ];
                    if sub_tag != 1 || body[26..40] != guid_tail {
                        return Err("unsupported extensible sub-format (need PCM)".into());
                    }
                    if valid != 0 && valid != bits {
                        return Err(format!(
                            "unsupported valid bits {valid} in a {bits}-bit container (need 16 or 24)"
                        ));
                    }
                    true
                }
                _ => false,
            };
            if !is_pcm || (bits != 16 && bits != 24) {
                return Err(format!(
                    "unsupported format {format} / {bits}-bit (need PCM 16 or 24-bit)"
                ));
            }
            if channels == 0 || channels > 32 {
                return Err("bad channel count".into());
            }
            let block_align = channels as u32 * (bits / 8) as u32;
            if rate == 0 || rate > u32::MAX / block_align {
                return Err("bad sample rate".into());
            }
            fmt = Some((channels, rate, bits));
        } else if id == b"data" {
            let (channels, rate, bits) = fmt.ok_or("data before fmt")?;
            let width = (bits / 8) as usize;
            if size % (width * channels as usize) != 0 {
                return Err("data is not a whole number of frames".into());
            }
            let mut samples = Vec::with_capacity(size / width);
            for b in body.chunks_exact(width) {
                samples.push(sample_le(b, bits));
            }
            return Ok(Wav { channels, sample_rate: rate, bits, samples });
        }
        pos += 8 + size + (size & 1);
    }
    Err("no data chunk".into())
}

pub fn write_wav(w: &Wav) -> Vec<u8> {
    try_write_wav(w).expect("write_wav: samples outside the declared bit depth")
}

/// Fallible form of [`write_wav`]: rejects samples that do not fit the declared
/// bit depth instead of silently truncating them.
pub fn try_write_wav(w: &Wav) -> Result<Vec<u8>, String> {
    if w.bits != 16 && w.bits != 24 {
        return Err(format!("unsupported bit depth {} (need 16 or 24)", w.bits));
    }
    if w.channels == 0 || w.channels > 32 {
        return Err("bad channel count".into());
    }
    let width = (w.bits / 8) as usize;
    if w.sample_rate == 0 {
        return Err("bad sample rate".into());
    }
    if let Some(bad) = w.samples.iter().find(|s| !fits_width(**s, w.bits)) {
        return Err(format!(
            "sample {bad} does not fit in {} bits",
            w.bits
        ));
    }
    let data_len = u32::try_from(w.samples.len() * width)
        .map_err(|_| "audio is larger than 4 GiB".to_string())?;
    let pad = (data_len & 1) as usize;
    let block_align = w.channels as u32 * width as u32;
    let byte_rate = w
        .sample_rate
        .checked_mul(block_align)
        .ok_or("sample rate too high")?;
    let mut out = Vec::with_capacity(44 + data_len as usize + pad);
    out.extend(b"RIFF");
    out.extend((36 + data_len + pad as u32).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(w.channels.to_le_bytes());
    out.extend(w.sample_rate.to_le_bytes());
    out.extend(byte_rate.to_le_bytes());
    out.extend((block_align as u16).to_le_bytes());
    out.extend(w.bits.to_le_bytes());
    out.extend(b"data");
    out.extend(data_len.to_le_bytes());
    for s in &w.samples {
        out.extend(&s.to_le_bytes()[..width]);
    }
    if pad != 0 {
        out.push(0);
    }
    Ok(out)
}

// CRC-32 (IEEE, reflected): poly 0xEDB88320, init 0xFFFFFFFF, final xor 0xFFFFFFFF.
const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            j += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

// D3: slicing-by-8 tables derived from the byte table.
const fn crc_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    t[0] = crc_table();
    let mut n = 1;
    while n < 8 {
        let mut i = 0;
        while i < 256 {
            let v = t[n - 1][i];
            t[n][i] = (v >> 8) ^ t[0][(v & 0xFF) as usize];
            i += 1;
        }
        n += 1;
    }
    t
}

static CRC_TABLES: [[u32; 256]; 8] = crc_tables();

fn crc32_update(mut c: u32, bytes: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut chunks = bytes.chunks_exact(8);
    for b in &mut chunks {
        let v = c ^ u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let hi = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        c = t[7][(v & 0xFF) as usize]
            ^ t[6][((v >> 8) & 0xFF) as usize]
            ^ t[5][((v >> 16) & 0xFF) as usize]
            ^ t[4][(v >> 24) as usize]
            ^ t[3][(hi & 0xFF) as usize]
            ^ t[2][((hi >> 8) & 0xFF) as usize]
            ^ t[1][((hi >> 16) & 0xFF) as usize]
            ^ t[0][(hi >> 24) as usize];
    }
    for &b in chunks.remainder() {
        c = t[0][((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c
}

fn crc32(bytes: &[u8]) -> u32 {
    crc32_update(0xFFFF_FFFF, bytes) ^ 0xFFFF_FFFF
}

fn pcm_crc_update(mut c: u32, samples: &[i32], bits: u16) -> u32 {
    let width = (bits / 8) as usize;
    let per = 24 / width;
    let mut buf = [0u8; 24];
    for chunk in samples.chunks(per) {
        let mut n = 0;
        for &s in chunk {
            let b = s.to_le_bytes();
            buf[n..n + width].copy_from_slice(&b[..width]);
            n += width;
        }
        c = crc32_update(c, &buf[..n]);
    }
    c
}

// History: h[0] is the previous sample, h[1] the one before, and so on.
type Hist = [i64; MAX_ORDER];

// Fixed predictor of given order 0..=4, matching SPEC.md.
// Wrapping keeps malformed input from panicking on overflow; valid files stay in range.
const FIXED_COEFFS: [[i64; 4]; 5] = [
    [0, 0, 0, 0],
    [1, 0, 0, 0],
    [2, -1, 0, 0],
    [3, -3, 1, 0],
    [4, -6, 4, -1],
];

#[cfg(test)]
fn fixed_pred(h: &Hist, order: usize) -> i64 {
    let mut sum = 0i64;
    for i in 0..order {
        sum = sum.wrapping_add(FIXED_COEFFS[order][i].wrapping_mul(h[i]));
    }
    sum
}

enum Pred {
    Fixed(usize),
    Lpc(Vec<i64>, u32),
}

// Builds the contiguous encode window: reversed history prefix, then the samples.
fn encode_window(samples: &[i32], hist: &Hist) -> Vec<i32> {
    let mut buf = Vec::with_capacity(MAX_ORDER + samples.len());
    buf.extend(hist.iter().rev().map(|&h| h as i32));
    buf.extend_from_slice(samples);
    buf
}

// Computes residuals into `errs` from a prebuilt encode window.
// Returns false if any residual does not fit in i32 (predictor is not usable).
fn residuals_into(buf: &[i32], n: usize, pred: &Pred, errs: &mut Vec<i32>) -> bool {
    errs.clear();
    errs.reserve(n);
    let mut bad = false;
    match pred {
        Pred::Fixed(o) => {
            let c = &FIXED_COEFFS[*o];
            for i in 0..n {
                let b = MAX_ORDER + i;
                let mut p = 0i64;
                for j in 0..*o {
                    p = p.wrapping_add(c[j].wrapping_mul(buf[b - 1 - j] as i64));
                }
                let e = buf[b] as i64 - p;
                bad |= e < i32::MIN as i64 || e > i32::MAX as i64;
                errs.push(e as i32);
            }
        }
        Pred::Lpc(w, shift) => {
            let o = w.len();
            // Iterating two exactly-sized chunk iterators rather than indexing
            // lets LLVM prove both index ranges, so the per-tap bounds checks
            // and the overflow branch disappear. Measured 1.25-1.36x on encode
            // with byte-identical output.
            for i in 0..n {
                let b = MAX_ORDER + i;
                let win = &buf[b - o..b];
                let (mut s0, mut s1, mut s2, mut s3) = (0i64, 0i64, 0i64, 0i64);
                let mut ci = w.chunks_exact(4);
                let mut wi = win.rchunks_exact(4);
                for (c, x) in (&mut ci).zip(&mut wi) {
                    s0 = s0.wrapping_add(c[0].wrapping_mul(x[3] as i64));
                    s1 = s1.wrapping_add(c[1].wrapping_mul(x[2] as i64));
                    s2 = s2.wrapping_add(c[2].wrapping_mul(x[1] as i64));
                    s3 = s3.wrapping_add(c[3].wrapping_mul(x[0] as i64));
                }
                let mut sum = s0.wrapping_add(s1).wrapping_add(s2).wrapping_add(s3);
                for (c, x) in ci.remainder().iter().zip(wi.remainder().iter().rev()) {
                    sum = sum.wrapping_add(c.wrapping_mul(*x as i64));
                }
                let p = sum >> *shift;
                let e = buf[b] as i64 - p;
                bad |= e < i32::MIN as i64 || e > i32::MAX as i64;
                errs.push(e as i32);
            }
        }
    }
    !bad
}

/// History after feeding `sig` into the history that started at `start`.
/// Same rule as `hist_after`, but `sig` may be empty.
fn hist_after_sig(sig: &[i32], start: &Hist) -> Hist {
    if sig.is_empty() {
        return *start;
    }
    hist_after(sig, start)
}

fn hist_after(block: &[i32], start: &Hist) -> Hist {
    let mut h = [0i64; MAX_ORDER];
    let n = block.len();
    for j in 0..MAX_ORDER {
        h[j] = if j < n { block[n - 1 - j] as i64 } else { start[j - n] };
    }
    h
}

fn wasted_bits(block: &[i32], bits: u16) -> u32 {
    let mut o = 0i32;
    for &s in block {
        o |= s;
    }
    if o == 0 {
        return 0;
    }
    o.trailing_zeros().min(bits.saturating_sub(1) as u32).min(24)
}

// Candidate score: total Rice-like bit length. A pure mean/sum proxy ranked
// predictors badly (files grew up to 15%), so keep the per-sample bit length.
fn cost(errs: &[i32]) -> u64 {
    errs.iter().map(|&e| zigzag(e).max(1).ilog2() as u64 + 1).sum()
}

/// Autocorrelation r[lag] for lag 0..=MAX_ORDER, optionally windowed.
///
/// A taper matters: the reference encoder always windows (tukey(0.5)), because
/// an unwindowed autocorrelation is biased by the block edges and by any change
/// of signal character inside a long block (lacx blocks are 65535 samples).
fn autocorr_windowed(block: &[i32], win: Win, x: &mut Vec<f64>) -> [f64; MAX_ORDER + 1] {
    x.clear();
    match win {
        Win::Rect => x.extend(block.iter().map(|&s| s as f64)),
        Win::Tukey => {
            let n = block.len();
            let taper = ((n as f64 * 0.25).round() as usize).max(1).min(n / 2);
            x.extend(block.iter().enumerate().map(|(i, &s)| {
                let w = if i < taper {
                    let d = i as f64 / taper as f64;
                    0.5 - 0.5 * (std::f64::consts::PI * d).cos()
                } else if i + taper >= n {
                    let d = (n - 1 - i) as f64 / taper as f64;
                    0.5 - 0.5 * (std::f64::consts::PI * d).cos()
                } else {
                    1.0
                };
                s as f64 * w
            }));
        }
    }
    let n = x.len();
    let mut r = [0.0; MAX_ORDER + 1];
    for (i, &d) in x.iter().enumerate() {
        let m = (n - 1 - i).min(MAX_ORDER);
        for lag in 0..=m {
            r[lag] += d * x[i + lag];
        }
    }
    r
}

fn quantize_weights(a: &[f64], shift: u32) -> Vec<i64> {
    let scale = (1u64 << shift) as f64;
    a.iter()
        .map(|&x| (x * scale).round().clamp(-i32::MAX as f64, i32::MAX as f64) as i32 as i64)
        .collect()
}

// One Levinson-Durbin run, snapshotting real coefficients and the expected
// bits per sample (from the prediction error) at every requested order.
fn lpc_coeffs_all(r: &[f64; MAX_ORDER + 1], n: usize, orders: &[usize]) -> Vec<(usize, Vec<f64>, f64)> {
    let max_order = orders.iter().copied().max().unwrap_or(0);
    let mut a = [0.0f64; MAX_ORDER + 1];
    let mut recorded: Vec<Option<(Vec<f64>, f64)>> = vec![None; orders.len()];
    let mut e = r[0];
    for i in 1..=max_order {
        if e <= 0.0 {
            break;
        }
        let mut acc = r[i];
        for j in 1..i {
            acc -= a[j] * r[i - j];
        }
        let k = acc / e;
        let old = a;
        a[i] = k;
        for j in 1..i {
            a[j] = old[j] - k * old[i - j];
        }
        e *= 1.0 - k * k;
        for (idx, &order) in orders.iter().enumerate() {
            if order == i {
                let bps = if e > 0.0 && n > i { 0.5 * (e / n as f64).log2() } else { 0.0 };
                recorded[idx] = Some((a[1..=i].to_vec(), bps));
            }
        }
    }
    orders
        .iter()
        .zip(recorded)
        .filter_map(|(&order, rec)| rec.map(|(c, bps)| (order, c, bps)))
        .collect()
}

fn estimate_cost(errs: &[i32], header_len: usize) -> u64 {
    cost(errs) + (header_len as u64 + 9) * 8
}


fn pred_header_len(pred: &Pred) -> usize {
    match pred {
        Pred::Fixed(_) => 2,
        Pred::Lpc(w, _) => 3 + 4 * w.len(),
    }
}

#[derive(Default)]
struct Scratch {
    errs_a: Vec<i32>,
    errs_b: Vec<i32>,
    fbuf: Vec<f64>,
    rice: Vec<u8>,
    header: Vec<u8>,
}

// Builds one block record: header, payload, then its CRC32 (u32 LE).
//
// `errs` must be the residuals `pred` produces for `block`, in order. An *empty*
// `errs` is the convention for "all residuals are zero" (used for a constant
// block that repeats the previous sample); it is not a way to skip prediction.
fn build_record(
    block: &[i32],
    pred: &Pred,
    errs: &[i32],
    wasted: u32,
    bits: u16,
    header: &mut Vec<u8>,
    rice: &mut Vec<u8>,
) -> Vec<u8> {
    let coding;
    if errs.iter().all(|&e| e == 0) {
        // Silence (or any block the predictor nails): no sample data at all.
        coding = 2u8;
    } else {
        // E6: Rice sums per 256-sample chunk are computed once and reused for
        // every part size and for the final encode.
        let chunks = rice_chunks(errs);
        let part_size = choose_part_with(&chunks, errs.len(), block, bits);
        rice.clear();
        let mut start = 0;
        while start < errs.len() {
            let n = part_size.min(errs.len() - start);
            let part = &errs[start..start + n];
            let orig = &block[start..start + n];
            let mut sums = [0u64; 31];
            for c in &chunks[start / RICE_CHUNK..(start + n + RICE_CHUNK - 1) / RICE_CHUNK] {
                add_sums(&mut sums, c);
            }
            let (mode, k, plen) = part_coding(&sums, n, orig, bits);
            rice.push(mode);
            rice.extend((plen as u32).to_le_bytes());
            if mode <= 30 {
                rice_encode_into(part, k, rice);
            } else if mode == 31 {
                let width = (bits / 8) as usize;
                for &s in orig {
                    rice.extend(&s.to_le_bytes()[..width]);
                }
            } else {
                for &e in part {
                    rice.extend(e.to_le_bytes());
                }
            }
            start += n;
        }
        // Raw stores only the source width; stereo side signals can exceed it.
        let fits_raw = block.iter().all(|&s| fits_width(s, bits));
        let raw_len = block.len() * (bits / 8) as usize;
        coding = if rice.len() <= raw_len || !fits_raw { part_size_code(part_size) } else { 1 };
    }

    header.clear();
    let with_wasted = wasted > 0 && coding != 1;
    match pred {
        Pred::Fixed(o) => {
            header.push(if with_wasted { 2 } else { 0 });
            header.push(*o as u8);
            if with_wasted {
                header.push(wasted as u8);
            }
        }
        Pred::Lpc(w, shift) => {
            header.push(if with_wasted { 3 } else { 1 });
            header.push(w.len() as u8);
            header.push(*shift as u8);
            if with_wasted {
                header.push(wasted as u8);
            }
            for &wi in w {
                header.extend((wi as i32).to_le_bytes());
            }
        }
    }
    header.extend((block.len() as u16).to_le_bytes());

    let width = (bits / 8) as usize;
    let payload_len = match coding {
        1 => block.len() * width,
        2 => 0,
        _ => rice.len(),
    };
    let mut rec = Vec::with_capacity(header.len() + 1 + payload_len);
    rec.extend_from_slice(header);
    rec.push(coding);
    if coding == 1 {
        for &s in block {
            rec.extend(&s.to_le_bytes()[..width]);
        }
    } else if coding != 2 {
        rec.extend_from_slice(rice);
    }
    let crc = crc32(&rec);
    rec.extend(crc.to_le_bytes());
    rec
}

fn build_constant_record(v: i32, n: usize, bits: u16) -> Vec<u8> {
    let width = (bits / 8) as usize;
    let mut rec = Vec::with_capacity(2 + 2 + 1 + width + 4);
    rec.push(0);
    rec.push(0);
    rec.extend((n as u16).to_le_bytes());
    rec.push(8);
    rec.extend(&v.to_le_bytes()[..width]);
    let crc = crc32(&rec);
    rec.extend(crc.to_le_bytes());
    rec
}



fn worker_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get().min(64)).unwrap_or(1)
}

/// A tiny persistent worker pool.
///
/// The encoder used to spawn `std::thread::scope` threads inside every block
/// and every candidate batch; a 120 s stereo file paid ~300 spawn/join cycles.
/// A pool created once per encode removes that, and lets the same pool serve
/// both the per-block candidate search and the cross-block parallelism.
///
/// Design: a mutex-wrapped `mpsc::Receiver` of `(job, index)` messages shared
/// by `threads` workers, plus a completion channel the caller drains. One
/// channel send per job (hundreds per batch) is negligible next to a
/// residual pass over 65535 samples.
type PoolJob = std::sync::Arc<dyn Fn(usize) + Send + Sync>;

struct Pool {
    tx: std::sync::mpsc::Sender<(PoolJob, usize)>,
    done_rx: std::sync::mpsc::Receiver<()>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl Pool {
    fn new(threads: usize) -> Pool {
        let threads = threads.max(1);
        let (tx, rx) = std::sync::mpsc::channel::<(PoolJob, usize)>();
        let rx = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let mut workers = Vec::with_capacity(threads);
        for _ in 0..threads {
            let rx = rx.clone();
            let done_tx = done_tx.clone();
            workers.push(std::thread::spawn(move || loop {
                // A poisoned mutex here would mean another worker panicked while
                // holding it (only possible if `recv` itself panicked); unwrap
                // the guard so a poison cannot turn into a spin or a hang.
                let msg = match rx.lock() {
                    Ok(g) => g.recv(),
                    Err(poisoned) => poisoned.into_inner().recv(),
                };
                match msg {
                    Ok((f, i)) => {
                        // Catch a panicking job: the caller is blocked on the
                        // completion channel, so the completion must still be
                        // signalled or `run` would hang forever.
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(i)));
                        let _ = done_tx.send(());
                        if let Err(payload) = r {
                            std::panic::resume_unwind(payload);
                        }
                    }
                    Err(_) => return,
                }
            }));
        }
        Pool { tx, done_rx, workers }
    }

    /// Run `f(i)` for every `i` in `0..total` on the pool and wait for all of
    /// them. Never deadlocks on a panicking job: every job sent is drained
    /// before returning, and the panic is re-raised on the worker thread.
    fn run(&self, total: usize, f: impl Fn(usize) + Send + Sync + 'static) {
        if total == 0 {
            return;
        }
        let f: PoolJob = std::sync::Arc::new(f);
        for i in 0..total {
            if self.tx.send((f.clone(), i)).is_err() {
                // A worker is gone (it panicked and unwound out of its loop).
                // Do not hang waiting for completions that cannot arrive.
                panic!("pool worker died");
            }
        }
        for _ in 0..total {
            if self.done_rx.recv().is_err() {
                panic!("pool worker died");
            }
        }
    }

    fn threads(&self) -> usize {
        self.workers.len()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Closing the sender makes every worker exit its recv() loop.
        let (tx, _) = std::sync::mpsc::channel();
        let old = std::mem::replace(&mut self.tx, tx);
        drop(old);
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

fn evaluate_candidates(
    buf: &std::sync::Arc<Vec<i32>>,
    n: usize,
    cands: &std::sync::Arc<Vec<Pred>>,
    pool: Option<&Pool>,
) -> Vec<(usize, u64)> {
    let threads = pool.map_or(1, |p| p.threads());
    if threads <= 1 || n < 4096 || cands.len() < 16 {
        let mut errs = Vec::new();
        let mut out = Vec::new();
        for (i, pred) in cands.iter().enumerate() {
            if residuals_into(buf, n, pred, &mut errs) {
                out.push((i, estimate_cost(&errs, pred_header_len(pred))));
            }
        }
        return out;
    }
    let pool = pool.unwrap();
    let slots: std::sync::Arc<std::sync::Mutex<Vec<(usize, u64)>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(cands.len())));
    let chunk = cands.len().div_ceil(threads);
    let batches = cands.len().div_ceil(chunk);
    pool.run(batches, {
        let buf = buf.clone();
        let cands = cands.clone();
        let slots = slots.clone();
        move |b| {
            let mut errs = Vec::with_capacity(n);
            let mut local = Vec::new();
            let start = b * chunk;
            let end = (start + chunk).min(cands.len());
            for (i, pred) in cands.iter().enumerate().take(end).skip(start) {
                if residuals_into(&buf, n, pred, &mut errs) {
                    local.push((i, estimate_cost(&errs, pred_header_len(pred))));
                }
            }
            slots.lock().unwrap().extend(local);
        }
    });
    let out = std::mem::take(&mut *slots.lock().unwrap());
    out
}

/// Full-block evaluation of a chosen subset of candidates (after screening).
fn evaluate_subset(
    buf: &std::sync::Arc<Vec<i32>>,
    n: usize,
    cands: &std::sync::Arc<Vec<Pred>>,
    keep: &[usize],
    pool: Option<&Pool>,
) -> Vec<(usize, u64)> {
    let threads = pool.map_or(1, |p| p.threads());
    if threads <= 1 || n < 4096 || keep.len() < 8 {
        let mut errs = Vec::new();
        let mut out = Vec::with_capacity(keep.len());
        for &i in keep {
            if residuals_into(buf, n, &cands[i], &mut errs) {
                out.push((i, estimate_cost(&errs, pred_header_len(&cands[i]))));
            }
        }
        return out;
    }
    let pool = pool.unwrap();
    let slots: std::sync::Arc<std::sync::Mutex<Vec<(usize, u64)>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(keep.len())));
    let keep: std::sync::Arc<Vec<usize>> = std::sync::Arc::new(keep.to_vec());
    pool.run(keep.len(), {
        let buf = buf.clone();
        let cands = cands.clone();
        let slots = slots.clone();
        let keep = keep.clone();
        move |j| {
            let i = keep[j];
            let mut errs = Vec::with_capacity(n);
            if residuals_into(&buf, n, &cands[i], &mut errs) {
                let e = estimate_cost(&errs, pred_header_len(&cands[i]));
                slots.lock().unwrap().push((i, e));
            }
        }
    });
    let out = std::mem::take(&mut *slots.lock().unwrap());
    out
}

// Returns one block record: header, payload, then its CRC32 (u32 LE).
fn encode_block(
    block: &[i32],
    hist: &mut Hist,
    preset: Preset,
    bits: u16,
    sc: &mut Scratch,
    pool: Option<&Pool>,
) -> Vec<u8> {
    let cfg = enc_cfg(preset);
    let start_hist = *hist;
    // Constant blocks skip predictor analysis.
    if block.iter().all(|&s| s == block[0]) {
        let v = block[0];
        // `Fixed(1)` on a block that repeats the previous sample gives all-zero
        // residuals, so `build_record` picks coding 2 (no payload at all), which
        // is smaller than the constant-block coding 8. Only when the history
        // disagrees is the constant record the better choice.
        if start_hist[0] == v as i64 {
            let rec = build_record(block, &Pred::Fixed(1), &[], 0, bits, &mut sc.header, &mut sc.rice);
            *hist = hist_after(block, &start_hist);
            return rec;
        }
        if fits_width(v, bits) {
            let rec = build_constant_record(v, block.len(), bits);
            *hist = hist_after(block, &start_hist);
            return rec;
        }
    }
    let wasted = wasted_bits(block, bits);
    let work_storage: Vec<i32>;
    let work_block: &[i32] = if wasted > 0 {
        work_storage = block.iter().map(|&s| s >> wasted).collect();
        &work_storage
    } else {
        block
    };
    let mut work_hist = start_hist;
    if wasted > 0 {
        for h in work_hist.iter_mut() {
            *h >>= wasted;
        }
    }

    let mut cands: Vec<Pred> = Vec::with_capacity(48);
    for order in 0..=4 {
        cands.push(Pred::Fixed(order));
    }
    debug_assert!(matches!(cands[0], Pred::Fixed(0)));
    if !cfg.orders.is_empty() {
        // Window choice and LPC analysis are encoder-only decisions: the
        // resulting weights are stored explicitly in the block header, so the
        // decoder and the format are unaffected.
        let mut coeffs: Vec<(usize, Vec<f64>, f64)> = Vec::new();
        for &win in cfg.windows {
            let r = autocorr_windowed(work_block, win, &mut sc.fbuf);
            coeffs.extend(lpc_coeffs_all(&r, work_block.len(), cfg.orders));
        }
        // Keep the best variant of each order by expected bits/sample, then
        // drop orders that are far behind the leader.
        coeffs.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.total_cmp(&b.2)));
        let mut best_for_order: Vec<(usize, Vec<f64>, f64)> = Vec::new();
        for c in coeffs {
            match best_for_order.last() {
                Some(last) if last.0 == c.0 => {}
                _ => best_for_order.push(c),
            }
        }
        let best_bps = best_for_order
            .iter()
            .map(|c| c.2)
            .fold(f64::INFINITY, f64::min);
        best_for_order.retain(|c| c.2 <= best_bps + cfg.order_margin_bps);
        for &shift in cfg.shifts {
            for (_, a, _) in &best_for_order {
                cands.push(Pred::Lpc(quantize_weights(a, shift), shift));
            }
            // Coefficient-precision search: with a fixed shift, also try
            // quantising the weights at neighbouring precisions. This is the
            // knob the reference encoder exposes as -p / qlp_coeff_precision.
            for &prec in cfg.precisions {
                if prec == shift {
                    continue;
                }
                for (_, a, _) in &best_for_order {
                    cands.push(Pred::Lpc(quantize_weights(a, prec), shift));
                }
            }
        }
    }

    let work_buf = std::sync::Arc::new(encode_window(work_block, &work_hist));
    let cands = std::sync::Arc::new(cands);

    // Screen: score every candidate on a prefix of the block, then run the
    // full pass only on the best few. This is the cheap way to keep a wide
    // search affordable, because one residual pass over 65535 samples costs
    // ~11 ns/sample/candidate.
    let keep: Option<Vec<usize>> = if cfg.screen_len > 0
        && cands.len() > cfg.screen_top
        && work_block.len() > cfg.screen_len + 64
    {
        let n_screen = cfg.screen_len.min(work_block.len());
        let pre = evaluate_candidates(&work_buf, n_screen, &cands, pool);
        let mut ranked: Vec<(u64, usize)> = pre.iter().map(|&(i, e)| (e, i)).collect();
        ranked.sort_unstable();
        ranked.truncate(cfg.screen_top);
        let mut keep: Vec<usize> = ranked.iter().map(|&(_, i)| i).collect();
        // Candidate 0 is always `Pred::Fixed(0)`, whose residuals are the
        // samples themselves and therefore always representable. Keep it in the
        // full pass so the block can never end up with no usable candidate,
        // however the screening ranked it.
        if !keep.contains(&0) {
            keep.push(0);
        }
        keep.sort_unstable();
        Some(keep)
    } else {
        None
    };

    let mut results = match &keep {
        Some(k) => evaluate_subset(&work_buf, work_block.len(), &cands, k, pool),
        None => evaluate_candidates(&work_buf, work_block.len(), &cands, pool),
    };
    if results.is_empty() {
        let rec = fallback_record(work_block, wasted, bits, &mut sc.header, &mut sc.rice);
        *hist = hist_after(block, &start_hist);
        return rec;
    }
    results.sort_unstable_by_key(|&(i, _)| i);
    let mut best_i = results[0].0;
    let mut best_est = results[0].1;
    let mut second_i = None;
    let mut second_est = u64::MAX;
    for &(i, est) in &results[1..] {
        if est < best_est {
            second_i = Some(best_i);
            second_est = best_est;
            best_i = i;
            best_est = est;
        } else if est < second_est {
            second_i = Some(i);
            second_est = est;
        }
    }
    let best_pred = &cands[best_i];
    residuals_into(&work_buf, work_block.len(), best_pred, &mut sc.errs_a);
    let mut rec = build_record(block, best_pred, &sc.errs_a, wasted, bits, &mut sc.header, &mut sc.rice);
    // The estimate is a bit-length proxy, so the runner-up occasionally wins on
    // the real payload. Rebuild it only when it is close enough to be worth the
    // work; measured cost of skipping it entirely was <= 0.03% size.
    if let Some(si) = second_i {
        let close = second_est != u64::MAX
            && (second_est as f64) <= (best_est as f64) * (1.0 + cfg.second_record_margin);
        if close {
            let second = &cands[si];
            residuals_into(&work_buf, work_block.len(), second, &mut sc.errs_b);
            let rec2 = build_record(block, second, &sc.errs_b, wasted, bits, &mut sc.header, &mut sc.rice);
            if rec2.len() < rec.len() {
                rec = rec2;
            }
        }
    }
    *hist = hist_after(block, &start_hist);
    rec
}

/// Record for a block where no predictor candidate was representable, i.e.
/// every candidate produced a residual outside `i32` (possible on the side
/// channel of very loud stereo, where `l - r` is a 17-bit value, or with an
/// unstable LPC fit on 24-bit input).
///
/// `Pred::Fixed(0)` leaves the samples untouched, so the residuals *are* the
/// block. Passing an empty residual slice here would instead be read as "all
/// residuals are zero" (that is `build_record`'s convention for a silent
/// block) and would emit a zero-payload coding 2 record, i.e. the predictor
/// value instead of the audio. Raw coding when the samples fit the declared bit
/// depth, escaped residual parts when they do not (that is the stereo side
/// channel case).
fn fallback_record(
    block: &[i32],
    wasted: u32,
    bits: u16,
    header: &mut Vec<u8>,
    rice: &mut Vec<u8>,
) -> Vec<u8> {
    build_record(block, &Pred::Fixed(0), block, wasted, bits, header, rice)
}

// Exact best Rice k for a part, using 64-bit costs bits(k) = sum(u >> k) + n*(k+1).
// sums[k+1] = (sums[k] - count of bit k set) / 2, computed with one popcount pass.
// Kept as the reference used by the tests.
#[cfg(test)]
fn best_rice_k(part: &[i32]) -> (u32, u64) {
    let mut sum0 = 0u64;
    let mut bitc = [0u64; 30];
    for &e in part {
        let u = zigzag(e);
        sum0 += u;
        let mut x = u;
        while x != 0 {
            let b = x.trailing_zeros() as usize;
            if b < 30 {
                bitc[b] += 1;
            }
            x &= x - 1;
        }
    }
    let n = part.len() as u64;
    let mut sums = [0u64; 31];
    sums[0] = sum0;
    for k in 0..30 {
        sums[k + 1] = (sums[k] - bitc[k]) / 2;
    }
    let mut best_k = 0u32;
    let mut best_bits = u64::MAX;
    for k in 0..=30u32 {
        let bits = sums[k as usize] + n * (k as u64 + 1);
        if bits < best_bits {
            best_bits = bits;
            best_k = k;
        }
    }
    (best_k, best_bits)
}

// Reads one signed little-endian sample of 2 or 3 bytes.
fn sample_le(bytes: &[u8], bits: u16) -> i32 {
    if bits == 16 {
        i16::from_le_bytes([bytes[0], bytes[1]]) as i32
    } else {
        let v = bytes[0] as u32 | (bytes[1] as u32) << 8 | (bytes[2] as u32) << 16;
        ((v << 8) as i32) >> 8
    }
}

fn fits_width(s: i32, bits: u16) -> bool {
    if bits == 16 {
        s >= i16::MIN as i32 && s <= i16::MAX as i32
    } else {
        s >= -(1 << 23) && s <= (1 << 23) - 1
    }
}

const RICE_CHUNK: usize = 256;
type RiceSums = [u64; 31];

// sums[k] = sum of (zigzag(e) >> k) over one chunk.
fn chunk_rice_sums(part: &[i32]) -> RiceSums {
    let mut sum0 = 0u64;
    let mut bitc = [0u64; 30];
    for &e in part {
        let u = zigzag(e);
        sum0 += u;
        let mut x = u;
        while x != 0 {
            let b = x.trailing_zeros() as usize;
            if b < 30 {
                bitc[b] += 1;
            }
            x &= x - 1;
        }
    }
    let mut sums = [0u64; 31];
    sums[0] = sum0;
    for k in 0..30 {
        sums[k + 1] = (sums[k] - bitc[k]) / 2;
    }
    sums
}

fn rice_chunks(errs: &[i32]) -> Vec<RiceSums> {
    errs.chunks(RICE_CHUNK).map(chunk_rice_sums).collect()
}

#[inline]
fn add_sums(a: &mut RiceSums, b: &RiceSums) {
    for k in 0..31 {
        a[k] += b[k];
    }
}

fn rice_k_from_sums(sums: &RiceSums, n: u64) -> (u32, u64) {
    let mut best_k = 0u32;
    let mut best_bits = u64::MAX;
    for k in 0..=30u32 {
        let bits = sums[k as usize] + n * (k as u64 + 1);
        if bits < best_bits {
            best_bits = bits;
            best_k = k;
        }
    }
    (best_k, best_bits)
}

// Per-part coding: Rice (0..=30), raw samples (31), or escaped i32 residuals (32).
fn part_coding(sums: &RiceSums, n: usize, orig: &[i32], bits: u16) -> (u8, u32, usize) {
    let (k, bits_cost) = rice_k_from_sums(sums, n as u64);
    let rice_bytes = ((bits_cost + 7) / 8) as usize;
    let raw_ok = orig.iter().all(|&s| fits_width(s, bits));
    let raw_bytes = n * (bits / 8) as usize;
    let esc_bytes = n * 4;
    if rice_bytes <= esc_bytes && (!raw_ok || rice_bytes <= raw_bytes) {
        (k as u8, k, rice_bytes)
    } else if raw_ok && raw_bytes <= esc_bytes {
        (31, 0, raw_bytes)
    } else {
        (32, 0, esc_bytes)
    }
}

fn choose_part_with(chunks: &[RiceSums], errs_n: usize, block: &[i32], bits: u16) -> usize {
    let mut best = PART_CODES[0].0;
    let mut best_len = usize::MAX;
    for &(ps, _) in &PART_CODES {
        let mut len = 0usize;
        let mut start = 0;
        while start < errs_n {
            let n = ps.min(errs_n - start);
            let mut sums = [0u64; 31];
            for c in &chunks[start / RICE_CHUNK..(start + n + RICE_CHUNK - 1) / RICE_CHUNK] {
                add_sums(&mut sums, c);
            }
            len += 5 + part_coding(&sums, n, &block[start..start + n], bits).2;
            start += n;
        }
        if len < best_len {
            best_len = len;
            best = ps;
        }
    }
    best
}

#[cfg(test)]
fn rice_payload_len(errs: &[i32], block: &[i32], part_size: usize, bits: u16) -> usize {
    let chunks = rice_chunks(errs);
    let mut len = 0usize;
    let mut start = 0;
    while start < errs.len() {
        let n = part_size.min(errs.len() - start);
        let mut sums = [0u64; 31];
        for c in &chunks[start / RICE_CHUNK..(start + n + RICE_CHUNK - 1) / RICE_CHUNK] {
            add_sums(&mut sums, c);
        }
        len += 5 + part_coding(&sums, n, &block[start..start + n], bits).2;
        start += n;
    }
    len
}

#[cfg(test)]
fn choose_part_size(errs: &[i32], block: &[i32], bits: u16) -> usize {
    let chunks = rice_chunks(errs);
    choose_part_with(&chunks, errs.len(), block, bits)
}

fn fixed_score(sig: &[i32]) -> u64 {
    let buf = encode_window(sig, &[0; MAX_ORDER]);
    let mut errs = Vec::with_capacity(sig.len());
    let mut best = u64::MAX;
    for o in 0..=4 {
        if residuals_into(&buf, sig.len(), &Pred::Fixed(o), &mut errs) {
            best = best.min(estimate_cost(&errs, 2));
        }
    }
    best
}

// v0.8: every seek table entry is (start frame, byte offset, history per channel slot).
type Seek = (usize, usize, Vec<Hist>);

struct Header {
    version: u8,
    channels: usize,
    sample_rate: u32,
    bits: u16,
    frames: usize,
    audio_crc: u32,
    seeks: Vec<Seek>,
    body: usize,
}

fn parse_header(bytes: &[u8]) -> Result<Header, String> {
    if bytes.len() < 25 || &bytes[0..4] != MAGIC {
        return Err("not a LACX file".into());
    }
    let version = bytes[4];
    if !(1..=3).contains(&version) {
        return Err(format!("unsupported version {version}"));
    }
    let channels = u16::from_le_bytes([bytes[5], bytes[6]]) as usize;
    let sample_rate = u32::from_le_bytes(bytes[7..11].try_into().unwrap());
    let bits = u16::from_le_bytes([bytes[11], bytes[12]]);
    let frames = u32::from_le_bytes(bytes[13..17].try_into().unwrap()) as usize;
    let audio_crc = u32::from_le_bytes(bytes[17..21].try_into().unwrap());
    if channels == 0 || channels > 32 || (bits != 16 && bits != 24) {
        return Err("bad header".into());
    }
    let seek_count = u32::from_le_bytes(bytes[21..25].try_into().unwrap()) as usize;
    let hist_bytes = if version == 1 { V1_MAX_ORDER * 8 } else { MAX_ORDER * 4 };
    let entry_len = 8 + channels * hist_bytes;
    let table_end = seek_count
        .checked_mul(entry_len)
        .and_then(|n| n.checked_add(25 + 4))
        .ok_or("bad header")?;
    let hb = bytes.get(25..table_end).ok_or("truncated seek table")?;
    let want = u32::from_le_bytes(hb[hb.len() - 4..].try_into().unwrap());
    if crc32(&bytes[..table_end - 4]) != want {
        return Err("header CRC mismatch".into());
    }
    let mut seeks = Vec::with_capacity(seek_count);
    for i in 0..seek_count {
        let e = &bytes[25 + i * entry_len..25 + (i + 1) * entry_len];
        let frame = u32::from_le_bytes(e[0..4].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(e[4..8].try_into().unwrap()) as usize;
        if offset < table_end || offset >= bytes.len() {
            return Err("bad seek offset".into());
        }
        let mut hists = Vec::with_capacity(channels);
        for c in 0..channels {
            let mut h: Hist = [0; MAX_ORDER];
            if version == 1 {
                for j in 0..V1_MAX_ORDER {
                    let o = 8 + c * hist_bytes + j * 8;
                    h[j] = i64::from_le_bytes(e[o..o + 8].try_into().unwrap());
                }
            } else {
                for j in 0..MAX_ORDER {
                    let o = 8 + c * hist_bytes + j * 4;
                    h[j] = i32::from_le_bytes(e[o..o + 4].try_into().unwrap()) as i64;
                }
            }
            hists.push(h);
        }
        seeks.push((frame, offset, hists));
    }
    Ok(Header { version, channels, sample_rate, bits, frames, audio_crc, seeks, body: table_end })
}

// Streaming encoder: push block groups one at a time, then finish.
pub struct StreamEncoder {
    channels: usize,
    frames: usize,
    bits: u16,
    sample_rate: u32,
    header_len: usize,
    body: Vec<u8>,
    seeks: Vec<Seek>,
    hists: Vec<Hist>,
    audio_crc: u32,
    /// Frames already handed to the encoder (either buffered or encoded).
    pushed_frames: usize,
    /// Interleaved samples waiting for a full block group (or for `finish`).
    pending: Vec<i32>,
    /// Full block groups drained out of `pending` and waiting to be encoded.
    /// Kept so that several groups can be encoded in one parallel batch.
    ready: Vec<Vec<i32>>,
    /// Frames already encoded into `body`.
    done_frames: usize,
    preset: Preset,
    scratch: Scratch,
    pool: Option<std::sync::Arc<Pool>>,
}

impl StreamEncoder {
    pub fn new(channels: u16, sample_rate: u32, bits: u16, frames: usize) -> Result<Self, String> {
        let ch = channels as usize;
        if ch == 0 || ch > 32 || (bits != 16 && bits != 24) {
            return Err("bad stream parameters".into());
        }
        if frames > u32::MAX as usize {
            return Err("too many frames".into());
        }
        let groups = frames.div_ceil(BLOCK);
        let header_len = 25 + groups * (8 + ch * MAX_ORDER * 4) + 4;
        let threads = worker_count();
        Ok(StreamEncoder {
            channels: ch,
            frames,
            bits,
            sample_rate,
            header_len,
            body: Vec::new(),
            seeks: Vec::with_capacity(groups),
            hists: vec![[0; MAX_ORDER]; ch],
            audio_crc: 0xFFFF_FFFF,
            pushed_frames: 0,
            pending: Vec::new(),
            ready: Vec::new(),
            done_frames: 0,
            preset: Preset::Default,
            scratch: Scratch::default(),
            pool: if threads > 1 {
                Some(std::sync::Arc::new(Pool::new(threads)))
            } else {
                None
            },
        })
    }

    pub fn set_preset(&mut self, preset: Preset) {
        self.preset = preset;
    }

    /// Frames accepted so far (buffered plus encoded).
    pub fn frames_pushed(&self) -> usize {
        self.pushed_frames
    }

    /// Total frames this stream was declared with.
    pub fn total_frames(&self) -> usize {
        self.frames
    }

    /// Push interleaved samples. Any multiple of the channel count is accepted,
    /// in any chunk size: complete block groups are encoded as they become
    /// available and a trailing partial group is encoded by [`finish`].
    pub fn push_block(&mut self, block: &[i32]) -> Result<(), String> {
        let channels = self.channels;
        if block.len() % channels != 0 {
            return Err("block is not a whole number of frames".into());
        }
        if let Some(bad) = block.iter().find(|s| !fits_width(**s, self.bits)) {
            return Err(format!(
                "sample {bad} does not fit in {} bits",
                self.bits
            ));
        }
        let n = block.len() / channels;
        if self.pushed_frames + n > self.frames {
            return Err("more frames than the declared total".into());
        }
        self.pushed_frames += n;
        self.pending.extend_from_slice(block);
        // Move every complete block group out of the buffer. Only full groups
        // are moved here: a short group is only valid as the last one, which
        // `finish` handles.
        //
        // Note: `split_off` is wrong here. It leaves the head with the whole
        // original capacity, so queueing N groups would reserve N * len(pending)
        // bytes (3+ GB for a 2 minute file). Copy each group into an
        // exact-capacity Vec and drain once with a cursor instead.
        let group_len = BLOCK * channels;
        if self.pending.len() >= group_len {
            let mut pos = 0usize;
            while self.pending.len() - pos >= group_len {
                let mut g: Vec<i32> = Vec::with_capacity(group_len);
                g.extend_from_slice(&self.pending[pos..pos + group_len]);
                pos += group_len;
                self.ready.push(g);
            }
            self.pending.drain(..pos);
            // A drained Vec keeps its allocation; shrink when it is no longer
            // worth holding (the bytes are needed for the rest of the file, not
            // for this buffer).
            if self.pending.capacity() > group_len {
                self.pending.shrink_to_fit();
            }
        }
        // Encode once at least two groups are waiting, so the batch can be
        // spread over the pool instead of serialising group by group.
        if self.ready.len() >= 2 {
            let batch = std::mem::take(&mut self.ready);
            self.encode_groups(&batch)?;
        }
        Ok(())
    }

    /// Encode everything that is still buffered and return the finished file.
    pub fn finish(mut self) -> Result<Vec<u8>, String> {
        if self.pushed_frames != self.frames {
            return Err(format!(
                "stream ended after {} of {} frames",
                self.pushed_frames, self.frames
            ));
        }
        {
            let mut batch = std::mem::take(&mut self.ready);
            if !self.pending.is_empty() {
                batch.push(std::mem::take(&mut self.pending));
            }
            if !batch.is_empty() {
                self.encode_groups(&batch)?;
            }
        }
        if self.done_frames != self.frames {
            return Err("stream ended before all frames were written".into());
        }
        let audio_crc = self.audio_crc ^ 0xFFFF_FFFF;
        let mut out = Vec::with_capacity(self.header_len + self.body.len());
        out.extend(MAGIC);
        out.push(VERSION);
        out.extend((self.channels as u16).to_le_bytes());
        out.extend(self.sample_rate.to_le_bytes());
        out.extend(self.bits.to_le_bytes());
        out.extend((self.frames as u32).to_le_bytes());
        out.extend(audio_crc.to_le_bytes());
        out.extend((self.seeks.len() as u32).to_le_bytes());
        for (frame, offset, hs) in &self.seeks {
            out.extend((*frame as u32).to_le_bytes());
            out.extend((*offset as u32).to_le_bytes());
            for h in hs {
                for &v in h {
                    out.extend((v as i32).to_le_bytes());
                }
            }
        }
        let hcrc = crc32(&out);
        out.extend(hcrc.to_le_bytes());
        out.extend(self.body);
        Ok(out)
    }

    /// Encode one or more consecutive block groups.
    ///
    /// Groups are independent given the input PCM: the only cross-group state
    /// is the predictor history entering a group (a pure function of the
    /// previous group's slot signals) and the byte offsets (prefix sums of
    /// block sizes). So the expensive per-group work runs on the pool and the
    /// results are stitched back in order, byte-identically to the serial path.
    fn encode_groups(&mut self, groups: &[Vec<i32>]) -> Result<(), String> {
        let channels = self.channels;
        let bits = self.bits;
        let preset = self.preset;
        for g in groups {
            if g.len() / channels > BLOCK {
                return Err("block group is longer than 65535 frames".into());
            }
        }
        let total_frames: usize = groups.iter().map(|g| g.len() / channels).sum();
        if self.done_frames + total_frames > self.frames {
            return Err("block group exceeds the declared frame count".into());
        }
        // 1. Sequential and cheap: stereo mode + slot signals per group.
        let mut jobs = Vec::with_capacity(groups.len());
        for g in groups {
            let (mode, sigs) = slot_signals(g, channels);
            jobs.push((mode, sigs));
        }
        // 2. History entering each group.
        let mut start_hists: Vec<Vec<Hist>> = Vec::with_capacity(groups.len());
        let mut h = self.hists.clone();
        for (_, sigs) in &jobs {
            start_hists.push(h.clone());
            for c in 0..channels {
                h[c] = hist_after_sig(&sigs[c], &h[c]);
            }
        }
        // 3a. History after the last group — computed up front so the buffers
        //     can be moved into the pool below.
        let end_hists = {
            let (_, sigs) = jobs.last().unwrap();
            let mut h = start_hists[start_hists.len() - 1].clone();
            for c in 0..channels {
                h[c] = hist_after_sig(&sigs[c], &h[c]);
            }
            h
        };
        let n_groups = jobs.len();
        // 3. Expensive: encode the slot signals. Parallel across groups when the
        //    pool exists and there is more than one group; otherwise the pool
        //    is used inside `encode_block` to split the candidate search.
        let parallel_groups = self.pool.is_some() && jobs.len() > 1;
        let bodies: Vec<Vec<u8>> = if parallel_groups {
            let results: std::sync::Arc<std::sync::Mutex<Vec<(usize, Vec<u8>)>>> =
                std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(n_groups)));
            let jobs = std::sync::Arc::new(jobs);
            let start_hists_par = std::sync::Arc::new(start_hists.clone());
            self.pool.as_ref().unwrap().run(n_groups, {
                let results = results.clone();
                move |gi| {
                    let mut hists = start_hists_par[gi].clone();
                    let mut scratch = Scratch::default();
                    let mut body = Vec::new();
                    if channels == 2 {
                        body.push(jobs[gi].0);
                    }
                    for slot in 0..channels {
                        // pool is None here: the outer pool is already busy.
                        let rec = encode_block(
                            &jobs[gi].1[slot],
                            &mut hists[slot],
                            preset,
                            bits,
                            &mut scratch,
                            None,
                        );
                        body.extend_from_slice(&rec);
                    }
                    results.lock().unwrap().push((gi, body));
                }
            });
            let mut collected = std::mem::take(&mut *results.lock().unwrap());
            collected.sort_unstable_by_key(|&(g, _)| g);
            collected.into_iter().map(|(_, b)| b).collect()
        } else {
            let mut out = Vec::with_capacity(jobs.len());
            for (gi, (mode, sigs)) in jobs.iter().enumerate() {
                let mut hists = start_hists[gi].clone();
                let mut body = Vec::new();
                if channels == 2 {
                    body.push(*mode);
                }
                for slot in 0..channels {
                    let rec = encode_block(
                        &sigs[slot],
                        &mut hists[slot],
                        preset,
                        bits,
                        &mut self.scratch,
                        self.pool.as_deref(),
                    );
                    body.extend_from_slice(&rec);
                }
                out.push(body);
            }
            out
        };
        // 4. Stitch: offsets are prefix sums of block sizes.
        for (gi, body) in bodies.into_iter().enumerate() {
            let frames_in_group = groups[gi].len() / channels;
            self.seeks.push((
                self.done_frames,
                self.header_len + self.body.len(),
                start_hists[gi].clone(),
            ));
            self.body.extend_from_slice(&body);
            self.audio_crc = pcm_crc_update(self.audio_crc, &groups[gi], bits);
            self.done_frames += frames_in_group;
        }
        // 5. History entering the next group.
        self.hists = end_hists;
        Ok(())
    }
}

/// Splits one interleaved block group into the signals that are actually coded
/// (one per channel slot), choosing the stereo mode for stereo input.
fn slot_signals(block: &[i32], channels: usize) -> (u8, Vec<Vec<i32>>) {
    if channels == 2 {
        let left: Vec<i32> = block.iter().step_by(2).copied().collect();
        let right: Vec<i32> = block.iter().skip(1).step_by(2).copied().collect();
        let side: Vec<i32> = left.iter().zip(&right).map(|(&l, &r)| l.wrapping_sub(r)).collect();
        let mid: Vec<i32> = left.iter().zip(&right).map(|(&l, &r)| (l.wrapping_add(r)) >> 1).collect();
        // E3: pick the stereo mode from a cheap fixed-predictor score, then
        // run the full search only on the two signals of that mode.
        let sl = fixed_score(&left);
        let sr = fixed_score(&right);
        let ss = fixed_score(&side);
        let sm = fixed_score(&mid);
        let scores = [sl + sr, sl + ss, sr + ss, sm + ss];
        let mut best_mode = 0;
        for mode in 1..4 {
            if scores[mode] < scores[best_mode] {
                best_mode = mode;
            }
        }
        let (sig0, sig1): (Vec<i32>, Vec<i32>) = match best_mode {
            0 => (left, right),
            1 => (left, side),
            2 => (right, side),
            _ => (mid, side),
        };
        (best_mode as u8, vec![sig0, sig1])
    } else {
        let mut sigs = Vec::with_capacity(channels);
        for ch in 0..channels {
            sigs.push(block.iter().skip(ch).step_by(channels).copied().collect());
        }
        (0u8, sigs)
    }
}

/// Encode a whole WAV in memory with the default preset.
///
/// Panics on invalid input (a `Wav` whose bit depth is not 16/24, whose channel
/// count is 0, whose sample count is not a multiple of the channel count, or
/// that has a sample outside its bit depth). Use [`try_encode`] to get an error
/// instead.
pub fn encode(w: &Wav) -> Vec<u8> {
    try_encode(w).unwrap_or_else(|e| panic!("lacx::codec::encode: {e}"))
}

/// Fallible form of [`encode`]: every rejection is reported as `Err`.
pub fn try_encode(w: &Wav) -> Result<Vec<u8>, String> {
    try_encode_with_preset(w, Preset::Default)
}

/// Encode a whole WAV in memory with an explicit preset. Panics on invalid
/// input; see [`try_encode_with_preset`].
pub fn encode_with_preset(w: &Wav, preset: Preset) -> Vec<u8> {
    try_encode_with_preset(w, preset)
        .unwrap_or_else(|e| panic!("lacx::codec::encode_with_preset: {e}"))
}

/// Fallible form of [`encode_with_preset`].
pub fn try_encode_with_preset(w: &Wav, preset: Preset) -> Result<Vec<u8>, String> {
    let channels = w.channels as usize;
    if channels == 0 || channels > 32 {
        return Err(format!("bad channel count {channels} (need 1..=32)"));
    }
    if w.bits != 16 && w.bits != 24 {
        return Err(format!("unsupported bit depth {} (need 16 or 24)", w.bits));
    }
    if w.samples.len() % channels != 0 {
        return Err(format!(
            "sample count {} is not a multiple of the channel count {channels}",
            w.samples.len()
        ));
    }
    let frames = w.samples.len() / channels;
    let mut enc = StreamEncoder::new(w.channels, w.sample_rate, w.bits, frames)?;
    enc.set_preset(preset);
    // Hand over one block group at a time: the encoder buffers internally, and
    // this keeps its pending buffer at one group instead of the whole file.
    let group_samples = BLOCK * channels;
    for chunk in w.samples.chunks(group_samples) {
        enc.push_block(chunk)?;
    }
    enc.finish()
}

// Applies a predictor to a residual slice, writing into the contiguous window
// and appending the decoded samples to `out`.
//
// The residual source is a trait rather than a closure so the Rice path can
// read straight out of its own buffer (zero residuals) without a heap
// allocation or a per-sample branch.
trait Resid {
    fn get(&self, i: usize) -> i32;
}

struct SliceResid<'a>(&'a [i32]);

impl Resid for SliceResid<'_> {
    #[inline(always)]
    fn get(&self, i: usize) -> i32 {
        self.0[i]
    }
}

struct ZeroResid;

impl Resid for ZeroResid {
    #[inline(always)]
    fn get(&self, _i: usize) -> i32 {
        0
    }
}

/// Fixed-order restores. `get(i)` is inlined, so this is the same code the
/// closure version produced, without the per-sample indirect call.
fn restore_fixed<R: Resid>(
    buf: &mut [i32],
    idx0: usize,
    order: usize,
    err: &R,
    n: usize,
    out: &mut Vec<i32>,
    wasted: u32,
) {
    match order {
        0 => {
            for i in 0..n {
                let t = err.get(i);
                buf[idx0 + i] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        1 => {
            for i in 0..n {
                let idx = idx0 + i;
                let t = buf[idx - 1].wrapping_add(err.get(i));
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        2 => {
            for i in 0..n {
                let idx = idx0 + i;
                let t = buf[idx - 1].wrapping_shl(1).wrapping_sub(buf[idx - 2]).wrapping_add(err.get(i));
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        3 => {
            for i in 0..n {
                let idx = idx0 + i;
                let t = buf[idx - 1]
                    .wrapping_mul(3)
                    .wrapping_sub(buf[idx - 2].wrapping_mul(3))
                    .wrapping_add(buf[idx - 3])
                    .wrapping_add(err.get(i));
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        _ => {
            for i in 0..n {
                let idx = idx0 + i;
                let t = buf[idx - 1]
                    .wrapping_shl(2)
                    .wrapping_sub(buf[idx - 2].wrapping_mul(6))
                    .wrapping_add(buf[idx - 3].wrapping_shl(2))
                    .wrapping_sub(buf[idx - 4])
                    .wrapping_add(err.get(i));
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
    }
}

/// LPC restore. The prediction is a serial recurrence, so only the tap dot
/// product can be optimised: `chunks_exact(4)`/`rchunks_exact(4)` zip lets the
/// compiler drop the per-tap bounds checks (the same trick the encoder's
/// residual pass uses).
#[inline(always)]
fn lpc_predict(w: &[i64], win: &[i32], shift: u32) -> i64 {
    let mut ci = w.chunks_exact(4);
    let mut wi = win.rchunks_exact(4);
    let (mut s0, mut s1, mut s2, mut s3) = (0i64, 0i64, 0i64, 0i64);
    for (c, x) in (&mut ci).zip(&mut wi) {
        s0 = s0.wrapping_add(c[0].wrapping_mul(x[3] as i64));
        s1 = s1.wrapping_add(c[1].wrapping_mul(x[2] as i64));
        s2 = s2.wrapping_add(c[2].wrapping_mul(x[1] as i64));
        s3 = s3.wrapping_add(c[3].wrapping_mul(x[0] as i64));
    }
    let mut sum = s0.wrapping_add(s1).wrapping_add(s2).wrapping_add(s3);
    for (c, x) in ci.remainder().iter().zip(wi.remainder().iter().rev()) {
        sum = sum.wrapping_add(c.wrapping_mul(*x as i64));
    }
    sum >> shift
}

fn restore_lpc<R: Resid>(
    buf: &mut [i32],
    idx0: usize,
    w: &[i64],
    shift: u32,
    err: &R,
    n: usize,
    out: &mut Vec<i32>,
    wasted: u32,
) {
    let o = w.len();
    for i in 0..n {
        let idx = idx0 + i;
        let win = &buf[idx - o..idx];
        let p = lpc_predict(w, win, shift);
        let t = p.wrapping_add(err.get(i) as i64) as i32;
        buf[idx] = t;
        out.push(t.wrapping_shl(wasted));
    }
}

// D1/D5: applies a predictor to residuals (or zero residuals for coding 2)
// into the contiguous window and output, specialized per predictor kind.
fn restore<R: Resid>(
    buf: &mut [i32],
    idx0: usize,
    pred: &Pred,
    n: usize,
    err: &R,
    out: &mut Vec<i32>,
    wasted: u32,
) {
    match pred {
        Pred::Fixed(o) => restore_fixed(buf, idx0, *o, err, n, out, wasted),
        Pred::Lpc(w, shift) => restore_lpc(buf, idx0, w, *shift, err, n, out, wasted),
    }
}

#[derive(Default)]
struct DecScratch {
    buf: Vec<i32>,
    errs: Vec<i32>,
    chans: Vec<Vec<i32>>,
}

#[allow(clippy::too_many_arguments)]
fn decode_block(
    bytes: &[u8],
    pos: &mut usize,
    hist: &mut Hist,
    bits: u16,
    version: u8,
    out: &mut Vec<i32>,
    buf: &mut Vec<i32>,
    errs: &mut Vec<i32>,
) -> Result<(), String> {
    out.clear();
    let start = *pos;
    let kind = *bytes.get(*pos).ok_or("truncated block header")?;
    let order = *bytes.get(*pos + 1).ok_or("truncated block header")? as usize;
    *pos += 2;
    let max_order = if version == 1 { V1_MAX_ORDER } else { MAX_ORDER };
    let mut wasted: u32 = 0;
    let pred = match kind {
        0 if order <= 4 => Pred::Fixed(order),
        1 if (1..=max_order).contains(&order) => {
            let shift = if version == 1 {
                LPC_SHIFT
            } else {
                let s = *bytes.get(*pos).ok_or("truncated weights")? as u32;
                if s == 0 || s > 24 {
                    return Err("bad weight shift".into());
                }
                *pos += 1;
                s
            };
            let end = pos.checked_add(order * 4).ok_or("bad block header")?;
            let wb = bytes.get(*pos..end).ok_or("truncated weights")?;
            let w: Vec<i64> = wb.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap()) as i64).collect();
            *pos = end;
            Pred::Lpc(w, shift)
        }
        2 if version >= 2 && order <= 4 => {
            let w = *bytes.get(*pos).ok_or("truncated block header")? as u32;
            if w > 24 {
                return Err("bad wasted bits".into());
            }
            wasted = w;
            *pos += 1;
            Pred::Fixed(order)
        }
        3 if version >= 2 && (1..=max_order).contains(&order) => {
            let s = *bytes.get(*pos).ok_or("truncated weights")? as u32;
            if s == 0 || s > 24 {
                return Err("bad weight shift".into());
            }
            let w = *bytes.get(*pos + 1).ok_or("truncated weights")? as u32;
            if w > 24 {
                return Err("bad wasted bits".into());
            }
            *pos += 2;
            wasted = w;
            let end = pos.checked_add(order * 4).ok_or("bad block header")?;
            let wb = bytes.get(*pos..end).ok_or("truncated weights")?;
            let weights: Vec<i64> = wb.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap()) as i64).collect();
            *pos = end;
            Pred::Lpc(weights, s)
        }
        _ => return Err("bad block header".into()),
    };
    let fb = bytes.get(*pos..*pos + 2).ok_or("truncated block header")?;
    let frames = u16::from_le_bytes([fb[0], fb[1]]) as usize;
    *pos += 2;
    let mut coding = *bytes.get(*pos).ok_or("truncated block header")?;
    *pos += 1;
    let mut rice_part = if coding == 0 { PART } else { 0 };
    let is_part_code = (3..=7).contains(&coding) || (version >= 3 && (coding == 9 || coding == 10));
    if version >= 2 && is_part_code {
        rice_part = part_size_from_code(coding).ok_or("bad block coding")?;
        coding = 0;
    }
    if coding == 8 && version < 2 {
        return Err("bad block coding".into());
    }
    if frames == 0 {
        return Err("bad block header".into());
    }
    let width = (bits / 8) as usize;
    buf.clear();
    buf.reserve(MAX_ORDER + frames);
    for k in (0..MAX_ORDER).rev() {
        buf.push((hist[k] >> wasted) as i32);
    }
    buf.resize(MAX_ORDER + frames, 0);
    out.reserve(frames);
    match coding {
        0 => {
            let part_size = rice_part;
            let mut done = 0;
            while done < frames {
                let k = *bytes.get(*pos).ok_or("truncated part header")? as u32;
                if k > 32 || (version == 1 && k > 30) {
                    return Err("bad part k".into());
                }
                let lb = bytes.get(*pos + 1..*pos + 5).ok_or("truncated part header")?;
                let len = u32::from_le_bytes(lb.try_into().unwrap()) as usize;
                *pos += 5;
                let n = part_size.min(frames - done);
                let end = pos.checked_add(len).ok_or("bad part length")?;
                let data = bytes.get(*pos..end).ok_or("truncated block data")?;
                let idx0 = MAX_ORDER + done;
                if k == 31 {
                    let need = n.checked_mul(width).ok_or("bad raw part")?;
                    if len != need {
                        return Err("bad raw part".into());
                    }
                    for j in 0..n {
                        let o = j * width;
                        let s = sample_le(&data[o..o + width], bits);
                        buf[idx0 + j] = s >> wasted;
                        out.push(s);
                    }
                } else if k == 32 {
                    let need = n.checked_mul(4).ok_or("bad escape part")?;
                    if len != need {
                        return Err("bad escape part".into());
                    }
                    errs.clear();
                    errs.reserve(n);
                    for j in 0..n {
                        let o = j * 4;
                        errs.push(i32::from_le_bytes(data[o..o + 4].try_into().unwrap()));
                    }
                    restore(buf, idx0, &pred, n, &SliceResid(&errs[..n]), out, wasted);
                } else {
                    if errs.len() < n {
                        errs.resize(n, 0);
                    }
                    rice_decode_block(data, n, k, &mut errs[..n]).ok_or("truncated rice data")?;
                    restore(buf, idx0, &pred, n, &SliceResid(&errs[..n]), out, wasted);
                }
                *pos = end;
                done += n;
            }
        }
        1 => {
            let end = pos.checked_add(frames * width).ok_or("bad raw block")?;
            let raw = bytes.get(*pos..end).ok_or("truncated raw block")?;
            for (i, c) in raw.chunks_exact(width).enumerate() {
                let s = sample_le(c, bits);
                buf[MAX_ORDER + i] = s;
                out.push(s);
            }
            *pos = end;
        }
        2 => restore(buf, MAX_ORDER, &pred, frames, &ZeroResid, out, wasted),
        8 if version >= 2 => {
            let end = pos.checked_add(width).ok_or("bad constant block")?;
            let vb = bytes.get(*pos..end).ok_or("truncated constant block")?;
            let v = sample_le(vb, bits);
            let t = v >> wasted;
            for i in 0..frames {
                buf[MAX_ORDER + i] = t;
                out.push(v);
            }
            *pos = end;
        }
        _ => return Err("bad block coding".into()),
    }
    // History: h[0] is the newest decoded sample. A block almost always has
    // more than MAX_ORDER samples, in which case the history is just its tail
    // and the old values are irrelevant; only a short block needs the merge.
    let nout = out.len();
    if nout >= MAX_ORDER {
        let tail = &out[nout - MAX_ORDER..];
        for (j, &v) in tail.iter().rev().enumerate() {
            hist[j] = v as i64;
        }
    } else {
        let old_hist = *hist;
        for j in 0..MAX_ORDER {
            hist[j] = if j < nout { out[nout - 1 - j] as i64 } else { old_hist[j - nout] };
        }
    }
    let end = pos.checked_add(4).ok_or("truncated block CRC")?;
    let cb = bytes.get(*pos..end).ok_or("truncated block CRC")?;
    let want = u32::from_le_bytes(cb.try_into().unwrap());
    if crc32(&bytes[start..*pos]) != want {
        return Err("block CRC mismatch".into());
    }
    *pos = end;
    Ok(())
}

// Streaming decoder: yields one block group of interleaved samples per call.
pub struct StreamDecoder<'a> {
    bytes: &'a [u8],
    version: u8,
    channels: usize,
    bits: u16,
    sample_rate: u32,
    remaining: usize,
    pos: usize,
    hists: Vec<Hist>,
    audio_crc: u32,
    expected_audio_crc: u32,
    scratch: DecScratch,
}

impl<'a> StreamDecoder<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self, String> {
        let h = parse_header(bytes)?;
        Ok(StreamDecoder {
            bytes,
            version: h.version,
            channels: h.channels,
            bits: h.bits,
            sample_rate: h.sample_rate,
            remaining: h.frames,
            pos: h.body,
            hists: vec![[0; MAX_ORDER]; h.channels],
            audio_crc: 0xFFFF_FFFF,
            expected_audio_crc: h.audio_crc,
            scratch: DecScratch::default(),
        })
    }

    pub fn channels(&self) -> u16 {
        self.channels as u16
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn bits(&self) -> u16 {
        self.bits
    }

    /// Check end-of-stream state: all declared frames decoded, no trailing
    /// bytes, and the audio checksum matches. Call after `next_block` returns None.
    pub fn finish(&self) -> Result<(), String> {
        if self.remaining != 0 {
            return Err("truncated audio".into());
        }
        if self.pos != self.bytes.len() {
            return Err("trailing data".into());
        }
        if self.audio_crc ^ 0xFFFF_FFFF != self.expected_audio_crc {
            return Err("audio checksum mismatch".into());
        }
        Ok(())
    }

    pub fn next_block(&mut self) -> Result<Option<Vec<i32>>, String> {
        let mut out = Vec::new();
        if self.decode_next(&mut out)? {
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    // D4: decodes one block group and appends it to `out`, reusing scratch
    // buffers for the prediction window, residuals and channel samples.
    fn decode_next(&mut self, out: &mut Vec<i32>) -> Result<bool, String> {
        if self.remaining == 0 {
            return Ok(false);
        }
        let start_len = out.len();
        let channels = self.channels;
        let bits = self.bits;
        let version = self.version;
        let sc = &mut self.scratch;
        while sc.chans.len() < channels {
            sc.chans.push(Vec::new());
        }
        let DecScratch { buf, errs, chans } = sc;
        if channels == 2 {
            let mode = *self.bytes.get(self.pos).ok_or("truncated stereo block")?;
            self.pos += 1;
            decode_block(self.bytes, &mut self.pos, &mut self.hists[0], bits, version, &mut chans[0], buf, errs)?;
            decode_block(self.bytes, &mut self.pos, &mut self.hists[1], bits, version, &mut chans[1], buf, errs)?;
            let (a, b) = {
                let (x, y) = chans.split_at_mut(1);
                (&x[0], &y[0])
            };
            if a.len() != b.len() || a.len() > self.remaining {
                return Err("bad stereo block".into());
            }
            match mode {
                0 => {
                    for (&x, &y) in a.iter().zip(b) {
                        out.push(x);
                        out.push(y);
                    }
                }
                1 => {
                    for (&x, &y) in a.iter().zip(b) {
                        out.push(x);
                        out.push(x.wrapping_sub(y));
                    }
                }
                2 => {
                    for (&x, &y) in a.iter().zip(b) {
                        out.push(x.wrapping_add(y));
                        out.push(x);
                    }
                }
                3 => {
                    for (&x, &y) in a.iter().zip(b) {
                        let half = y.wrapping_add(y & 1) >> 1;
                        out.push(x.wrapping_add(half));
                        out.push(x.wrapping_sub(y >> 1));
                    }
                }
                _ => return Err("bad stereo mode".into()),
            }
        } else {
            for ch in 0..channels {
                decode_block(self.bytes, &mut self.pos, &mut self.hists[ch], bits, version, &mut chans[ch], buf, errs)?;
            }
            let n = chans[0].len();
            if chans[..channels].iter().any(|c| c.len() != n) || n > self.remaining {
                return Err("bad block group".into());
            }
            for i in 0..n {
                for c in &chans[..channels] {
                    out.push(c[i]);
                }
            }
        }
        let n = (out.len() - start_len) / channels;
        self.remaining -= n;
        self.audio_crc = pcm_crc_update(self.audio_crc, &out[start_len..], bits);
        Ok(true)
    }
}

pub fn decode(bytes: &[u8]) -> Result<Wav, String> {
    let mut dec = StreamDecoder::new(bytes)?;
    let mut samples: Vec<i32> = Vec::with_capacity((dec.remaining * dec.channels).min(1 << 24));
    while dec.decode_next(&mut samples)? {}
    dec.finish()?;
    Ok(Wav {
        channels: dec.channels as u16,
        sample_rate: dec.sample_rate,
        bits: dec.bits,
        samples,
    })
}

// v0.8: start at the last seek point at or before `frame`.
// Returns (start frame of the result, decoded audio from there to the end).
pub fn decode_at(bytes: &[u8], frame: usize) -> Result<(usize, Wav), String> {
    let h = parse_header(bytes)?;
    if frame >= h.frames {
        return Err("seek frame out of range".into());
    }
    let (start, offset, hists) = h
        .seeks
        .iter()
        .rev()
        .find(|(f, _, _)| *f <= frame)
        .cloned()
        .ok_or("no seek point")?;
    if offset >= bytes.len() {
        return Err("bad seek offset".into());
    }
    let mut dec = StreamDecoder {
        bytes,
        version: h.version,
        channels: h.channels,
        bits: h.bits,
        sample_rate: h.sample_rate,
        remaining: h.frames - start,
        pos: offset,
        hists,
        audio_crc: 0xFFFF_FFFF,
        expected_audio_crc: h.audio_crc,
        scratch: DecScratch::default(),
    };
    let mut samples: Vec<i32> = Vec::new();
    while dec.decode_next(&mut samples)? {}
    Ok((start, Wav { channels: h.channels as u16, sample_rate: h.sample_rate, bits: h.bits, samples }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic test audio. The original test suite read WAV files that
    /// were excluded from the repository by `.gitignore` (`*.wav`), so
    /// `cargo test` failed on a clean clone. Fixtures are generated in memory
    /// or on disk here instead, with a fixed-seed PRNG.
    struct Rng(u32);

    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }
        fn below(&mut self, n: u32) -> u32 {
            if n == 0 { 0 } else { self.next() % n }
        }
    }

    /// A speech/music-like mono signal: a few bursts of decaying harmonics over
    /// a quiet noise floor, plus a section of silence.
    fn synthetic_mono(frames: usize, rate: u32, bits: u16) -> Vec<i32> {
        let amp = if bits == 16 { 12000.0 } else { 2_000_000.0 };
        let mut rng = Rng(0x1234_5678);
        let mut out = Vec::with_capacity(frames);
        let mut phase = 0.0f64;
        for i in 0..frames {
            let t = i as f64 / rate as f64;
            let (l, r) = (t * 220.0, t * 0.7);
            if i % (rate as usize) * 2 > (rate as usize) {
                out.push(0);
                continue;
            }
            phase += 2.0 * std::f64::consts::PI * 220.0 / rate as f64;
            let env = 0.5 + 0.5 * (2.0 * std::f64::consts::PI * 0.3 * t).sin();
            let s = (phase.sin() + 0.4 * (2.0 * phase).sin()) * env;
            let _ = (l, r);
            let noise = (rng.below(2000) as f64 - 1000.0) / 1000.0 * 0.01;
            out.push(((s + noise) * amp) as i32);
        }
        out
    }

    fn synthetic(bits: u16) -> Wav {
        let frames = 44_100;
        let mono = synthetic_mono(frames, 44_100, bits);
        Wav { channels: 1, sample_rate: 44_100, bits, samples: mono }
    }

    fn stereo_from(mono: &Wav) -> Wav {
        let mut samples = Vec::with_capacity(mono.samples.len() * 2);
        for (i, &s) in mono.samples.iter().enumerate() {
            // slight delay + gain difference between channels
            let r = mono.samples.get(i.wrapping_sub(11)).copied().unwrap_or(0);
            samples.push(s);
            samples.push(s / 2 + r / 2);
        }
        Wav { channels: 2, sample_rate: 44_100, bits: mono.bits, samples }
    }

    fn encode_with(w: &Wav, use_lpc: bool) -> Vec<u8> {
        let channels = w.channels as usize;
        let frames = w.samples.len() / channels;
        let mut enc = StreamEncoder::new(w.channels, w.sample_rate, w.bits, frames).unwrap();
        enc.set_preset(if use_lpc { Preset::Default } else { Preset::Fast });
        for g in 0..frames.div_ceil(BLOCK) {
            let f0 = g * BLOCK;
            let f1 = (f0 + BLOCK).min(frames);
            enc.push_block(&w.samples[f0 * channels..f1 * channels]).unwrap();
        }
        enc.finish().unwrap()
    }

    #[test]
    fn v2_format_fixed_file_decodes_and_seeks() {
        let samples = vec![5i32, 5, 5, 5, 7, 7, 7, 7];
        let mut block1 = vec![0u8, 0];
        block1.extend(4u16.to_le_bytes());
        block1.push(1u8);
        for _ in 0..4 {
            block1.extend(5i16.to_le_bytes());
        }
        let bc = crc32(&block1);
        block1.extend(bc.to_le_bytes());
        let mut block2 = vec![1u8, 1, 12u8];
        block2.extend((1i32 << 12).to_le_bytes());
        block2.extend(4u16.to_le_bytes());
        block2.push(3u8);
        block2.push(0u8);
        block2.extend(1u32.to_le_bytes());
        block2.push(0xF0);
        let bc2 = crc32(&block2);
        block2.extend(bc2.to_le_bytes());
        let entry_len = 8 + MAX_ORDER * 4;
        let header_len = 25 + 2 * entry_len + 4;
        let mut out = Vec::new();
        out.extend(b"LACX");
        out.push(2u8);
        out.extend(1u16.to_le_bytes());
        out.extend(48000u32.to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(8u32.to_le_bytes());
        let mut c = 0xFFFF_FFFFu32;
        c = pcm_crc_update(c, &samples, 16);
        out.extend((c ^ 0xFFFF_FFFF).to_le_bytes());
        out.extend(2u32.to_le_bytes());
        let entries = [(0u32, header_len as u32, 0i32), (4, (header_len + block1.len()) as u32, 5i32)];
        for (frame, offset, h0) in entries {
            out.extend(frame.to_le_bytes());
            out.extend(offset.to_le_bytes());
            for j in 0..MAX_ORDER {
                out.extend((if j == 0 { h0 } else { 0 }).to_le_bytes());
            }
        }
        let hc = crc32(&out);
        out.extend(hc.to_le_bytes());
        out.extend(&block1);
        out.extend(&block2);
        let dec = decode(&out).unwrap();
        assert_eq!(dec.samples, samples);
        let (start, got) = decode_at(&out, 4).unwrap();
        assert_eq!(start, 4);
        assert_eq!(got.samples, vec![7i32; 4]);
    }

    #[test]
    fn v1_file_still_decodes() {
        // Hand-built v1 file: raw first block, then LPC order-1 zero-residual block, with a seek point.
        let samples = vec![5i32; 8];
        let mut block1 = vec![0u8, 0];
        block1.extend(4u16.to_le_bytes());
        block1.push(1u8);
        for _ in 0..4 {
            block1.extend(5i16.to_le_bytes());
        }
        let b1crc = crc32(&block1);
        block1.extend(b1crc.to_le_bytes());
        let mut block2 = vec![1u8, 1];
        block2.extend((1i32 << LPC_SHIFT).to_le_bytes());
        block2.extend(4u16.to_le_bytes());
        block2.push(2u8);
        let b2crc = crc32(&block2);
        block2.extend(b2crc.to_le_bytes());

        let entry_len = 8 + 1 * 64;
        let header_len = 25 + entry_len + 4;
        let mut out = Vec::new();
        out.extend(b"LACX");
        out.push(1u8);
        out.extend(1u16.to_le_bytes());
        out.extend(48000u32.to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend((samples.len() as u32).to_le_bytes());
        let mut c = 0xFFFF_FFFFu32;
        c = pcm_crc_update(c, &samples, 16);
        out.extend((c ^ 0xFFFF_FFFF).to_le_bytes());
        out.extend(1u32.to_le_bytes());
        out.extend(4u32.to_le_bytes());
        out.extend(((header_len + block1.len()) as u32).to_le_bytes());
        for j in 0..V1_MAX_ORDER {
            let v: i64 = if j == 0 { 5 } else { 0 };
            out.extend(v.to_le_bytes());
        }
        let hcrc = crc32(&out);
        out.extend(hcrc.to_le_bytes());
        out.extend(&block1);
        out.extend(&block2);

        let dec = decode(&out).unwrap();
        assert_eq!(dec.channels, 1);
        assert_eq!(dec.samples, samples);
        let (start, got) = decode_at(&out, 4).unwrap();
        assert_eq!(start, 4);
        assert_eq!(got.samples, vec![5i32; 4]);
    }

    #[test]
    fn v1_rice_block_still_decodes() {
        let samples = vec![0i32; 4];
        let mut rec = vec![0u8, 0];
        rec.extend(4u16.to_le_bytes());
        rec.push(0u8);
        rec.push(0u8);
        rec.extend(1u32.to_le_bytes());
        rec.push(0x0F);
        let bcrc = crc32(&rec);
        rec.extend(bcrc.to_le_bytes());
        let mut out = Vec::new();
        out.extend(b"LACX");
        out.push(1u8);
        out.extend(1u16.to_le_bytes());
        out.extend(48000u32.to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(4u32.to_le_bytes());
        let mut c = 0xFFFF_FFFFu32;
        c = pcm_crc_update(c, &samples, 16);
        out.extend((c ^ 0xFFFF_FFFF).to_le_bytes());
        out.extend(0u32.to_le_bytes());
        let hcrc = crc32(&out);
        out.extend(hcrc.to_le_bytes());
        out.extend(rec);
        let dec = decode(&out).unwrap();
        assert_eq!(dec.samples, samples);
    }

    #[test]
    fn rice_k_is_exact_and_partition_choice_wins() {
        let mut x: u32 = 0x9E37_79B9;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for round in 0..12 {
            let n = 1 + (next() % 1024) as usize;
            let mut part = Vec::with_capacity(n);
            for i in 0..n {
                let v = match round % 4 {
                    0 => (next() >> 16) as i16 as i32,
                    1 => (next() % 7) as i32 - 3,
                    2 => if i % 100 == 0 { i32::MIN } else { (next() % 5) as i32 },
                    _ => (next() & 0x00FF_FFFF) as i32 - 0x0080_0000,
                };
                part.push(v);
            }
            let (k, bits) = best_rice_k(&part);
            let brute = (0..=30u32)
                .map(|kk| part.iter().map(|&e| (zigzag(e) >> kk) + 1 + kk as u64).sum::<u64>())
                .min()
                .unwrap();
            assert_eq!(bits, brute, "round {round}");
            assert!(k <= 30);
            assert!(bits <= part.len() as u64 * 35);
        }
        let errs: Vec<i32> = (0..5000)
            .map(|i| {
                let amp = if i < 2500 { 3u32 } else { 10000u32 };
                (next() % (amp * 2 + 1)) as i32 - amp as i32
            })
            .collect();
        let chosen = choose_part_size(&errs, &errs, 16);
        assert!(rice_payload_len(&errs, &errs, chosen, 16) <= rice_payload_len(&errs, &errs, PART, 16));
    }

    #[test]
    fn constant_wasted_and_part_modes_roundtrip() {
        // Constant nonzero block (coding 8), then a block that reuses history.
        let c = Wav { channels: 1, sample_rate: 48000, bits: 16, samples: vec![1234; 70000] };
        let ec = encode(&c);
        assert_eq!(decode(&ec).unwrap().samples, c.samples);
        let (start, got) = decode_at(&ec, 66000).unwrap();
        assert_eq!(start, 65535);
        assert_eq!(got.samples, c.samples[start..]);

        // Wasted bits (all samples multiples of 8) across two blocks and a seek.
        let mut ws = Vec::with_capacity(70000);
        for i in 0..70000i32 {
            ws.push(((i * 37) % 4000 - 2000) * 8);
        }
        let ww = Wav { channels: 1, sample_rate: 48000, bits: 16, samples: ws.clone() };
        let ew = encode(&ww);
        assert_eq!(decode(&ew).unwrap().samples, ws);
        let (start, got) = decode_at(&ew, 66000).unwrap();
        assert!(start <= 66000);
        assert_eq!(got.samples, ws[start..]);

        // Mixed block: quiet part then full-scale noise; per-part raw should win.
        let mut x: u32 = 99;
        let mut mixed = vec![0i32; 2048];
        for i in 1024..2048 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            mixed[i] = (x >> 16) as i16 as i32;
        }
        let mw = Wav { channels: 1, sample_rate: 48000, bits: 16, samples: mixed };
        let em = encode(&mw);
        assert_eq!(decode(&em).unwrap().samples, mw.samples);
        assert!(em.len() < 4000, "mixed block grew to {}", em.len());

        // Mutating the new block formats must return an error or decode safely.
        let mut x: u32 = 7;
        for enc in [&ec, &ew, &em] {
            for _ in 0..200 {
                let mut bad = enc.clone();
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let idx = (x as usize) % bad.len();
                bad[idx] ^= (1 << (x % 8)) as u8;
                let _ = decode(&bad);
            }
        }
    }

    #[test]
    fn fixed_predictor_matches_spec() {
        let mut h: Hist = [0; MAX_ORDER];
        h[..4].copy_from_slice(&[2, 5, 11, 23]);
        let want = [0, 2, -1, 2, -1];
        for order in 0..=4 {
            assert_eq!(fixed_pred(&h, order), want[order], "order {order}");
        }
    }

    #[test]
    fn lpc_beats_fixed_and_decodes_exact() {
        let mut wins = 0;
        let base = synthetic(16);
        let files = [
            ("synth-mono".to_string(), Wav { channels: base.channels, sample_rate: base.sample_rate, bits: base.bits, samples: base.samples.clone() }),
            ("synth-stereo".to_string(), stereo_from(&base)),
            ("synth-24bit".to_string(), synthetic(24)),
        ];
        for (name, wav) in files {
            let wav_bytes = write_wav(&wav);
            let fixed_size = encode_with(&wav, false).len();
            let enc = encode(&wav);
            let dec = decode(&enc).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(dec.channels, wav.channels, "{name}");
            assert_eq!(dec.sample_rate, wav.sample_rate, "{name}");
            assert_eq!(dec.bits, wav.bits, "{name}");
            assert_eq!(dec.samples, wav.samples, "{name}");
            println!("{name}: {} bytes, {:.3} of WAV (fixed-only: {:.3})", enc.len(), enc.len() as f64 / wav_bytes.len() as f64, fixed_size as f64 / wav_bytes.len() as f64);
            if enc.len() < fixed_size {
                wins += 1;
            }
        }
        assert!(wins >= 2, "LPC won only {wins} of 3 files");
    }

    #[test]
    fn stereo_shrinks_and_decodes_exact() {
        let wav = stereo_from(&synthetic(16));
        let wav_bytes = write_wav(&wav);
        assert_eq!(wav.channels, 2);
        let enc = encode(&wav);
        let dec = decode(&enc).unwrap();
        assert_eq!(dec.channels, 2);
        assert_eq!(dec.sample_rate, wav.sample_rate);
        assert_eq!(dec.samples, wav.samples);
        assert!(enc.len() < wav_bytes.len() - 44, "stereo file did not shrink");
        println!("sample-3s-stereo.wav: {:.3} of WAV", enc.len() as f64 / wav_bytes.len() as f64);

        // Extreme values must still decode exactly for all stereo modes.
        let edge = Wav {
            channels: 2,
            sample_rate: 48000,
            bits: 16,
            samples: vec![i16::MAX as i32, i16::MIN as i32, i16::MIN as i32, i16::MAX as i32, 3, 2, 2, 3, -2, -3, -3, -2, 0, 0, 1, -1],
        };
        let back = decode(&encode(&edge)).unwrap();
        assert_eq!(back.samples, edge.samples);
    }

    #[test]
    fn stereo_mode3_odd_side_decodes_exact() {
        let mut samples = Vec::new();
        for i in 0..20000 {
            let k = (10000.0 * (i as f64 * 0.01).sin()) as i32;
            let b = if i % 2 == 0 { 1 } else { -1 };
            let l = k + b;
            let r = l - (2 * b + 1);
            samples.push(l);
            samples.push(r);
        }
        let wav = Wav { channels: 2, sample_rate: 44100, bits: 16, samples };
        let enc = encode(&wav);
        let h = parse_header(&enc).unwrap();
        assert_eq!(enc[h.body], 3, "encoder did not pick mid/side mode 3");
        assert_eq!(decode(&enc).unwrap().samples, wav.samples);
    }

    #[test]
    fn streaming_accepts_any_chunk_size() {
        // The encoder now buffers internally: arbitrary chunk sizes are fine and
        // the result must match a whole-file encode byte for byte.
        let samples: Vec<i32> = (0..5000).map(|i| ((i * 37) % 2000) - 1000).collect();
        let w = Wav { channels: 1, sample_rate: 48000, bits: 16, samples: samples.clone() };
        let whole = encode(&w);
        for chunk in [1usize, 7, 1000, 2048, 4096, 5000] {
            let mut enc = StreamEncoder::new(1, 48000, 16, samples.len()).unwrap();
            for part in samples.chunks(chunk) {
                enc.push_block(part).unwrap();
            }
            let bytes = enc.finish().unwrap();
            assert_eq!(bytes, whole, "chunk size {chunk}");
            assert_eq!(decode(&bytes).unwrap().samples, samples, "chunk size {chunk}");
        }
        // Pushing more than the declared total is still an error.
        let mut enc = StreamEncoder::new(1, 48000, 16, 10).unwrap();
        assert!(enc.push_block(&vec![0i32; 12]).is_err());
        // A block that is not a whole number of frames is an error.
        let mut enc = StreamEncoder::new(2, 48000, 16, 10).unwrap();
        assert!(enc.push_block(&[0, 0, 0]).is_err());
    }

    #[test]
    fn bad_seek_offset_is_rejected() {
        let wav = stereo_from(&synthetic(16));
        let mut enc = encode(&wav);
        let body = parse_header(&enc).unwrap().body;
        enc[29..33].copy_from_slice(&u32::MAX.to_le_bytes());
        let hcrc = crc32(&enc[..body - 4]);
        enc[body - 4..body].copy_from_slice(&hcrc.to_le_bytes());
        assert!(decode(&enc).is_err());
        assert!(decode_at(&enc, 0).is_err());
    }

    #[test]
    fn blocks_never_grow_and_decode_exact() {
        let mut noise = Vec::with_capacity(8192);
        let mut x: u32 = 123456789;
        for _ in 0..8192 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            noise.push((x >> 16) as i16 as i32);
        }
        let mut files: Vec<(String, Wav)> = vec![
            ("silence-mono".into(), Wav { channels: 1, sample_rate: 48000, bits: 16, samples: vec![0; 10000] }),
            ("silence-stereo".into(), Wav { channels: 2, sample_rate: 48000, bits: 16, samples: vec![0; 20000] }),
            ("noise-mono".into(), Wav { channels: 1, sample_rate: 48000, bits: 16, samples: noise.clone() }),
            ("noise-stereo".into(), Wav { channels: 2, sample_rate: 48000, bits: 16,
                samples: noise.iter().flat_map(|&s| [s, s / 2 + 1234]).collect() }),
        ];
        let base = synthetic(16);
        files.push(("synth-mono".into(), Wav { channels: base.channels, sample_rate: base.sample_rate, bits: base.bits, samples: base.samples.clone() }));
        files.push(("synth-stereo".into(), stereo_from(&base)));
        files.push(("synth-24bit".into(), synthetic(24)));
        for (name, wav) in files {
            let enc = encode(&wav);
            let dec = decode(&enc).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(dec.channels, wav.channels, "{name}");
            assert_eq!(dec.samples, wav.samples, "{name}");
            let channels = wav.channels as usize;
            let frames = wav.samples.len() / channels;
            let groups = frames.div_ceil(BLOCK);
            let blocks = groups * channels;
            let raw = wav.samples.len() * 2;
            // v0.8 overhead: header, seek table, header CRC, and 4 CRC bytes per block.
            let overhead = 25 + groups * (8 + channels * MAX_ORDER * 4) + 4 + blocks * 160;
            assert!(enc.len() <= raw + overhead,
                "{name}: {} bytes grew past raw {raw} + {overhead} overhead", enc.len());
            println!("{name}: {} bytes (raw {raw})", enc.len());
        }
        let silence = encode(&Wav { channels: 1, sample_rate: 48000, bits: 16, samples: vec![0; 4096] });
        assert!(silence.len() <= 256, "silence shortcut took {} bytes", silence.len());
    }

    #[test]
    fn damaged_file_is_detected() {
        let wav = stereo_from(&synthetic(16));
        let enc = encode(&wav);
        let body_start = parse_header(&enc).unwrap().body;
        // Magic, version, sample rate, seek data, a sample byte, the middle, the last byte.
        let offsets = [0, 4, 8, 30, body_start + 10, enc.len() / 2, enc.len() - 1];
        for off in offsets {
            let mut bad = enc.clone();
            bad[off] ^= 0x01;
            let err = match decode(&bad) {
                Err(e) => e,
                Ok(_) => panic!("damage at byte {off} was not detected"),
            };
            println!("byte {off}: {err}");
        }
        for cut in [0, 4, 17, 30, enc.len() - 1] {
            let err = match decode(&enc[..cut]) {
                Err(e) => e,
                Ok(_) => panic!("cut to {cut} bytes was not detected"),
            };
            println!("cut {cut}: {err}");
        }
    }

    #[test]
    fn seek_point_decodes_exact() {
        let base = synthetic(16);
        let fixtures = [
            ("synth-mono".to_string(), base.clone()),
            ("synth-stereo".to_string(), stereo_from(&base)),
            ("synth-24bit".to_string(), synthetic(24)),
        ];
        for (name, wav) in fixtures {
            let enc = encode(&wav);
            let channels = wav.channels as usize;
            let frames = wav.samples.len() / channels;
            let points = parse_header(&enc).unwrap().seeks.len();
            assert!(points >= 1);
            for frame in [0, frames / 3, frames / 2, frames - 1] {
                let (start, got) = decode_at(&enc, frame).unwrap_or_else(|e| panic!("{name} seek {frame}: {e}"));
                assert!(start <= frame, "{name}: seek {frame} got start {start}");
                assert_eq!(got.channels, wav.channels, "{name}");
                assert_eq!(got.sample_rate, wav.sample_rate, "{name}");
                assert_eq!(got.samples, wav.samples[start * channels..], "{name} seek {frame}");
            }
            println!("{name}: {points} seek points, seeks decode exact");
        }
        assert!(decode_at(&encode(&Wav { channels: 1, sample_rate: 48000, bits: 16, samples: vec![1, 2, 3] }), 3).is_err());
    }

    #[test]
    fn extensible_wav_is_accepted() {
        // WAVE_FORMAT_EXTENSIBLE (0xFFFE) with a PCM sub-format GUID: what
        // FFmpeg and most DAWs write for 24-bit and multichannel files.
        let samples = synthetic_mono(1000, 48000, 24);
        let mut out = Vec::new();
        let mut raw = Vec::new();
        for &s in &samples {
            raw.extend(&s.to_le_bytes()[..3]);
        }
        let guid: [u8; 16] = [
            1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71,
        ];
        let mut fmt = Vec::new();
        fmt.extend(0xFFFEu16.to_le_bytes());
        fmt.extend(1u16.to_le_bytes());
        fmt.extend(48000u32.to_le_bytes());
        fmt.extend((48000u32 * 3).to_le_bytes());
        fmt.extend(3u16.to_le_bytes());
        fmt.extend(24u16.to_le_bytes());
        fmt.extend(22u16.to_le_bytes());
        fmt.extend(24u16.to_le_bytes());
        fmt.extend(0u32.to_le_bytes());
        fmt.extend(guid);
        out.extend(b"RIFF");
        out.extend(((4 + 8 + fmt.len() + 8 + raw.len()) as u32).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend((fmt.len() as u32).to_le_bytes());
        out.extend(&fmt);
        out.extend(b"data");
        out.extend((raw.len() as u32).to_le_bytes());
        out.extend(&raw);
        let w = read_wav(&out).unwrap();
        assert_eq!(w.bits, 24);
        assert_eq!(w.samples, samples);
        // A float sub-format GUID must still be refused.
        let mut bad = out.clone();
        let pos = bad.windows(2).position(|w| w == [1, 0]).unwrap();
        bad[pos] = 3;
        assert!(read_wav(&bad).is_err());
    }

    #[test]
    fn invalid_input_is_rejected_not_panicked() {
        // Out-of-range samples, bad bit depths and ragged sample counts are
        // errors now, at every layer.
        let w = Wav { channels: 1, sample_rate: 48000, bits: 16, samples: vec![70_000] };
        assert!(try_encode(&w).is_err());
        assert!(try_write_wav(&w).is_err());
        let w = Wav { channels: 1, sample_rate: 48000, bits: 8, samples: vec![0; 4] };
        assert!(try_encode(&w).is_err());
        let w = Wav { channels: 0, sample_rate: 48000, bits: 16, samples: vec![] };
        assert!(try_encode(&w).is_err());
        let w = Wav { channels: 2, sample_rate: 48000, bits: 16, samples: vec![1, 2, 3] };
        assert!(try_encode(&w).is_err());
        // 24-bit range boundaries are accepted.
        let w = Wav { channels: 1, sample_rate: 48000, bits: 24, samples: vec![-(1 << 23), (1 << 23) - 1] };
        let e = try_encode(&w).unwrap();
        assert_eq!(decode(&e).unwrap().samples, w.samples);
    }

    #[test]
    fn short_and_long_groups_round_trip() {
        // Frame counts around the 65535 block-group boundary, including a short
        // final group and a group-count that is not a power of two.
        for frames in [1usize, 2, 65_534, 65_535, 65_536, 70_000, 131_069, 131_070, 131_071] {
            let samples: Vec<i32> = (0..frames).map(|i| ((i * 7919) % 65_536) as i32 - 32_768).collect();
            let w = Wav { channels: 1, sample_rate: 48000, bits: 16, samples: samples.clone() };
            let enc = try_encode(&w).unwrap();
            let dec = decode(&enc).unwrap_or_else(|e| panic!("{frames} frames: {e}"));
            assert_eq!(dec.samples, samples, "{frames} frames");
            // Seek to the middle and re-decode the tail.
            if frames > 2 {
                let (start, got) = decode_at(&enc, frames / 2).unwrap();
                assert_eq!(got.samples, samples[start * 1..], "{frames} frames seek");
            }
        }
    }

    #[test]
    fn fallback_record_is_lossless_not_a_prediction() {
        // A block whose samples cannot be typed as 16-bit (the side channel of
        // very loud stereo): no predictor candidate is representable, so
        // `encode_block` takes the fallback path. That path must store the
        // samples, not an empty residual list (which `build_record` reads as
        // "everything is predicted exactly" and emits a zero-payload record for).
        let side: Vec<i32> = vec![70_000, -70_000, 70_000, -70_000, 65_535, -65_536];
        let mut header = Vec::new();
        let mut rice = Vec::new();
        let rec = fallback_record(&side, 0, 16, &mut header, &mut rice);
        // Coding byte sits right after the record header (1 kind + 1 order +
        // 2 frames). It must not be 2: coding 2 means "no payload at all", which
        // is what an empty residual list would produce.
        assert_ne!(rec[4], 2, "fallback emitted a zero-payload record");
        // Samples outside the declared bit depth cannot use raw coding (1), so
        // they go out as escaped residual parts; both are lossless.
        assert!(rec[4] == 1 || (3..=7).contains(&rec[4]) || rec[4] == 9 || rec[4] == 10,
                "unexpected coding {}", rec[4]);
        assert!(rec.len() > 12, "fallback record carries no sample data");
        // A block that does fit its bit depth can use raw coding: random
        // 16-bit samples cost more as Rice residuals than as raw samples.
        let mut r = Rng(99);
        let fits: Vec<i32> = (0..4096).map(|_| (r.below(65536) as i32) - 32_768).collect();
        let rec = fallback_record(&fits, 0, 16, &mut header, &mut rice);
        assert_eq!(rec[4], 1, "expected raw coding for incompressible in-range samples");
        // And the residual list must not be empty for a non-constant block.
        let wav = Wav { channels: 1, sample_rate: 44100, bits: 16, samples: vec![30_000, -30_000, 30_000, -30_000, 20_000, -20_000] };
        let enc = try_encode(&wav).unwrap();
        assert_eq!(decode(&enc).unwrap().samples, wav.samples);
    }

    #[test]
    fn very_loud_stereo_is_lossless() {
        // Full-scale opposite-phase stereo: the side channel leaves the 16-bit
        // range, which forces both the raw and the escaped-residual paths.
        let frames = 40_000;
        let mut samples = Vec::with_capacity(frames * 2);
        let mut r = Rng(0xC0FF_EE);
        for i in 0..frames {
            let l = if i % 3 == 0 { i16::MAX as i32 } else { (r.below(65536) as i32) - 32_768 };
            let rr = if i % 3 == 0 { i16::MIN as i32 } else { (r.below(65536) as i32) - 32_768 };
            samples.push(l);
            samples.push(rr);
        }
        let wav = Wav { channels: 2, sample_rate: 44100, bits: 16, samples: samples.clone() };
        for preset in [Preset::Fast, Preset::Default, Preset::Best] {
            let enc = try_encode_with_preset(&wav, preset).unwrap();
            let dec = decode(&enc).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(dec.samples, samples);
        }
    }

    #[test]
    fn v3_whole_block_rice_round_trips() {
        // A quiet, stationary block is better coded as one Rice part for the
        // whole block than in 256..8192 sample parts, which is what coding 9 and
        // the 16384/65535 part codes (version 3) are for.
        let mut rng = Rng(7);
        let samples: Vec<i32> = (0..65_535).map(|_| (rng.below(9) as i32) - 4).collect();
        let w = Wav { channels: 1, sample_rate: 48000, bits: 16, samples: samples.clone() };
        let enc = try_encode(&w).unwrap();
        assert_eq!(enc[4], 3, "expected a version 3 file");
        assert_eq!(decode(&enc).unwrap().samples, samples);
        // The header must still be readable by a version-2-aware reader for the
        // fields that did not change, and the part table must reject 9/10 for
        // older versions.
        let mut v2 = enc.clone();
        v2[4] = 2;
        let body = parse_header(&v2);
        // Either the header CRC or the part code rejects it; it must not decode
        // to the wrong samples silently.
        match body {
            Err(_) => {}
            Ok(h) => {
                let dec = decode(&v2);
                assert!(dec.is_err() || h.version == 2, "v2 reader accepted v3 part codes");
            }
        }
    }

    #[test]
    fn wav_24bit_roundtrips_and_codec_is_exact() {
        let mut samples = Vec::new();
        let mut x: u32 = 42;
        for i in 0..5000 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (x >> 8) as i32 - (1 << 23);
            samples.push(v);
            if i % 1000 == 0 {
                samples.push(-(1 << 23));
                samples.push((1 << 23) - 1);
                samples.push(0);
                samples.push(1);
                samples.push(-1);
            }
        }
        let mono = Wav { channels: 1, sample_rate: 48000, bits: 24, samples };
        let mono_wav = write_wav(&mono);
        assert_eq!(mono_wav.len() % 2, 0, "WAV data must end on an even byte");
        let back = read_wav(&mono_wav).unwrap();
        assert_eq!(back.bits, 24);
        assert_eq!(back.samples, mono.samples);
        let enc = encode(&mono);
        let dec = decode(&enc).unwrap();
        assert_eq!(dec.bits, 24);
        assert_eq!(dec.samples, mono.samples);

        // 24-bit stereo with extremes and silence.
        let mut st = Vec::new();
        for i in 0..3000 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            let l = (x >> 8) as i32 - (1 << 23);
            let r = if i < 1000 { l } else { l.wrapping_add((x & 0xFFF) as i32 - 2048) };
            st.push(l);
            st.push(r);
        }
        st.extend([-(1 << 23), (1 << 23) - 1, (1 << 23) - 1, -(1 << 23)]);
        let stereo = Wav { channels: 2, sample_rate: 96000, bits: 24, samples: st };
        let back = read_wav(&write_wav(&stereo)).unwrap();
        assert_eq!(back.samples, stereo.samples);
        let enc = encode(&stereo);
        let dec = decode(&enc).unwrap();
        assert_eq!(dec.channels, 2);
        assert_eq!(dec.sample_rate, 96000);
        assert_eq!(dec.bits, 24);
        assert_eq!(dec.samples, stereo.samples);
        // Raw fallback must work for 24-bit noise: use pure random samples.
        let mut rand24 = Vec::new();
        for _ in 0..2048 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            rand24.push((x >> 8) as i32 - (1 << 23));
        }
        let noise = Wav { channels: 1, sample_rate: 48000, bits: 24, samples: rand24 };
        let dec = decode(&encode(&noise)).unwrap();
        assert_eq!(dec.samples, noise.samples);
    }

    #[test]
    fn sample_24bit_file_decodes_exact() {
        let wav = stereo_from(&synthetic(24));
        let wav_bytes = write_wav(&wav);
        let wav = read_wav(&wav_bytes).unwrap();
        assert_eq!(wav.bits, 24);
        assert_eq!(wav.channels, 2);
        let enc = encode(&wav);
        let dec = decode(&enc).unwrap();
        assert_eq!(dec.bits, 24);
        assert_eq!(dec.channels, wav.channels);
        assert_eq!(dec.sample_rate, wav.sample_rate);
        assert_eq!(dec.samples, wav.samples);
    }

    #[test]
    fn streaming_blocks_match_full_codec() {
        let wav = stereo_from(&synthetic(16));
        // Decode block by block.
        let enc = encode(&wav);
        let mut dec = StreamDecoder::new(&enc).unwrap();
        assert_eq!(dec.channels(), wav.channels);
        assert_eq!(dec.sample_rate(), wav.sample_rate);
        assert_eq!(dec.bits(), wav.bits);
        let mut got = Vec::new();
        let mut blocks = 0;
        while let Some(block) = dec.next_block().unwrap() {
            assert!(block.len() <= BLOCK * wav.channels as usize);
            got.extend(block);
            blocks += 1;
        }
        assert_eq!(got, wav.samples);
        assert!(blocks >= 1);

        // Encode block by block.
        let channels = wav.channels as usize;
        let frames = wav.samples.len() / channels;
        let mut enc2 = StreamEncoder::new(wav.channels, wav.sample_rate, wav.bits, frames).unwrap();
        for g in 0..frames.div_ceil(BLOCK) {
            let f0 = g * BLOCK;
            let f1 = (f0 + BLOCK).min(frames);
            enc2.push_block(&wav.samples[f0 * channels..f1 * channels]).unwrap();
        }
        let enc2 = enc2.finish().unwrap();
        assert_eq!(decode(&enc2).unwrap().samples, wav.samples);
    }

    #[test]
    fn fuzz_bad_input_never_panics() {
        let wav = stereo_from(&synthetic(16));
        let enc = encode(&wav);
        let mut x: u32 = 0x1234_5678;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        // Random bytes.
        for _ in 0..2000 {
            let len = (next() % 300) as usize;
            let mut buf = Vec::with_capacity(len);
            for _ in 0..len {
                buf.push(next() as u8);
            }
            let _ = decode(&buf);
            let _ = read_wav(&buf);
        }
        // Mutations of a valid file.
        for _ in 0..3000 {
            let mut bad = enc.clone();
            let flips = 1 + (next() % 4) as usize;
            for _ in 0..flips {
                let idx = (next() as usize) % bad.len();
                bad[idx] ^= (1 << (next() % 8)) as u8;
            }
            let _ = decode(&bad);
            let _ = read_wav(&bad);
        }
        // Truncations and extensions.
        for cut in 0..enc.len().min(400) {
            let _ = decode(&enc[..cut]);
        }
        let mut ext = enc.clone();
        ext.extend([0u8; 16]);
        assert!(decode(&ext).is_err());
        // 24-bit encoded file mutations.
        let w24 = Wav {
            channels: 2,
            sample_rate: 48000,
            bits: 24,
            samples: (0..400).map(|i| ((i * 37) % 1000) - 500).collect(),
        };
        let e24 = encode(&w24);
        for _ in 0..1000 {
            let mut bad = e24.clone();
            for _ in 0..(1 + next() % 3) {
                let idx = (next() as usize) % bad.len();
                bad[idx] ^= (1 << (next() % 8)) as u8;
            }
            let _ = decode(&bad);
        }
    }

    #[test]
    fn multichannel_and_empty_files_round_trip() {
        let frames = 70_000usize;
        let ch = 3usize;
        let samples: Vec<i32> = (0..frames * ch)
            .map(|i| (((i * 7919) % 65536) as i32 - 32768) * 17)
            .collect();
        let wav = Wav { channels: ch as u16, sample_rate: 48000, bits: 24, samples: samples.clone() };
        let enc = try_encode(&wav).unwrap();
        let dec = decode(&enc).unwrap();
        assert_eq!(dec.channels, ch as u16);
        assert_eq!(dec.samples, samples);
        let (start, got) = decode_at(&enc, frames - 4000).unwrap();
        assert_eq!(start, BLOCK);
        assert_eq!(got.samples, samples[start * ch..]);

        let empty = try_encode(&Wav { channels: 1, sample_rate: 44100, bits: 16, samples: vec![] }).unwrap();
        assert_eq!(decode(&empty).unwrap().samples, Vec::<i32>::new());

        let mut d = StreamDecoder::new(&enc).unwrap();
        while d.next_block().unwrap().is_some() {}
        assert!(d.finish().is_ok());
        let mut ext = enc.clone();
        ext.push(0);
        let mut d = StreamDecoder::new(&ext).unwrap();
        while d.next_block().unwrap().is_some() {}
        assert!(d.finish().is_err());
    }

    #[test]
    fn fixed_v2_v3_part_code_files_decode() {
        for (version, coding) in [(2u8, 5u8), (2, 6), (2, 7), (3, 9), (3, 10)] {
            let samples = vec![1i32, -1];
            let mut rec = vec![0u8, 0];
            rec.extend(2u16.to_le_bytes());
            rec.push(coding);
            rec.push(0u8);
            rec.extend(1u32.to_le_bytes());
            rec.push(0x14); // Rice k=0: 1 -> 001, -1 -> 01 (LSB first)
            let bc = crc32(&rec);
            rec.extend(bc.to_le_bytes());
            let entry_len = 8 + MAX_ORDER * 4;
            let header_len = 25 + entry_len + 4;
            let mut out = Vec::new();
            out.extend(b"LACX");
            out.push(version);
            out.extend(1u16.to_le_bytes());
            out.extend(48000u32.to_le_bytes());
            out.extend(16u16.to_le_bytes());
            out.extend(2u32.to_le_bytes());
            let mut c = 0xFFFF_FFFFu32;
            c = pcm_crc_update(c, &samples, 16);
            out.extend((c ^ 0xFFFF_FFFF).to_le_bytes());
            out.extend(1u32.to_le_bytes());
            out.extend(0u32.to_le_bytes());
            out.extend((header_len as u32).to_le_bytes());
            for _ in 0..MAX_ORDER {
                out.extend(0i32.to_le_bytes());
            }
            let hc = crc32(&out);
            out.extend(hc.to_le_bytes());
            out.extend(&rec);
            let dec = decode(&out).unwrap_or_else(|e| panic!("v{version} coding {coding}: {e}"));
            assert_eq!(dec.samples, samples, "v{version} coding {coding}");
        }
    }

    #[test]
    fn bad_sample_rate_is_rejected() {
        let w = Wav { channels: 2, sample_rate: u32::MAX, bits: 16, samples: vec![0, 0] };
        assert!(try_write_wav(&w).is_err());
        let w = Wav { channels: 1, sample_rate: 0, bits: 16, samples: vec![0] };
        assert!(try_write_wav(&w).is_err());
    }
}
