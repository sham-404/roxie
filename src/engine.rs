use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering},
};

use crate::{
    board::Board,
    r#const::{BLACK, MATE, MAX_PLY, WHITE},
    items::{GameHistory, Move, Piece, PieceInfo},
    network::{EvalBuf, HL1, NETWORK},
    param,
    search::{MAX_HISTORY, SearchInfo, SearchLimits},
    tt::TranspositionTable,
    uci::MAX_THREADS,
    uci_print,
};

#[repr(align(64))]
pub struct ThreadVote(pub AtomicU64);

impl ThreadVote {
    const MOVE_BITS: u64 = 16;
    const SCORE_BITS: u64 = 16;
    const DEPTH_BITS: u64 = 16;

    const MOVE_SHIFT: u64 = 0;
    const SCORE_SHIFT: u64 = 16;
    const DEPTH_SHIFT: u64 = 32;

    const MOVE_MASK: u64 = ((1 << Self::MOVE_BITS) - 1) << Self::MOVE_SHIFT;
    const SCORE_MASK: u64 = ((1 << Self::SCORE_BITS) - 1) << Self::SCORE_SHIFT;
    const DEPTH_MASK: u64 = ((1 << Self::DEPTH_BITS) - 1) << Self::DEPTH_SHIFT;

    #[inline(always)]
    fn pack(mv: u16, score: i16, depth: u16) -> u64 {
        let u16_score = (score as i32 + MATE as i32) as u16;

        ((mv as u64) << Self::MOVE_SHIFT)
            | ((u16_score as u64) << Self::SCORE_SHIFT)
            | ((depth as u64) << Self::DEPTH_SHIFT)
    }

    #[inline(always)]
    pub fn store(&self, mv: Move, score: i16, depth: u16) {
        self.0.store(Self::pack(mv.0, score, depth), Ordering::Release);
    }

    #[inline(always)]
    pub fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }

    #[inline(always)]
    pub fn unpack(&self) -> (Move, i16, u16) {
        let raw = self.0.load(Ordering::Acquire);

        let mv_bit = ((raw & Self::MOVE_MASK) >> Self::MOVE_SHIFT) as u16;
        let u16_score = ((raw & Self::SCORE_MASK) >> Self::SCORE_SHIFT) as u16;
        let score = (u16_score as i32 - MATE as i32) as i16;
        let depth = ((raw & Self::DEPTH_MASK) >> Self::DEPTH_SHIFT) as u16;

        (Move(mv_bit), score, depth)
    }
}

impl Default for ThreadVote {
    fn default() -> Self {
        Self(AtomicU64::new(0))
    }
}

#[derive(Clone)]
pub struct SharedState {
    pub tt: Arc<TranspositionTable>,
    pub abort: Arc<AtomicBool>,
    pub nodes: Arc<AtomicU64>,
    /// Array of u16, indicating how many workers have
    /// searched at that depth, used for depth skipping
    /// of helper threads
    pub searched_depths: Arc<[AtomicU16; MAX_PLY + 1]>,
    pub vote_slots: Arc<[ThreadVote]>,
    pub num_threads: Arc<AtomicUsize>,
}

impl SharedState {
    pub fn reset(&self) {
        self.tt.clear();
        self.abort.store(false, Ordering::Relaxed);
        self.nodes.store(0, Ordering::Relaxed);

        for depth in self.searched_depths.iter() {
            depth.store(0, Ordering::Relaxed);
        }

        for vote in self.vote_slots.iter() {
            vote.clear();
        }
    }
}

pub struct Engine {
    pub board: Board,
    pub game_history: GameHistory,

    pub history: HistoryTable,
    pub continuation_history: ContinuationHistory,
    pub continuation_history_2: ContinuationHistory,
    pub continuation_history_4: ContinuationHistory,
    pub counter_moves: CountermoveTable,
    pub eval_history: EvalHistory,
    pub capture_history: CaptureHistory,
    pub correction_history: CorrectionHistory,

    pub killers: Killers,

    pub eval_buf: EvalBuf,
    pub accumulators: Accumulators,

    pub thread_id: u16,
    // Shared States across all threads
    pub shared: SharedState,
}

impl Engine {
    pub fn new() -> Self {
        let board = Board::start_pos();
        let mut game_history = GameHistory::new();
        game_history.push(board.get_hash());
        const ATOMIC_0U16: AtomicU16 = AtomicU16::new(0);
        const EMPTY_VOTE: ThreadVote = ThreadVote(AtomicU64::new(0));

        Self {
            board,
            game_history,

            history: HistoryTable::new(),
            continuation_history: ContinuationHistory::new(),
            continuation_history_2: ContinuationHistory::new(),
            continuation_history_4: ContinuationHistory::new(),
            counter_moves: CountermoveTable::new(),
            eval_history: EvalHistory::new(),
            capture_history: CaptureHistory::new(),
            correction_history: CorrectionHistory::new(),
            killers: Killers::new(),

            eval_buf: EvalBuf::new(),
            accumulators: Accumulators::new(),

            thread_id: 0,
            shared: SharedState {
                tt: Arc::new(TranspositionTable::new(16)),
                abort: Arc::new(AtomicBool::new(false)),
                nodes: Arc::new(AtomicU64::new(0)),
                searched_depths: Arc::new([ATOMIC_0U16; MAX_PLY + 1]),
                vote_slots: Arc::new([EMPTY_VOTE; MAX_THREADS as usize]),
                num_threads: Arc::new(AtomicUsize::new(1)),
            },
        }
    }

    /// Assumes it is already a child of the base engine, and
    /// contains valid thread id and shared state of it's own
    pub fn inherit_game(&mut self, other: &Self) {
        self.board = other.board;
        self.game_history.clone_from(&other.game_history);
    }

    pub fn setup_pos(&mut self, fen: &str) {
        self.board = Board::load_fen(fen);
        self.game_history.clear();
        self.game_history.push(self.board.get_hash());
    }

    /// single threaded search where the [`Engine`] struct contents
    /// are refreshed and ready for the go commands. (in [`UCI`],
    /// the prepare_for_go() is handled explicitely)
    pub fn search_without_uci<F>(&mut self, limits: &SearchLimits, on_iteration: F) -> SearchInfo
    where
        F: FnMut(&SearchInfo),
    {
        self.prepare_for_go();
        self.search_ids(limits, on_iteration)
    }

    /// Updates the shared resources of [`Engine`] with respect to
    /// the uci `go` command
    pub fn prepare_for_go(&self) {
        self.shared.abort.store(false, Ordering::Relaxed);
        self.shared.tt.inc_generation();
        self.shared.nodes.store(0, Ordering::Relaxed);

        for depth in self.shared.searched_depths.iter() {
            depth.store(0, Ordering::Relaxed);
        }

        for vote in self.shared.vote_slots.iter() {
            vote.clear();
        }
    }

    pub fn child(&self, thread_id: u16) -> Self {
        Self {
            board: self.board,
            game_history: self.game_history.clone(),

            history: HistoryTable::new(),
            continuation_history: ContinuationHistory::new(),
            continuation_history_2: ContinuationHistory::new(),
            continuation_history_4: ContinuationHistory::new(),
            counter_moves: CountermoveTable::new(),
            eval_history: EvalHistory::new(),
            capture_history: CaptureHistory::new(),
            correction_history: CorrectionHistory::new(),
            killers: Killers::new(),

            eval_buf: EvalBuf::new(),
            accumulators: Accumulators::new(),

            thread_id,
            shared: self.shared.clone(),
        }
    }

    pub fn reset(&mut self) {
        self.board = Board::start_pos();
        self.game_history.clear();
        self.game_history.push(self.board.get_hash());
        self.history = HistoryTable::new();
        self.continuation_history = ContinuationHistory::new();
        self.continuation_history_2 = ContinuationHistory::new();
        self.continuation_history_4 = ContinuationHistory::new();
        self.counter_moves = CountermoveTable::new();
        self.eval_history = EvalHistory::new();
        self.capture_history = CaptureHistory::new();
        self.correction_history = CorrectionHistory::new();
        self.killers = Killers::new();
        self.eval_buf = EvalBuf::new();
        self.accumulators = Accumulators::new();

        if self.thread_id == 0 {
            self.shared.reset();
        }
    }

    #[inline(always)]
    pub fn info(&self) {
        uci_print!("Roxie v{}\n", env!("CARGO_PKG_VERSION"));
        self.shared.tt.info();
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

pub struct HistoryTable {
    table: [[[i32; 64]; 64]; 2],
}

impl HistoryTable {
    pub fn new() -> Self {
        Self { table: [[[0; 64]; 64]; 2] }
    }

    #[inline(always)]
    pub fn update(&mut self, stm: usize, from: usize, to: usize, bonus: i32) {
        let h = &mut self.table[stm][from][to];
        *h += bonus - (*h * bonus.abs()) / MAX_HISTORY;
        *h = (*h).clamp(-MAX_HISTORY, MAX_HISTORY);
    }

    #[inline(always)]
    pub fn get(&self, stm: usize, from: usize, to: usize) -> i32 {
        self.table[stm][from][to]
    }
}

impl Default for HistoryTable {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Killers {
    table: [[Move; 2]; MAX_PLY],
}

impl Killers {
    #[inline(always)]
    pub fn new() -> Self {
        Self { table: [[Move::NULL; 2]; MAX_PLY] }
    }

    #[inline(always)]
    pub fn get(&self, ply: i32) -> [Move; 2] {
        self.table[ply as usize]
    }

    #[inline(always)]
    pub fn update(&mut self, mv: Move, ply: i32) {
        let ply = ply as usize;

        if self.table[ply][0] != mv {
            self.table[ply][1] = self.table[ply][0];
            self.table[ply][0] = mv;
        }
    }
}

pub struct CountermoveTable {
    pub table: [[Move; 64]; 64],
}

impl CountermoveTable {
    pub fn new() -> Self {
        Self { table: [[Move::NULL; 64]; 64] }
    }

    #[inline(always)]
    pub fn update(&mut self, prev_mv: Move, cur_mv: Move) {
        if prev_mv == Move::NULL {
            return;
        }
        self.table[prev_mv.from()][prev_mv.to()] = cur_mv;
    }

    #[inline(always)]
    pub fn get(&self, prev_mv: Move) -> Move {
        self.table[prev_mv.from()][prev_mv.to()]
    }
}

impl Default for CountermoveTable {
    fn default() -> Self {
        Self::new()
    }
}

pub struct ContinuationHistory {
    // table[piece_idx * 64 + prev_mv.to][piece_idx * 64 + cur_mv.to]
    pub table: Box<[[i16; 768]; 768]>,
}

impl ContinuationHistory {
    pub fn new() -> Self {
        let table = vec![[0i16; 768]; 768];
        Self { table: table.into_boxed_slice().try_into().unwrap() }
    }

    #[inline(always)]
    pub fn get(
        &self,
        prev_mv: Move,
        prev_piece: PieceInfo,
        cur_mv: Move,
        cur_piece: PieceInfo,
    ) -> i16 {
        if prev_mv == Move::NULL || prev_piece == Piece::NONE || cur_piece == Piece::NONE {
            return 0;
        }

        let prev_idx = Piece::to_idx(prev_piece) * 64 + prev_mv.to();
        let cur_idx = Piece::to_idx(cur_piece) * 64 + cur_mv.to();

        self.table[prev_idx][cur_idx]
    }

    #[inline(always)]
    pub fn update(
        &mut self,
        prev_mv: Move,
        prev_piece: PieceInfo,
        cur_mv: Move,
        cur_piece: PieceInfo,
        bonus: i32,
    ) {
        if prev_mv == Move::NULL || prev_piece == Piece::NONE || cur_piece == Piece::NONE {
            return;
        }

        let prev_idx = Piece::to_idx(prev_piece) * 64 + prev_mv.to();
        let cur_idx = Piece::to_idx(cur_piece) * 64 + cur_mv.to();

        let cur_val = self.table[prev_idx][cur_idx];
        let new_val = cur_val as i32 + bonus - (cur_val as i32 * bonus.abs() / MAX_HISTORY);

        self.table[prev_idx][cur_idx] = new_val.clamp(-MAX_HISTORY, MAX_HISTORY) as i16;
    }
}

impl Default for ContinuationHistory {
    fn default() -> Self {
        Self::new()
    }
}

pub struct EvalHistory {
    evals: [i16; MAX_PLY],
    checks: [bool; MAX_PLY],
}

impl EvalHistory {
    pub fn new() -> Self {
        Self { evals: [0; MAX_PLY], checks: [false; MAX_PLY] }
    }

    #[inline(always)]
    pub fn update(&mut self, score: i16, in_check: bool, ply: usize) {
        self.evals[ply] = score;
        self.checks[ply] = in_check;
    }

    #[inline(always)]
    pub fn is_improving(&self, current_eval: i16, in_check: bool, ply: usize) -> bool {
        if in_check {
            return false;
        }

        if ply >= 2 {
            let mut past_ply = ply - 2;

            // If we were in check last turn, then check the next previous round, (ply - 4)
            if past_ply >= 2 && self.checks[past_ply] {
                past_ply -= 2;
            }

            return current_eval > self.evals[past_ply];
        }

        true // true for first 2 plies btw
    }
}

impl Default for EvalHistory {
    fn default() -> Self {
        Self::new()
    }
}

const MAX_CAP_HISTORY: i32 = 8192;
pub struct CaptureHistory {
    // [atk_piece_idx (0 - 11)][victim_type_idx (0 - 5)][to_sq (0 - 64)]
    table: [[[i32; 64]; 6]; 12],
}

impl CaptureHistory {
    pub fn new() -> Self {
        Self { table: [[[0; 64]; 6]; 12] }
    }

    #[inline(always)]
    pub fn get(&self, attacker: PieceInfo, victim: PieceInfo, to: usize) -> i32 {
        let att_idx = Piece::to_idx(attacker);
        let vic_type_idx = Piece::to_idx(victim) % 6;
        self.table[att_idx][vic_type_idx][to]
    }

    #[inline(always)]
    pub fn update(&mut self, attacker: PieceInfo, victim: PieceInfo, to: usize, bonus: i32) {
        let att_idx = Piece::to_idx(attacker);
        let vic_type_idx = Piece::to_idx(victim) % 6;

        let h = &mut self.table[att_idx][vic_type_idx][to];
        *h += bonus - (*h * bonus.abs()) / MAX_CAP_HISTORY;
        *h = (*h).clamp(-MAX_CAP_HISTORY, MAX_CAP_HISTORY);
    }
}

impl Default for CaptureHistory {
    fn default() -> Self {
        Self::new()
    }
}

const CORR_HIST_SIZE: usize = 16384; // must be a power of 2
const MAX_CORR_HISTORY: usize = 16384;
pub const CORR_GRAIN: usize = 256; // multiplier for higher precision score while avoiding floats

// get() converts the grain-scaled stored error back into centipawns.
const CORR_SCALE: i32 = CORR_GRAIN as i32;

pub struct CorrectionHistory {
    // [stm color][pawn_key % size]
    pawn_table: Box<[[i32; CORR_HIST_SIZE]; 2]>,
    // [stm color][major_key % size]
    major_table: Box<[[i32; CORR_HIST_SIZE]; 2]>,
    // [stm color][non_pawn_key % size]
    non_pawn_table: Box<[[i32; CORR_HIST_SIZE]; 2]>,
    // [stm color][material_key % size]
    material_table: Box<[[i32; CORR_HIST_SIZE]; 2]>,
    // [stm color][king_key % size]
    king_table: Box<[[i32; CORR_HIST_SIZE]; 2]>,
}

impl CorrectionHistory {
    pub fn new() -> Self {
        Self {
            pawn_table: vec![[0; CORR_HIST_SIZE]; 2].into_boxed_slice().try_into().unwrap(),
            major_table: vec![[0; CORR_HIST_SIZE]; 2].into_boxed_slice().try_into().unwrap(),
            non_pawn_table: vec![[0; CORR_HIST_SIZE]; 2].into_boxed_slice().try_into().unwrap(),
            material_table: vec![[0; CORR_HIST_SIZE]; 2].into_boxed_slice().try_into().unwrap(),
            king_table: vec![[0; CORR_HIST_SIZE]; 2].into_boxed_slice().try_into().unwrap(),
        }
    }

    #[inline(always)]
    fn blend(entry: &mut i32, err: i32, weight: i32) {
        // fixed point EMA interpolation blending old value with new error
        let interp = (*entry * (1024 - weight) + err * weight) / 1024;

        *entry = interp.clamp(-(MAX_CORR_HISTORY as i32), MAX_CORR_HISTORY as i32);
    }

    pub fn get(
        &self,
        stm: usize,
        pawn_key: u64,
        major_key: u64,
        non_pawn_key: u64,
        material_key: u64,
        king_key: u64,
    ) -> i32 {
        let pawn_idx = (pawn_key as usize) & (CORR_HIST_SIZE - 1);
        let major_idx = (major_key as usize) & (CORR_HIST_SIZE - 1);
        let non_pawn_idx = (non_pawn_key as usize) & (CORR_HIST_SIZE - 1);
        let material_idx = (material_key as usize) & (CORR_HIST_SIZE - 1);
        let king_idx = (king_key as usize) & (CORR_HIST_SIZE - 1);

        let sum = param!(CORR_WEIGHT_PAWN) * self.pawn_table[stm][pawn_idx]
            + param!(CORR_WEIGHT_MAJOR) * self.major_table[stm][major_idx]
            + param!(CORR_WEIGHT_NON_PAWN) * self.non_pawn_table[stm][non_pawn_idx]
            + param!(CORR_WEIGHT_MATERIAL) * self.material_table[stm][material_idx]
            + param!(CORR_WEIGHT_KING) * self.king_table[stm][king_idx];

        let total = (param!(CORR_WEIGHT_PAWN)
            + param!(CORR_WEIGHT_MAJOR)
            + param!(CORR_WEIGHT_NON_PAWN)
            + param!(CORR_WEIGHT_MATERIAL)
            + param!(CORR_WEIGHT_KING))
        .max(1);

        (sum / total) / CORR_SCALE
    }

    pub fn update(
        &mut self,
        stm: usize,
        pawn_key: u64,
        major_key: u64,
        non_pawn_key: u64,
        material_key: u64,
        king_key: u64,
        err: i32,
        depth: i32,
    ) {
        let pawn_idx = (pawn_key as usize) & (CORR_HIST_SIZE - 1);
        let major_idx = (major_key as usize) & (CORR_HIST_SIZE - 1);
        let non_pawn_idx = (non_pawn_key as usize) & (CORR_HIST_SIZE - 1);
        let material_idx = (material_key as usize) & (CORR_HIST_SIZE - 1);
        let king_idx = (king_key as usize) & (CORR_HIST_SIZE - 1);

        // using quadratic formula for weight calculation
        let weight = (depth * depth + 2 * depth + 1).min(128);

        Self::blend(&mut self.pawn_table[stm][pawn_idx], err, weight);
        Self::blend(&mut self.major_table[stm][major_idx], err, weight);
        Self::blend(&mut self.non_pawn_table[stm][non_pawn_idx], err, weight);
        Self::blend(&mut self.material_table[stm][material_idx], err, weight);
        Self::blend(&mut self.king_table[stm][king_idx], err, weight);
    }
}

impl Default for CorrectionHistory {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Accumulators {
    table: Box<[[[i16; HL1]; 2]; MAX_PLY]>,
}

impl Accumulators {
    #[inline(always)]
    pub fn new() -> Self {
        Self { table: vec![[[0; HL1]; 2]; MAX_PLY].into_boxed_slice().try_into().unwrap() }
    }

    #[inline(always)]
    pub fn get_mut(&mut self, ply: usize) -> &mut [[i16; HL1]; 2] {
        &mut self.table[ply]
    }

    #[inline(always)]
    pub fn get(&self, ply: usize) -> &[[i16; HL1]; 2] {
        &self.table[ply]
    }

    pub fn setup(&mut self, board: &Board) {
        if let Some(nn) = NETWORK.get() {
            let rebuild = nn.build_acc(board);
            self.table[0][WHITE].copy_from_slice(&rebuild[WHITE]);
            self.table[0][BLACK].copy_from_slice(&rebuild[BLACK]);
        }
    }
}
