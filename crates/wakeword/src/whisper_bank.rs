// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Compact int8-quantized background negative embedding bank (`QNB1`, ~2 MB for 512 x 3840).
//! Loaded lazily ONLY during online adaptation or custom-phrase compilation (0 MB idle RAM).

use std::fs;
use std::path::Path;

use crate::whisper_mel::fnv1a_64;

const QNB_MAGIC: &[u8; 4] = b"QNB1";
const QNB_VERSION: u32 = 1;

/// Compact int8-quantized background negative embedding bank (`QNB1`, ~2 MB for 512 x 3840).
/// Loaded lazily ONLY during online adaptation or custom-phrase compilation (0 MB idle RAM!).
#[derive(Debug, Clone)]
pub struct NegativeEmbeddingBank {
    pub dims: usize,
    pub scales: Vec<f32>,
    /// Row-major `[num_rows * dims]` quantized values (`v ≈ q as f32 * scales[row]`).
    pub data: Vec<i8>,
}

impl NegativeEmbeddingBank {
    pub fn num_rows(&self) -> usize {
        self.scales.len()
    }

    /// Quantizes float32 unit-norm embeddings `[num_rows][dims]` into a compact `QNB1` bank.
    pub fn from_embeddings(embs: &[Vec<f32>]) -> Result<Self, String> {
        let first = embs.first().ok_or_else(|| "empty negative bank".to_string())?;
        let dims = first.len();
        if dims == 0 || dims > 16_384 {
            return Err(format!("invalid negative bank dims {dims}"));
        }
        let mut scales = Vec::with_capacity(embs.len());
        let mut data = Vec::with_capacity(embs.len() * dims);
        for row in embs {
            if row.len() != dims {
                return Err("inconsistent embedding dimension in negative bank".into());
            }
            let max_abs = row.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
            let scale = if max_abs > 1e-8 { max_abs / 127.0 } else { 1.0 };
            scales.push(scale);
            let inv = 1.0 / scale;
            for &x in row {
                let q = (x * inv).round().clamp(-127.0, 127.0) as i8;
                data.push(q);
            }
        }
        Ok(Self { dims, scales, data })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let n = self.scales.len();
        let mut buf = Vec::with_capacity(16 + n * (4 + self.dims) + 8);
        buf.extend_from_slice(QNB_MAGIC);
        buf.extend_from_slice(&QNB_VERSION.to_le_bytes());
        buf.extend_from_slice(&(n as u32).to_le_bytes());
        buf.extend_from_slice(&(self.dims as u32).to_le_bytes());
        for (i, &sc) in self.scales.iter().enumerate() {
            buf.extend_from_slice(&sc.to_le_bytes());
            let row = &self.data[i * self.dims..(i + 1) * self.dims];
            buf.extend(row.iter().map(|&q| q as u8));
        }
        let csum = fnv1a_64(&buf);
        buf.extend_from_slice(&csum.to_le_bytes());
        buf
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 24 || &bytes[0..4] != QNB_MAGIC {
            return Err("invalid qnb1 header".into());
        }
        let body = &bytes[..bytes.len() - 8];
        let expected = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
        let actual = fnv1a_64(body);
        if actual != expected {
            return Err("qnb1 checksum mismatch".into());
        }
        let rd_u32 = |o: usize| u32::from_le_bytes(body[o..o + 4].try_into().unwrap());
        if rd_u32(4) != QNB_VERSION {
            return Err("unsupported qnb1 version".into());
        }
        let n = rd_u32(8) as usize;
        let dims = rd_u32(12) as usize;
        if n == 0 || n > 8192 || dims == 0 || dims > 16_384 {
            return Err(format!("invalid qnb1 shape ({n}, {dims})"));
        }
        let row_bytes = 4usize.checked_add(dims).ok_or("qnb1 row overflow")?;
        let need = 16usize
            .checked_add(n.checked_mul(row_bytes).ok_or("qnb1 size overflow")?)
            .ok_or("qnb1 size overflow")?;
        if body.len() != need {
            return Err(format!("qnb1 length mismatch ({} != {need})", body.len()));
        }
        let mut scales = Vec::with_capacity(n);
        let mut data = Vec::with_capacity(n * dims);
        let mut off = 16;
        for _ in 0..n {
            let sc = f32::from_le_bytes(body[off..off + 4].try_into().unwrap());
            if !sc.is_finite() || sc < 0.0 {
                return Err("invalid qnb1 row scale".into());
            }
            scales.push(sc);
            off += 4;
            data.extend(body[off..off + dims].iter().map(|&u| u as i8));
            off += dims;
        }
        Ok(Self { dims, scales, data })
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        Self::from_bytes(&data)
    }

    /// Dot product of row `idx` against weight vector `w` plus `bias`.
    #[inline]
    pub fn score_row(&self, idx: usize, w: &[f32], bias: f32) -> f32 {
        let row = &self.data[idx * self.dims..(idx + 1) * self.dims];
        let mut acc = 0.0f64;
        for (&q, &wi) in row.iter().zip(w.iter()) {
            acc += (q as f64) * (wi as f64);
        }
        (acc * (self.scales[idx] as f64) + (bias as f64)) as f32
    }

    /// Maximum score achieved by any background negative row in the bank.
    pub fn max_score(&self, w: &[f32], bias: f32) -> f32 {
        let mut best = f32::NEG_INFINITY;
        for i in 0..self.scales.len() {
            let s = self.score_row(i, w, bias);
            if s > best {
                best = s;
            }
        }
        best
    }
}
