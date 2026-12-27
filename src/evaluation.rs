use crate::{
    board::Board,
    r#const::{BLACK, MATE_IN_MAX_PLY, WHITE},
    engine::Engine,
    items::Color,
    network::NETWORK,
};

pub const GAME_PHASE_VAL: [i32; 12] = [0, 1, 1, 2, 4, 0, 0, 1, 1, 2, 4, 0];

fn scaled_score_for_50_mv_rule(board: &Board, score: i32) -> i32 {
    if score.abs() > MATE_IN_MAX_PLY as i32 {
        return score;
    }

    let halfmoves = board.halfmove_clock();

    // scaling done when halfmove goes above 70
    if halfmoves > 70 {
        let remaining = 100 - halfmoves as i32;
        let scale = (remaining * 100) / 30;

        return score * scale / 100;
    }
    score
}

impl Engine {
    pub fn evaluate(&mut self, ply: usize) -> i16 {
        let nn = NETWORK.get().expect("Network is not initialized for some bizzare reasons");
        self.accumulators.ensure_updated(ply, nn, &self.board, &mut self.finny_table);
        let acc = self.accumulators.get(ply);
        let (stm_acc, opp_acc) = match self.board.side_to_move() {
            Color::White => (&acc[WHITE], &acc[BLACK]),
            Color::Black => (&acc[BLACK], &acc[WHITE]),
        };

        let score = nn.eval_with_acc(stm_acc, opp_acc, self.board.piece_count()) as i32;
        return scaled_score_for_50_mv_rule(&self.board, score) as i16;
    }
}
