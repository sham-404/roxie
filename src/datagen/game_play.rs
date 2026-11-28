use crate::{
    datagen::viriformat::{PackedBoard, ViriGame, pack_move},
    engine::Engine,
    items::{Color, Move},
    search::SearchLimits,
};

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GameResult {
    BlackWin = 0,
    Draw = 1,
    WhiteWin = 2,
}

impl GameResult {
    fn win_for(color: Color) -> Self {
        match color {
            Color::White => Self::WhiteWin,
            Color::Black => Self::BlackWin,
        }
    }
}

pub fn play_game(engine: &mut Engine, limits: &SearchLimits, max_plies: u32) -> ViriGame {
    let mut header = PackedBoard::from_board(&engine.board);
    let mut moves: Vec<(u16, i16)> = Vec::with_capacity(max_plies as usize);

    let mut ply = 0u32;
    let mut resign_count = [0u8; 2];

    let result = loop {
        if ply >= max_plies
            || engine.board.halfmove_clock() >= 100
            || engine.board.is_repetition(engine.game_history.as_slice())
        {
            break GameResult::Draw;
        }

        let stm = engine.board.side_to_move();
        let res = engine.search_ids(limits, |_| {});

        if res.best_move == Move::NULL {
            break if engine.board.in_check() {
                GameResult::win_for(stm.opponent())
            } else {
                GameResult::Draw
            };
        }

        let white_score = if stm == Color::White {
            res.score
        } else {
            res.score.saturating_neg()
        };
        moves.push((pack_move(res.best_move), white_score));

        if let Some(mate_in) = res.get_mate_depth() {
            if mate_in > 0 && mate_in <= 8 {
                break GameResult::win_for(stm);
            }
            if mate_in < 0 && mate_in >= -8 {
                break GameResult::win_for(stm.opponent());
            }
        }

        let side_idx = stm as usize;
        if res.score <= -1000 {
            resign_count[side_idx] += 1;
            if resign_count[side_idx] >= 4 {
                break GameResult::win_for(stm.opponent());
            }
        } else {
            resign_count[side_idx] = 0;
        }

        engine.make_mv(&res.best_move);
        ply += 1;
    };

    header.wdl = result as u8;

    ViriGame { header, moves }
}
