//! Pure-Rust, zero-dependency, AVX2-accelerated ITU-T H.264 Baseline Profile (`profile_idc=66`)
//! fast encoder for draft (`--preset ultrafast`) CPU rendering.
//!
//! Encodes planar BT.709 TV-range YUV420p frames directly from shared memory into Annex-B H.264
//! closed-GOP streams (`SPS + PPS + IDR + P-slices` with `repeat-headers=1`), eliminating per-worker
//! FFmpeg subprocess overhead and multi-gigabyte Unix pipe transfers.

use cef_rs_core::{ErrorCode, RenderResult, StructuredError};

// ---------------------------------------------------------------------------
// H.264 quantization / dequantization / scan tables (ITU-T H.264 Annex / Ch. 8)
// ---------------------------------------------------------------------------

/// Forward quantization multipliers `MF[qp % 6][pos_type]` (`0: even,even`, `1: odd,odd`, `2: mixed`).
const MF: [[i32; 3]; 6] = [
    [13107, 5243, 8066],
    [11916, 4660, 7490],
    [10082, 4194, 6554],
    [9362, 3647, 5825],
    [8192, 3355, 5243],
    [7282, 2893, 4559],
];

/// Dequantization scale factors `V[qp % 6][pos_type]` (H.264 Table 8-14).
const V_SCALE: [[i32; 3]; 6] = [
    [10, 16, 13],
    [11, 18, 14],
    [13, 20, 16],
    [14, 23, 18],
    [16, 25, 20],
    [18, 29, 23],
];

/// Position type (0, 1, or 2) for each raster index `0..16` in a 4x4 block.
const POS_TYPE: [usize; 16] = [0, 2, 0, 2, 2, 1, 2, 1, 0, 2, 0, 2, 2, 1, 2, 1];

/// Standard 4x4 zigzag scan order.
const ZIGZAG_4X4: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

/// H.264 Table 8-15: `QP_C` mapping from luma QP `0..=51`.
const CHROMA_QP_TABLE: [u8; 52] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 29, 30, 31, 32, 32, 33, 34, 34, 35, 35, 36, 36, 37, 37, 37, 38, 38, 38, 39, 39,
    39, 39,
];

/// Inter `coded_block_pattern` -> `codeNum` lookup (inverse of H.264 Table 9-4 for Inter MBs).
const INTER_CBP_TO_CODE_NUM: [u8; 48] = {
    const TABLE: [u8; 48] = [
        0, 16, 1, 2, 4, 8, 32, 3, 5, 10, 12, 15, 47, 7, 11, 13, 14, 6, 9, 31, 35, 37, 42, 44, 33,
        34, 36, 40, 39, 43, 45, 46, 17, 18, 20, 24, 19, 21, 26, 28, 23, 27, 29, 30, 22, 25, 38, 41,
    ];
    let mut inv = [0u8; 48];
    let mut i = 0;
    while i < 48 {
        inv[TABLE[i] as usize] = i as u8;
        i += 1;
    }
    inv
};

// ---------------------------------------------------------------------------
// CAVLC VLC tables (H.264 Tables 9-5, 9-7, 9-8, 9-9, 9-10)
// Stored as `(code, bit_len)` tuples.
// ---------------------------------------------------------------------------

/// `coeff_token` VLC table for `0 <= nC < 2` (Table 9-5 col 1): indexed by `[total_coeff][trailing_ones]`.
const COEFF_TOKEN_0: [[(u16, u8); 4]; 17] = [
    [(1, 1), (0, 0), (0, 0), (0, 0)],
    [(5, 6), (1, 2), (0, 0), (0, 0)],
    [(7, 8), (4, 6), (1, 3), (0, 0)],
    [(7, 9), (6, 8), (5, 7), (3, 5)],
    [(7, 10), (6, 9), (5, 8), (3, 6)],
    [(7, 11), (6, 10), (5, 9), (4, 7)],
    [(15, 13), (6, 11), (5, 10), (4, 8)],
    [(11, 13), (14, 13), (5, 11), (4, 9)],
    [(8, 13), (10, 13), (13, 13), (4, 10)],
    [(15, 14), (14, 14), (9, 13), (4, 11)],
    [(11, 14), (10, 14), (13, 14), (12, 13)],
    [(15, 15), (14, 15), (9, 14), (12, 14)],
    [(11, 15), (10, 15), (13, 15), (8, 14)],
    [(15, 16), (1, 15), (9, 15), (12, 15)],
    [(11, 16), (14, 16), (13, 16), (8, 15)],
    [(7, 16), (10, 16), (9, 16), (12, 16)],
    [(4, 16), (6, 16), (5, 16), (8, 16)],
];

/// `coeff_token` VLC table for `2 <= nC < 4` (Table 9-5 col 2).
const COEFF_TOKEN_1: [[(u16, u8); 4]; 17] = [
    [(3, 2), (0, 0), (0, 0), (0, 0)],
    [(11, 6), (2, 2), (0, 0), (0, 0)],
    [(7, 6), (7, 5), (3, 3), (0, 0)],
    [(7, 7), (10, 6), (9, 6), (5, 4)],
    [(7, 8), (6, 6), (5, 6), (4, 4)],
    [(4, 8), (6, 7), (5, 7), (6, 5)],
    [(7, 9), (6, 8), (5, 8), (8, 6)],
    [(15, 11), (6, 9), (5, 9), (4, 6)],
    [(11, 11), (14, 11), (13, 11), (4, 7)],
    [(15, 12), (10, 11), (9, 11), (4, 9)],
    [(11, 12), (14, 12), (13, 12), (12, 11)],
    [(8, 12), (10, 12), (9, 12), (8, 11)],
    [(15, 13), (14, 13), (13, 13), (12, 12)],
    [(11, 13), (10, 13), (9, 13), (12, 13)],
    [(7, 13), (11, 14), (6, 13), (8, 13)],
    [(9, 14), (8, 14), (10, 14), (1, 13)],
    [(7, 14), (6, 14), (5, 14), (4, 14)],
];

/// `coeff_token` VLC table for `4 <= nC < 8` (Table 9-5 col 3).
const COEFF_TOKEN_2: [[(u16, u8); 4]; 17] = [
    [(15, 4), (0, 0), (0, 0), (0, 0)],
    [(15, 6), (14, 4), (0, 0), (0, 0)],
    [(11, 6), (15, 5), (13, 4), (0, 0)],
    [(8, 6), (12, 5), (14, 5), (12, 4)],
    [(15, 7), (10, 5), (11, 5), (11, 4)],
    [(11, 7), (8, 5), (9, 5), (10, 4)],
    [(9, 7), (14, 6), (13, 6), (9, 4)],
    [(8, 7), (10, 6), (9, 6), (8, 4)],
    [(15, 8), (14, 7), (13, 7), (13, 5)],
    [(11, 8), (14, 8), (10, 7), (12, 6)],
    [(15, 9), (10, 8), (13, 8), (12, 7)],
    [(11, 9), (14, 9), (9, 8), (12, 8)],
    [(8, 9), (10, 9), (13, 9), (8, 8)],
    [(13, 10), (7, 9), (9, 9), (12, 9)],
    [(9, 10), (12, 10), (11, 10), (10, 10)],
    [(5, 10), (8, 10), (7, 10), (6, 10)],
    [(1, 10), (4, 10), (3, 10), (2, 10)],
];

/// `coeff_token` VLC table for Chroma DC (`nC == -1`, Table 9-5 col 5): `[0..=4][0..=3]`.
const COEFF_TOKEN_CHROMA_DC: [[(u16, u8); 4]; 5] = [
    [(1, 2), (0, 0), (0, 0), (0, 0)],
    [(7, 6), (1, 1), (0, 0), (0, 0)],
    [(4, 6), (6, 6), (1, 3), (0, 0)],
    [(3, 6), (3, 7), (2, 7), (5, 6)],
    [(2, 6), (3, 8), (2, 8), (0, 7)],
];

/// `total_zeros` for 4x4 blocks (Tables 9-7 & 9-8): `[total_coeff - 1][total_zeros]`.
const TOTAL_ZEROS_4X4: [[(u16, u8); 16]; 15] = [
    [
        (1, 1),
        (3, 3),
        (2, 3),
        (3, 4),
        (2, 4),
        (3, 5),
        (2, 5),
        (3, 6),
        (2, 6),
        (3, 7),
        (2, 7),
        (3, 8),
        (2, 8),
        (3, 9),
        (2, 9),
        (1, 9),
    ],
    [
        (7, 3),
        (6, 3),
        (5, 3),
        (4, 3),
        (3, 3),
        (5, 4),
        (4, 4),
        (3, 4),
        (2, 4),
        (3, 5),
        (2, 5),
        (3, 6),
        (2, 6),
        (1, 6),
        (0, 6),
        (0, 0),
    ],
    [
        (5, 4),
        (7, 3),
        (6, 3),
        (5, 3),
        (4, 4),
        (3, 4),
        (4, 3),
        (3, 3),
        (2, 4),
        (3, 5),
        (2, 5),
        (1, 6),
        (1, 5),
        (0, 6),
        (0, 0),
        (0, 0),
    ],
    [
        (3, 5),
        (7, 3),
        (5, 4),
        (4, 4),
        (6, 3),
        (5, 3),
        (4, 3),
        (3, 4),
        (3, 3),
        (2, 4),
        (2, 5),
        (1, 5),
        (0, 5),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (5, 4),
        (4, 4),
        (3, 4),
        (7, 3),
        (6, 3),
        (5, 3),
        (4, 3),
        (3, 3),
        (2, 4),
        (1, 5),
        (1, 4),
        (0, 5),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (1, 6),
        (1, 5),
        (7, 3),
        (6, 3),
        (5, 3),
        (4, 3),
        (3, 3),
        (2, 3),
        (1, 4),
        (1, 3),
        (0, 6),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (1, 6),
        (1, 5),
        (5, 3),
        (4, 3),
        (3, 3),
        (3, 2),
        (2, 3),
        (1, 4),
        (1, 3),
        (0, 6),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (1, 6),
        (1, 4),
        (1, 5),
        (3, 3),
        (3, 2),
        (2, 2),
        (2, 3),
        (1, 3),
        (0, 6),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (1, 6),
        (0, 6),
        (1, 4),
        (3, 2),
        (2, 2),
        (1, 3),
        (1, 2),
        (1, 5),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (1, 5),
        (0, 5),
        (1, 3),
        (3, 2),
        (2, 2),
        (1, 2),
        (1, 4),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (0, 4),
        (1, 4),
        (1, 3),
        (2, 3),
        (1, 1),
        (3, 3),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (0, 4),
        (1, 4),
        (1, 2),
        (1, 1),
        (1, 3),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (0, 3),
        (1, 3),
        (1, 1),
        (1, 2),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (0, 2),
        (1, 2),
        (1, 1),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (0, 1),
        (1, 1),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
];

/// `total_zeros` for Chroma DC 2x2 blocks (Table 9-9a): `[total_coeff - 1][total_zeros]`.
const TOTAL_ZEROS_CHROMA_DC: [[(u16, u8); 4]; 3] = [
    [(1, 1), (1, 2), (1, 3), (0, 3)],
    [(1, 1), (1, 2), (0, 2), (0, 0)],
    [(1, 1), (0, 1), (0, 0), (0, 0)],
];

/// `run_before` VLC table (Table 9-10): `[zeros_left_idx (0..6 for 1..=6, 6 for >=7)][run_before]`.
const RUN_BEFORE_TABLE: [[(u16, u8); 15]; 7] = [
    [
        (1, 1),
        (0, 1),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (1, 1),
        (1, 2),
        (0, 2),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (3, 2),
        (2, 2),
        (1, 2),
        (0, 2),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (3, 2),
        (2, 2),
        (1, 2),
        (1, 3),
        (0, 3),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (3, 2),
        (2, 2),
        (3, 3),
        (2, 3),
        (1, 3),
        (0, 3),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (3, 2),
        (0, 3),
        (1, 3),
        (3, 3),
        (2, 3),
        (5, 3),
        (4, 3),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
        (0, 0),
    ],
    [
        (7, 3),
        (6, 3),
        (5, 3),
        (4, 3),
        (3, 3),
        (2, 3),
        (1, 3),
        (1, 4),
        (1, 5),
        (1, 6),
        (1, 7),
        (1, 8),
        (1, 9),
        (1, 10),
        (1, 11),
    ],
];

// ---------------------------------------------------------------------------
// Fast 64-bit buffered bitstream writer with Annex-B EPB escaping
// ---------------------------------------------------------------------------

struct BitWriter {
    rbsp: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl BitWriter {
    fn new(capacity: usize) -> Self {
        Self {
            rbsp: Vec::with_capacity(capacity),
            acc: 0,
            bits: 0,
        }
    }

    #[inline(always)]
    fn clear(&mut self) {
        self.rbsp.clear();
        self.acc = 0;
        self.bits = 0;
    }

    #[inline(always)]
    fn write_bits(&mut self, val: u32, n: u32) {
        debug_assert!(n <= 32);
        if n == 0 {
            return;
        }
        let mask = if n == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << n) - 1
        };
        self.acc = (self.acc << n) | (u64::from(val) & mask);
        self.bits += n;
        if self.bits >= 32 {
            self.bits -= 32;
            let word = (self.acc >> self.bits) as u32;
            self.rbsp.extend_from_slice(&word.to_be_bytes());
        }
    }

    #[inline(always)]
    fn write_bit(&mut self, bit: u32) {
        self.acc = (self.acc << 1) | u64::from(bit & 1);
        self.bits += 1;
        if self.bits >= 32 {
            self.bits -= 32;
            let word = (self.acc >> self.bits) as u32;
            self.rbsp.extend_from_slice(&word.to_be_bytes());
        }
    }

    #[inline(always)]
    fn flush_bytes(&mut self) {
        while self.bits >= 8 {
            self.bits -= 8;
            self.rbsp.push((self.acc >> self.bits) as u8);
        }
    }

    /// Unsigned Exp-Golomb `ue(v)`.
    #[inline(always)]
    fn write_ue(&mut self, val: u32) {
        let v = val + 1;
        let len = 32 - v.leading_zeros();
        let leading_zeros = len - 1;
        if leading_zeros > 0 {
            self.write_bits(0, leading_zeros);
        }
        self.write_bits(v, len);
    }

    /// Signed Exp-Golomb `se(v)`.
    #[inline(always)]
    fn write_se(&mut self, val: i32) {
        let code_num = if val <= 0 {
            ((-val) as u32) * 2
        } else {
            (val as u32) * 2 - 1
        };
        self.write_ue(code_num);
    }

    /// Appends RBSP trailing bits (`1` followed by zero-padding to byte boundary).
    fn finish_rbsp(&mut self) {
        self.write_bit(1);
        let rem = self.bits & 7;
        if rem != 0 {
            self.write_bits(0, 8 - rem);
        }
        self.flush_bytes();
    }

    /// Emits `00 00 00 01 <nal_hdr>` + emulation-prevention-escaped RBSP into `out`.
    fn emit_nalu(&mut self, nal_header: u8, out: &mut Vec<u8>) {
        self.finish_rbsp();
        out.extend_from_slice(&[0, 0, 0, 1, nal_header]);
        let mut zeros = 0u32;
        for &b in &self.rbsp {
            if zeros >= 2 && b <= 3 {
                out.push(0x03);
                zeros = 0;
            }
            out.push(b);
            if b == 0 {
                zeros += 1;
            } else {
                zeros = 0;
            }
        }
        self.clear();
    }
}

// ---------------------------------------------------------------------------
// Transform, quantization, inverse transform, and CAVLC block coding
// ---------------------------------------------------------------------------

#[inline(always)]
fn fwd_dct_4x4(src: &[i16; 16], dst: &mut [i32; 16]) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let r = i * 4;
        let s0 = src[r] as i32;
        let s1 = src[r + 1] as i32;
        let s2 = src[r + 2] as i32;
        let s3 = src[r + 3] as i32;
        let a0 = s0 + s3;
        let a1 = s1 + s2;
        let a2 = s1 - s2;
        let a3 = s0 - s3;
        tmp[r] = a0 + a1;
        tmp[r + 1] = 2 * a3 + a2;
        tmp[r + 2] = a0 - a1;
        tmp[r + 3] = a3 - 2 * a2;
    }
    for j in 0..4 {
        let t0 = tmp[j];
        let t1 = tmp[4 + j];
        let t2 = tmp[8 + j];
        let t3 = tmp[12 + j];
        let a0 = t0 + t3;
        let a1 = t1 + t2;
        let a2 = t1 - t2;
        let a3 = t0 - t3;
        dst[j] = a0 + a1;
        dst[4 + j] = 2 * a3 + a2;
        dst[8 + j] = a0 - a1;
        dst[12 + j] = a3 - 2 * a2;
    }
}

#[inline(always)]
fn inv_dct_4x4(src: &[i32; 16], dst: &mut [i16; 16]) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let r = i * 4;
        let e0 = src[r];
        let e1 = src[r + 1];
        let e2 = src[r + 2];
        let e3 = src[r + 3];
        let d0 = e0 + e2;
        let d1 = e0 - e2;
        let d2 = (e1 >> 1) - e3;
        let d3 = e1 + (e3 >> 1);
        tmp[r] = d0 + d3;
        tmp[r + 1] = d1 + d2;
        tmp[r + 2] = d1 - d2;
        tmp[r + 3] = d0 - d3;
    }
    for j in 0..4 {
        let f0 = tmp[j];
        let f1 = tmp[4 + j];
        let f2 = tmp[8 + j];
        let f3 = tmp[12 + j];
        let g0 = f0 + f2;
        let g1 = f0 - f2;
        let g2 = (f1 >> 1) - f3;
        let g3 = f1 + (f3 >> 1);
        dst[j] = ((g0 + g3 + 32) >> 6) as i16;
        dst[4 + j] = ((g1 + g2 + 32) >> 6) as i16;
        dst[8 + j] = ((g1 - g2 + 32) >> 6) as i16;
        dst[12 + j] = ((g0 - g3 + 32) >> 6) as i16;
    }
}

#[inline(always)]
fn hadamard_4x4(src: &[i32; 16], dst: &mut [i32; 16]) {
    let mut tmp = [0i32; 16];
    for i in 0..4 {
        let r = i * 4;
        let a0 = src[r] + src[r + 3];
        let a1 = src[r + 1] + src[r + 2];
        let a2 = src[r + 1] - src[r + 2];
        let a3 = src[r] - src[r + 3];
        tmp[r] = a0 + a1;
        tmp[r + 1] = a3 + a2;
        tmp[r + 2] = a0 - a1;
        tmp[r + 3] = a3 - a2;
    }
    for j in 0..4 {
        let a0 = tmp[j] + tmp[12 + j];
        let a1 = tmp[4 + j] + tmp[8 + j];
        let a2 = tmp[4 + j] - tmp[8 + j];
        let a3 = tmp[j] - tmp[12 + j];
        dst[j] = a0 + a1;
        dst[4 + j] = a3 + a2;
        dst[8 + j] = a0 - a1;
        dst[12 + j] = a3 - a2;
    }
}

#[inline(always)]
fn quantize_4x4(
    dct: &[i32; 16],
    qp: u8,
    is_intra: bool,
    skip_dc: bool,
    levels: &mut [i16; 16],
    deq: &mut [i32; 16],
) -> u8 {
    let q_div = (qp / 6) as u32;
    let q_rem = (qp % 6) as usize;
    let qbits = 15 + q_div;
    let f = if is_intra {
        (1i32 << qbits) / 3
    } else {
        (1i32 << qbits) / 6
    };
    let mf = &MF[q_rem];
    let vs = &V_SCALE[q_rem];
    let mut nnz = 0u8;
    let start = usize::from(skip_dc);
    if skip_dc {
        levels[0] = 0;
        deq[0] = 0;
    }
    for i in start..16 {
        let c = dct[i];
        let pt = POS_TYPE[i];
        let abs_c = c.abs();
        let q = (abs_c * mf[pt] + f) >> qbits;
        if q != 0 {
            let signed = if c < 0 { -q } else { q };
            levels[i] = signed as i16;
            deq[i] = (signed * vs[pt]) << q_div;
            nnz += 1;
        } else {
            levels[i] = 0;
            deq[i] = 0;
        }
    }
    nnz
}

/// Emits `coeff_token(total_coeff=0, trailing_ones=0)` directly for known-empty blocks.
#[inline(always)]
fn write_cavlc_zero_block(bw: &mut BitWriter, nc: i32) {
    if nc == -1 {
        bw.write_bits(1, 2);
    } else if nc >= 8 {
        bw.write_bits(3, 6);
    } else if nc < 2 {
        bw.write_bit(1);
    } else if nc < 4 {
        bw.write_bits(3, 2);
    } else {
        bw.write_bits(15, 4);
    }
}

fn write_cavlc_block(bw: &mut BitWriter, coeffs: &[i16], max_coeffs: usize, nc: i32) {
    debug_assert!(coeffs.len() >= max_coeffs);
    // Collect non-zero levels and run_before counts in a single reverse scan.
    let mut nz_levels = [0i16; 16];
    let mut nz_runs = [0u8; 16];
    let mut total_coeff = 0usize;
    let mut first_nz_idx = 0usize;
    let mut cur_run = 0u8;

    let mut idx = max_coeffs;
    while idx > 0 {
        idx -= 1;
        let v = coeffs[idx];
        if v != 0 {
            if total_coeff == 0 {
                first_nz_idx = idx;
            } else {
                nz_runs[total_coeff - 1] = cur_run;
            }
            nz_levels[total_coeff] = v;
            total_coeff += 1;
            cur_run = 0;
        } else if total_coeff > 0 {
            cur_run += 1;
        }
    }

    // Count trailing +/-1s (up to 3) from highest frequency downwards (indices 0..total_coeff).
    let mut trailing_ones = 0usize;
    let mut t1_signs = 0u32;
    while trailing_ones < 3 && trailing_ones < total_coeff {
        let v = nz_levels[trailing_ones];
        if v == 1 || v == -1 {
            t1_signs = (t1_signs << 1) | u32::from(v < 0);
            trailing_ones += 1;
        } else {
            break;
        }
    }

    // Emit coeff_token.
    if nc == -1 {
        let (code, len) = COEFF_TOKEN_CHROMA_DC[total_coeff][trailing_ones];
        bw.write_bits(u32::from(code), u32::from(len));
    } else if nc >= 8 {
        if total_coeff == 0 {
            bw.write_bits(3, 6);
        } else {
            let code = (((total_coeff - 1) as u32) << 2) | (trailing_ones as u32);
            bw.write_bits(code, 6);
        }
    } else {
        let (code, len) = if nc < 2 {
            COEFF_TOKEN_0[total_coeff][trailing_ones]
        } else if nc < 4 {
            COEFF_TOKEN_1[total_coeff][trailing_ones]
        } else {
            COEFF_TOKEN_2[total_coeff][trailing_ones]
        };
        bw.write_bits(u32::from(code), u32::from(len));
    }

    if total_coeff == 0 {
        return;
    }

    // Emit trailing_ones signs.
    if trailing_ones > 0 {
        bw.write_bits(t1_signs, trailing_ones as u32);
    }

    // Emit remaining levels (H.264 9.2.2).
    let mut suffix_length: u32 = if total_coeff > 10 && trailing_ones < 3 {
        1
    } else {
        0
    };
    for (i, &nz_lvl) in nz_levels
        .iter()
        .enumerate()
        .take(total_coeff)
        .skip(trailing_ones)
    {
        let level = i32::from(nz_lvl);
        let mut level_code = if level > 0 {
            ((level - 1) << 1) as u32
        } else {
            (((-level - 1) << 1) + 1) as u32
        };
        if i == trailing_ones && trailing_ones < 3 {
            level_code -= 2;
        }
        let prefix = level_code >> suffix_length;
        if suffix_length == 0 {
            if level_code < 14 {
                bw.write_bits(1, level_code + 1);
            } else if level_code < 30 {
                // level_prefix = 14 (14 zeros + 1) + 4-bit suffix
                bw.write_bits(1, 15);
                bw.write_bits(level_code - 14, 4);
            } else {
                // Escape code: level_prefix >= 15 (H.264 9.2.2)
                let esc = level_code - 30;
                if esc < 4096 {
                    bw.write_bits(1, 16);
                    bw.write_bits(esc, 12);
                } else {
                    let mut p = 16u32;
                    let mut offset = 4096u32;
                    while esc >= offset + (1u32 << (p - 3)) {
                        offset += 1u32 << (p - 3);
                        p += 1;
                    }
                    let suffix_bits = p - 3;
                    bw.write_bits(0, p);
                    bw.write_bit(1);
                    bw.write_bits(esc - offset, suffix_bits);
                }
            }
        } else if prefix < 15 {
            bw.write_bits(1, prefix + 1);
            bw.write_bits(level_code & ((1 << suffix_length) - 1), suffix_length);
        } else {
            let esc = level_code - (15 << suffix_length);
            if esc < 4096 {
                bw.write_bits(1, 16);
                bw.write_bits(esc, 12);
            } else {
                let mut p = 16u32;
                let mut offset = 4096u32;
                while esc >= offset + (1u32 << (p - 3)) {
                    offset += 1u32 << (p - 3);
                    p += 1;
                }
                let suffix_bits = p - 3;
                bw.write_bits(0, p);
                bw.write_bit(1);
                bw.write_bits(esc - offset, suffix_bits);
            }
        }

        if suffix_length == 0 {
            suffix_length = 1;
        }
        if level.abs() > (3 << (suffix_length - 1)) && suffix_length < 6 {
            suffix_length += 1;
        }
    }

    // Compute total_zeros and run_before for each non-zero coeff.
    let total_zeros = (first_nz_idx + 1) - total_coeff;
    if total_coeff < max_coeffs {
        let (code, len) = if max_coeffs == 4 {
            TOTAL_ZEROS_CHROMA_DC[total_coeff - 1][total_zeros]
        } else {
            TOTAL_ZEROS_4X4[total_coeff - 1][total_zeros]
        };
        bw.write_bits(u32::from(code), u32::from(len));
    }

    if total_zeros == 0 {
        return;
    }

    let mut zeros_left = total_zeros;
    for &run in &nz_runs[..total_coeff - 1] {
        if zeros_left == 0 {
            break;
        }
        let table_idx = (zeros_left - 1).min(6);
        let (code, len) = RUN_BEFORE_TABLE[table_idx][run as usize];
        bw.write_bits(u32::from(code), u32::from(len));
        zeros_left -= run as usize;
    }
}

// ---------------------------------------------------------------------------
// Fast AVX2/scalar macroblock SAD helpers
// ---------------------------------------------------------------------------

#[inline(always)]
fn sad_16x16_fast(has_avx2: bool, a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_avx2 {
        return unsafe { sad_16x16_avx2(a, a_stride, b, b_stride) };
    }
    let _ = has_avx2;
    let mut sum = 0u32;
    for y in 0..16 {
        let ra = &a[y * a_stride..y * a_stride + 16];
        let rb = &b[y * b_stride..y * b_stride + 16];
        for x in 0..16 {
            sum += ra[x].abs_diff(rb[x]) as u32;
        }
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn sad_16x16_avx2(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let mut acc = _mm_setzero_si128();
    let mut ap = a.as_ptr();
    let mut bp = b.as_ptr();
    for _ in 0..16 {
        let va = _mm_loadu_si128(ap as *const __m128i);
        let vb = _mm_loadu_si128(bp as *const __m128i);
        acc = _mm_add_epi32(acc, _mm_sad_epu8(va, vb));
        ap = ap.add(a_stride);
        bp = bp.add(b_stride);
    }
    let hi = _mm_srli_si128(acc, 8);
    let sum = _mm_add_epi32(acc, hi);
    _mm_cvtsi128_si32(sum) as u32
}

#[inline(always)]
fn sad_8x8_fast(has_avx2: bool, a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_avx2 {
        return unsafe { sad_8x8_avx2(a, a_stride, b, b_stride) };
    }
    let _ = has_avx2;
    let mut sum = 0u32;
    for y in 0..8 {
        let ra = &a[y * a_stride..y * a_stride + 8];
        let rb = &b[y * b_stride..y * b_stride + 8];
        for x in 0..8 {
            sum += ra[x].abs_diff(rb[x]) as u32;
        }
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn sad_8x8_avx2(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let mut acc = _mm_setzero_si128();
    let mut ap = a.as_ptr();
    let mut bp = b.as_ptr();
    for _ in 0..4 {
        let a0 = _mm_loadl_epi64(ap as *const __m128i);
        let a1 = _mm_loadl_epi64(ap.add(a_stride) as *const __m128i);
        let b0 = _mm_loadl_epi64(bp as *const __m128i);
        let b1 = _mm_loadl_epi64(bp.add(b_stride) as *const __m128i);
        let va = _mm_unpacklo_epi64(a0, a1);
        let vb = _mm_unpacklo_epi64(b0, b1);
        acc = _mm_add_epi32(acc, _mm_sad_epu8(va, vb));
        ap = ap.add(a_stride * 2);
        bp = bp.add(b_stride * 2);
    }
    let hi = _mm_srli_si128(acc, 8);
    let sum = _mm_add_epi32(acc, hi);
    _mm_cvtsi128_si32(sum) as u32
}

// ---------------------------------------------------------------------------
// AVX2 4-block parallel 4x4 DCT + Quant + Dequant + IDCT + Reconstruction
// ---------------------------------------------------------------------------

/// Zigzag scan offsets into a 4-block column-major strip `[col * 16 + blk * 4 + row]` (for `blk = 0`).
/// Add `blk * 4` to access block `blk ∈ 0..4`.
const ZIGZAG_STRIP_OFF: [usize; 16] = {
    let mut out = [0usize; 16];
    let mut k = 0;
    while k < 16 {
        let idx = ZIGZAG_4X4[k];
        let row = idx >> 2;
        let col = idx & 3;
        out[k] = col * 16 + row;
        k += 1;
    }
    out
};

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_transpose_4x4_x4(
    r0: std::arch::x86_64::__m256i,
    r1: std::arch::x86_64::__m256i,
    r2: std::arch::x86_64::__m256i,
    r3: std::arch::x86_64::__m256i,
) -> (
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
) {
    use std::arch::x86_64::*;
    let p0 = _mm256_unpacklo_epi16(r0, r1);
    let p1 = _mm256_unpackhi_epi16(r0, r1);
    let p2 = _mm256_unpacklo_epi16(r2, r3);
    let p3 = _mm256_unpackhi_epi16(r2, r3);
    let q0 = _mm256_unpacklo_epi32(p0, p2);
    let q1 = _mm256_unpackhi_epi32(p0, p2);
    let q2 = _mm256_unpacklo_epi32(p1, p3);
    let q3 = _mm256_unpackhi_epi32(p1, p3);
    (
        _mm256_unpacklo_epi64(q0, q2),
        _mm256_unpackhi_epi64(q0, q2),
        _mm256_unpacklo_epi64(q1, q3),
        _mm256_unpackhi_epi64(q1, q3),
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_fwd_dct_1d(
    r0: std::arch::x86_64::__m256i,
    r1: std::arch::x86_64::__m256i,
    r2: std::arch::x86_64::__m256i,
    r3: std::arch::x86_64::__m256i,
) -> (
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
) {
    use std::arch::x86_64::*;
    let a0 = _mm256_add_epi16(r0, r3);
    let a1 = _mm256_add_epi16(r1, r2);
    let a2 = _mm256_sub_epi16(r1, r2);
    let a3 = _mm256_sub_epi16(r0, r3);
    let t0 = _mm256_add_epi16(a0, a1);
    let t1 = _mm256_add_epi16(_mm256_slli_epi16(a3, 1), a2);
    let t2 = _mm256_sub_epi16(a0, a1);
    let t3 = _mm256_sub_epi16(a3, _mm256_slli_epi16(a2, 1));
    (t0, t1, t2, t3)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_inv_dct_1d(
    e0: std::arch::x86_64::__m256i,
    e1: std::arch::x86_64::__m256i,
    e2: std::arch::x86_64::__m256i,
    e3: std::arch::x86_64::__m256i,
) -> (
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
) {
    use std::arch::x86_64::*;
    let d0 = _mm256_add_epi16(e0, e2);
    let d1 = _mm256_sub_epi16(e0, e2);
    let d2 = _mm256_sub_epi16(_mm256_srai_epi16(e1, 1), e3);
    let d3 = _mm256_add_epi16(e1, _mm256_srai_epi16(e3, 1));
    (
        _mm256_add_epi16(d0, d3),
        _mm256_add_epi16(d1, d2),
        _mm256_sub_epi16(d1, d2),
        _mm256_sub_epi16(d0, d3),
    )
}

/// Counts non-zero `i16` coefficients in each of the 4 blocks `[b0, b1, b2, b3]` across 4 columns.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn avx2_count_nnz_4blocks(
    q0: std::arch::x86_64::__m256i,
    q1: std::arch::x86_64::__m256i,
    q2: std::arch::x86_64::__m256i,
    q3: std::arch::x86_64::__m256i,
) -> [u8; 4] {
    use std::arch::x86_64::*;
    let zero = _mm256_setzero_si256();
    let ones = _mm256_set1_epi16(1);
    let c0 = _mm256_andnot_si256(_mm256_cmpeq_epi16(q0, zero), ones);
    let c1 = _mm256_andnot_si256(_mm256_cmpeq_epi16(q1, zero), ones);
    let c2 = _mm256_andnot_si256(_mm256_cmpeq_epi16(q2, zero), ones);
    let c3 = _mm256_andnot_si256(_mm256_cmpeq_epi16(q3, zero), ones);
    let sum = _mm256_add_epi16(_mm256_add_epi16(c0, c1), _mm256_add_epi16(c2, c3));
    // Sum each 4-element group `[b0(4), b1(4) || b2(4), b3(4)]` with 2 horizontal adds.
    let h1 = _mm256_hadd_epi16(sum, zero);
    let h2 = _mm256_hadd_epi16(h1, zero);
    let lo = _mm256_castsi256_si128(h2);
    let hi = _mm256_extracti128_si256(h2, 1);
    [
        _mm_extract_epi16(lo, 0) as u8,
        _mm_extract_epi16(lo, 1) as u8,
        _mm_extract_epi16(hi, 0) as u8,
        _mm_extract_epi16(hi, 1) as u8,
    ]
}

/// Forward 4x4 DCT + quantization of 4 adjacent 4x4 blocks (16x4 strip).
///
/// When `skip_dc == false` (Inter Luma), also performs dequant + 4x4 IDCT + reconstruction into
/// `recon_dst` (skipping completely if all 4 blocks quantize to zero!).
/// When `skip_dc == true` (Intra_16x16 Luma or Chroma), writes raw forward DCs to `dc_out` and
/// leaves reconstruction to `avx2_deq_idct_recon_strip_16x4` after DC Hadamard.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn avx2_fwd_quant_strip_16x4(
    cur_ptr: *const u8,
    cur_stride: usize,
    pred_ptr: *const u8,
    pred_stride: usize,
    recon_ptr: *mut u8,
    recon_stride: usize,
    qp: u8,
    is_intra: bool,
    skip_dc: bool,
    dc_out: &mut [i32; 4],
    levels_col: &mut [i16; 64],
) -> [u8; 4] {
    use std::arch::x86_64::*;

    let p0 = _mm256_cvtepu8_epi16(_mm_loadu_si128(pred_ptr as *const __m128i));
    let p1 = _mm256_cvtepu8_epi16(_mm_loadu_si128(pred_ptr.add(pred_stride) as *const __m128i));
    let p2 = _mm256_cvtepu8_epi16(_mm_loadu_si128(
        pred_ptr.add(pred_stride * 2) as *const __m128i
    ));
    let p3 = _mm256_cvtepu8_epi16(_mm_loadu_si128(
        pred_ptr.add(pred_stride * 3) as *const __m128i
    ));

    let r0 = _mm256_sub_epi16(
        _mm256_cvtepu8_epi16(_mm_loadu_si128(cur_ptr as *const __m128i)),
        p0,
    );
    let r1 = _mm256_sub_epi16(
        _mm256_cvtepu8_epi16(_mm_loadu_si128(cur_ptr.add(cur_stride) as *const __m128i)),
        p1,
    );
    let r2 = _mm256_sub_epi16(
        _mm256_cvtepu8_epi16(_mm_loadu_si128(
            cur_ptr.add(cur_stride * 2) as *const __m128i
        )),
        p2,
    );
    let r3 = _mm256_sub_epi16(
        _mm256_cvtepu8_epi16(_mm_loadu_si128(
            cur_ptr.add(cur_stride * 3) as *const __m128i
        )),
        p3,
    );

    // 2D H.264 forward 4x4 DCT: vertical pass -> transpose -> horizontal pass.
    let (v0, v1, v2, v3) = avx2_fwd_dct_1d(r0, r1, r2, r3);
    let (c0, c1, c2, c3) = avx2_transpose_4x4_x4(v0, v1, v2, v3);
    let (d0, d1, d2, d3) = avx2_fwd_dct_1d(c0, c1, c2, c3);

    if skip_dc {
        let lo = _mm256_castsi256_si128(d0);
        let hi = _mm256_extracti128_si256(d0, 1);
        dc_out[0] = _mm_extract_epi16(lo, 0) as i16 as i32;
        dc_out[1] = _mm_extract_epi16(lo, 4) as i16 as i32;
        dc_out[2] = _mm_extract_epi16(hi, 0) as i16 as i32;
        dc_out[3] = _mm_extract_epi16(hi, 4) as i16 as i32;
    }

    // Quantize in 16-bit using mulhi_epu16(|d|, 2*MF) == (|d|*MF) >> 15.
    let q_div = (qp / 6) as i32;
    let q_rem = (qp % 6) as usize;
    let mf0 = (MF[q_rem][0] * 2) as i16;
    let mf1 = (MF[q_rem][1] * 2) as i16;
    let mf2 = (MF[q_rem][2] * 2) as i16;
    let mf_even = _mm256_setr_epi16(
        mf0, mf2, mf0, mf2, mf0, mf2, mf0, mf2, mf0, mf2, mf0, mf2, mf0, mf2, mf0, mf2,
    );
    let mf_odd = _mm256_setr_epi16(
        mf2, mf1, mf2, mf1, mf2, mf1, mf2, mf1, mf2, mf1, mf2, mf1, mf2, mf1, mf2, mf1,
    );
    let f_bias = if is_intra {
        ((1i32 << q_div) / 3) as i16
    } else {
        ((1i32 << q_div) / 6) as i16
    };
    let f_vec = _mm256_set1_epi16(f_bias);
    let shift_q = _mm_cvtsi32_si128(q_div);

    let mut q0 = _mm256_sign_epi16(
        _mm256_srl_epi16(
            _mm256_add_epi16(_mm256_mulhi_epu16(_mm256_abs_epi16(d0), mf_even), f_vec),
            shift_q,
        ),
        d0,
    );
    let q1 = _mm256_sign_epi16(
        _mm256_srl_epi16(
            _mm256_add_epi16(_mm256_mulhi_epu16(_mm256_abs_epi16(d1), mf_odd), f_vec),
            shift_q,
        ),
        d1,
    );
    let q2 = _mm256_sign_epi16(
        _mm256_srl_epi16(
            _mm256_add_epi16(_mm256_mulhi_epu16(_mm256_abs_epi16(d2), mf_even), f_vec),
            shift_q,
        ),
        d2,
    );
    let q3 = _mm256_sign_epi16(
        _mm256_srl_epi16(
            _mm256_add_epi16(_mm256_mulhi_epu16(_mm256_abs_epi16(d3), mf_odd), f_vec),
            shift_q,
        ),
        d3,
    );

    if skip_dc {
        let mask_no_dc =
            _mm256_setr_epi16(0, -1, -1, -1, 0, -1, -1, -1, 0, -1, -1, -1, 0, -1, -1, -1);
        q0 = _mm256_and_si256(q0, mask_no_dc);
    }

    // Fast all-zero check across all 64 coefficients of all 4 blocks!
    let any_nz = _mm256_or_si256(_mm256_or_si256(q0, q1), _mm256_or_si256(q2, q3));
    if _mm256_testz_si256(any_nz, any_nz) != 0 {
        return [0, 0, 0, 0];
    }

    let lp = levels_col.as_mut_ptr() as *mut __m256i;
    _mm256_storeu_si256(lp, q0);
    _mm256_storeu_si256(lp.add(1), q1);
    _mm256_storeu_si256(lp.add(2), q2);
    _mm256_storeu_si256(lp.add(3), q3);

    let nnz = avx2_count_nnz_4blocks(q0, q1, q2, q3);

    if !skip_dc {
        // Inter Luma immediate dequant + 4x4 IDCT + exact reconstruction into recon_ptr!
        let v0 = V_SCALE[q_rem][0] as i16;
        let v1 = V_SCALE[q_rem][1] as i16;
        let v2 = V_SCALE[q_rem][2] as i16;
        let v_even = _mm256_setr_epi16(
            v0, v2, v0, v2, v0, v2, v0, v2, v0, v2, v0, v2, v0, v2, v0, v2,
        );
        let v_odd = _mm256_setr_epi16(
            v2, v1, v2, v1, v2, v1, v2, v1, v2, v1, v2, v1, v2, v1, v2, v1,
        );
        let e0 = _mm256_sll_epi16(_mm256_mullo_epi16(q0, v_even), shift_q);
        let e1 = _mm256_sll_epi16(_mm256_mullo_epi16(q1, v_odd), shift_q);
        let e2 = _mm256_sll_epi16(_mm256_mullo_epi16(q2, v_even), shift_q);
        let e3 = _mm256_sll_epi16(_mm256_mullo_epi16(q3, v_odd), shift_q);

        let (f0, f1, f2, f3) = avx2_inv_dct_1d(e0, e1, e2, e3);
        let (tr0, tr1, tr2, tr3) = avx2_transpose_4x4_x4(f0, f1, f2, f3);
        let (g0, g1, g2, g3) = avx2_inv_dct_1d(tr0, tr1, tr2, tr3);

        let r32 = _mm256_set1_epi16(32);
        let out0 = _mm256_add_epi16(p0, _mm256_srai_epi16(_mm256_add_epi16(g0, r32), 6));
        let out1 = _mm256_add_epi16(p1, _mm256_srai_epi16(_mm256_add_epi16(g1, r32), 6));
        let out2 = _mm256_add_epi16(p2, _mm256_srai_epi16(_mm256_add_epi16(g2, r32), 6));
        let out3 = _mm256_add_epi16(p3, _mm256_srai_epi16(_mm256_add_epi16(g3, r32), 6));

        let b0 = _mm_packus_epi16(
            _mm256_castsi256_si128(out0),
            _mm256_extracti128_si256(out0, 1),
        );
        let b1 = _mm_packus_epi16(
            _mm256_castsi256_si128(out1),
            _mm256_extracti128_si256(out1, 1),
        );
        let b2 = _mm_packus_epi16(
            _mm256_castsi256_si128(out2),
            _mm256_extracti128_si256(out2, 1),
        );
        let b3 = _mm_packus_epi16(
            _mm256_castsi256_si128(out3),
            _mm256_extracti128_si256(out3, 1),
        );

        _mm_storeu_si128(recon_ptr as *mut __m128i, b0);
        _mm_storeu_si128(recon_ptr.add(recon_stride) as *mut __m128i, b1);
        _mm_storeu_si128(recon_ptr.add(recon_stride * 2) as *mut __m128i, b2);
        _mm_storeu_si128(recon_ptr.add(recon_stride * 3) as *mut __m128i, b3);
    }

    nnz
}

/// Dequantizes AC `levels_col` + injects dequantized `dc_inv[4]`, runs AVX2 4x4 IDCT across
/// all 4 blocks in parallel, adds `pred`, clamps to `0..=255`, and stores into `recon_ptr`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn avx2_deq_idct_recon_strip_16x4(
    levels_col: &[i16; 64],
    has_ac: bool,
    dc_inv: [i32; 4],
    pred_ptr: *const u8,
    pred_stride: usize,
    recon_ptr: *mut u8,
    recon_stride: usize,
    qp: u8,
) {
    use std::arch::x86_64::*;

    let p0 = _mm256_cvtepu8_epi16(_mm_loadu_si128(pred_ptr as *const __m128i));
    let p1 = _mm256_cvtepu8_epi16(_mm_loadu_si128(pred_ptr.add(pred_stride) as *const __m128i));
    let p2 = _mm256_cvtepu8_epi16(_mm_loadu_si128(
        pred_ptr.add(pred_stride * 2) as *const __m128i
    ));
    let p3 = _mm256_cvtepu8_epi16(_mm_loadu_si128(
        pred_ptr.add(pred_stride * 3) as *const __m128i
    ));

    let dc_vec = _mm256_setr_epi16(
        dc_inv[0] as i16,
        0,
        0,
        0,
        dc_inv[1] as i16,
        0,
        0,
        0,
        dc_inv[2] as i16,
        0,
        0,
        0,
        dc_inv[3] as i16,
        0,
        0,
        0,
    );

    let (e0, e1, e2, e3) = if has_ac {
        let q_div = (qp / 6) as i32;
        let q_rem = (qp % 6) as usize;
        let shift_q = _mm_cvtsi32_si128(q_div);
        let v0 = V_SCALE[q_rem][0] as i16;
        let v1 = V_SCALE[q_rem][1] as i16;
        let v2 = V_SCALE[q_rem][2] as i16;
        let v_even = _mm256_setr_epi16(
            v0, v2, v0, v2, v0, v2, v0, v2, v0, v2, v0, v2, v0, v2, v0, v2,
        );
        let v_odd = _mm256_setr_epi16(
            v2, v1, v2, v1, v2, v1, v2, v1, v2, v1, v2, v1, v2, v1, v2, v1,
        );
        let lp = levels_col.as_ptr() as *const __m256i;
        let q0 = _mm256_loadu_si256(lp);
        let q1 = _mm256_loadu_si256(lp.add(1));
        let q2 = _mm256_loadu_si256(lp.add(2));
        let q3 = _mm256_loadu_si256(lp.add(3));
        (
            _mm256_add_epi16(
                _mm256_sll_epi16(_mm256_mullo_epi16(q0, v_even), shift_q),
                dc_vec,
            ),
            _mm256_sll_epi16(_mm256_mullo_epi16(q1, v_odd), shift_q),
            _mm256_sll_epi16(_mm256_mullo_epi16(q2, v_even), shift_q),
            _mm256_sll_epi16(_mm256_mullo_epi16(q3, v_odd), shift_q),
        )
    } else {
        let z = _mm256_setzero_si256();
        (dc_vec, z, z, z)
    };

    let (f0, f1, f2, f3) = avx2_inv_dct_1d(e0, e1, e2, e3);
    let (tr0, tr1, tr2, tr3) = avx2_transpose_4x4_x4(f0, f1, f2, f3);
    let (g0, g1, g2, g3) = avx2_inv_dct_1d(tr0, tr1, tr2, tr3);

    let r32 = _mm256_set1_epi16(32);
    let out0 = _mm256_add_epi16(p0, _mm256_srai_epi16(_mm256_add_epi16(g0, r32), 6));
    let out1 = _mm256_add_epi16(p1, _mm256_srai_epi16(_mm256_add_epi16(g1, r32), 6));
    let out2 = _mm256_add_epi16(p2, _mm256_srai_epi16(_mm256_add_epi16(g2, r32), 6));
    let out3 = _mm256_add_epi16(p3, _mm256_srai_epi16(_mm256_add_epi16(g3, r32), 6));

    let b0 = _mm_packus_epi16(
        _mm256_castsi256_si128(out0),
        _mm256_extracti128_si256(out0, 1),
    );
    let b1 = _mm_packus_epi16(
        _mm256_castsi256_si128(out1),
        _mm256_extracti128_si256(out1, 1),
    );
    let b2 = _mm_packus_epi16(
        _mm256_castsi256_si128(out2),
        _mm256_extracti128_si256(out2, 1),
    );
    let b3 = _mm_packus_epi16(
        _mm256_castsi256_si128(out3),
        _mm256_extracti128_si256(out3, 1),
    );

    _mm_storeu_si128(recon_ptr as *mut __m128i, b0);
    _mm_storeu_si128(recon_ptr.add(recon_stride) as *mut __m128i, b1);
    _mm_storeu_si128(recon_ptr.add(recon_stride * 2) as *mut __m128i, b2);
    _mm_storeu_si128(recon_ptr.add(recon_stride * 3) as *mut __m128i, b3);
}

// ---------------------------------------------------------------------------
// FastH264Encoder: stateful closed-GOP Baseline Profile encoder
// ---------------------------------------------------------------------------

/// Stateful zero-dependency H.264 Baseline Profile (`profile_idc=66`) encoder for planar
/// BT.709 TV-range YUV420p frames.
pub struct FastH264Encoder {
    width: usize,
    height: usize,
    mb_w: usize,
    mb_h: usize,
    stride_y: usize,
    stride_uv: usize,
    fps: u32,
    qp: u8,
    qpc: u8,
    gop_frames: u32,
    frame_in_gop: u32,
    /// Padded input frame scratch (`stride_y * mb_h * 16` etc.) for non-16-aligned resolutions (e.g. 1080 -> 1088).
    cur_y: Vec<u8>,
    cur_u: Vec<u8>,
    cur_v: Vec<u8>,
    /// Reconstructed reference frame (exact match to decoder's reference buffer).
    ref_y: Vec<u8>,
    ref_u: Vec<u8>,
    ref_v: Vec<u8>,
    /// Non-zero coefficient counts per 4x4 block for CAVLC `nC` derivation.
    nz_y: Vec<u8>,
    nz_u: Vec<u8>,
    nz_v: Vec<u8>,
    bw: BitWriter,
    sps_pps_nalus: Vec<u8>,
    has_avx2: bool,
}

impl FastH264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, crf: u8, gop_frames: u32) -> RenderResult<Self> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(StructuredError::new(
                ErrorCode::InvalidArguments,
                format!("FastH264Encoder requires positive even dimensions, got {width}x{height}."),
                "Use even dimensions.",
                false,
            ));
        }
        let w = width as usize;
        let h = height as usize;
        let mb_w = w.div_ceil(16);
        let mb_h = h.div_ceil(16);
        let stride_y = mb_w * 16;
        let stride_uv = mb_w * 8;
        let y_size = stride_y * mb_h * 16;
        let uv_size = stride_uv * mb_h * 8;
        let qp = if crf >= 24 {
            crf.saturating_add(2).clamp(12, 51)
        } else {
            crf.clamp(12, 51)
        };
        let qpc = CHROMA_QP_TABLE[qp as usize];

        #[cfg(target_arch = "x86_64")]
        let has_avx2 = std::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let has_avx2 = false;

        let mut enc = Self {
            width: w,
            height: h,
            mb_w,
            mb_h,
            stride_y,
            stride_uv,
            fps: fps.max(1),
            qp,
            qpc,
            gop_frames: gop_frames.max(1),
            frame_in_gop: 0,
            cur_y: vec![16; y_size],
            cur_u: vec![128; uv_size],
            cur_v: vec![128; uv_size],
            ref_y: vec![16; y_size],
            ref_u: vec![128; uv_size],
            ref_v: vec![128; uv_size],
            nz_y: vec![0; mb_w * 4 * mb_h * 4],
            nz_u: vec![0; mb_w * 2 * mb_h * 2],
            nz_v: vec![0; mb_w * 2 * mb_h * 2],
            bw: BitWriter::new(w * h / 2),
            sps_pps_nalus: Vec::with_capacity(128),
            has_avx2,
        };
        enc.build_sps_pps();
        Ok(enc)
    }

    /// Forces the next encoded frame to begin a fresh closed GOP (`SPS + PPS + IDR`).
    pub fn reset_gop(&mut self) {
        self.frame_in_gop = 0;
    }

    fn build_sps_pps(&mut self) {
        self.sps_pps_nalus.clear();
        let crop_right = (self.mb_w * 16 - self.width) / 2;
        let crop_bottom = (self.mb_h * 16 - self.height) / 2;
        let has_crop = crop_right > 0 || crop_bottom > 0;

        // --- SPS (nal_unit_type = 7, nal_ref_idc = 3 -> 0x67) ---
        let bw = &mut self.bw;
        bw.clear();
        bw.write_bits(66, 8); // profile_idc = Baseline (66)
        bw.write_bits(0b1100_0000, 8); // constraint_set0=1, constraint_set1=1
        bw.write_bits(42, 8); // level_idc = 4.2 (supports 1080p60)
        bw.write_ue(0); // seq_parameter_set_id
        bw.write_ue(4); // log2_max_frame_num_minus4 => max_frame_num = 256
        bw.write_ue(2); // pic_order_cnt_type = 2 (no POC in slice header)
        bw.write_ue(1); // max_num_ref_frames = 1
        bw.write_bit(0); // gaps_in_frame_num_value_allowed_flag
        bw.write_ue((self.mb_w - 1) as u32);
        bw.write_ue((self.mb_h - 1) as u32);
        bw.write_bit(1); // frame_mbs_only_flag = 1
        bw.write_bit(1); // direct_8x8_inference_flag = 1
        bw.write_bit(u32::from(has_crop));
        if has_crop {
            bw.write_ue(0); // left
            bw.write_ue(crop_right as u32);
            bw.write_ue(0); // top
            bw.write_ue(crop_bottom as u32);
        }
        // VUI parameters: BT.709 TV-range + CFR timing info
        bw.write_bit(1); // vui_parameters_present_flag
        bw.write_bit(0); // aspect_ratio_info_present_flag
        bw.write_bit(0); // overscan_info_present_flag
        bw.write_bit(1); // video_signal_type_present_flag
        bw.write_bits(5, 3); // video_format = unspecified
        bw.write_bit(0); // video_full_range_flag = 0 (TV range 16..235)
        bw.write_bit(1); // colour_description_present_flag
        bw.write_bits(1, 8); // colour_primaries = BT.709
        bw.write_bits(1, 8); // transfer_characteristics = BT.709
        bw.write_bits(1, 8); // matrix_coefficients = BT.709
        bw.write_bit(0); // chroma_loc_info_present_flag
        bw.write_bit(1); // timing_info_present_flag
        bw.write_bits(1, 32); // num_units_in_tick
        bw.write_bits(self.fps.saturating_mul(2), 32); // time_scale
        bw.write_bit(1); // fixed_frame_rate_flag
        bw.write_bit(0); // nal_hrd_parameters_present_flag
        bw.write_bit(0); // vcl_hrd_parameters_present_flag
        bw.write_bit(0); // pic_struct_present_flag
        bw.write_bit(0); // bitstream_restriction_flag
        bw.emit_nalu(0x67, &mut self.sps_pps_nalus);

        // --- PPS (nal_unit_type = 8, nal_ref_idc = 3 -> 0x68) ---
        bw.write_ue(0); // pic_parameter_set_id
        bw.write_ue(0); // seq_parameter_set_id
        bw.write_bit(0); // entropy_coding_mode_flag = 0 (CAVLC)
        bw.write_bit(0); // bottom_field_pic_order_in_frame_present_flag
        bw.write_ue(0); // num_slice_groups_minus1
        bw.write_ue(0); // num_ref_idx_l0_default_active_minus1
        bw.write_ue(0); // num_ref_idx_l1_default_active_minus1
        bw.write_bit(0); // weighted_pred_flag
        bw.write_bits(0, 2); // weighted_bipred_idc
        bw.write_se(self.qp as i32 - 26); // pic_init_qp_minus26
        bw.write_se(0); // pic_init_qs_minus26
        bw.write_se(0); // chroma_qp_index_offset
        bw.write_bit(1); // deblocking_filter_control_present_flag = 1
        bw.write_bit(0); // constrained_intra_pred_flag
        bw.write_bit(0); // redundant_pic_cnt_present_flag
        bw.emit_nalu(0x68, &mut self.sps_pps_nalus);
    }

    fn load_yuv420p(&mut self, yuv: &[u8]) {
        let w = self.width;
        let h = self.height;
        let y_len = w * h;
        let uv_w = w / 2;
        let uv_h = h / 2;
        let uv_len = uv_w * uv_h;
        debug_assert_eq!(yuv.len(), y_len + 2 * uv_len);

        let src_y = &yuv[..y_len];
        let src_u = &yuv[y_len..y_len + uv_len];
        let src_v = &yuv[y_len + uv_len..];

        let sy = self.stride_y;
        let pad_h = self.mb_h * 16;
        if sy == w {
            self.cur_y[..y_len].copy_from_slice(src_y);
            for row in h..pad_h {
                let src_off = (h - 1) * sy;
                let dst_off = row * sy;
                self.cur_y.copy_within(src_off..src_off + sy, dst_off);
            }
        } else {
            for row in 0..h {
                let dst_off = row * sy;
                self.cur_y[dst_off..dst_off + w].copy_from_slice(&src_y[row * w..(row + 1) * w]);
                let edge = src_y[(row + 1) * w - 1];
                self.cur_y[dst_off + w..dst_off + sy].fill(edge);
            }
            for row in h..pad_h {
                let src_off = (h - 1) * sy;
                let dst_off = row * sy;
                self.cur_y.copy_within(src_off..src_off + sy, dst_off);
            }
        }

        let suv = self.stride_uv;
        let pad_uv_h = self.mb_h * 8;
        if suv == uv_w {
            self.cur_u[..uv_len].copy_from_slice(src_u);
            self.cur_v[..uv_len].copy_from_slice(src_v);
            for row in uv_h..pad_uv_h {
                let src_off = (uv_h - 1) * suv;
                let dst_off = row * suv;
                self.cur_u.copy_within(src_off..src_off + suv, dst_off);
                self.cur_v.copy_within(src_off..src_off + suv, dst_off);
            }
        } else {
            for row in 0..uv_h {
                let dst_off = row * suv;
                self.cur_u[dst_off..dst_off + uv_w]
                    .copy_from_slice(&src_u[row * uv_w..(row + 1) * uv_w]);
                self.cur_v[dst_off..dst_off + uv_w]
                    .copy_from_slice(&src_v[row * uv_w..(row + 1) * uv_w]);
                let eu = src_u[(row + 1) * uv_w - 1];
                let ev = src_v[(row + 1) * uv_w - 1];
                self.cur_u[dst_off + uv_w..dst_off + suv].fill(eu);
                self.cur_v[dst_off + uv_w..dst_off + suv].fill(ev);
            }
            for row in uv_h..pad_uv_h {
                let src_off = (uv_h - 1) * suv;
                let dst_off = row * suv;
                self.cur_u.copy_within(src_off..src_off + suv, dst_off);
                self.cur_v.copy_within(src_off..src_off + suv, dst_off);
            }
        }
    }

    /// Encodes one planar BT.709 TV-range YUV420p frame and appends Annex-B NAL units to `out`.
    /// Every `gop_frames` frames starts a fresh closed-GOP IDR preceded by SPS + PPS.
    pub fn encode_frame(&mut self, yuv: &[u8], out: &mut Vec<u8>) {
        self.load_yuv420p(yuv);
        let is_idr = self.frame_in_gop == 0;
        if is_idr {
            out.extend_from_slice(&self.sps_pps_nalus);
        }

        self.nz_y.fill(0);
        self.nz_u.fill(0);
        self.nz_v.fill(0);

        let frame_num = self.frame_in_gop & 0xFF;
        // --- Slice header ---
        self.bw.clear();
        self.bw.write_ue(0); // first_mb_in_slice = 0
        self.bw.write_ue(if is_idr { 7 } else { 5 }); // slice_type = I (all I) or P (all P)
        self.bw.write_ue(0); // pic_parameter_set_id
        self.bw.write_bits(frame_num, 8); // frame_num (log2_max_frame_num_minus4 + 4 = 8)
        if is_idr {
            self.bw.write_ue(0); // idr_pic_id
        } else {
            self.bw.write_bit(0); // num_ref_idx_active_override_flag = 0
            self.bw.write_bit(0); // ref_pic_list_modification_flag_l0 = 0
        }
        // dec_ref_pic_marking
        if is_idr {
            self.bw.write_bit(0); // no_output_of_prior_pics_flag
            self.bw.write_bit(0); // long_term_reference_flag
        } else {
            self.bw.write_bit(0); // adaptive_ref_pic_marking_mode_flag = 0 (sliding window)
        }
        self.bw.write_se(0); // slice_qp_delta = 0
        self.bw.write_ue(1); // disable_deblocking_filter_idc = 1 (no deblock; matches ultrafast)

        let mb_w = self.mb_w;
        let mb_h = self.mb_h;
        let mut skip_run = 0u32;

        // P-skip SAD threshold scaled mildly with QP so unchanged or sub-quantizer-deadzone
        // macroblocks skip immediately in ~2 ns with zero visible artifacts.
        let skip_thresh_y: u32 = if self.qp >= 28 {
            256
        } else if self.qp >= 24 {
            128
        } else {
            32
        };
        let skip_thresh_uv: u32 = if self.qp >= 28 {
            48
        } else if self.qp >= 24 {
            32
        } else {
            8
        };

        for mb_y in 0..mb_h {
            for mb_x in 0..mb_w {
                if is_idr {
                    self.encode_mb_intra_16x16(mb_x, mb_y, true);
                } else {
                    let y_off = mb_y * 16 * self.stride_y + mb_x * 16;
                    let uv_off = mb_y * 8 * self.stride_uv + mb_x * 8;
                    let sy = sad_16x16_fast(
                        self.has_avx2,
                        &self.cur_y[y_off..],
                        self.stride_y,
                        &self.ref_y[y_off..],
                        self.stride_y,
                    );
                    if sy <= skip_thresh_y {
                        let su = sad_8x8_fast(
                            self.has_avx2,
                            &self.cur_u[uv_off..],
                            self.stride_uv,
                            &self.ref_u[uv_off..],
                            self.stride_uv,
                        );
                        if su <= skip_thresh_uv {
                            let sv = sad_8x8_fast(
                                self.has_avx2,
                                &self.cur_v[uv_off..],
                                self.stride_uv,
                                &self.ref_v[uv_off..],
                                self.stride_uv,
                            );
                            if sv <= skip_thresh_uv {
                                // Zero-MV P_Skip: reference frame already holds the reconstructed MB
                                // and nz_y/nz_u/nz_v for this MB are already 0!
                                skip_run += 1;
                                continue;
                            }
                        }
                    }

                    // Decide between Zero-MV Inter P_L0_16x16 and Intra I_16x16.
                    // When inter SAD is already small (<= 768, < 3/pixel), Inter always beats Intra;
                    // skip evaluating the 3 Intra prediction modes altogether.
                    if sy > 768 {
                        let (best_intra_mode, best_intra_sad) =
                            self.pick_intra_16x16_mode(mb_x, mb_y);
                        if best_intra_sad + 192 < sy {
                            self.bw.write_ue(skip_run);
                            skip_run = 0;
                            self.encode_mb_intra_16x16_with_mode(
                                mb_x,
                                mb_y,
                                false,
                                best_intra_mode,
                            );
                            continue;
                        }
                    }
                    self.encode_mb_inter_zero_mv(mb_x, mb_y, skip_thresh_uv, &mut skip_run);
                }
            }
        }
        if !is_idr && skip_run > 0 {
            self.bw.write_ue(skip_run);
        }

        let nal_hdr = if is_idr { 0x65 } else { 0x41 };
        self.bw.emit_nalu(nal_hdr, out);

        self.frame_in_gop += 1;
        if self.frame_in_gop >= self.gop_frames {
            self.frame_in_gop = 0;
        }
    }

    /// Computes nC for luma 4x4 block at global 4x4 grid coordinates `(bx4, by4)`.
    #[inline(always)]
    fn luma_nc(&self, bx4: usize, by4: usize) -> i32 {
        let stride = self.mb_w * 4;
        match (bx4 > 0, by4 > 0) {
            (true, true) => {
                let na = self.nz_y[by4 * stride + (bx4 - 1)] as i32;
                let nb = self.nz_y[(by4 - 1) * stride + bx4] as i32;
                (na + nb + 1) >> 1
            }
            (true, false) => self.nz_y[by4 * stride + (bx4 - 1)] as i32,
            (false, true) => self.nz_y[(by4 - 1) * stride + bx4] as i32,
            (false, false) => 0,
        }
    }

    #[inline(always)]
    fn chroma_nc(nz: &[u8], stride: usize, bx4: usize, by4: usize) -> i32 {
        match (bx4 > 0, by4 > 0) {
            (true, true) => {
                let na = nz[by4 * stride + (bx4 - 1)] as i32;
                let nb = nz[(by4 - 1) * stride + bx4] as i32;
                (na + nb + 1) >> 1
            }
            (true, false) => nz[by4 * stride + (bx4 - 1)] as i32,
            (false, true) => nz[(by4 - 1) * stride + bx4] as i32,
            (false, false) => 0,
        }
    }

    /// Builds Intra_16x16 prediction (`mode`: 0=V, 1=H, 2=DC) from reconstructed `ref_y`.
    fn build_intra_16x16_pred(&self, mb_x: usize, mb_y: usize, mode: u8, pred: &mut [u8; 256]) {
        let sy = self.stride_y;
        let x0 = mb_x * 16;
        let y0 = mb_y * 16;
        match mode {
            0 => {
                // Vertical (top row repeated)
                let top = &self.ref_y[(y0 - 1) * sy + x0..(y0 - 1) * sy + x0 + 16];
                for r in 0..16 {
                    pred[r * 16..(r + 1) * 16].copy_from_slice(top);
                }
            }
            1 => {
                // Horizontal (left column repeated)
                for r in 0..16 {
                    let lv = self.ref_y[(y0 + r) * sy + (x0 - 1)];
                    pred[r * 16..(r + 1) * 16].fill(lv);
                }
            }
            _ => {
                // DC (H.264 8.3.3.3)
                let dc = match (mb_x > 0, mb_y > 0) {
                    (true, true) => {
                        let mut sum = 0u32;
                        for i in 0..16 {
                            sum += self.ref_y[(y0 - 1) * sy + x0 + i] as u32;
                            sum += self.ref_y[(y0 + i) * sy + (x0 - 1)] as u32;
                        }
                        ((sum + 16) >> 5) as u8
                    }
                    (true, false) => {
                        let mut sum = 0u32;
                        for i in 0..16 {
                            sum += self.ref_y[(y0 + i) * sy + (x0 - 1)] as u32;
                        }
                        ((sum + 8) >> 4) as u8
                    }
                    (false, true) => {
                        let mut sum = 0u32;
                        for i in 0..16 {
                            sum += self.ref_y[(y0 - 1) * sy + x0 + i] as u32;
                        }
                        ((sum + 8) >> 4) as u8
                    }
                    (false, false) => 128u8,
                };
                pred.fill(dc);
            }
        }
    }

    fn pick_intra_16x16_mode(&self, mb_x: usize, mb_y: usize) -> (u8, u32) {
        let sy = self.stride_y;
        let x0 = mb_x * 16;
        let y0 = mb_y * 16;
        let cur_off = y0 * sy + x0;

        #[cfg(target_arch = "x86_64")]
        if self.has_avx2 {
            return unsafe { self.pick_intra_16x16_mode_avx2(mb_x, mb_y) };
        }

        let mut pred = [0u8; 256];
        self.build_intra_16x16_pred(mb_x, mb_y, 2, &mut pred);
        let mut best_mode = 2u8;
        let mut best_sad = sad_16x16_fast(false, &self.cur_y[cur_off..], sy, &pred, 16);

        if mb_y > 0 {
            self.build_intra_16x16_pred(mb_x, mb_y, 0, &mut pred);
            let s = sad_16x16_fast(false, &self.cur_y[cur_off..], sy, &pred, 16);
            if s < best_sad {
                best_sad = s;
                best_mode = 0;
            }
        }
        if mb_x > 0 {
            self.build_intra_16x16_pred(mb_x, mb_y, 1, &mut pred);
            let s = sad_16x16_fast(false, &self.cur_y[cur_off..], sy, &pred, 16);
            if s < best_sad {
                best_sad = s;
                best_mode = 1;
            }
        }
        (best_mode, best_sad)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn pick_intra_16x16_mode_avx2(&self, mb_x: usize, mb_y: usize) -> (u8, u32) {
        use std::arch::x86_64::*;
        let sy = self.stride_y;
        let x0 = mb_x * 16;
        let y0 = mb_y * 16;
        let cur_base = self.cur_y.as_ptr().add(y0 * sy + x0);
        let ref_ptr = self.ref_y.as_ptr();
        let zero = _mm_setzero_si128();

        let top_vec = if mb_y > 0 {
            _mm_loadu_si128(ref_ptr.add((y0 - 1) * sy + x0) as *const __m128i)
        } else {
            zero
        };
        let top_sum = if mb_y > 0 {
            let s = _mm_sad_epu8(top_vec, zero);
            _mm_cvtsi128_si32(_mm_add_epi32(s, _mm_srli_si128(s, 8))) as u32
        } else {
            0
        };
        let mut left_sum = 0u32;
        if mb_x > 0 {
            for r in 0..16 {
                left_sum += *ref_ptr.add((y0 + r) * sy + (x0 - 1)) as u32;
            }
        }
        let dc = match (mb_x > 0, mb_y > 0) {
            (true, true) => ((top_sum + left_sum + 16) >> 5) as u8,
            (true, false) => ((left_sum + 8) >> 4) as u8,
            (false, true) => ((top_sum + 8) >> 4) as u8,
            (false, false) => 128u8,
        };
        let dc_vec = _mm_set1_epi8(dc as i8);

        let mut acc_dc = zero;
        let mut acc_v = zero;
        let mut acc_h = zero;
        let mut cp = cur_base;
        for r in 0..16 {
            let vc = _mm_loadu_si128(cp as *const __m128i);
            acc_dc = _mm_add_epi32(acc_dc, _mm_sad_epu8(vc, dc_vec));
            if mb_y > 0 {
                acc_v = _mm_add_epi32(acc_v, _mm_sad_epu8(vc, top_vec));
            }
            if mb_x > 0 {
                let lv = *ref_ptr.add((y0 + r) * sy + (x0 - 1));
                acc_h = _mm_add_epi32(acc_h, _mm_sad_epu8(vc, _mm_set1_epi8(lv as i8)));
            }
            cp = cp.add(sy);
        }
        let sum_lane = |a: __m128i| -> u32 {
            _mm_cvtsi128_si32(_mm_add_epi32(a, _mm_srli_si128(a, 8))) as u32
        };
        let mut best_mode = 2u8;
        let mut best_sad = sum_lane(acc_dc);
        if mb_y > 0 {
            let sv = sum_lane(acc_v);
            if sv < best_sad {
                best_sad = sv;
                best_mode = 0;
            }
        }
        if mb_x > 0 {
            let sh = sum_lane(acc_h);
            if sh < best_sad {
                best_sad = sh;
                best_mode = 1;
            }
        }
        (best_mode, best_sad)
    }

    /// Builds Intra_Chroma_DC prediction (mode 0, H.264 8.3.4.1 per-4x4 quadrant rules).
    fn build_intra_chroma_dc_pred(
        ref_plane: &[u8],
        stride: usize,
        mb_x: usize,
        mb_y: usize,
        pred: &mut [u8; 64],
    ) {
        let x0 = mb_x * 8;
        let y0 = mb_y * 8;
        let has_l = mb_x > 0;
        let has_t = mb_y > 0;

        let mut top0 = 0u32;
        let mut top1 = 0u32;
        if has_t {
            for i in 0..4 {
                top0 += ref_plane[(y0 - 1) * stride + x0 + i] as u32;
                top1 += ref_plane[(y0 - 1) * stride + x0 + 4 + i] as u32;
            }
        }
        let mut left0 = 0u32;
        let mut left1 = 0u32;
        if has_l {
            for i in 0..4 {
                left0 += ref_plane[(y0 + i) * stride + (x0 - 1)] as u32;
                left1 += ref_plane[(y0 + 4 + i) * stride + (x0 - 1)] as u32;
            }
        }

        // H.264 8.3.4.1 exact quadrant DC formulas:
        let dc00 = match (has_l, has_t) {
            (true, true) => ((top0 + left0 + 4) >> 3) as u8,
            (true, false) => ((left0 + 2) >> 2) as u8,
            (false, true) => ((top0 + 2) >> 2) as u8,
            (false, false) => 128,
        };
        let dc01 = if has_t {
            ((top1 + 2) >> 2) as u8
        } else if has_l {
            ((left0 + 2) >> 2) as u8
        } else {
            128
        };
        let dc10 = if has_l {
            ((left1 + 2) >> 2) as u8
        } else if has_t {
            ((top0 + 2) >> 2) as u8
        } else {
            128
        };
        let dc11 = match (has_l, has_t) {
            (true, true) => ((top1 + left1 + 4) >> 3) as u8,
            (true, false) => ((left1 + 2) >> 2) as u8,
            (false, true) => ((top1 + 2) >> 2) as u8,
            (false, false) => 128,
        };

        for r in 0..4 {
            pred[r * 8..r * 8 + 4].fill(dc00);
            pred[r * 8 + 4..r * 8 + 8].fill(dc01);
            pred[(r + 4) * 8..(r + 4) * 8 + 4].fill(dc10);
            pred[(r + 4) * 8 + 4..(r + 4) * 8 + 8].fill(dc11);
        }
    }

    fn encode_mb_intra_16x16(&mut self, mb_x: usize, mb_y: usize, is_i_slice: bool) {
        let (mode, _) = self.pick_intra_16x16_mode(mb_x, mb_y);
        self.encode_mb_intra_16x16_with_mode(mb_x, mb_y, is_i_slice, mode);
    }

    fn encode_mb_intra_16x16_with_mode(
        &mut self,
        mb_x: usize,
        mb_y: usize,
        is_i_slice: bool,
        luma_mode: u8,
    ) {
        let sy = self.stride_y;
        let suv = self.stride_uv;
        let x0 = mb_x * 16;
        let y0 = mb_y * 16;

        let mut pred_y = [0u8; 256];
        self.build_intra_16x16_pred(mb_x, mb_y, luma_mode, &mut pred_y);

        // 1. Forward 4x4 DCT + AC quantization across all 16 luma blocks.
        let mut dc_block = [0i32; 16]; // raster (4x4) of sub-block DCs
        #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
        let mut strip_levels = [[0i16; 64]; 4];
        #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
        let mut strip_nnz = [[0u8; 4]; 4];
        let mut ac_levels_scalar = [[0i16; 16]; 16];
        let mut ac_deq_scalar = [[0i32; 16]; 16];
        let mut ac_nnz_scalar = [0u8; 16];
        let mut any_luma_ac = false;
        let use_avx2 = self.has_avx2;

        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            for s in 0..4 {
                let mut dc4 = [0i32; 4];
                let nnz4 = unsafe {
                    avx2_fwd_quant_strip_16x4(
                        self.cur_y.as_ptr().add((y0 + s * 4) * sy + x0),
                        sy,
                        pred_y.as_ptr().add(s * 64),
                        16,
                        std::ptr::null_mut(),
                        0,
                        self.qp,
                        true,
                        true,
                        &mut dc4,
                        &mut strip_levels[s],
                    )
                };
                dc_block[s * 4..s * 4 + 4].copy_from_slice(&dc4);
                strip_nnz[s] = nnz4;
                if (nnz4[0] | nnz4[1] | nnz4[2] | nnz4[3]) != 0 {
                    any_luma_ac = true;
                }
            }
        }

        if !use_avx2 {
            for blk in 0..16 {
                let bx = ((blk & 1) | ((blk & 4) >> 1)) * 4;
                let by = (((blk & 2) >> 1) | ((blk & 8) >> 2)) * 4;
                let mut diff = [0i16; 16];
                for r in 0..4 {
                    let s_off = (y0 + by + r) * sy + (x0 + bx);
                    let p_off = (by + r) * 16 + bx;
                    for c in 0..4 {
                        diff[r * 4 + c] = self.cur_y[s_off + c] as i16 - pred_y[p_off + c] as i16;
                    }
                }
                let mut dct = [0i32; 16];
                fwd_dct_4x4(&diff, &mut dct);
                dc_block[(by / 4) * 4 + (bx / 4)] = dct[0];
                let nnz = quantize_4x4(
                    &dct,
                    self.qp,
                    true,
                    true,
                    &mut ac_levels_scalar[blk],
                    &mut ac_deq_scalar[blk],
                );
                ac_nnz_scalar[blk] = nnz;
                if nnz > 0 {
                    any_luma_ac = true;
                }
            }
        }

        // 2. 4x4 Luma DC Hadamard + quantize + inverse Hadamard + dequant.
        let mut dc_had = [0i32; 16];
        hadamard_4x4(&dc_block, &mut dc_had);
        let q_div = (self.qp / 6) as u32;
        let q_rem = (self.qp % 6) as usize;
        let qbits_dc = 16 + q_div;
        let f_dc = (1i32 << qbits_dc) / 3;
        let mf0 = MF[q_rem][0];
        let v0 = V_SCALE[q_rem][0];

        let mut dc_levels_raster = [0i32; 16];
        let mut dc_levels_zz = [0i16; 16];
        let mut dc_has_nz = false;
        for i in 0..16 {
            let c = dc_had[i] >> 1;
            let q = (c.abs() * mf0 + f_dc) >> qbits_dc;
            let signed = if c < 0 { -q } else { q };
            dc_levels_raster[i] = signed;
            if signed != 0 {
                dc_has_nz = true;
            }
        }
        if dc_has_nz {
            for i in 0..16 {
                dc_levels_zz[i] = dc_levels_raster[ZIGZAG_4X4[i]] as i16;
            }
        }

        let mut dc_inv = [0i32; 16];
        if dc_has_nz {
            hadamard_4x4(&dc_levels_raster, &mut dc_inv);
            for v in &mut dc_inv {
                *v = if q_div >= 2 {
                    (*v * v0) << (q_div - 2)
                } else {
                    (*v * v0 + (1 << (1 - q_div))) >> (2 - q_div)
                };
            }
        }

        // 3. Reconstruct all 16 luma 4x4 blocks into `ref_y` (exact decoder match!).
        let nz_stride_y = self.mb_w * 4;
        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            for s in 0..4 {
                let s_has_ac =
                    (strip_nnz[s][0] | strip_nnz[s][1] | strip_nnz[s][2] | strip_nnz[s][3]) != 0;
                unsafe {
                    avx2_deq_idct_recon_strip_16x4(
                        &strip_levels[s],
                        s_has_ac,
                        [
                            dc_inv[s * 4],
                            dc_inv[s * 4 + 1],
                            dc_inv[s * 4 + 2],
                            dc_inv[s * 4 + 3],
                        ],
                        pred_y.as_ptr().add(s * 64),
                        16,
                        self.ref_y.as_mut_ptr().add((y0 + s * 4) * sy + x0),
                        sy,
                        self.qp,
                    );
                }
                let nz_row = (mb_y * 4 + s) * nz_stride_y + mb_x * 4;
                if any_luma_ac {
                    self.nz_y[nz_row..nz_row + 4].copy_from_slice(&strip_nnz[s]);
                } else {
                    self.nz_y[nz_row..nz_row + 4].fill(0);
                }
            }
        }
        if !use_avx2 {
            for blk in 0..16 {
                let bx = ((blk & 1) | ((blk & 4) >> 1)) * 4;
                let by = (((blk & 2) >> 1) | ((blk & 8) >> 2)) * 4;
                ac_deq_scalar[blk][0] = dc_inv[(by / 4) * 4 + (bx / 4)];
                let mut recon = [0i16; 16];
                inv_dct_4x4(&ac_deq_scalar[blk], &mut recon);
                for r in 0..4 {
                    let d_off = (y0 + by + r) * sy + (x0 + bx);
                    let p_off = (by + r) * 16 + bx;
                    for c in 0..4 {
                        let val = (pred_y[p_off + c] as i16 + recon[r * 4 + c]).clamp(0, 255) as u8;
                        self.ref_y[d_off + c] = val;
                    }
                }
                self.nz_y[(mb_y * 4 + by / 4) * nz_stride_y + (mb_x * 4 + bx / 4)] =
                    if any_luma_ac { ac_nnz_scalar[blk] } else { 0 };
            }
        }

        // 4. Chroma U and V (Intra_Chroma_DC mode 0).
        let mut pred_u = [0u8; 64];
        let mut pred_v = [0u8; 64];
        Self::build_intra_chroma_dc_pred(&self.ref_u, suv, mb_x, mb_y, &mut pred_u);
        Self::build_intra_chroma_dc_pred(&self.ref_v, suv, mb_x, mb_y, &mut pred_v);

        let mut u_dc_zz = [0i16; 4];
        let mut v_dc_zz = [0i16; 4];
        let mut u_ac_strip = [0i16; 64];
        let mut v_ac_strip = [0i16; 64];
        let mut u_ac_levels = [[0i16; 16]; 4];
        let mut v_ac_levels = [[0i16; 16]; 4];
        let mut u_ac_nnz = [0u8; 4];
        let mut v_ac_nnz = [0u8; 4];

        let (u_has_dc, u_has_ac) = encode_reconstruct_chroma_plane(
            &self.cur_u,
            &mut self.ref_u,
            suv,
            mb_x,
            mb_y,
            Some(&pred_u),
            self.qpc,
            true,
            use_avx2,
            &mut u_dc_zz,
            &mut u_ac_strip,
            &mut u_ac_levels,
            &mut u_ac_nnz,
        );
        let (v_has_dc, v_has_ac) = encode_reconstruct_chroma_plane(
            &self.cur_v,
            &mut self.ref_v,
            suv,
            mb_x,
            mb_y,
            Some(&pred_v),
            self.qpc,
            true,
            use_avx2,
            &mut v_dc_zz,
            &mut v_ac_strip,
            &mut v_ac_levels,
            &mut v_ac_nnz,
        );

        let cbp_chroma: u8 = if u_has_ac || v_has_ac {
            2
        } else if u_has_dc || v_has_dc {
            1
        } else {
            0
        };
        let nz_stride_uv = self.mb_w * 2;
        for blk in 0..4 {
            let bx = blk & 1;
            let by = blk >> 1;
            let idx = (mb_y * 2 + by) * nz_stride_uv + (mb_x * 2 + bx);
            self.nz_u[idx] = if cbp_chroma == 2 { u_ac_nnz[blk] } else { 0 };
            self.nz_v[idx] = if cbp_chroma == 2 { v_ac_nnz[blk] } else { 0 };
        }

        // 5. Write I_16x16 bitstream!
        let cbp_luma_flag: u32 = u32::from(any_luma_ac);
        let mb_type_i = 1 + u32::from(luma_mode) + 4 * u32::from(cbp_chroma) + 12 * cbp_luma_flag;
        let mb_type = if is_i_slice { mb_type_i } else { mb_type_i + 5 };
        self.bw.write_ue(mb_type);
        self.bw.write_ue(0); // intra_chroma_pred_mode = 0 (DC)
        self.bw.write_se(0); // mb_qp_delta = 0

        // Luma DC (nC from top-left 4x4 block of this MB).
        let nc_dc = self.luma_nc(mb_x * 4, mb_y * 4);
        if dc_has_nz {
            write_cavlc_block(&mut self.bw, &dc_levels_zz, 16, nc_dc);
        } else {
            write_cavlc_zero_block(&mut self.bw, nc_dc);
        }

        // Luma AC (15 coeffs each, in Morton order) if cbp_luma != 0.
        if any_luma_ac {
            for blk in 0..16 {
                let col_b = (blk & 1) | ((blk & 4) >> 1);
                let row_b = ((blk & 2) >> 1) | ((blk & 8) >> 2);
                let nc = self.luma_nc(mb_x * 4 + col_b, mb_y * 4 + row_b);
                if use_avx2 {
                    if strip_nnz[row_b][col_b] == 0 {
                        write_cavlc_zero_block(&mut self.bw, nc);
                    } else {
                        let base = col_b * 4;
                        let strip = &strip_levels[row_b];
                        let mut zz = [0i16; 15];
                        for i in 0..15 {
                            zz[i] = strip[ZIGZAG_STRIP_OFF[i + 1] + base];
                        }
                        write_cavlc_block(&mut self.bw, &zz, 15, nc);
                    }
                } else if ac_nnz_scalar[blk] == 0 {
                    write_cavlc_zero_block(&mut self.bw, nc);
                } else {
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = ac_levels_scalar[blk][ZIGZAG_4X4[i + 1]];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                }
            }
        }

        // Chroma DC & AC.
        if cbp_chroma >= 1 {
            if u_has_dc {
                write_cavlc_block(&mut self.bw, &u_dc_zz, 4, -1);
            } else {
                write_cavlc_zero_block(&mut self.bw, -1);
            }
            if v_has_dc {
                write_cavlc_block(&mut self.bw, &v_dc_zz, 4, -1);
            } else {
                write_cavlc_zero_block(&mut self.bw, -1);
            }
        }
        if cbp_chroma == 2 {
            for blk in 0..4 {
                let bx4 = mb_x * 2 + (blk & 1);
                let by4 = mb_y * 2 + (blk >> 1);
                let nc = Self::chroma_nc(&self.nz_u, nz_stride_uv, bx4, by4);
                if u_ac_nnz[blk] == 0 {
                    write_cavlc_zero_block(&mut self.bw, nc);
                } else if use_avx2 {
                    let base = blk * 4;
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = u_ac_strip[ZIGZAG_STRIP_OFF[i + 1] + base];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                } else {
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = u_ac_levels[blk][ZIGZAG_4X4[i + 1]];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                }
            }
            for blk in 0..4 {
                let bx4 = mb_x * 2 + (blk & 1);
                let by4 = mb_y * 2 + (blk >> 1);
                let nc = Self::chroma_nc(&self.nz_v, nz_stride_uv, bx4, by4);
                if v_ac_nnz[blk] == 0 {
                    write_cavlc_zero_block(&mut self.bw, nc);
                } else if use_avx2 {
                    let base = blk * 4;
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = v_ac_strip[ZIGZAG_STRIP_OFF[i + 1] + base];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                } else {
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = v_ac_levels[blk][ZIGZAG_4X4[i + 1]];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                }
            }
        }
    }

    fn encode_mb_inter_zero_mv(
        &mut self,
        mb_x: usize,
        mb_y: usize,
        skip_thresh_uv: u32,
        skip_run: &mut u32,
    ) {
        let sy = self.stride_y;
        let suv = self.stride_uv;
        let x0 = mb_x * 16;
        let y0 = mb_y * 16;
        let use_avx2 = self.has_avx2;

        #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
        let mut strip_levels = [[0i16; 64]; 4];
        #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
        let mut strip_nnz = [[0u8; 4]; 4];
        let mut y_levels_scalar = [[0i16; 16]; 16];
        let mut y_deq_scalar = [[0i32; 16]; 16];
        let mut y_nnz_scalar = [0u8; 16];
        let mut cbp_luma = 0u8;

        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            let mut dc_dummy = [0i32; 4];
            for s in 0..4 {
                let off = (y0 + s * 4) * sy + x0;
                let nnz4 = unsafe {
                    avx2_fwd_quant_strip_16x4(
                        self.cur_y.as_ptr().add(off),
                        sy,
                        self.ref_y.as_ptr().add(off),
                        sy,
                        self.ref_y.as_mut_ptr().add(off),
                        sy,
                        self.qp,
                        false,
                        false,
                        &mut dc_dummy,
                        &mut strip_levels[s],
                    )
                };
                strip_nnz[s] = nnz4;
                let q_row = (s >> 1) * 2;
                if (nnz4[0] | nnz4[1]) != 0 {
                    cbp_luma |= 1u8 << q_row;
                }
                if (nnz4[2] | nnz4[3]) != 0 {
                    cbp_luma |= 1u8 << (q_row + 1);
                }
            }
        }

        if !use_avx2 {
            for blk in 0..16 {
                let bx = ((blk & 1) | ((blk & 4) >> 1)) * 4;
                let by = (((blk & 2) >> 1) | ((blk & 8) >> 2)) * 4;
                let mut diff = [0i16; 16];
                for r in 0..4 {
                    let off = (y0 + by + r) * sy + (x0 + bx);
                    for c in 0..4 {
                        diff[r * 4 + c] = self.cur_y[off + c] as i16 - self.ref_y[off + c] as i16;
                    }
                }
                let mut dct = [0i32; 16];
                fwd_dct_4x4(&diff, &mut dct);
                let nnz = quantize_4x4(
                    &dct,
                    self.qp,
                    false,
                    false,
                    &mut y_levels_scalar[blk],
                    &mut y_deq_scalar[blk],
                );
                y_nnz_scalar[blk] = nnz;
                if nnz > 0 {
                    cbp_luma |= 1u8 << (blk >> 2);
                }
            }
        }

        // Fast SAD early-skip for unchanged Inter chroma U and V planes!
        let uv_off = mb_y * 8 * suv + mb_x * 8;
        let su = sad_8x8_fast(
            use_avx2,
            &self.cur_u[uv_off..],
            suv,
            &self.ref_u[uv_off..],
            suv,
        );
        let sv = sad_8x8_fast(
            use_avx2,
            &self.cur_v[uv_off..],
            suv,
            &self.ref_v[uv_off..],
            suv,
        );

        let mut u_dc_zz = [0i16; 4];
        let mut v_dc_zz = [0i16; 4];
        let mut u_ac_strip = [0i16; 64];
        let mut v_ac_strip = [0i16; 64];
        let mut u_ac_levels = [[0i16; 16]; 4];
        let mut v_ac_levels = [[0i16; 16]; 4];
        let mut u_ac_nnz = [0u8; 4];
        let mut v_ac_nnz = [0u8; 4];

        let (u_has_dc, u_has_ac) = if su <= skip_thresh_uv {
            (false, false)
        } else {
            encode_reconstruct_chroma_plane(
                &self.cur_u,
                &mut self.ref_u,
                suv,
                mb_x,
                mb_y,
                None,
                self.qpc,
                false,
                use_avx2,
                &mut u_dc_zz,
                &mut u_ac_strip,
                &mut u_ac_levels,
                &mut u_ac_nnz,
            )
        };
        let (v_has_dc, v_has_ac) = if sv <= skip_thresh_uv {
            (false, false)
        } else {
            encode_reconstruct_chroma_plane(
                &self.cur_v,
                &mut self.ref_v,
                suv,
                mb_x,
                mb_y,
                None,
                self.qpc,
                false,
                use_avx2,
                &mut v_dc_zz,
                &mut v_ac_strip,
                &mut v_ac_levels,
                &mut v_ac_nnz,
            )
        };

        let cbp_chroma: u8 = if u_has_ac || v_has_ac {
            2
        } else if u_has_dc || v_has_dc {
            1
        } else {
            0
        };

        // If every quantized luma & chroma coefficient rounded to zero, emit P_Skip (0 bits!).
        if cbp_luma == 0 && cbp_chroma == 0 {
            *skip_run += 1;
            return;
        }

        // Update nz_y (and scalar recon when AVX2 is unavailable).
        let nz_stride_y = self.mb_w * 4;
        if use_avx2 {
            for (s, nnz_row) in strip_nnz.iter().enumerate() {
                let nz_row = (mb_y * 4 + s) * nz_stride_y + mb_x * 4;
                self.nz_y[nz_row..nz_row + 4].copy_from_slice(nnz_row);
            }
        } else {
            for blk in 0..16 {
                let bx = ((blk & 1) | ((blk & 4) >> 1)) * 4;
                let by = (((blk & 2) >> 1) | ((blk & 8) >> 2)) * 4;
                let nz_idx = (mb_y * 4 + by / 4) * nz_stride_y + (mb_x * 4 + bx / 4);
                if y_nnz_scalar[blk] > 0 {
                    let mut recon = [0i16; 16];
                    inv_dct_4x4(&y_deq_scalar[blk], &mut recon);
                    for r in 0..4 {
                        let off = (y0 + by + r) * sy + (x0 + bx);
                        for c in 0..4 {
                            let val =
                                (self.ref_y[off + c] as i16 + recon[r * 4 + c]).clamp(0, 255) as u8;
                            self.ref_y[off + c] = val;
                        }
                    }
                    self.nz_y[nz_idx] = y_nnz_scalar[blk];
                } else {
                    self.nz_y[nz_idx] = 0;
                }
            }
        }

        let nz_stride_uv = self.mb_w * 2;
        for blk in 0..4 {
            let idx = (mb_y * 2 + (blk >> 1)) * nz_stride_uv + (mb_x * 2 + (blk & 1));
            self.nz_u[idx] = if cbp_chroma == 2 { u_ac_nnz[blk] } else { 0 };
            self.nz_v[idx] = if cbp_chroma == 2 { v_ac_nnz[blk] } else { 0 };
        }

        // Emit P_L0_16x16 (`mb_type = 0`, `mvd = (0, 0)` since all MVs in this slice are 0).
        self.bw.write_ue(*skip_run);
        *skip_run = 0;
        self.bw.write_ue(0); // P_L0_16x16
        self.bw.write_se(0); // mvd_l0_x = 0
        self.bw.write_se(0); // mvd_l0_y = 0

        let cbp = (cbp_chroma << 4) | cbp_luma;
        self.bw
            .write_ue(u32::from(INTER_CBP_TO_CODE_NUM[cbp as usize]));
        self.bw.write_se(0); // mb_qp_delta = 0

        // Luma 4x4 blocks (all 16 coeffs per block in each coded 8x8 quadrant).
        for q8 in 0..4 {
            if (cbp_luma & (1 << q8)) == 0 {
                continue;
            }
            for sub in 0..4 {
                let blk = q8 * 4 + sub;
                let col_b = (blk & 1) | ((blk & 4) >> 1);
                let row_b = ((blk & 2) >> 1) | ((blk & 8) >> 2);
                let nc = self.luma_nc(mb_x * 4 + col_b, mb_y * 4 + row_b);
                if use_avx2 {
                    if strip_nnz[row_b][col_b] == 0 {
                        write_cavlc_zero_block(&mut self.bw, nc);
                    } else {
                        let base = col_b * 4;
                        let strip = &strip_levels[row_b];
                        let mut zz = [0i16; 16];
                        for i in 0..16 {
                            zz[i] = strip[ZIGZAG_STRIP_OFF[i] + base];
                        }
                        write_cavlc_block(&mut self.bw, &zz, 16, nc);
                    }
                } else if y_nnz_scalar[blk] == 0 {
                    write_cavlc_zero_block(&mut self.bw, nc);
                } else {
                    let mut zz = [0i16; 16];
                    for i in 0..16 {
                        zz[i] = y_levels_scalar[blk][ZIGZAG_4X4[i]];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 16, nc);
                }
            }
        }

        if cbp_chroma >= 1 {
            if u_has_dc {
                write_cavlc_block(&mut self.bw, &u_dc_zz, 4, -1);
            } else {
                write_cavlc_zero_block(&mut self.bw, -1);
            }
            if v_has_dc {
                write_cavlc_block(&mut self.bw, &v_dc_zz, 4, -1);
            } else {
                write_cavlc_zero_block(&mut self.bw, -1);
            }
        }
        if cbp_chroma == 2 {
            for blk in 0..4 {
                let bx4 = mb_x * 2 + (blk & 1);
                let by4 = mb_y * 2 + (blk >> 1);
                let nc = Self::chroma_nc(&self.nz_u, nz_stride_uv, bx4, by4);
                if u_ac_nnz[blk] == 0 {
                    write_cavlc_zero_block(&mut self.bw, nc);
                } else if use_avx2 {
                    let base = blk * 4;
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = u_ac_strip[ZIGZAG_STRIP_OFF[i + 1] + base];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                } else {
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = u_ac_levels[blk][ZIGZAG_4X4[i + 1]];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                }
            }
            for blk in 0..4 {
                let bx4 = mb_x * 2 + (blk & 1);
                let by4 = mb_y * 2 + (blk >> 1);
                let nc = Self::chroma_nc(&self.nz_v, nz_stride_uv, bx4, by4);
                if v_ac_nnz[blk] == 0 {
                    write_cavlc_zero_block(&mut self.bw, nc);
                } else if use_avx2 {
                    let base = blk * 4;
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = v_ac_strip[ZIGZAG_STRIP_OFF[i + 1] + base];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                } else {
                    let mut zz = [0i16; 15];
                    for i in 0..15 {
                        zz[i] = v_ac_levels[blk][ZIGZAG_4X4[i + 1]];
                    }
                    write_cavlc_block(&mut self.bw, &zz, 15, nc);
                }
            }
        }
    }
}

/// Forward DCT + 2x2 DC Hadamard + quantize + exact inverse reconstruction for one 8x8 chroma plane.
/// When `pred_opt` is `None`, zero-MV Inter prediction reads directly from `ref_plane`.
#[allow(clippy::too_many_arguments)]
fn encode_reconstruct_chroma_plane(
    cur: &[u8],
    ref_plane: &mut [u8],
    stride: usize,
    mb_x: usize,
    mb_y: usize,
    pred_opt: Option<&[u8; 64]>,
    qpc: u8,
    is_intra: bool,
    use_avx2: bool,
    dc_out: &mut [i16; 4],
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_variables))] ac_strip_out: &mut [i16; 64],
    ac_levels: &mut [[i16; 16]; 4],
    ac_nnz: &mut [u8; 4],
) -> (bool, bool) {
    let x0 = mb_x * 8;
    let y0 = mb_y * 8;
    let mut dc_raw = [0i32; 4];
    let mut ac_deq = [[0i32; 16]; 4];
    let mut has_ac = false;
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut, unused_variables))]
    let mut cur_strip = [0u8; 64];
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut, unused_variables))]
    let mut pred_strip = [0u8; 64];

    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        // Pack 8x8 plane into a 16x4 strip: [top-left 4x4, top-right 4x4, bot-left 4x4, bot-right 4x4].
        for r in 0..4 {
            let c_top = (y0 + r) * stride + x0;
            let c_bot = (y0 + r + 4) * stride + x0;
            cur_strip[r * 16..r * 16 + 8].copy_from_slice(&cur[c_top..c_top + 8]);
            cur_strip[r * 16 + 8..r * 16 + 16].copy_from_slice(&cur[c_bot..c_bot + 8]);
            if let Some(pred) = pred_opt {
                pred_strip[r * 16..r * 16 + 8].copy_from_slice(&pred[r * 8..r * 8 + 8]);
                pred_strip[r * 16 + 8..r * 16 + 16]
                    .copy_from_slice(&pred[(r + 4) * 8..(r + 4) * 8 + 8]);
            } else {
                pred_strip[r * 16..r * 16 + 8].copy_from_slice(&ref_plane[c_top..c_top + 8]);
                pred_strip[r * 16 + 8..r * 16 + 16].copy_from_slice(&ref_plane[c_bot..c_bot + 8]);
            }
        }
        let nnz4 = unsafe {
            avx2_fwd_quant_strip_16x4(
                cur_strip.as_ptr(),
                16,
                pred_strip.as_ptr(),
                16,
                std::ptr::null_mut(),
                0,
                qpc,
                is_intra,
                true,
                &mut dc_raw,
                ac_strip_out,
            )
        };
        *ac_nnz = nnz4;
        has_ac = (nnz4[0] | nnz4[1] | nnz4[2] | nnz4[3]) != 0;
    }

    if !use_avx2 {
        for blk in 0..4 {
            let bx = (blk & 1) * 4;
            let by = (blk >> 1) * 4;
            let mut diff = [0i16; 16];
            for r in 0..4 {
                let c_off = (y0 + by + r) * stride + (x0 + bx);
                let p_off = (by + r) * 8 + bx;
                for c in 0..4 {
                    let pv = match pred_opt {
                        Some(pred) => pred[p_off + c],
                        None => ref_plane[c_off + c],
                    };
                    diff[r * 4 + c] = cur[c_off + c] as i16 - pv as i16;
                }
            }
            let mut dct = [0i32; 16];
            fwd_dct_4x4(&diff, &mut dct);
            dc_raw[blk] = dct[0];
            let nnz = quantize_4x4(
                &dct,
                qpc,
                is_intra,
                true,
                &mut ac_levels[blk],
                &mut ac_deq[blk],
            );
            ac_nnz[blk] = nnz;
            if nnz > 0 {
                has_ac = true;
            }
        }
    }

    // 2x2 Hadamard DC transform + quantize.
    let h0 = dc_raw[0] + dc_raw[1] + dc_raw[2] + dc_raw[3];
    let h1 = dc_raw[0] - dc_raw[1] + dc_raw[2] - dc_raw[3];
    let h2 = dc_raw[0] + dc_raw[1] - dc_raw[2] - dc_raw[3];
    let h3 = dc_raw[0] - dc_raw[1] - dc_raw[2] + dc_raw[3];
    let dc_had = [h0, h1, h2, h3];

    let q_div = (qpc / 6) as u32;
    let q_rem = (qpc % 6) as usize;
    let qbits = 16 + q_div;
    let f = if is_intra {
        (1i32 << qbits) / 3
    } else {
        (1i32 << qbits) / 6
    };
    let mf0 = MF[q_rem][0];
    let v0 = V_SCALE[q_rem][0];

    let mut dc_q = [0i32; 4];
    let mut has_dc = false;
    for i in 0..4 {
        let c = dc_had[i];
        let q = (c.abs() * mf0 + f) >> qbits;
        let signed = if c < 0 { -q } else { q };
        dc_q[i] = signed;
        dc_out[i] = signed as i16;
        if signed != 0 {
            has_dc = true;
        }
    }

    if !is_intra && !has_dc && !has_ac {
        // Unchanged inter chroma block: leave `ref_plane` untouched!
        return (false, false);
    }

    // Inverse 2x2 Hadamard + dequant (H.264 8.5.11).
    let ih0 = dc_q[0] + dc_q[1] + dc_q[2] + dc_q[3];
    let ih1 = dc_q[0] - dc_q[1] + dc_q[2] - dc_q[3];
    let ih2 = dc_q[0] + dc_q[1] - dc_q[2] - dc_q[3];
    let ih3 = dc_q[0] - dc_q[1] - dc_q[2] + dc_q[3];
    let dc_inv = [
        ((ih0 * v0) << q_div) >> 1,
        ((ih1 * v0) << q_div) >> 1,
        ((ih2 * v0) << q_div) >> 1,
        ((ih3 * v0) << q_div) >> 1,
    ];

    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        let mut recon_strip = [0u8; 64];
        unsafe {
            avx2_deq_idct_recon_strip_16x4(
                ac_strip_out,
                has_ac,
                dc_inv,
                pred_strip.as_ptr(),
                16,
                recon_strip.as_mut_ptr(),
                16,
                qpc,
            );
        }
        for r in 0..4 {
            let d_top = (y0 + r) * stride + x0;
            let d_bot = (y0 + r + 4) * stride + x0;
            ref_plane[d_top..d_top + 8].copy_from_slice(&recon_strip[r * 16..r * 16 + 8]);
            ref_plane[d_bot..d_bot + 8].copy_from_slice(&recon_strip[r * 16 + 8..r * 16 + 16]);
        }
        return (has_dc, has_ac);
    }

    for blk in 0..4 {
        let bx = (blk & 1) * 4;
        let by = (blk >> 1) * 4;
        ac_deq[blk][0] = dc_inv[blk];
        let mut recon = [0i16; 16];
        inv_dct_4x4(&ac_deq[blk], &mut recon);
        for r in 0..4 {
            let d_off = (y0 + by + r) * stride + (x0 + bx);
            let p_off = (by + r) * 8 + bx;
            for c in 0..4 {
                let pv = match pred_opt {
                    Some(pred) => pred[p_off + c],
                    None => ref_plane[d_off + c],
                };
                let val = (pv as i16 + recon[r * 4 + c]).clamp(0, 255) as u8;
                ref_plane[d_off + c] = val;
            }
        }
    }
    (has_dc, has_ac)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn fast_h264_bitstream_decodes_bit_exact_via_ffmpeg_including_non_16_height_cropping() {
        // Test 1080p-style non-multiple-of-16 height (320x184? 180 = 11*16 + 4 -> tests crop_bottom!)
        let w = 320u32;
        let h = 180u32;
        let gop = 4u32;
        let total_frames = 8u32;
        let mut enc = FastH264Encoder::new(w, h, 60, 26, gop).unwrap();
        let mut stream = Vec::new();
        let mut expected_recons: Vec<Vec<u8>> = Vec::new();

        let y_len = (w * h) as usize;
        let uv_len = ((w / 2) * (h / 2)) as usize;
        for f in 0..total_frames {
            let mut yuv = vec![0u8; y_len + 2 * uv_len];
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let moving = if x >= (f as usize) * 20
                        && x < (f as usize) * 20 + 64
                        && (40..120).contains(&y)
                    {
                        220u8
                    } else {
                        (20 + ((x + y) % 180)) as u8
                    };
                    yuv[y * (w as usize) + x] = moving;
                }
            }
            for y in 0..(h / 2) as usize {
                for x in 0..(w / 2) as usize {
                    yuv[y_len + y * (w as usize / 2) + x] =
                        (90 + ((x * 2 + f as usize * 5) % 80)) as u8;
                    yuv[y_len + uv_len + y * (w as usize / 2) + x] = (100 + ((y * 2) % 90)) as u8;
                }
            }
            enc.encode_frame(&yuv, &mut stream);

            // Snapshot cropped reconstructed frame from encoder's reference buffer.
            let mut rec = Vec::with_capacity(yuv.len());
            for row in 0..h as usize {
                rec.extend_from_slice(
                    &enc.ref_y[row * enc.stride_y..row * enc.stride_y + w as usize],
                );
            }
            for row in 0..(h / 2) as usize {
                rec.extend_from_slice(
                    &enc.ref_u[row * enc.stride_uv..row * enc.stride_uv + (w as usize / 2)],
                );
            }
            for row in 0..(h / 2) as usize {
                rec.extend_from_slice(
                    &enc.ref_v[row * enc.stride_uv..row * enc.stride_uv + (w as usize / 2)],
                );
            }
            expected_recons.push(rec);
        }

        // Verify exact closed-GOP SPS splitting produces 2 GOPs (8 frames / 4 gop).
        let gops = crate::ffmpeg_pipe::split_annexb_sps_gops(&stream);
        assert_eq!(gops.len(), 2, "expected 2 closed GOPs in Annex-B stream");

        // Decode with FFmpeg and assert ZERO decoder errors + BIT-EXACT pixel match!
        let dir = tempfile::tempdir().unwrap();
        let h264_path = dir.path().join("test.h264");
        std::fs::write(&h264_path, &stream).unwrap();
        let out = Command::new("ffmpeg")
            .args(["-hide_banner", "-v", "error", "-f", "h264", "-i"])
            .arg(&h264_path)
            .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ffmpeg failed decoding FastH264Encoder bitstream: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "ffmpeg emitted H.264 decoder warnings/errors: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let frame_bytes = y_len + 2 * uv_len;
        assert_eq!(out.stdout.len(), frame_bytes * total_frames as usize);
        for (f, exp) in expected_recons.iter().enumerate() {
            let got = &out.stdout[f * frame_bytes..(f + 1) * frame_bytes];
            assert_eq!(
                got,
                exp.as_slice(),
                "FFmpeg decoded pixels diverged from encoder reconstruction on frame {f}"
            );
        }
    }

    #[test]
    fn fast_h264_high_contrast_cavlc_and_reset_gop_decode_bit_exact() {
        // Exercises sharp checkerboards & high-frequency transitions (CAVLC level escapes,
        // COEFF_TOKEN_2 high-nC entries, and explicit reset_gop() mid-stream) across multiple QPs.
        let w = 128u32;
        let h = 68u32; // non-16 height -> crop_bottom = 6
        let y_len = (w * h) as usize;
        let uv_len = ((w / 2) * (h / 2)) as usize;
        let frame_bytes = y_len + 2 * uv_len;

        for crf in [18u8, 28u8, 36u8] {
            let mut enc = FastH264Encoder::new(w, h, 60, crf, 10).unwrap();
            let mut stream = Vec::new();
            let mut expected_recons = Vec::new();

            for f in 0..6u32 {
                if f == 3 {
                    enc.reset_gop();
                }
                let mut yuv = vec![128u8; frame_bytes];
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        // Sharp alternating high-contrast stripes + pseudo-random noise pattern.
                        let v = if ((x + f as usize * 3) ^ (y * 2)) & 3 == 0 {
                            235u8
                        } else if ((x * 7 + y * 13 + f as usize * 17) & 7) == 0 {
                            16u8
                        } else {
                            ((x * 11 + y * 5 + f as usize * 29) % 200 + 20) as u8
                        };
                        yuv[y * w as usize + x] = v;
                    }
                }
                for y in 0..(h / 2) as usize {
                    for x in 0..(w / 2) as usize {
                        yuv[y_len + y * (w as usize / 2) + x] = if (x + y + f as usize) & 1 == 0 {
                            220
                        } else {
                            40
                        };
                        yuv[y_len + uv_len + y * (w as usize / 2) + x] =
                            if (x ^ y) & 2 == 0 { 200 } else { 55 };
                    }
                }
                enc.encode_frame(&yuv, &mut stream);
                let mut rec = Vec::with_capacity(frame_bytes);
                for row in 0..h as usize {
                    rec.extend_from_slice(
                        &enc.ref_y[row * enc.stride_y..row * enc.stride_y + w as usize],
                    );
                }
                for row in 0..(h / 2) as usize {
                    rec.extend_from_slice(
                        &enc.ref_u[row * enc.stride_uv..row * enc.stride_uv + (w as usize / 2)],
                    );
                }
                for row in 0..(h / 2) as usize {
                    rec.extend_from_slice(
                        &enc.ref_v[row * enc.stride_uv..row * enc.stride_uv + (w as usize / 2)],
                    );
                }
                expected_recons.push(rec);
            }

            let gops = crate::ffmpeg_pipe::split_annexb_sps_gops(&stream);
            assert_eq!(
                gops.len(),
                2,
                "reset_gop() at frame 3 must produce 2 closed GOPs"
            );

            let dir = tempfile::tempdir().unwrap();
            let h264_path = dir.path().join(format!("hc_crf{crf}.h264"));
            std::fs::write(&h264_path, &stream).unwrap();
            let out = Command::new("ffmpeg")
                .args(["-hide_banner", "-v", "error", "-f", "h264", "-i"])
                .arg(&h264_path)
                .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-"])
                .output()
                .unwrap();
            assert!(out.status.success());
            assert!(
                out.stderr.is_empty(),
                "ffmpeg errors at crf={crf}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout.len(), frame_bytes * 6);
            for (f, exp) in expected_recons.iter().enumerate() {
                let got = &out.stdout[f * frame_bytes..(f + 1) * frame_bytes];
                assert_eq!(got, exp.as_slice(), "pixel mismatch at crf={crf} frame={f}");
            }
        }
    }
}
