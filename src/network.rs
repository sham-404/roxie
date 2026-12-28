use std::{io::Read, sync::OnceLock};

#[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
use std::arch::x86_64::*;

#[cfg(target_arch = "aarch64")]
use std::arch::aarch64::*;

use crate::{
    board::{Board, pop_lsb},
    r#const::{BLACK, MAX_PLY, WHITE},
    engine::Engine,
    items::{Color, Move, MoveFlag, Piece, Undo},
};

pub const NUM_BUCKETS: usize = 16;
pub const NUM_MIRRORS: usize = 2;
pub const NUM_FINNY_ENTRIES: usize = 2 * NUM_MIRRORS * NUM_BUCKETS;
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

#[derive(Clone, Copy, Default)]
pub struct DirtyPiece {
    /// (piece_idx in 0..12, sq in 0..64)
    pub subs: [(u8, u8); 2],
    pub adds: [(u8, u8); 2],
    pub num_subs: u8,
    pub num_adds: u8,

    /// WHITE: bool, BLACK: bool
    pub refresh: [bool; 2],
}

/// Accumulator needed for the whole search (one per search thread).
/// used one accumulator for one [`Engine`] instance.
pub struct Accumulators {
    table: Box<[[[i16; HL1]; 2]; MAX_PLY]>,
    computed: [[bool; 2]; MAX_PLY],
    dirty: [DirtyPiece; MAX_PLY],
    finny_table: FinnyTable,
}

impl Accumulators {
    pub fn new() -> Self {
        Self {
            table: vec![[[0; HL1]; 2]; MAX_PLY].into_boxed_slice().try_into().unwrap(),
            computed: [[false; 2]; MAX_PLY],
            dirty: [DirtyPiece::default(); MAX_PLY],
            finny_table: FinnyTable::new(),
        }
    }

    pub fn reset_root(&mut self, nn: &Network, board: &Board) {
        self.finny_table.refresh_both(nn, board, &mut self.table[0]);
        self.computed[0] = [true, true];
    }

    #[inline(always)]
    pub fn get(&self, ply: usize) -> &[[i16; HL1]; 2] {
        &self.table[ply]
    }

    #[inline(always)]
    pub fn push_dirty(&mut self, next_ply: usize, dirty: DirtyPiece) {
        self.dirty[next_ply] = dirty;
        self.computed[next_ply] = [false, false];
    }

    #[inline(always)]
    pub fn push_null(&mut self, next_ply: usize) {
        self.dirty[next_ply] = DirtyPiece::default();
        self.computed[next_ply] = [false, false];
    }

    #[inline(always)]
    pub fn ensure_updated(&mut self, ply: usize, nn: &Network, board: &Board) {
        if !self.computed[ply][WHITE] {
            self.update_perspective::<false>(ply, nn, board);
        }
        if !self.computed[ply][BLACK] {
            self.update_perspective::<true>(ply, nn, board);
        }
    }

    fn update_perspective<const IS_BLACK: bool>(
        &mut self,
        ply: usize,
        nn: &Network,
        board: &Board,
    ) {
        let color = if IS_BLACK { BLACK } else { WHITE };

        // Walk backward to a valid ancestor or a forced refresh.
        let mut base = ply;
        while !self.computed[base][color] {
            if self.dirty[base].refresh[color] || base == 0 {
                let mut k_bb =
                    board.bb((if IS_BLACK { Piece::BLACK } else { Piece::WHITE }) | Piece::KING);
                let k_sq = pop_lsb(&mut k_bb).expect("No king dummy");

                if IS_BLACK {
                    self.finny_table.refresh_black(nn, board, k_sq, &mut self.table[ply][BLACK]);
                } else {
                    self.finny_table.refresh_white(nn, board, k_sq, &mut self.table[ply][WHITE]);
                }
                self.computed[ply][color] = true;
                return;
            }
            base -= 1;
        }

        // No refresh occurred in (base + 1)..=ply, so current king's bucket & mirror
        // are identical across the entire range.
        let mut k_bb = board.bb((if IS_BLACK { Piece::BLACK } else { Piece::WHITE }) | Piece::KING);
        let k_sq = pop_lsb(&mut k_bb).expect("No king present!");
        let k_sq_pov = if IS_BLACK { k_sq ^ 56 } else { k_sq };
        let bucket_base = KING_BUCKETS[k_sq_pov] * 768;
        let mirror_mask = MIRROR_MASK[k_sq_pov] as usize;

        for i in (base + 1)..=ply {
            let (left, right) = self.table.split_at_mut(i);
            let src = &left[i - 1][color];
            let dst = &mut right[0][color];

            Self::apply_delta::<IS_BLACK>(
                src,
                dst,
                &nn.w1,
                &self.dirty[i],
                bucket_base,
                mirror_mask,
            );
            self.computed[i][color] = true;
        }
    }

    #[inline(always)]
    fn feature_index<const IS_BLACK: bool>(
        piece_idx: u8,
        sq: u8,
        bucket_base: usize,
        mirror_mask: usize,
    ) -> usize {
        let pov_piece = if IS_BLACK { (piece_idx as usize + 6) % 12 } else { piece_idx as usize };
        let pov_sq =
            if IS_BLACK { ((sq as usize) ^ 56) ^ mirror_mask } else { (sq as usize) ^ mirror_mask };
        bucket_base + pov_piece * 64 + pov_sq
    }

    fn apply_delta<const IS_BLACK: bool>(
        src: &[i16; HL1],
        dst: &mut [i16; HL1],
        w1: &[i16],
        d: &DirtyPiece,
        bucket_base: usize,
        mirror_mask: usize,
    ) {
        match (d.num_subs, d.num_adds) {
            (0, 0) => dst.copy_from_slice(src), // null move
            (1, 1) => {
                let s0 = Self::feature_index::<IS_BLACK>(
                    d.subs[0].0,
                    d.subs[0].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                let a0 = Self::feature_index::<IS_BLACK>(
                    d.adds[0].0,
                    d.adds[0].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                Self::apply_delta_kernel(src, dst, [&w1[s0..(s0 + HL1)]], [&w1[a0..(a0 + HL1)]]);
            }
            (2, 1) => {
                let s0 = Self::feature_index::<IS_BLACK>(
                    d.subs[0].0,
                    d.subs[0].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                let s1 = Self::feature_index::<IS_BLACK>(
                    d.subs[1].0,
                    d.subs[1].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                let a0 = Self::feature_index::<IS_BLACK>(
                    d.adds[0].0,
                    d.adds[0].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                Self::apply_delta_kernel(
                    src,
                    dst,
                    [&w1[s0..(s0 + HL1)], &w1[s1..(s1 + HL1)]],
                    [&w1[a0..(a0 + HL1)]],
                );
            }
            (2, 2) => {
                let s0 = Self::feature_index::<IS_BLACK>(
                    d.subs[0].0,
                    d.subs[0].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                let s1 = Self::feature_index::<IS_BLACK>(
                    d.subs[1].0,
                    d.subs[1].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                let a0 = Self::feature_index::<IS_BLACK>(
                    d.adds[0].0,
                    d.adds[0].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                let a1 = Self::feature_index::<IS_BLACK>(
                    d.adds[1].0,
                    d.adds[1].1,
                    bucket_base,
                    mirror_mask,
                ) * HL1;
                Self::apply_delta_kernel(
                    src,
                    dst,
                    [&w1[s0..(s0 + HL1)], &w1[s1..(s1 + HL1)]],
                    [&w1[a0..(a0 + HL1)], &w1[a1..(a1 + HL1)]],
                );
            }
            _ => unreachable!("Unexpected DirtyPiece counts"),
        }
    }

    fn apply_delta_kernel<const SUBS: usize, const ADDS: usize>(
        src: &[i16; HL1],
        dst: &mut [i16; HL1],
        subs: [&[i16]; SUBS],
        adds: [&[i16]; ADDS],
    ) {
        for s in subs {
            debug_assert!(s.len() >= HL1);
        }
        for a in adds {
            debug_assert!(a.len() >= HL1);
        }

        #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
        unsafe {
            Self::apply_delta_avx2(src, dst, subs, adds);
        }

        #[cfg(target_arch = "aarch64")]
        unsafe {
            Self::apply_delta_neon(src, dst, subs, adds);
        }

        #[cfg(not(any(
            all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"),
            target_arch = "aarch64"
        )))]
        Self::apply_delta_scalar(src, dst, subs, adds);
    }

    #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
    #[target_feature(enable = "avx2")]
    unsafe fn apply_delta_avx2<const SUBS: usize, const ADDS: usize>(
        src: &[i16; HL1],
        dst: &mut [i16; HL1],
        subs: [&[i16]; SUBS],
        adds: [&[i16]; ADDS],
    ) {
        unsafe {
            let src_ptr = src.as_ptr();
            let dst_ptr = dst.as_mut_ptr();
            let sub_ptrs = subs.map(|s| s.as_ptr());
            let add_ptrs = adds.map(|a| a.as_ptr());
            let mut i = 0;

            while i + 16 <= HL1 {
                let mut v = _mm256_loadu_si256(src_ptr.add(i) as *const __m256i);
                for s in sub_ptrs {
                    let sv = _mm256_loadu_si256(s.add(i) as *const __m256i);
                    v = _mm256_sub_epi16(v, sv);
                }
                for a in add_ptrs {
                    let av = _mm256_loadu_si256(a.add(i) as *const __m256i);
                    v = _mm256_add_epi16(v, av);
                }
                _mm256_storeu_si256(dst_ptr.add(i) as *mut __m256i, v);
                i += 16;
            }

            while i < HL1 {
                let mut v = *src_ptr.add(i);
                for s in sub_ptrs {
                    v = v.wrapping_sub(*s.add(i));
                }
                for a in add_ptrs {
                    v = v.wrapping_add(*a.add(i));
                }
                *dst_ptr.add(i) = v;
                i += 1;
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn apply_delta_neon<const SUBS: usize, const ADDS: usize>(
        src: &[i16; HL1],
        dst: &mut [i16; HL1],
        subs: [&[i16]; SUBS],
        adds: [&[i16]; ADDS],
    ) {
        unsafe {
            let src_ptr = src.as_ptr();
            let dst_ptr = dst.as_mut_ptr();
            let sub_ptrs = subs.map(|s| s.as_ptr());
            let add_ptrs = adds.map(|a| a.as_ptr());
            let mut i = 0;

            while i + 8 <= HL1 {
                let mut v = vld1q_s16(src_ptr.add(i));
                for s in sub_ptrs {
                    v = vsubq_s16(v, vld1q_s16(s.add(i)));
                }
                for a in add_ptrs {
                    v = vaddq_s16(v, vld1q_s16(a.add(i)));
                }
                vst1q_s16(dst_ptr.add(i), v);
                i += 8;
            }

            while i < HL1 {
                let mut v = *src_ptr.add(i);
                for s in sub_ptrs {
                    v = v.wrapping_sub(*s.add(i));
                }
                for a in add_ptrs {
                    v = v.wrapping_add(*a.add(i));
                }
                *dst_ptr.add(i) = v;
                i += 1;
            }
        }
    }

    #[cfg(not(any(
        all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"),
        target_arch = "aarch64"
    )))]
    fn apply_delta_scalar<const SUBS: usize, const ADDS: usize>(
        src: &[i16; HL1],
        dst: &mut [i16; HL1],
        subs: [&[i16]; SUBS],
        adds: [&[i16]; ADDS],
    ) {
        for i in 0..HL1 {
            let mut v = src[i];
            for s in subs {
                v = v.wrapping_sub(s[i]);
            }
            for a in adds {
                v = v.wrapping_add(a[i]);
            }
            dst[i] = v;
        }
    }
}

#[repr(C, align(64))]
struct FinnyEntry {
    acc: [i16; HL1],
    bitboards: [u64; 12],
    initialized: bool,
}

struct FinnyTable {
    entries: Box<[FinnyEntry; NUM_FINNY_ENTRIES]>,
}

impl FinnyTable {
    pub fn new() -> Self {
        let mut entries = Vec::with_capacity(NUM_FINNY_ENTRIES);
        for _ in 0..NUM_FINNY_ENTRIES {
            entries.push(FinnyEntry {
                acc: [0i16; HL1],
                bitboards: [0u64; 12],
                initialized: false,
            });
        }
        let entries: Box<[FinnyEntry; NUM_FINNY_ENTRIES]> =
            entries.into_boxed_slice().try_into().ok().expect("FinnyTable entry count mismatch");
        Self { entries }
    }

    #[inline(always)]
    fn entry_index(color: usize, mirror: usize, bucket: usize) -> usize {
        debug_assert!(color < 2);
        debug_assert!(mirror < NUM_MIRRORS);
        debug_assert!(bucket < NUM_BUCKETS);
        (color * NUM_MIRRORS + mirror) * NUM_BUCKETS + bucket
    }

    #[inline(always)]
    pub fn refresh_white(
        &mut self,
        nn: &Network,
        board: &Board,
        w_king: usize,
        out_acc: &mut [i16; HL1],
    ) {
        self.refresh_perspective::<false>(nn, board, w_king, out_acc);
    }

    #[inline(always)]
    pub fn refresh_black(
        &mut self,
        nn: &Network,
        board: &Board,
        b_king: usize,
        out_acc: &mut [i16; HL1],
    ) {
        self.refresh_perspective::<true>(nn, board, b_king, out_acc);
    }

    pub fn refresh_both(&mut self, nn: &Network, board: &Board, out_acc: &mut [[i16; HL1]; 2]) {
        let mut wk_bb = board.bb(Piece::WHITE | Piece::KING);
        let mut bk_bb = board.bb(Piece::BLACK | Piece::KING);
        let w_king = pop_lsb(&mut wk_bb).expect("No king present!");
        let b_king = pop_lsb(&mut bk_bb).expect("No king present!");

        self.refresh_white(nn, board, w_king, &mut out_acc[WHITE]);
        self.refresh_black(nn, board, b_king, &mut out_acc[BLACK]);
    }

    #[inline(always)]
    fn refresh_perspective<const IS_BLACK: bool>(
        &mut self,
        nn: &Network,
        board: &Board,
        king_sq: usize,
        out_acc: &mut [i16; HL1],
    ) {
        let k_sq_pov = if IS_BLACK { king_sq ^ 56 } else { king_sq };
        let bucket = KING_BUCKETS[k_sq_pov];
        let mirror_mask = MIRROR_MASK[k_sq_pov] as usize;
        debug_assert!(mirror_mask == 0 || mirror_mask == 7);
        let mirror = usize::from(mirror_mask != 0);
        let color = if IS_BLACK { BLACK } else { WHITE };

        let entry = &mut self.entries[Self::entry_index(color, mirror, bucket)];

        if !entry.initialized {
            entry.acc.copy_from_slice(&nn.b1);
            entry.bitboards = [0u64; 12];
            entry.initialized = true;
        }

        const BUF_CAP: usize = 32;
        let mut added = [0usize; BUF_CAP];
        let mut removed = [0usize; BUF_CAP];
        let mut add_cnt = 0usize;
        let mut rem_cnt = 0usize;

        let bucket_base = bucket * 768;
        let bb = board.get_bb();
        debug_assert_eq!(bb.len(), 12);

        for (piece_idx, &cur_bb) in bb.iter().enumerate() {
            let prev_bb = entry.bitboards[piece_idx];
            if cur_bb == prev_bb {
                continue;
            }

            let pov_piece_idx = if IS_BLACK { (piece_idx + 6) % 12 } else { piece_idx };
            let piece_base = bucket_base + pov_piece_idx * 64;

            let mut to_add = cur_bb & !prev_bb;
            while let Some(sq) = pop_lsb(&mut to_add) {
                let pov_sq = if IS_BLACK { (sq ^ 56) ^ mirror_mask } else { sq ^ mirror_mask };
                added[add_cnt] = piece_base + pov_sq;
                add_cnt += 1;
            }

            let mut to_rem = prev_bb & !cur_bb;
            while let Some(sq) = pop_lsb(&mut to_rem) {
                let pov_sq = if IS_BLACK { (sq ^ 56) ^ mirror_mask } else { sq ^ mirror_mask };
                removed[rem_cnt] = piece_base + pov_sq;
                rem_cnt += 1;
            }

            entry.bitboards[piece_idx] = cur_bb;
        }

        Network::apply_batch_update(
            &mut entry.acc,
            Some(out_acc),
            &nn.w1,
            &added[..add_cnt],
            &removed[..rem_cnt],
        );
    }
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
        debug_assert!(
            max_w2 <= 128,
            "w2 max|w|={max_w2} > 128 would overflow QA={QA} mullo_epi16!"
        );

        Network { w1, b1, w2, b2 }
    }

    #[inline(always)]
    pub fn output_bucket(piece_count: usize) -> usize {
        const OUTPUT_DIVISOR: usize = 32usize.div_ceil(OUTPUT_BUCKETS);
        (piece_count.saturating_sub(2) / OUTPUT_DIVISOR).min(OUTPUT_BUCKETS - 1)
    }

    /// Applies all `added` and `removed` feature rows to `cache_acc` in a single pass.
    /// When `out_acc` is `Some(dst)`, writes the updated values to `dst` as well.
    pub fn apply_batch_update(
        cache_acc: &mut [i16; HL1],
        out_acc: Option<&mut [i16; HL1]>,
        w: &[i16],
        added: &[usize],
        removed: &[usize],
    ) {
        if added.is_empty() && removed.is_empty() {
            if let Some(out) = out_acc {
                out.copy_from_slice(cache_acc);
            }
            return;
        }

        let num_features = w.len() / HL1;
        for &feat in added {
            debug_assert!(feat < num_features, "added feature index {feat} out of bounds");
        }
        for &feat in removed {
            debug_assert!(feat < num_features, "removed feature index {feat} out of bounds");
        }

        #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
        unsafe {
            Self::apply_batch_update_avx2(cache_acc, out_acc, w, added, removed);
        }

        #[cfg(target_arch = "aarch64")]
        unsafe {
            Self::apply_batch_update_neon(cache_acc, out_acc, w, added, removed);
        }

        #[cfg(not(any(
            all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"),
            target_arch = "aarch64"
        )))]
        Self::apply_batch_update_scalar(cache_acc, out_acc, w, added, removed);
    }

    #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"))]
    #[target_feature(enable = "avx2")]
    unsafe fn apply_batch_update_avx2(
        cache_acc: &mut [i16; HL1],
        out_acc: Option<&mut [i16; HL1]>,
        w: &[i16],
        added: &[usize],
        removed: &[usize],
    ) {
        unsafe {
            let cache_ptr = cache_acc.as_mut_ptr();
            let out_ptr = out_acc.map(|o| o.as_mut_ptr());
            let w_base = w.as_ptr();

            let mut i = 0usize;
            // 8 AVX2 registers = 128 i16s (256 bytes, 4 cache lines)
            while i + 128 <= HL1 {
                let mut r0 = _mm256_loadu_si256(cache_ptr.add(i) as *const __m256i);
                let mut r1 = _mm256_loadu_si256(cache_ptr.add(i + 16) as *const __m256i);
                let mut r2 = _mm256_loadu_si256(cache_ptr.add(i + 32) as *const __m256i);
                let mut r3 = _mm256_loadu_si256(cache_ptr.add(i + 48) as *const __m256i);
                let mut r4 = _mm256_loadu_si256(cache_ptr.add(i + 64) as *const __m256i);
                let mut r5 = _mm256_loadu_si256(cache_ptr.add(i + 80) as *const __m256i);
                let mut r6 = _mm256_loadu_si256(cache_ptr.add(i + 96) as *const __m256i);
                let mut r7 = _mm256_loadu_si256(cache_ptr.add(i + 112) as *const __m256i);

                for &feat in added {
                    let wp = w_base.add(feat * HL1 + i);
                    r0 = _mm256_add_epi16(r0, _mm256_loadu_si256(wp as *const __m256i));
                    r1 = _mm256_add_epi16(r1, _mm256_loadu_si256(wp.add(16) as *const __m256i));
                    r2 = _mm256_add_epi16(r2, _mm256_loadu_si256(wp.add(32) as *const __m256i));
                    r3 = _mm256_add_epi16(r3, _mm256_loadu_si256(wp.add(48) as *const __m256i));
                    r4 = _mm256_add_epi16(r4, _mm256_loadu_si256(wp.add(64) as *const __m256i));
                    r5 = _mm256_add_epi16(r5, _mm256_loadu_si256(wp.add(80) as *const __m256i));
                    r6 = _mm256_add_epi16(r6, _mm256_loadu_si256(wp.add(96) as *const __m256i));
                    r7 = _mm256_add_epi16(r7, _mm256_loadu_si256(wp.add(112) as *const __m256i));
                }

                for &feat in removed {
                    let wp = w_base.add(feat * HL1 + i);
                    r0 = _mm256_sub_epi16(r0, _mm256_loadu_si256(wp as *const __m256i));
                    r1 = _mm256_sub_epi16(r1, _mm256_loadu_si256(wp.add(16) as *const __m256i));
                    r2 = _mm256_sub_epi16(r2, _mm256_loadu_si256(wp.add(32) as *const __m256i));
                    r3 = _mm256_sub_epi16(r3, _mm256_loadu_si256(wp.add(48) as *const __m256i));
                    r4 = _mm256_sub_epi16(r4, _mm256_loadu_si256(wp.add(64) as *const __m256i));
                    r5 = _mm256_sub_epi16(r5, _mm256_loadu_si256(wp.add(80) as *const __m256i));
                    r6 = _mm256_sub_epi16(r6, _mm256_loadu_si256(wp.add(96) as *const __m256i));
                    r7 = _mm256_sub_epi16(r7, _mm256_loadu_si256(wp.add(112) as *const __m256i));
                }

                _mm256_storeu_si256(cache_ptr.add(i) as *mut __m256i, r0);
                _mm256_storeu_si256(cache_ptr.add(i + 16) as *mut __m256i, r1);
                _mm256_storeu_si256(cache_ptr.add(i + 32) as *mut __m256i, r2);
                _mm256_storeu_si256(cache_ptr.add(i + 48) as *mut __m256i, r3);
                _mm256_storeu_si256(cache_ptr.add(i + 64) as *mut __m256i, r4);
                _mm256_storeu_si256(cache_ptr.add(i + 80) as *mut __m256i, r5);
                _mm256_storeu_si256(cache_ptr.add(i + 96) as *mut __m256i, r6);
                _mm256_storeu_si256(cache_ptr.add(i + 112) as *mut __m256i, r7);

                if let Some(op) = out_ptr {
                    _mm256_storeu_si256(op.add(i) as *mut __m256i, r0);
                    _mm256_storeu_si256(op.add(i + 16) as *mut __m256i, r1);
                    _mm256_storeu_si256(op.add(i + 32) as *mut __m256i, r2);
                    _mm256_storeu_si256(op.add(i + 48) as *mut __m256i, r3);
                    _mm256_storeu_si256(op.add(i + 64) as *mut __m256i, r4);
                    _mm256_storeu_si256(op.add(i + 80) as *mut __m256i, r5);
                    _mm256_storeu_si256(op.add(i + 96) as *mut __m256i, r6);
                    _mm256_storeu_si256(op.add(i + 112) as *mut __m256i, r7);
                }

                i += 128;
            }

            while i + 16 <= HL1 {
                let mut r = _mm256_loadu_si256(cache_ptr.add(i) as *const __m256i);
                for &feat in added {
                    r = _mm256_add_epi16(
                        r,
                        _mm256_loadu_si256(w_base.add(feat * HL1 + i) as *const __m256i),
                    );
                }
                for &feat in removed {
                    r = _mm256_sub_epi16(
                        r,
                        _mm256_loadu_si256(w_base.add(feat * HL1 + i) as *const __m256i),
                    );
                }
                _mm256_storeu_si256(cache_ptr.add(i) as *mut __m256i, r);
                if let Some(op) = out_ptr {
                    _mm256_storeu_si256(op.add(i) as *mut __m256i, r);
                }
                i += 16;
            }

            while i < HL1 {
                let mut val = *cache_ptr.add(i);
                for &feat in added {
                    val = val.wrapping_add(*w_base.add(feat * HL1 + i));
                }
                for &feat in removed {
                    val = val.wrapping_sub(*w_base.add(feat * HL1 + i));
                }
                *cache_ptr.add(i) = val;
                if let Some(op) = out_ptr {
                    *op.add(i) = val;
                }
                i += 1;
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    unsafe fn apply_batch_update_neon(
        cache_acc: &mut [i16; HL1],
        out_acc: Option<&mut [i16; HL1]>,
        w: &[i16],
        added: &[usize],
        removed: &[usize],
    ) {
        unsafe {
            let cache_ptr = cache_acc.as_mut_ptr();
            let out_ptr = out_acc.map(|o| o.as_mut_ptr());
            let w_base = w.as_ptr();

            let mut i = 0usize;
            // 8 NEON registers = 64 i16s (128 bytes, 2 cache lines)
            while i + 64 <= HL1 {
                let mut r0 = vld1q_s16(cache_ptr.add(i));
                let mut r1 = vld1q_s16(cache_ptr.add(i + 8));
                let mut r2 = vld1q_s16(cache_ptr.add(i + 16));
                let mut r3 = vld1q_s16(cache_ptr.add(i + 24));
                let mut r4 = vld1q_s16(cache_ptr.add(i + 32));
                let mut r5 = vld1q_s16(cache_ptr.add(i + 40));
                let mut r6 = vld1q_s16(cache_ptr.add(i + 48));
                let mut r7 = vld1q_s16(cache_ptr.add(i + 56));

                for &feat in added {
                    let wp = w_base.add(feat * HL1 + i);
                    r0 = vaddq_s16(r0, vld1q_s16(wp));
                    r1 = vaddq_s16(r1, vld1q_s16(wp.add(8)));
                    r2 = vaddq_s16(r2, vld1q_s16(wp.add(16)));
                    r3 = vaddq_s16(r3, vld1q_s16(wp.add(24)));
                    r4 = vaddq_s16(r4, vld1q_s16(wp.add(32)));
                    r5 = vaddq_s16(r5, vld1q_s16(wp.add(40)));
                    r6 = vaddq_s16(r6, vld1q_s16(wp.add(48)));
                    r7 = vaddq_s16(r7, vld1q_s16(wp.add(56)));
                }

                for &feat in removed {
                    let wp = w_base.add(feat * HL1 + i);
                    r0 = vsubq_s16(r0, vld1q_s16(wp));
                    r1 = vsubq_s16(r1, vld1q_s16(wp.add(8)));
                    r2 = vsubq_s16(r2, vld1q_s16(wp.add(16)));
                    r3 = vsubq_s16(r3, vld1q_s16(wp.add(24)));
                    r4 = vsubq_s16(r4, vld1q_s16(wp.add(32)));
                    r5 = vsubq_s16(r5, vld1q_s16(wp.add(40)));
                    r6 = vsubq_s16(r6, vld1q_s16(wp.add(48)));
                    r7 = vsubq_s16(r7, vld1q_s16(wp.add(56)));
                }

                vst1q_s16(cache_ptr.add(i), r0);
                vst1q_s16(cache_ptr.add(i + 8), r1);
                vst1q_s16(cache_ptr.add(i + 16), r2);
                vst1q_s16(cache_ptr.add(i + 24), r3);
                vst1q_s16(cache_ptr.add(i + 32), r4);
                vst1q_s16(cache_ptr.add(i + 40), r5);
                vst1q_s16(cache_ptr.add(i + 48), r6);
                vst1q_s16(cache_ptr.add(i + 56), r7);

                if let Some(op) = out_ptr {
                    vst1q_s16(op.add(i), r0);
                    vst1q_s16(op.add(i + 8), r1);
                    vst1q_s16(op.add(i + 16), r2);
                    vst1q_s16(op.add(i + 24), r3);
                    vst1q_s16(op.add(i + 32), r4);
                    vst1q_s16(op.add(i + 40), r5);
                    vst1q_s16(op.add(i + 48), r6);
                    vst1q_s16(op.add(i + 56), r7);
                }

                i += 64;
            }

            while i + 8 <= HL1 {
                let mut r = vld1q_s16(cache_ptr.add(i));
                for &feat in added {
                    r = vaddq_s16(r, vld1q_s16(w_base.add(feat * HL1 + i)));
                }
                for &feat in removed {
                    r = vsubq_s16(r, vld1q_s16(w_base.add(feat * HL1 + i)));
                }
                vst1q_s16(cache_ptr.add(i), r);
                if let Some(op) = out_ptr {
                    vst1q_s16(op.add(i), r);
                }
                i += 8;
            }

            while i < HL1 {
                let mut val = *cache_ptr.add(i);
                for &feat in added {
                    val = val.wrapping_add(*w_base.add(feat * HL1 + i));
                }
                for &feat in removed {
                    val = val.wrapping_sub(*w_base.add(feat * HL1 + i));
                }
                *cache_ptr.add(i) = val;
                if let Some(op) = out_ptr {
                    *op.add(i) = val;
                }
                i += 1;
            }
        }
    }

    #[cfg(not(any(
        all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "avx2"),
        target_arch = "aarch64"
    )))]
    fn apply_batch_update_scalar(
        cache_acc: &mut [i16; HL1],
        out_acc: Option<&mut [i16; HL1]>,
        w: &[i16],
        added: &[usize],
        removed: &[usize],
    ) {
        for i in 0..HL1 {
            let mut val = cache_acc[i];
            for &feat in added {
                val = val.wrapping_add(w[feat * HL1 + i]);
            }
            for &feat in removed {
                val = val.wrapping_sub(w[feat * HL1 + i]);
            }
            cache_acc[i] = val;
        }
        if let Some(out) = out_acc {
            out.copy_from_slice(cache_acc);
        }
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
                acc[i] = acc[i].wrapping_sub(w[offset + i]);
            } else {
                acc[i] = acc[i].wrapping_add(w[offset + i]);
            }
        }
    }

    #[inline(always)]
    fn finalize_eval(&self, dot: i64, ob: usize) -> f32 {
        let mut out = dot / (QA as i64);
        out += self.b2[ob] as i64;
        ((out * (SCALE as i64)) / (QAB as i64)) as f32
    }

    pub fn eval_with_acc(&self, stm_acc: &[i16], opp_acc: &[i16], piece_count: usize) -> f32 {
        let ob = Network::output_bucket(piece_count);
        let w_offset = ob * HL1 * 2;
        let (w_stm, w_opp) = self.w2[w_offset..w_offset + HL1 * 2].split_at(HL1);
        let dot = Network::screlu_dot(&stm_acc[..HL1], w_stm)
            + Network::screlu_dot(&opp_acc[..HL1], w_opp);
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
    #[inline(always)]
    pub fn update_nnue(&mut self, mv: &Move, undo: &Undo, ply: usize) {
        let (from, to, flag) = (mv.from(), mv.to(), mv.flag());

        // update_nnue is called AFTER make_move, so the piece is already at to
        let moved_piece = self.board.piece_on(to);
        let pt = Piece::get_type(moved_piece);
        let side = Piece::get_color(moved_piece);

        let mut dirty = DirtyPiece::default();

        // Check if king castled or crossed a bucket / horizontal mirror boundary
        if pt == Piece::KING {
            if matches!(flag, MoveFlag::KING_CASTLE | MoveFlag::QUEEN_CASTLE) {
                // Both perspectives refresh via FinnyTable, so subs/adds aren't needed
                dirty.refresh = [true, true];
                self.accumulators.push_dirty(ply + 1, dirty);
                return;
            }

            if side == Piece::WHITE {
                if KING_BUCKETS[from] != KING_BUCKETS[to] || MIRROR_MASK[from] != MIRROR_MASK[to] {
                    dirty.refresh[WHITE] = true;
                }
            } else {
                let o = from ^ 56;
                let n = to ^ 56;
                if KING_BUCKETS[o] != KING_BUCKETS[n] || MIRROR_MASK[o] != MIRROR_MASK[n] {
                    dirty.refresh[BLACK] = true;
                }
            }
        }

        // Keep subs/adds populated even if one side refreshes, so the other
        // perspective can still update incrementally.
        let piece_idx = Piece::to_idx(moved_piece);
        let rem_idx = if flag.is_promo() { Piece::to_idx(Piece::PAWN | side) } else { piece_idx };

        dirty.subs[0] = (rem_idx as u8, from as u8);
        dirty.adds[0] = (piece_idx as u8, to as u8);
        dirty.num_subs = 1;
        dirty.num_adds = 1;

        if flag.is_capture() {
            let cap_sq = if flag == MoveFlag::EN_PASSANT {
                if side == Piece::WHITE { to - 8 } else { to + 8 }
            } else {
                to
            };

            dirty.subs[1] = (Piece::to_idx(undo.captured) as u8, cap_sq as u8);
            dirty.num_subs = 2;
        }

        self.accumulators.push_dirty(ply + 1, dirty);
    }

    #[inline(always)]
    pub fn update_nnue_null_move(&mut self, ply: usize) {
        self.accumulators.push_null(ply + 1);
    }
}
