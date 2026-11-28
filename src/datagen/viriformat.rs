use crate::{
    board::{Board, mask, pop_lsb},
    items::{Color, Move, MoveFlag, Piece},
};

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct PackedBoard {
    pub occ: u64,
    pub pcs: [u8; 16],
    pub stm_ep: u8,
    pub halfmove: u8,
    pub fullmove: u16,
    pub eval: i16,
    pub wdl: u8,
    pub extra: u8,
}

const _: () = assert!(std::mem::size_of::<PackedBoard>() == 32);

impl PackedBoard {
    const PAWN: u8 = 0;
    const KNIGHT: u8 = 1;
    const BISHOP: u8 = 2;
    const ROOK: u8 = 3;
    const QUEEN: u8 = 4;
    const KING: u8 = 5;
    const ROOK_CAN_CASTLE: u8 = 6;
    pub fn from_board(board: &Board) -> PackedBoard {
        let occ = board.all_occ();
        let mut pcs = [0u8; 16];

        let castling_rooks = {
            let castling = board.get_castling_rights();
            let mut rights = 0u64;

            if castling.white_kingside() {
                rights |= 1u64 << 7 // h1
            }

            if castling.white_queenside() {
                rights |= 1u64 << 0 // a1
            }

            if castling.black_kingside() {
                rights |= 1u64 << 63 // h8
            }

            if castling.black_queenside() {
                rights |= 1u64 << 56 // a8
            }

            rights
        };

        let mut pcs_count = 0;
        let mut iter = occ;
        while let Some(sq) = pop_lsb(&mut iter) {
            let piece = board.piece_on(sq);

            let piece_type = match Piece::get_type(piece) {
                Piece::PAWN => Self::PAWN,
                Piece::KNIGHT => Self::KNIGHT,
                Piece::BISHOP => Self::BISHOP,
                Piece::ROOK => {
                    if castling_rooks & mask(sq) != 0 {
                        Self::ROOK_CAN_CASTLE
                    } else {
                        Self::ROOK
                    }
                }
                Piece::QUEEN => Self::QUEEN,
                Piece::KING => Self::KING,
                _ => unreachable!("You have a bomb or something?"),
            };

            let color = if Piece::get_color(piece) == Piece::WHITE {
                0
            } else {
                1
            };

            let packed_piece = piece_type | (color << 3);

            let idx = pcs_count / 2;
            if pcs_count % 2 == 0 {
                pcs[idx] |= packed_piece;
            } else {
                pcs[idx] |= packed_piece << 4;
            }

            pcs_count += 1;
        }

        let stm = if board.side_to_move() == Color::White {
            0
        } else {
            1
        };

        let stm_ep = board.get_en_passant().unwrap_or(64) | (stm << 7);
        let halfmove = board.halfmove_clock() as u8;
        let fullmove = board.fullmove_clock() as u16;

        PackedBoard {
            occ: occ.to_le(),
            pcs: pcs,
            stm_ep: stm_ep.to_le(),
            halfmove: halfmove.to_le(),
            fullmove: fullmove.to_le(),
            eval: 0i16.to_le(),
            wdl: 1u8.to_le(),
            extra: 0u8.to_le(),
        }
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        unsafe { &*(self as *const Self as *const [u8; 32]) }
    }

    #[cfg(test)]
    pub fn to_fen(&self) -> String {
        let occ = u64::from_le(self.occ);
        let mut squares = [None; 64];
        let mut castle_wk = false;
        let mut castle_wq = false;
        let mut castle_bk = false;
        let mut castle_bq = false;

        let mut pcs_count = 0;
        let mut iter = occ;
        while let Some(sq) = pop_lsb(&mut iter) {
            let byte = self.pcs[pcs_count / 2];
            let nibble = if pcs_count % 2 == 0 {
                byte & 0x0F
            } else {
                byte >> 4
            };

            let piece_type = nibble & 0x07;
            let is_black = (nibble >> 3) != 0;

            if piece_type == Self::ROOK_CAN_CASTLE {
                match sq {
                    7 => castle_wk = true,
                    0 => castle_wq = true,
                    63 => castle_bk = true,
                    56 => castle_bq = true,
                    _ => unreachable!("Invalid castling rook square: {sq}"),
                }
            }

            let mut ch = match piece_type {
                Self::PAWN => 'P',
                Self::KNIGHT => 'N',
                Self::BISHOP => 'B',
                Self::ROOK | Self::ROOK_CAN_CASTLE => 'R',
                Self::QUEEN => 'Q',
                Self::KING => 'K',
                _ => unreachable!("Invalid packed piece type: {piece_type}"),
            };
            if is_black {
                ch = ch.to_ascii_lowercase();
            }

            squares[sq as usize] = Some(ch);
            pcs_count += 1;
        }

        let mut fen = String::with_capacity(80);
        for rank in (0..8).rev() {
            let mut empty = 0u8;
            for file in 0..8 {
                let sq = rank * 8 + file;
                if let Some(ch) = squares[sq] {
                    if empty > 0 {
                        fen.push((b'0' + empty) as char);
                        empty = 0;
                    }
                    fen.push(ch);
                } else {
                    empty += 1;
                }
            }
            if empty > 0 {
                fen.push((b'0' + empty) as char);
            }
            if rank > 0 {
                fen.push('/');
            }
        }

        fen.push(' ');
        fen.push(if (self.stm_ep >> 7) == 0 { 'w' } else { 'b' });

        fen.push(' ');
        let mut any_castle = false;
        if castle_wk {
            fen.push('K');
            any_castle = true;
        }
        if castle_wq {
            fen.push('Q');
            any_castle = true;
        }
        if castle_bk {
            fen.push('k');
            any_castle = true;
        }
        if castle_bq {
            fen.push('q');
            any_castle = true;
        }
        if !any_castle {
            fen.push('-');
        }

        fen.push(' ');
        let ep = self.stm_ep & 0x7F;
        if ep < 64 {
            fen.push((b'a' + (ep % 8)) as char);
            fen.push((b'1' + (ep / 8)) as char);
        } else {
            fen.push('-');
        }

        let fullmove = u16::from_le(self.fullmove).max(1);
        fen.push_str(&format!(" {} {}", self.halfmove, fullmove));
        fen
    }

    #[cfg(test)]
    pub fn to_board(&self) -> Board {
        Board::load_fen(&self.to_fen())
    }
}

#[cfg(test)]
#[inline]
pub fn unpack_move(packed: u16, board: &Board) -> Move {
    let from = (packed & 0x3F) as u8;
    let mut to = ((packed >> 6) & 0x3F) as u8;
    let promo = ((packed >> 12) & 0x3) as u8;
    let mv_type = ((packed >> 14) & 0x3) as u8;

    let is_cap = (board.all_occ() & mask(to as usize)) != 0;

    let flag = match mv_type {
        1 => MoveFlag::EN_PASSANT,
        2 => match to {
            7 | 63 => {
                to -= 1; // h1/h8 -> g1/g8
                MoveFlag::KING_CASTLE
            }
            0 | 56 => {
                to += 2; // a1/a8 -> c1/c8
                MoveFlag::QUEEN_CASTLE
            }
            _ => unreachable!("Invalid castling rook target: {to}"),
        },
        3 => match (promo, is_cap) {
            (3, true) => MoveFlag::PROMO_CAP_QUEEN,
            (3, false) => MoveFlag::PROMO_QUEEN,
            (2, true) => MoveFlag::PROMO_CAP_ROOK,
            (2, false) => MoveFlag::PROMO_ROOK,
            (1, true) => MoveFlag::PROMO_CAP_BISHOP,
            (1, false) => MoveFlag::PROMO_BISHOP,
            (0, true) => MoveFlag::PROMO_CAP_KNIGHT,
            (0, false) => MoveFlag::PROMO_KNIGHT,
            _ => unreachable!(),
        },
        0 => {
            if is_cap {
                MoveFlag::CAPTURE
            } else if Piece::get_type(board.piece_on(from as usize)) == Piece::PAWN
                && from.abs_diff(to) == 16
            {
                MoveFlag::DOUBLE_PUSH
            } else {
                MoveFlag::QUIET
            }
        }
        _ => unreachable!(),
    };

    Move::new(from.into(), to.into(), flag)
}

#[inline(always)]
pub fn pack_move(mv: Move) -> u16 {
    let from = mv.from() as u16;
    let mut to = mv.to() as u16;
    let (promo, mv_type) = match mv.flag() {
        MoveFlag::PROMO_CAP_QUEEN | MoveFlag::PROMO_QUEEN => (3, 3),
        MoveFlag::PROMO_CAP_ROOK | MoveFlag::PROMO_ROOK => (2, 3),
        MoveFlag::PROMO_CAP_BISHOP | MoveFlag::PROMO_BISHOP => (1, 3),
        MoveFlag::PROMO_CAP_KNIGHT | MoveFlag::PROMO_KNIGHT => (0, 3),
        MoveFlag::EN_PASSANT => (0, 1),
        MoveFlag::QUEEN_CASTLE => {
            to = to - 2; // Adjusting to king captures rook
            (0, 2)
        }
        MoveFlag::KING_CASTLE => {
            to = to + 1;
            (0, 2)
        }
        _ => (0, 0),
    };

    let mut packed = 0u16;
    packed |= (from << 0) | (to << 6) | (promo << 12) | (mv_type << 14);

    packed
}

#[derive(Debug)]
pub struct ViriGame {
    pub header: PackedBoard,
    pub moves: Vec<(u16, i16)>,
}

impl ViriGame {
    pub fn write_bytes(&self, out: &mut Vec<u8>) {
        out.reserve(36 + self.moves.len() * 4);
        out.extend_from_slice(self.header.as_bytes());
        for &(mv, score) in &self.moves {
            out.extend_from_slice(&mv.to_le_bytes());
            out.extend_from_slice(&score.to_le_bytes());
        }
        out.extend_from_slice(&0u32.to_le_bytes());
    }

    #[cfg(test)]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(36 + self.moves.len() * 4);
        self.write_bytes(&mut buf);
        buf
    }

    #[cfg(test)]
    pub fn from_bytes(bytes: &[u8]) -> Option<(Self, usize)> {
        if bytes.len() < 36 {
            return None;
        }

        let header = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const PackedBoard) };
        let mut moves = Vec::new();
        let mut offset = 32;

        while offset + 4 <= bytes.len() {
            let mv = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
            let score = i16::from_le_bytes([bytes[offset + 2], bytes[offset + 3]]);
            offset += 4;

            if mv == 0 && score == 0 {
                return Some((Self { header, moves }, offset));
            }
            moves.push((mv, score));
        }

        None // Missing 0u32 terminator
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        board::Board,
        datagen::viriformat::{PackedBoard, ViriGame, pack_move, unpack_move},
        init_all,
        items::{Color, Move, MoveFlag},
    };

    #[test]
    fn vf_startpos_check() {
        init_all();
        let board = PackedBoard::from_board(&Board::start_pos());
        let bytes = board.as_bytes();
        assert_eq!(
            bytes,
            &[
                255, 255, 0, 0, 0, 0, 255, 255, 22, 66, 37, 97, 0, 0, 0, 0, 136, 136, 136, 136,
                158, 202, 173, 233, 64, 0, 1, 0, 0, 0, 1, 0
            ]
        );
    }

    #[test]
    fn vf_roundtrip_replay_check() {
        init_all();

        // Position with both kingside/queenside castling, en-passant target (d6), and promotion threats
        let fen = "r3k2r/1P1p2P1/8/2Pp4/8/8/pp6/R3K2R w KQkq d6 0 12";
        let mut orig_board = Board::load_fen(fen);

        let test_line: &[(Move, i16)] = &[
            // 1. White captures-promotes to Knight on a8 (score +320)
            (Move::new(49, 56, MoveFlag::PROMO_CAP_KNIGHT), 320),
            // 1... Black castles kingside e8->g8 (White-relative score +290)
            (Move::new(60, 62, MoveFlag::KING_CASTLE), 290),
            // 2. White plays en-passant c5xd6 (score +350)
            (Move::new(34, 43, MoveFlag::EN_PASSANT), 350),
            // 2... Black promotes to Queen on a1 (White-relative score -150)
            (Move::new(9, 1, MoveFlag::PROMO_QUEEN), -150),
            // 3. White castles kingside e1->g1 (score -140)
            (Move::new(4, 6, MoveFlag::KING_CASTLE), -140),
        ];

        let mut header = PackedBoard::from_board(&orig_board);
        header.wdl = 2; // White win

        let mut expected_hashes = vec![orig_board.get_hash()];
        let mut packed_moves = Vec::new();

        for &(mv, white_score) in test_line {
            let stm = orig_board.side_to_move();
            let stm_score = if stm == Color::White {
                white_score
            } else {
                -white_score
            };
            let normalized = if stm == Color::White {
                stm_score
            } else {
                stm_score.saturating_neg()
            };

            packed_moves.push((pack_move(mv), normalized));
            orig_board.make_move(&mv);
            expected_hashes.push(orig_board.get_hash());
        }

        let game = ViriGame {
            header,
            moves: packed_moves,
        };
        let bytes = game.to_bytes();

        // Deserialize and replay from scratch
        let (decoded, consumed) = ViriGame::from_bytes(&bytes).expect("Failed to parse .vf bytes");
        assert_eq!(consumed, bytes.len());
        assert_eq!(decoded.header.wdl, 2);

        let mut replayed = decoded.header.to_board();
        assert_eq!(replayed.get_hash(), expected_hashes[0]);

        for (ply, &(packed_mv, score)) in decoded.moves.iter().enumerate() {
            assert_eq!(score, test_line[ply].1);
            let mv = unpack_move(packed_mv, &replayed);
            assert_eq!(mv, test_line[ply].0);
            replayed.make_move(&mv);
            assert_eq!(replayed.get_hash(), expected_hashes[ply + 1]);
        }
    }
}
