//! `quickXorHash`, le hash de contenu de OneDrive (comptes personnels et
//! professionnels). Calcul en flux : la mémoire utilisée est constante.
//!
//! Le hash est un registre circulaire de 160 bits. Chaque octet y est combiné
//! par XOR à une position qui avance de 11 bits, puis la longueur totale est
//! combinée aux 8 derniers octets.

use std::io::Read;
use std::path::Path;

use base64::Engine;

#[cfg(test)]
mod vectors;

const WIDTH_BITS: usize = 160;
const SHIFT: usize = 11;

#[derive(Clone, Default)]
pub struct QuickXor {
    reg: [u8; 20],
    pos: usize,
    len: u64,
}

impl QuickXor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, data: &[u8]) {
        for &b in data {
            let idx = self.pos / 8;
            let off = self.pos % 8;
            self.reg[idx] ^= b << off;
            if off != 0 {
                // Les bits qui débordent de l'octet passent au suivant ; après
                // le dernier octet le registre reboucle sur le premier.
                self.reg[(idx + 1) % 20] ^= b >> (8 - off);
            }
            self.pos = (self.pos + SHIFT) % WIDTH_BITS;
        }
        self.len = self.len.wrapping_add(data.len() as u64);
    }

    pub fn finalize(mut self) -> [u8; 20] {
        for (i, b) in self.len.to_le_bytes().iter().enumerate() {
            self.reg[12 + i] ^= b;
        }
        self.reg
    }

    /// Hash au format de Graph (`file.hashes.quickXorHash`) : base64 standard.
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
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finalize_base64());
        }
        h.update(&buf[..n]);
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
            assert_eq!(&hash_bytes(&data), expected, "entrée de {} octets", data.len());
        }
    }

    #[test]
    fn chunking_does_not_change_the_result() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let whole = hash_bytes(&data);
        for chunk in [1, 7, 160, 4096] {
            let mut h = QuickXor::new();
            data.chunks(chunk).for_each(|c| h.update(c));
            assert_eq!(h.finalize_base64(), whole);
        }
        assert_eq!(hash_reader(&data[..]).unwrap(), whole);
    }
}
