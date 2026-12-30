use crate::bits::{rice_decode_block, rice_encode_into, zigzag};

pub const BLOCK: usize = 65535; // v0.7: largest block that fits the u16 frame count
const MAGIC: &[u8; 4] = b"LACX";
const VERSION: u8 = 2; // v2: LPC up to order 32, shift stored per block
const MAX_ORDER: usize = 32;
const V1_MAX_ORDER: usize = 8;
const LPC_SHIFT: u32 = 12; // weights are fixed-point with 12 fraction bits
const PART: usize = 1024; // v1 samples per Rice part inside a block
const PART_CODES: [(usize, u8); 6] = [(256, 3), (512, 4), (1024, 0), (2048, 5), (4096, 6), (8192, 7)];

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

fn lpc_params(preset: Preset) -> Option<(&'static [usize], &'static [u32])> {
    match preset {
        Preset::Fast => None,
        Preset::Default => Some((&[2, 4, 6, 8, 12, 16, 24, 32], &[10, 11, 12, 13, 14, 15])),
        Preset::Best => Some((
            &[2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30, 32],
            &[9, 10, 11, 12, 13, 14, 15, 16],
        )),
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
            if format != 1 || (bits != 16 && bits != 24) {
                return Err(format!("unsupported format {format} / {bits}-bit (need PCM 16 or 24-bit)"));
            }
            if channels == 0 || channels > 32 {
                return Err("bad channel count".into());
            }
            fmt = Some((channels, rate, bits));
        } else if id == b"data" {
            let (channels, rate, bits) = fmt.ok_or("data before fmt")?;
            let width = (bits / 8) as usize;
            if size % (width * channels as usize) != 0 {
                return Err("data is not a whole number of frames".into());
            }
            let mut samples = Vec::with_capacity(size / width);
            if bits == 16 {
                for b in body.chunks_exact(2) {
                    samples.push(i16::from_le_bytes([b[0], b[1]]) as i32);
                }
            } else {
                for b in body.chunks_exact(3) {
                    let v = b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16;
                    samples.push(((v << 8) as i32) >> 8);
                }
            }
            return Ok(Wav { channels, sample_rate: rate, bits, samples });
        }
        pos += 8 + size + (size & 1);
    }
    Err("no data chunk".into())
}

pub fn write_wav(w: &Wav) -> Vec<u8> {
    let width = (w.bits / 8) as usize;
    let data_len = (w.samples.len() * width) as u32;
    let pad = (data_len & 1) as usize;
    let block_align = w.channels as u32 * width as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize + pad);
    out.extend(b"RIFF");
    out.extend((36 + data_len + pad as u32).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(w.channels.to_le_bytes());
    out.extend(w.sample_rate.to_le_bytes());
    out.extend((w.sample_rate * block_align).to_le_bytes());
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
    out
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
    Lpc(Vec<i32>, u32),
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
            for i in 0..n {
                let b = MAX_ORDER + i;
                let mut j = 0;
                let (mut s0, mut s1, mut s2, mut s3) = (0i64, 0i64, 0i64, 0i64);
                while j + 4 <= o {
                    let base = b - 1 - j;
                    s0 = s0.wrapping_add((w[j] as i64).wrapping_mul(buf[base] as i64));
                    s1 = s1.wrapping_add((w[j + 1] as i64).wrapping_mul(buf[base - 1] as i64));
                    s2 = s2.wrapping_add((w[j + 2] as i64).wrapping_mul(buf[base - 2] as i64));
                    s3 = s3.wrapping_add((w[j + 3] as i64).wrapping_mul(buf[base - 3] as i64));
                    j += 4;
                }
                let mut sum = s0.wrapping_add(s1).wrapping_add(s2).wrapping_add(s3);
                while j < o {
                    sum = sum.wrapping_add((w[j] as i64).wrapping_mul(buf[b - 1 - j] as i64));
                    j += 1;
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

// Autocorrelation r[lag] for lag 0..=MAX_ORDER in one pass over the samples.
fn autocorr(block: &[i32], x: &mut Vec<f64>) -> [f64; MAX_ORDER + 1] {
    x.clear();
    x.extend(block.iter().map(|&s| s as f64));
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

fn quantize_weights(a: &[f64], shift: u32) -> Vec<i32> {
    let scale = (1u64 << shift) as f64;
    a.iter()
        .map(|&x| (x * scale).round().clamp(-i32::MAX as f64, i32::MAX as f64) as i32)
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
            for wi in w {
                header.extend(wi.to_le_bytes());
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
    // ponytail: cap at 8 workers; raise if much larger blocks need more.
    std::thread::available_parallelism().map(|n| n.get().min(8)).unwrap_or(1)
}

fn evaluate_candidates(buf: &[i32], n: usize, cands: &[Pred]) -> Vec<(usize, u64)> {
    let threads = worker_count();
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
    let chunk = (cands.len() + threads - 1) / threads;
    let mut out = Vec::new();
    // ponytail: scoped threads per block call, not a persistent pool; seen only
    // once per channel, so spawn cost is small next to the residual passes.
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for (ci, chunk_cands) in cands.chunks(chunk).enumerate() {
            let base = ci * chunk;
            handles.push(s.spawn(move || {
                let mut errs = Vec::with_capacity(n);
                let mut local = Vec::with_capacity(chunk_cands.len());
                for (j, pred) in chunk_cands.iter().enumerate() {
                    if residuals_into(buf, n, pred, &mut errs) {
                        local.push((base + j, estimate_cost(&errs, pred_header_len(pred))));
                    }
                }
                local
            }));
        }
        for h in handles {
            out.extend(h.join().unwrap());
        }
    });
    out
}

// Returns one block record: header, payload, then its CRC32 (u32 LE).
fn encode_block(block: &[i32], hist: &mut Hist, preset: Preset, bits: u16, sc: &mut Scratch) -> Vec<u8> {
    let start_hist = *hist;
    // Constant blocks skip predictor analysis.
    if block.iter().all(|&s| s == block[0]) {
        let v = block[0];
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
    let params = lpc_params(preset);
    let mut cands = Vec::with_capacity(5 + params.map_or(0, |(o, s)| o.len() * s.len()));
    for order in 0..=4 {
        cands.push(Pred::Fixed(order));
    }
    if let Some((orders, shifts)) = params {
        let r = autocorr(work_block, &mut sc.fbuf);
        let mut coeffs = lpc_coeffs_all(&r, work_block.len(), orders);
        // E1: rank orders by the expected bits per sample from Levinson-Durbin
        // and drop orders more than 0.25 bits above the best. Top-2-only lost
        // 2.6% on the 3-second sample; this margin kept every sample size.
        coeffs.sort_by(|a, b| a.2.total_cmp(&b.2));
        let best_bps = coeffs.first().map_or(f64::INFINITY, |c| c.2);
        coeffs.retain(|c| c.2 <= best_bps + 0.25);
        for &shift in shifts {
            for (_, a, _) in &coeffs {
                cands.push(Pred::Lpc(quantize_weights(a, shift), shift));
            }
        }
    }
    let work_buf = encode_window(work_block, &work_hist);
    let mut results = evaluate_candidates(&work_buf, work_block.len(), &cands);
    results.sort_unstable_by_key(|&(i, _)| i);
    let mut best_i = None;
    let mut best_est = u64::MAX;
    let mut second_i = None;
    let mut second_est = u64::MAX;
    for (i, est) in results {
        if est < best_est {
            second_i = best_i;
            second_est = best_est;
            best_i = Some(i);
            best_est = est;
        } else if est < second_est {
            second_i = Some(i);
            second_est = est;
        }
    }
    let best_pred = &cands[best_i.unwrap()];
    residuals_into(&work_buf, work_block.len(), best_pred, &mut sc.errs_a);
    let mut rec = build_record(block, best_pred, &sc.errs_a, wasted, bits, &mut sc.header, &mut sc.rice);
    if let Some(si) = second_i {
        let second = &cands[si];
        residuals_into(&work_buf, work_block.len(), second, &mut sc.errs_b);
        let rec2 = build_record(block, second, &sc.errs_b, wasted, bits, &mut sc.header, &mut sc.rice);
        if rec2.len() < rec.len() {
            rec = rec2;
        }
    }
    *hist = hist_after(block, &start_hist);
    rec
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
    if version != 1 && version != 2 {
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
    groups: usize,
    header_len: usize,
    body: Vec<u8>,
    seeks: Vec<Seek>,
    hists: Vec<Hist>,
    audio_crc: u32,
    done_frames: usize,
    preset: Preset,
    scratch: Scratch,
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
        Ok(StreamEncoder {
            channels: ch,
            frames,
            bits,
            sample_rate,
            groups,
            header_len,
            body: Vec::new(),
            seeks: Vec::with_capacity(groups),
            hists: vec![[0; MAX_ORDER]; ch],
            audio_crc: 0xFFFF_FFFF,
            done_frames: 0,
            preset: Preset::Default,
            scratch: Scratch::default(),
        })
    }

    pub fn set_preset(&mut self, preset: Preset) {
        self.preset = preset;
    }

    pub fn push_block(&mut self, block: &[i32]) -> Result<(), String> {
        let channels = self.channels;
        if block.len() % channels != 0 {
            return Err("block is not a whole number of frames".into());
        }
        let n = block.len() / channels;
        if n == 0 || n > BLOCK || self.done_frames + n > self.frames {
            return Err("bad block length".into());
        }
        if n != BLOCK.min(self.frames - self.done_frames) {
            return Err("block must be one full block group".into());
        }
        self.seeks.push((self.done_frames, self.header_len + self.body.len(), self.hists.clone()));
        let preset = self.preset;
        let bits = self.bits;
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
            let (sig0, sig1): (&[i32], &[i32]) = match best_mode {
                0 => (&left, &right),
                1 => (&left, &side),
                2 => (&right, &side),
                _ => (&mid, &side),
            };
            let rec0 = encode_block(sig0, &mut self.hists[0], preset, bits, &mut self.scratch);
            let rec1 = encode_block(sig1, &mut self.hists[1], preset, bits, &mut self.scratch);
            self.body.push(best_mode as u8);
            self.body.extend_from_slice(&rec0);
            self.body.extend_from_slice(&rec1);
        } else {
            for ch in 0..channels {
                let samples: Vec<i32> = block.iter().skip(ch).step_by(channels).copied().collect();
                let rec = encode_block(&samples, &mut self.hists[ch], preset, bits, &mut self.scratch);
                self.body.extend(rec);
            }
        }
        self.audio_crc = pcm_crc_update(self.audio_crc, block, self.bits);
        self.done_frames += n;
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<u8>, String> {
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
        out.extend((self.groups as u32).to_le_bytes());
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
}

pub fn encode(w: &Wav) -> Vec<u8> {
    encode_with_preset(w, Preset::Default)
}

pub fn encode_with_preset(w: &Wav, preset: Preset) -> Vec<u8> {
    let channels = w.channels as usize;
    let frames = w.samples.len() / channels;
    let mut enc = StreamEncoder::new(w.channels, w.sample_rate, w.bits, frames).unwrap();
    enc.set_preset(preset);
    for g in 0..frames.div_ceil(BLOCK) {
        let f0 = g * BLOCK;
        let f1 = (f0 + BLOCK).min(frames);
        enc.push_block(&w.samples[f0 * channels..f1 * channels]).unwrap();
    }
    enc.finish().unwrap()
}

// D1/D5: applies a predictor to residuals (or zero residuals for coding 2)
// into the contiguous window and output, specialized per predictor kind.
fn restore<E: Fn(usize) -> i32>(
    buf: &mut [i32],
    idx0: usize,
    pred: &Pred,
    n: usize,
    err: E,
    out: &mut Vec<i32>,
    wasted: u32,
) {
    match pred {
        Pred::Fixed(0) => {
            for i in 0..n {
                let t = err(i);
                buf[idx0 + i] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        Pred::Fixed(1) => {
            for i in 0..n {
                let idx = idx0 + i;
                let t = buf[idx - 1].wrapping_add(err(i));
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        Pred::Fixed(2) => {
            for i in 0..n {
                let idx = idx0 + i;
                let t = buf[idx - 1].wrapping_shl(1).wrapping_sub(buf[idx - 2]).wrapping_add(err(i));
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        Pred::Fixed(3) => {
            for i in 0..n {
                let idx = idx0 + i;
                let t = buf[idx - 1]
                    .wrapping_mul(3)
                    .wrapping_sub(buf[idx - 2].wrapping_mul(3))
                    .wrapping_add(buf[idx - 3])
                    .wrapping_add(err(i));
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        Pred::Fixed(_) => {
            for i in 0..n {
                let idx = idx0 + i;
                let t = buf[idx - 1]
                    .wrapping_shl(2)
                    .wrapping_sub(buf[idx - 2].wrapping_mul(6))
                    .wrapping_add(buf[idx - 3].wrapping_shl(2))
                    .wrapping_sub(buf[idx - 4])
                    .wrapping_add(err(i));
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
        Pred::Lpc(w, shift) => {
            let o = w.len();
            let shift = *shift;
            for i in 0..n {
                let idx = idx0 + i;
                let mut j = 0;
                let (mut s0, mut s1, mut s2, mut s3) = (0i64, 0i64, 0i64, 0i64);
                while j + 4 <= o {
                    let base = idx - 1 - j;
                    s0 = s0.wrapping_add((w[j] as i64).wrapping_mul(buf[base] as i64));
                    s1 = s1.wrapping_add((w[j + 1] as i64).wrapping_mul(buf[base - 1] as i64));
                    s2 = s2.wrapping_add((w[j + 2] as i64).wrapping_mul(buf[base - 2] as i64));
                    s3 = s3.wrapping_add((w[j + 3] as i64).wrapping_mul(buf[base - 3] as i64));
                    j += 4;
                }
                let mut sum = s0.wrapping_add(s1).wrapping_add(s2).wrapping_add(s3);
                while j < o {
                    sum = sum.wrapping_add((w[j] as i64).wrapping_mul(buf[idx - 1 - j] as i64));
                    j += 1;
                }
                let t = (sum >> shift).wrapping_add(err(i) as i64) as i32;
                buf[idx] = t;
                out.push(t.wrapping_shl(wasted));
            }
        }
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
            let w: Vec<i32> = wb.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect();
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
            let weights: Vec<i32> = wb.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect();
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
    if version >= 2 && (3..=7).contains(&coding) {
        rice_part = part_size_from_code(coding).ok_or("bad block coding")?;
        coding = 0;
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
                        let s = if bits == 16 {
                            i16::from_le_bytes([data[o], data[o + 1]]) as i32
                        } else {
                            let v = data[o] as u32 | (data[o + 1] as u32) << 8 | (data[o + 2] as u32) << 16;
                            ((v << 8) as i32) >> 8
                        };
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
                    restore(buf, idx0, &pred, n, |i| errs[i], out, wasted);
                } else {
                    errs.clear();
                    errs.resize(n, 0);
                    rice_decode_block(data, n, k, errs).ok_or("truncated rice data")?;
                    restore(buf, idx0, &pred, n, |i| errs[i], out, wasted);
                }
                *pos = end;
                done += n;
            }
        }
        1 => {
            let end = pos.checked_add(frames * width).ok_or("bad raw block")?;
            let raw = bytes.get(*pos..end).ok_or("truncated raw block")?;
            let mut i = 0;
            if bits == 16 {
                for c in raw.chunks_exact(2) {
                    let s = i16::from_le_bytes([c[0], c[1]]) as i32;
                    buf[MAX_ORDER + i] = s;
                    out.push(s);
                    i += 1;
                }
            } else {
                for c in raw.chunks_exact(3) {
                    let v = c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16;
                    let s = ((v << 8) as i32) >> 8;
                    buf[MAX_ORDER + i] = s;
                    out.push(s);
                    i += 1;
                }
            }
            *pos = end;
        }
        2 => restore(buf, MAX_ORDER, &pred, frames, |_| 0, out, wasted),
        8 if version >= 2 => {
            let end = pos.checked_add(width).ok_or("bad constant block")?;
            let vb = bytes.get(*pos..end).ok_or("truncated constant block")?;
            let v = if bits == 16 {
                i16::from_le_bytes([vb[0], vb[1]]) as i32
            } else {
                let x = vb[0] as u32 | (vb[1] as u32) << 8 | (vb[2] as u32) << 16;
                ((x << 8) as i32) >> 8
            };
            let t = v >> wasted;
            for i in 0..frames {
                buf[MAX_ORDER + i] = t;
                out.push(v);
            }
            *pos = end;
        }
        _ => return Err("bad block coding".into()),
    }
    let old_hist = *hist;
    let nout = out.len();
    for j in 0..MAX_ORDER {
        hist[j] = if j < nout { out[nout - 1 - j] as i64 } else { old_hist[j - nout] };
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
    if dec.pos != bytes.len() {
        return Err("trailing data".into());
    }
    if dec.audio_crc ^ 0xFFFF_FFFF != dec.expected_audio_crc {
        return Err("audio checksum mismatch".into());
    }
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
        for name in ["sample-15s.wav", "sample-3s-stereo.wav", "sample-speech-5m.wav"] {
            let wav_bytes = std::fs::read(name).unwrap_or_else(|e| panic!("{name}: {e}"));
            let wav = read_wav(&wav_bytes).unwrap();
            let fixed_size = encode_with(&wav, false).len();
            let enc = encode(&wav);
            let dec = decode(&enc).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(dec.channels, wav.channels, "{name}");
            assert_eq!(dec.sample_rate, wav.sample_rate, "{name}");
            assert_eq!(dec.bits, wav.bits, "{name}");
            assert_eq!(dec.samples, wav.samples, "{name}");
            println!("{name}: {} bytes, {:.3} of WAV (v0.3 fixed: {:.3})", enc.len(), enc.len() as f64 / wav_bytes.len() as f64, fixed_size as f64 / wav_bytes.len() as f64);
            if enc.len() < fixed_size {
                wins += 1;
            }
        }
        assert!(wins >= 2, "LPC won only {wins} of 3 files");
    }

    #[test]
    fn stereo_shrinks_and_decodes_exact() {
        let wav_bytes = std::fs::read("sample-3s-stereo.wav").unwrap();
        let wav = read_wav(&wav_bytes).unwrap();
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
    fn streaming_requires_full_block_groups() {
        let mut enc = StreamEncoder::new(1, 48000, 16, 2048).unwrap();
        assert!(enc.push_block(&vec![0i32; 1024]).is_err());
        enc.push_block(&vec![0i32; 2048]).unwrap();
        let bytes = enc.finish().unwrap();
        assert_eq!(decode(&bytes).unwrap().samples, vec![0i32; 2048]);
    }

    #[test]
    fn bad_seek_offset_is_rejected() {
        let wav = read_wav(&std::fs::read("sample-3s-stereo.wav").unwrap()).unwrap();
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
                samples: noise.iter().flat_map(|&s| [s, s.wrapping_add(12345)]).collect() }),
        ];
        for name in ["sample-15s.wav", "sample-3s-stereo.wav", "sample-speech-5m.wav"] {
            files.push((name.into(), read_wav(&std::fs::read(name).unwrap()).unwrap()));
        }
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
        let wav = read_wav(&std::fs::read("sample-3s-stereo.wav").unwrap()).unwrap();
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
        for name in ["sample-15s.wav", "sample-3s-stereo.wav", "sample-speech-5m.wav"] {
            let wav = read_wav(&std::fs::read(name).unwrap()).unwrap();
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
        let wav_bytes = std::fs::read("tests/sample-24bit.wav").unwrap();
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
        let wav = read_wav(&std::fs::read("sample-3s-stereo.wav").unwrap()).unwrap();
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
        let wav = read_wav(&std::fs::read("sample-3s-stereo.wav").unwrap()).unwrap();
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
}
