//! `quickXorHash`, OneDrive's content hash (personal and work accounts).
//! Computed as a stream: memory use is constant.
//!
//! The hash is a 160-bit circular register. Each byte is XORed into it at a
//! position that advances by 11 bits, then the total length is combined
//! into the last 8 bytes.

use std::io::Read;
use std::path::Path;

use base64::Engine;

#[cfg(test)]
mod vectors;

const WIDTH_BITS: usize = 160;
const SHIFT: usize = 11;

#[derive(Clone)]
pub struct QuickXor {
    /// Accumulated XOR per byte-position modulo 160. Because bit shifts repeat
    /// every 160 bytes (`gcd(160, 11) == 1`) and XOR is commutative/associative,
    /// full 160-byte chunks fold via straight SIMD-friendly XOR and are only
    /// bit-shifted into the 20-byte register once in `finalize`.
    lanes: [u8; WIDTH_BITS],
    offset: usize,
    len: u64,
}

impl Default for QuickXor {
    fn default() -> Self {
        Self {
            lanes: [0u8; WIDTH_BITS],
            offset: 0,
            len: 0,
        }
    }
}

impl QuickXor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.len = self.len.wrapping_add(data.len() as u64);

        if self.offset != 0 {
            let take = (WIDTH_BITS - self.offset).min(data.len());
            for (dst, &src) in self.lanes[self.offset..self.offset + take]
                .iter_mut()
                .zip(&data[..take])
            {
                *dst ^= src;
            }
            self.offset = (self.offset + take) % WIDTH_BITS;
            data = &data[take..];
        }

        let (chunks, rem) = data.as_chunks::<WIDTH_BITS>();
        for chunk in chunks {
            for (dst, &src) in self.lanes.iter_mut().zip(chunk) {
                *dst ^= src;
            }
        }

        if !rem.is_empty() {
            for (dst, &src) in self.lanes[..rem.len()].iter_mut().zip(rem) {
                *dst ^= src;
            }
            self.offset = rem.len();
        }
    }

    pub fn finalize(self) -> [u8; 20] {
        let mut reg = [0u8; 20];
        let mut pos = 0usize;
        for b in self.lanes {
            if b != 0 {
                let idx = pos / 8;
                let off = pos % 8;
                reg[idx] ^= b << off;
                if off != 0 {
                    // Bits that overflow the byte go to the next one; after the last
                    // byte the register wraps around to the first.
                    reg[(idx + 1) % 20] ^= b >> (8 - off);
                }
            }
            pos = (pos + SHIFT) % WIDTH_BITS;
        }
        for (i, b) in self.len.to_le_bytes().iter().enumerate() {
            reg[12 + i] ^= b;
        }
        reg
    }

    /// Hash in Graph's format (`file.hashes.quickXorHash`): standard base64.
    pub fn finalize_base64(self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.finalize())
    }
}

pub fn hash_bytes(data: &[u8]) -> String {
    let mut h = QuickXor::new();
    h.update(data);
    h.finalize_base64()
}

pub fn hash_reader(mut reader: impl Read) -> std::io::Result<String> {
    let mut h = QuickXor::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(h.finalize_base64()),
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn hash_file(path: &Path) -> std::io::Result<String> {
    hash_reader(std::fs::File::open(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_reference_vectors() {
        let b64 = base64::engine::general_purpose::STANDARD;
        assert!(vectors::VECTORS.len() >= 70);
        for (input, expected) in vectors::VECTORS {
            let data = b64.decode(input).unwrap();
            assert_eq!(&hash_bytes(&data), expected, "input of {} bytes", data.len());
        }
    }

    #[test]
    fn chunking_does_not_change_the_result() {
        let data: Vec<u8> = (0..10_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let whole = hash_bytes(&data);
        for chunk in [1, 7, 160, 4096] {
            let mut h = QuickXor::new();
            data.chunks(chunk).for_each(|c| h.update(c));
            assert_eq!(h.finalize_base64(), whole);
        }
        assert_eq!(hash_reader(&data[..]).unwrap(), whole);
    }
}
