// Bit packing (LSB first) and Rice coding.

// Appends a bit stream to an existing byte buffer, starting at a byte boundary.
struct BitSink<'a> {
    bytes: &'a mut Vec<u8>,
    buf: u64,
    nbits: u32,
}

impl<'a> BitSink<'a> {
    #[inline]
    fn write_bits(&mut self, value: u64, count: u32) {
        debug_assert!(count < 64);
        if count == 0 {
            return;
        }
        let mask = (1u64 << count) - 1;
        self.buf |= (value & mask) << self.nbits;
        self.nbits += count;
        while self.nbits >= 8 {
            self.bytes.push(self.buf as u8);
            self.buf >>= 8;
            self.nbits -= 8;
        }
    }

    #[inline]
    fn write_zeros(&mut self, mut q: u64) {
        if q == 0 {
            return;
        }
        if self.nbits != 0 {
            let take = ((8 - self.nbits) as u64).min(q);
            self.nbits += take as u32;
            q -= take;
            if self.nbits == 8 {
                self.bytes.push(self.buf as u8);
                self.buf >>= 8;
                self.nbits = 0;
            }
        }
        let whole = (q / 8) as usize;
        if whole != 0 {
            self.bytes.resize(self.bytes.len() + whole, 0);
            q -= whole as u64 * 8;
        }
        if q != 0 {
            self.nbits = q as u32;
        }
    }

    #[inline]
    fn write_unary(&mut self, q: u64) {
        self.write_zeros(q);
        self.write_bits(1, 1);
    }

    fn finish(self) {
        if self.nbits > 0 {
            self.bytes.push(self.buf as u8);
        }
    }
}

// signed -> unsigned: 0, -1, 1, -2 -> 0, 1, 2, 3
pub fn zigzag(x: i32) -> u64 {
    (((x << 1) ^ (x >> 31)) as u32) as u64
}

pub fn unzigzag(u: u64) -> i32 {
    ((u >> 1) as i32) ^ -((u & 1) as i32)
}

pub fn rice_encode(values: &[i32], k: u32) -> Vec<u8> {
    let mut out = Vec::new();
    rice_encode_into(values, k, &mut out);
    out
}

pub fn rice_encode_into(values: &[i32], k: u32, out: &mut Vec<u8>) {
    let mut w = BitSink { bytes: out, buf: 0, nbits: 0 };
    if k == 0 {
        for &v in values {
            w.write_unary(zigzag(v));
        }
    } else {
        let mask = (1u64 << k) - 1;
        for &v in values {
            let u = zigzag(v);
            w.write_unary(u >> k);
            w.write_bits(u & mask, k);
        }
    }
    w.finish();
}

// D2: decodes `count` Rice residuals into `out[..count]` in one pass over the
// byte slice, keeping the current 64-bit word in registers.
pub fn rice_decode_block(bytes: &[u8], count: usize, k: u32, out: &mut [i32]) -> Option<()> {
    if k > 32 || out.len() < count {
        return None;
    }
    let mut pos = 0usize;
    let mut buf = 0u64;
    let mut nbits = 0u32;
    for slot in out.iter_mut().take(count) {
        let mut q = 0u64;
        loop {
            while nbits <= 56 && pos < bytes.len() {
                buf |= (bytes[pos] as u64) << nbits;
                pos += 1;
                nbits += 8;
            }
            if nbits == 0 {
                return None;
            }
            let tz = buf.trailing_zeros() as u64;
            if tz < nbits as u64 {
                q = q.checked_add(tz)?;
                let used = tz as u32 + 1;
                if used >= 64 {
                    buf = 0;
                    nbits = 0;
                } else {
                    buf >>= used;
                    nbits -= used;
                }
                break;
            }
            q = q.checked_add(nbits as u64)?;
            if q > u32::MAX as u64 {
                return None;
            }
            buf = 0;
            nbits = 0;
        }
        if q > u32::MAX as u64 {
            return None;
        }
        let rem = if k > 0 {
            while nbits < k && pos < bytes.len() {
                buf |= (bytes[pos] as u64) << nbits;
                pos += 1;
                nbits += 8;
            }
            if nbits < k {
                return None;
            }
            let r = buf & ((1u64 << k) - 1);
            buf >>= k;
            nbits -= k;
            r
        } else {
            0
        };
        *slot = unzigzag((q << k) | rem);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(values: &[i32], k: u32) {
        let enc = rice_encode(values, k);
        let mut out = vec![0i32; values.len()];
        assert_eq!(rice_decode_block(&enc, values.len(), k, &mut out), Some(()), "k={k}");
        assert_eq!(out, values, "k={k}");
    }

    #[test]
    fn integers_survive_rice() {
        let list: Vec<i32> = vec![0, -1, 1, -2, 2, 3, -3, 100, -100, 32767, -32768];
        for k in 0..=16 {
            roundtrip(&list, k);
        }
        // ponytail: unary q takes q bits, so huge values need a big k
        roundtrip(&[i32::MAX, i32::MIN], 24);
    }
}
