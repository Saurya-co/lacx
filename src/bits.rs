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

pub struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    buf: u64,
    nbits: u32,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        BitReader { bytes, pos: 0, buf: 0, nbits: 0 }
    }

    #[inline]
    fn refill(&mut self) {
        while self.nbits <= 56 && self.pos < self.bytes.len() {
            self.buf |= (self.bytes[self.pos] as u64) << self.nbits;
            self.pos += 1;
            self.nbits += 8;
        }
    }

    pub fn read_bits(&mut self, count: u32) -> Option<u64> {
        if count == 0 {
            return Some(0);
        }
        if count > 64 {
            return None;
        }
        if self.nbits >= count {
            let value = if count == 64 { self.buf } else { self.buf & ((1u64 << count) - 1) };
            if count == 64 {
                self.buf = 0;
                self.nbits = 0;
            } else {
                self.buf >>= count;
                self.nbits -= count;
            }
            return Some(value);
        }
        let mut value = 0u64;
        let mut done = 0u32;
        while done < count {
            if self.nbits == 0 {
                self.refill();
                if self.nbits == 0 {
                    return None;
                }
            }
            let take = (count - done).min(self.nbits);
            let mask = if take == 64 { u64::MAX } else { (1u64 << take) - 1 };
            value |= (self.buf & mask) << done;
            self.buf >>= take;
            self.nbits -= take;
            done += take;
        }
        Some(value)
    }

    pub fn read_unary(&mut self) -> Option<u32> {
        let mut q = 0u32;
        loop {
            if self.nbits == 0 {
                self.refill();
                if self.nbits == 0 {
                    return None;
                }
            }
            let valid = if self.nbits == 64 { u64::MAX } else { (1u64 << self.nbits) - 1 };
            let ones = self.buf & valid;
            if ones != 0 {
                let t = ones.trailing_zeros();
                let used = t + 1;
                if used >= 64 {
                    self.buf = 0;
                    self.nbits = 0;
                } else {
                    self.buf >>= used;
                    self.nbits -= used;
                }
                return q.checked_add(t);
            }
            q = q.checked_add(self.nbits)?;
            self.buf = 0;
            self.nbits = 0;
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

pub fn rice_decode(bytes: &[u8], count: usize, k: u32) -> Option<Vec<i32>> {
    let mut out = Vec::with_capacity(count);
    rice_decode_into(bytes, count, k, &mut out)?;
    Some(out)
}

pub fn rice_decode_into(bytes: &[u8], count: usize, k: u32, out: &mut Vec<i32>) -> Option<()> {
    let mut r = BitReader::new(bytes);
    for _ in 0..count {
        let q = r.read_unary()? as u64;
        let rem = if k > 0 { r.read_bits(k)? } else { 0 };
        out.push(unzigzag((q << k) | rem));
    }
    Some(())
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

    #[test]
    fn integers_survive_rice() {
        let list: Vec<i32> = vec![0, -1, 1, -2, 2, 3, -3, 100, -100, 32767, -32768];
        for k in 0..=16 {
            let enc = rice_encode(&list, k);
            assert_eq!(rice_decode(&enc, list.len(), k), Some(list.clone()), "k={k}");
        }
        // ponytail: unary q takes q bits, so huge values need a big k
        let big = vec![i32::MAX, i32::MIN];
        let enc = rice_encode(&big, 24);
        assert_eq!(rice_decode(&enc, big.len(), 24), Some(big));
    }

    #[test]
    fn read_bits_large_after_partial() {
        let data = [0b1010_0101u8, 0x5A, 0x33, 0xFF, 0x80, 0x7F, 0x01, 0xAA, 0xC3];
        let mut r = BitReader::new(&data);
        assert_eq!(r.read_bits(4), Some(0b0101));
        let mut want = 0u64;
        for i in 0..64 {
            let bit = (data[(i + 4) / 8] >> ((i + 4) % 8)) & 1;
            want |= (bit as u64) << i;
        }
        assert_eq!(r.read_bits(64), Some(want));
        assert_eq!(r.read_bits(4), Some(0b1100));
        assert_eq!(r.read_bits(1), None);
    }
}
