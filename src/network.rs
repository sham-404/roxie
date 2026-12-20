use std::{io::Read, sync::OnceLock};

#[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
use std::arch::x86_64::*;

#[cfg(target_arch = "aarch64")]
use std::arch::aarch64::*;

use crate::{
    board::{Board, pop_lsb},
    r#const::{BLACK, WHITE},
    engine::Engine,
    items::{Color, Move, MoveFlag, Piece, Undo},
};

pub const NUM_BUCKETS: usize = 16;
pub const INPUT: usize = 768 * NUM_BUCKETS;
pub const HL1: usize = 1024;
pub const OUTPUT_BUCKETS: usize = 8;
pub const MAGIC: &[u8; 8] = b"BLAZE_V$";

#[cfg(feature = "embed-nnue")]
pub const NN_DATA: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/blaze.nnue"));

#[cfg(not(feature = "embed-nnue"))]
pub const NN_PATH: &str = "blaze.nnue";

pub const QA: i16 = 255;
pub const QB: i16 = 64;
pub const QAB: i32 = (QA as i32) * (QB as i32);
pub const SCALE: i32 = 400;

#[rustfmt::skip]
pub const KING_BUCKETS: [usize; 64] = [
     0,  1,  2,  3,  3,  2,  1,  0,
     4,  5,  6,  7,  7,  6,  5,  4,
     8,  8,  9,  9,  9,  9,  8,  8,
    10, 10, 11, 11, 11, 11, 10, 10,
    12, 12, 13, 13, 13, 13, 12, 12,
    12, 12, 13, 13, 13, 13, 12, 12,
    14, 14, 15, 15, 15, 15, 14, 14,
    14, 14, 15, 15, 15, 15, 14, 14,
];

#[rustfmt::skip]
pub const MIRROR_MASK: [u8; 64] = [
    0, 0, 0, 0, 7, 7, 7, 7,
    0, 0, 0, 0, 7, 7, 7, 7,
    0, 0, 0, 0, 7, 7, 7, 7,
    0, 0, 0, 0, 7, 7, 7, 7,
    0, 0, 0, 0, 7, 7, 7, 7,
    0, 0, 0, 0, 7, 7, 7, 7,
    0, 0, 0, 0, 7, 7, 7, 7,
    0, 0, 0, 0, 7, 7, 7, 7,
];

pub static NETWORK: OnceLock<Network> = OnceLock::new();

pub fn init_nn() {
    NETWORK.get_or_init(|| {
        #[cfg(feature = "embed-nnue")]
        {
            let mut reader = std::io::Cursor::new(NN_DATA);
            let nn = Network::load(&mut reader);
            assert_eq!(reader.position() as usize, NN_DATA.len());
            nn
        }

        #[cfg(not(feature = "embed-nnue"))]
        {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .expect("Failed to determine executable directory");
            let path = exe_dir.join(NN_PATH);

            let file = std::fs::File::open(&path)
                .unwrap_or_else(|e| panic!("Failed to open {}: {e}", path.display()));
            let mut reader = std::io::BufReader::new(file);
            Network::load(&mut reader)
        }
    });
}

pub struct Network {
    w1: Vec<i16>,
    b1: Vec<i16>,

    w2: Vec<i16>,
    b2: Vec<i16>,
}

impl Network {
    pub fn load(reader: &mut impl Read) -> Network {
        let mut magic = [0u8; MAGIC.len()];
        reader.read_exact(&mut magic).unwrap();
        assert_eq!(&magic, MAGIC, "Magic header mismatch! Ensure this is the f32 export.");

        let mut read_i16 = |size: usize| -> Vec<i16> {
            let mut byte_buffer = vec![0u8; size * 2];
            reader.read_exact(&mut byte_buffer).unwrap();

            let mut i16_data = Vec::with_capacity(size);
            for chunk in byte_buffer.as_chunks::<2>().0 {
                i16_data.push(i16::from_le_bytes([chunk[0], chunk[1]]));
            }
            i16_data
        };

        let w1 = read_i16(INPUT * HL1);
        let b1 = read_i16(HL1);
        let w2 = read_i16(HL1 * 2 * OUTPUT_BUCKETS);
        let b2 = read_i16(OUTPUT_BUCKETS);

        let max_w2 = w2.iter().map(|&w| (w as i32).abs()).max().unwrap_or(0);
        assert!(max_w2 <= 128, "w2 max|w|={max_w2} > 128 would overflow QA={QA} mullo_epi16!");

        Network { w1, b1, w2, b2 }
    }

    #[inline(always)]
    pub fn output_bucket(piece_count: usize) -> usize {
        const OUTPUT_DIVISOR: usize = 32usize.div_ceil(OUTPUT_BUCKETS);
        (piece_count.saturating_sub(2) / OUTPUT_DIVISOR).min(OUTPUT_BUCKETS - 1)
    }

    #[inline(always)]
    pub fn feature_w(piece_idx: usize, sq: usize, wk_sq: usize) -> usize {
        let wb = KING_BUCKETS[wk_sq];
        let w_mask = MIRROR_MASK[wk_sq] as usize;
        wb * 768 + piece_idx * 64 + (sq ^ w_mask)
    }

    #[inline(always)]
    pub fn feature_b(piece_idx: usize, sq: usize, bk_sq: usize) -> usize {
        let bk_sq_flip = bk_sq ^ 56;
        let bb_bucket = KING_BUCKETS[bk_sq_flip];
        let b_mask = MIRROR_MASK[bk_sq_flip] as usize;
        let b_idx = (piece_idx + 6) % 12;
        let b_sq = (sq ^ 56) ^ b_mask;
        bb_bucket * 768 + b_idx * 64 + b_sq
    }

    pub fn build_acc_white(&self, board: &Board, wk_sq: usize) -> [i16; HL1] {
        let mut acc = [0; HL1];
        acc.copy_from_slice(&self.b1);
        let bb = board.get_bb();
        for (idx, &bitboard) in bb.iter().enumerate() {
            let mut piece_bb = bitboard;
            while let Some(sq) = pop_lsb(&mut piece_bb) {
                let feat = Network::feature_w(idx, sq, wk_sq);
                Network::apply_single_update(&mut acc, &self.w1, feat, false);
            }
        }
        acc
    }

    pub fn build_acc_black(&self, board: &Board, bk_sq: usize) -> [i16; HL1] {
        let mut acc = [0; HL1];
        acc.copy_from_slice(&self.b1);
        let bb = board.get_bb();
        for (idx, &bitboard) in bb.iter().enumerate() {
            let mut piece_bb = bitboard;
            while let Some(sq) = pop_lsb(&mut piece_bb) {
                let feat = Network::feature_b(idx, sq, bk_sq);
                Network::apply_single_update(&mut acc, &self.w1, feat, false);
            }
        }
        acc
    }

    pub fn build_acc(&self, board: &Board) -> [[i16; HL1]; 2] {
        let mut wk_bb = board.bb(Piece::WHITE | Piece::KING);
        let mut bk_bb = board.bb(Piece::BLACK | Piece::KING);
        let wk_sq = pop_lsb(&mut wk_bb).expect("No king present!");
        let bk_sq = pop_lsb(&mut bk_bb).expect("No king present!");

        let mut acc = [[0; HL1]; 2];
        acc[WHITE] = self.build_acc_white(board, wk_sq);
        acc[BLACK] = self.build_acc_black(board, bk_sq);
        acc
    }

    #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
    pub fn apply_single_update(acc: &mut [i16; HL1], w: &[i16], feat: usize, remove: bool) {
        unsafe { Self::apply_single_update_avx2(acc, w, feat, remove) };
    }

    #[cfg(target_arch = "aarch64")]
    pub fn apply_single_update(acc: &mut [i16; HL1], w: &[i16], feat: usize, remove: bool) {
        unsafe { Self::apply_single_update_neon(acc, w, feat, remove) };
    }

    #[cfg(not(any(
        all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"),
        target_arch = "aarch64"
    )))]
    pub fn apply_single_update(acc: &mut [i16; HL1], w: &[i16], feat: usize, remove: bool) {
        Self::apply_single_update_scalar(acc, w, feat, remove);
    }

    #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
    #[target_feature(enable = "avx2")]
    unsafe fn apply_single_update_avx2(acc: &mut [i16; HL1], w: &[i16], feat: usize, remove: bool) {
        unsafe {
            let mut i = 0;
            let acc_ptr = acc.as_mut_ptr();
            let w_ptr = w.as_ptr().add(feat * HL1);

            while i < HL1 {
                let a = _mm256_loadu_si256(acc_ptr.add(i) as *const __m256i);
                let b = _mm256_loadu_si256(w_ptr.add(i) as *const __m256i);
                let res = if remove { _mm256_sub_epi16(a, b) } else { _mm256_add_epi16(a, b) };
                _mm256_storeu_si256(acc_ptr.add(i) as *mut __m256i, res);
                i += 16;
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn apply_single_update_neon(acc: &mut [i16; HL1], w: &[i16], feat: usize, remove: bool) {
        unsafe {
            let mut i = 0;
            let acc_ptr = acc.as_mut_ptr();
            let w_ptr = w.as_ptr().add(feat * HL1);

            while i < HL1 {
                let a = vld1q_s16(acc_ptr.add(i));
                let b = vld1q_s16(w_ptr.add(i));
                let res = if remove { vsubq_s16(a, b) } else { vaddq_s16(a, b) };
                vst1q_s16(acc_ptr.add(i), res);
                i += 8;
            }
        }
    }

    #[cfg(not(any(
        all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"),
        target_arch = "aarch64"
    )))]
    fn apply_single_update_scalar(acc: &mut [i16; HL1], w: &[i16], feat: usize, remove: bool) {
        let offset = feat * HL1;
        for i in 0..HL1 {
            if remove {
                acc[i] -= w[offset + i];
            } else {
                acc[i] += w[offset + i];
            }
        }
    }

    #[inline(always)]
    fn finalize_eval(&self, dot: i64, ob: usize) -> f32 {
        let mut out = dot / (QA as i64);
        out += self.b2[ob] as i64;
        ((out * (SCALE as i64)) / (QAB as i64)) as f32
    }

    pub fn eval_with_acc(&self, acc: &[i16], piece_count: usize) -> f32 {
        let ob = Network::output_bucket(piece_count);
        let w_offset = ob * HL1 * 2;
        let dot = Network::screlu_dot(&acc[..HL1 * 2], &self.w2[w_offset..w_offset + HL1 * 2]);
        self.finalize_eval(dot, ob)
    }

    pub fn evaluate(&self, board: &Board) -> f32 {
        let bb = board.get_bb();

        let mut wk_bb = board.bb(Piece::WHITE | Piece::KING);
        let mut bk_bb = board.bb(Piece::BLACK | Piece::KING);
        let wk_sq = pop_lsb(&mut wk_bb).unwrap_or(0);
        let bk_sq = pop_lsb(&mut bk_bb).unwrap_or(0);

        let wb = KING_BUCKETS[wk_sq];
        let w_mask = MIRROR_MASK[wk_sq] as usize;

        let bk_sq_flip = bk_sq ^ 56;
        let bb_bucket = KING_BUCKETS[bk_sq_flip];
        let b_mask = MIRROR_MASK[bk_sq_flip] as usize;

        let mut w_acc = [0i16; HL1];
        let mut b_acc = [0i16; HL1];
        w_acc.copy_from_slice(&self.b1);
        b_acc.copy_from_slice(&self.b1);

        let mut piece_count = 0usize;

        // building accumulators
        for (idx, &bitboard) in bb.iter().enumerate() {
            piece_count += bitboard.count_ones() as usize;
            let mut piece_bb = bitboard;
            while let Some(sq) = pop_lsb(&mut piece_bb) {
                // --- White Perspective ---
                let w_sq = sq ^ w_mask;
                let w_idx = wb * 768 + idx * 64 + w_sq;
                Network::apply_single_update(&mut w_acc, &self.w1, w_idx, false);

                // --- Black Perspective ---
                let b_idx = (idx + 6) % 12;
                let b_sq = (sq ^ 56) ^ b_mask;
                let b_feat_idx = bb_bucket * 768 + b_idx * 64 + b_sq;
                Network::apply_single_update(&mut b_acc, &self.w1, b_feat_idx, false);
            }
        }

        let ob = Network::output_bucket(piece_count);
        let w_offset = ob * HL1 * 2;
        let w = &self.w2[w_offset..w_offset + HL1 * 2];

        let is_white = board.side_to_move() == Color::White;
        let dot = if is_white {
            Network::screlu_dot(&w_acc, &w[..HL1]) + Network::screlu_dot(&b_acc, &w[HL1..])
        } else {
            Network::screlu_dot(&b_acc, &w[..HL1]) + Network::screlu_dot(&w_acc, &w[HL1..])
        };

        self.finalize_eval(dot, ob)
    }

    // SIMD SCReLU
    #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
    pub fn screlu_dot(acc: &[i16], weight: &[i16]) -> i64 {
        assert_eq!(acc.len(), weight.len());
        unsafe { Self::screlu_dot_avx2(acc, weight) }
    }

    #[cfg(target_arch = "aarch64")]
    pub fn screlu_dot(acc: &[i16], weight: &[i16]) -> i64 {
        assert_eq!(acc.len(), weight.len());
        unsafe { Self::screlu_dot_neon(acc, weight) }
    }

    #[cfg(not(any(
        all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"),
        target_arch = "aarch64"
    )))]
    pub fn screlu_dot(acc: &[i16], weight: &[i16]) -> i64 {
        assert_eq!(acc.len(), weight.len());
        Self::screlu_dot_scalar(acc, weight)
    }

    // SIMD LINEAR LAYER
    #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
    #[target_feature(enable = "avx2")]
    unsafe fn screlu_dot_avx2(acc: &[i16], weight: &[i16]) -> i64 {
        unsafe {
            let len = acc.len();
            let mut i = 0;
            let v_min = _mm256_setzero_si256();
            let v_max = _mm256_set1_epi16(QA);
            let mut sum = _mm256_setzero_si256();

            while i + 16 <= len {
                let x = _mm256_loadu_si256(acc.as_ptr().add(i) as *const __m256i);
                let w = _mm256_loadu_si256(weight.as_ptr().add(i) as *const __m256i);

                let clamped = _mm256_min_epi16(_mm256_max_epi16(x, v_min), v_max);
                let prod = _mm256_mullo_epi16(clamped, w);
                let sq_w = _mm256_madd_epi16(prod, clamped);
                sum = _mm256_add_epi32(sum, sq_w);

                i += 16;
            }

            let mut sums = [0i32; 8];
            _mm256_storeu_si256(sums.as_mut_ptr() as *mut __m256i, sum);
            let mut dot: i64 = 0;
            for s in sums {
                dot += s as i64;
            }

            while i < len {
                let c = (*acc.get_unchecked(i) as i32).clamp(0, QA as i32);
                let w = *weight.get_unchecked(i) as i32;
                dot += (c * c * w) as i64;
                i += 1;
            }

            dot
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn screlu_dot_neon(acc: &[i16], weight: &[i16]) -> i64 {
        unsafe {
            let len = acc.len();
            let mut i = 0;
            let v_min = vdupq_n_s16(0);
            let v_max = vdupq_n_s16(QA);
            let mut sum_lo = vdupq_n_s32(0);
            let mut sum_hi = vdupq_n_s32(0);

            while i + 8 <= len {
                let x = vld1q_s16(acc.as_ptr().add(i));
                let w = vld1q_s16(weight.as_ptr().add(i));

                let clamped = vminq_s16(vmaxq_s16(x, v_min), v_max);
                let prod = vmulq_s16(clamped, w);
                sum_lo = vmlal_s16(sum_lo, vget_low_s16(prod), vget_low_s16(clamped));
                sum_hi = vmlal_high_s16(sum_hi, prod, clamped);

                i += 8;
            }

            let mut lo_arr = [0i32; 4];
            let mut hi_arr = [0i32; 4];
            vst1q_s32(lo_arr.as_mut_ptr(), sum_lo);
            vst1q_s32(hi_arr.as_mut_ptr(), sum_hi);
            let mut dot: i64 = 0;
            for k in 0..4 {
                dot += lo_arr[k] as i64 + hi_arr[k] as i64;
            }

            while i < len {
                let c = (*acc.get_unchecked(i) as i32).clamp(0, QA as i32);
                let w = *weight.get_unchecked(i) as i32;
                dot += (c * c * w) as i64;
                i += 1;
            }

            dot
        }
    }

    #[cfg(not(any(
        all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"),
        target_arch = "aarch64"
    )))]
    fn screlu_dot_scalar(acc: &[i16], weight: &[i16]) -> i64 {
        let len = acc.len();
        let mut dot: i64 = 0;
        let mut i = 0;
        while i < len {
            unsafe {
                let c = (*acc.get_unchecked(i) as i32).clamp(0, QA as i32);
                let w = *weight.get_unchecked(i) as i32;
                dot += (c * c * w) as i64;
            }
            i += 1;
        }
        dot
    }
}

impl Engine {
    pub fn update_nnue(&mut self, mv: &Move, undo: &Undo, ply: usize) {
        let Some(nn) = NETWORK.get() else {
            return;
        };

        *self.accumulators.get_mut(ply + 1) = *self.accumulators.get(ply);
        let acc = self.accumulators.get_mut(ply + 1);

        let (from, to, flag) = (mv.from(), mv.to(), mv.flag());

        // Note: update_nnue is called AFTER make_move, so the piece is already at `to`
        let moved_piece = self.board.piece_on(to);
        let pt = Piece::get_type(moved_piece);
        let side = Piece::get_color(moved_piece);

        // Fetch King squares safely directly from the bitboards
        let w_king = pop_lsb(&mut self.board.bb(Piece::WHITE | Piece::KING))
            .expect("Where is the king dude??");
        let b_king = pop_lsb(&mut self.board.bb(Piece::BLACK | Piece::KING))
            .expect("Where is the king dude??");

        let mut do_full_w = false;
        let mut do_full_b = false;

        // Check if king moved across the bucket
        if pt == Piece::KING {
            let is_castle = (from as i32 - to as i32).abs() == 2;
            if is_castle {
                do_full_w = true;
                do_full_b = true;
            } else {
                if side == Piece::WHITE {
                    if KING_BUCKETS[from] != KING_BUCKETS[to]
                        || MIRROR_MASK[from] != MIRROR_MASK[to]
                    {
                        do_full_w = true;
                    }
                } else {
                    let o = from ^ 56;
                    let n = to ^ 56;
                    if KING_BUCKETS[o] != KING_BUCKETS[n] || MIRROR_MASK[o] != MIRROR_MASK[n] {
                        do_full_b = true;
                    }
                }
            }
        }

        // registering added and removed features for incremental update
        let mut w_removed = [0usize; 3];
        let mut b_removed = [0usize; 3];
        let mut w_added = [0usize; 3];
        let mut b_added = [0usize; 3];
        let mut r_cnt = 0;
        let mut a_cnt = 0;

        let piece_idx = Piece::to_idx(moved_piece);

        if flag.is_promo() {
            let pawn_idx = Piece::to_idx(Piece::PAWN | side);
            w_removed[r_cnt] = Network::feature_w(pawn_idx, from, w_king);
            b_removed[r_cnt] = Network::feature_b(pawn_idx, from, b_king);
            r_cnt += 1;
        } else {
            w_removed[r_cnt] = Network::feature_w(piece_idx, from, w_king);
            b_removed[r_cnt] = Network::feature_b(piece_idx, from, b_king);
            r_cnt += 1;
        }

        w_added[a_cnt] = Network::feature_w(piece_idx, to, w_king);
        b_added[a_cnt] = Network::feature_b(piece_idx, to, b_king);
        a_cnt += 1;

        if flag.is_capture() {
            let cap_sq = if flag == MoveFlag::EN_PASSANT {
                if side == Piece::WHITE { to - 8 } else { to + 8 }
            } else {
                to
            };

            let cap_piece = undo.captured;
            let cap_idx = Piece::to_idx(cap_piece);

            w_removed[r_cnt] = Network::feature_w(cap_idx, cap_sq, w_king);
            b_removed[r_cnt] = Network::feature_b(cap_idx, cap_sq, b_king);
            r_cnt += 1;
        }

        if do_full_w {
            acc[WHITE].copy_from_slice(&nn.build_acc_white(&self.board, w_king));
        } else {
            for i in 0..a_cnt {
                Network::apply_single_update(&mut acc[WHITE], &nn.w1, w_added[i], false);
            }
            for i in 0..r_cnt {
                Network::apply_single_update(&mut acc[WHITE], &nn.w1, w_removed[i], true);
            }
        }

        if do_full_b {
            acc[BLACK].copy_from_slice(&nn.build_acc_black(&self.board, b_king));
        } else {
            for i in 0..a_cnt {
                Network::apply_single_update(&mut acc[BLACK], &nn.w1, b_added[i], false);
            }
            for i in 0..r_cnt {
                Network::apply_single_update(&mut acc[BLACK], &nn.w1, b_removed[i], true);
            }
        }
    }

    pub fn update_nnue_null_move(&mut self, ply: usize) {
        *self.accumulators.get_mut(ply + 1) = *self.accumulators.get(ply);
    }
}
