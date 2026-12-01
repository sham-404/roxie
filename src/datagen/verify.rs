//! Verification pipeline for Roxie's `.vf` (viriformat) datagen files.
//!
//! The file format is stream oriented:
//!
//! ```text
//! [32 byte PackedBoard header][(u16 packed_move, i16 score)]*[0u32 terminator]
//! ```
//!
//! This module reads one game at a time through a `BufReader` (so a huge file
//! never has to be loaded into memory), validates the packed header, rebuilds
//! the starting position from it, and replays every packed move against the
//! legal moves available
//!
//! A bad game never aborts the verification: the verifier records the failure and skips
//! to the next `0u32` terminator so the remaining games can still be checked.

use std::{
    fmt,
    fs::File,
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
};

use crate::{
    board::{Board, pop_lsb},
    r#const::{BK_START_POS, WK_START_POS},
    datagen::viriformat::PackedBoard,
    items::{Color, Move, MoveFlag, Piece},
    uci_print,
};

pub const HEADER_SIZE: usize = 32;
pub const MOVE_RECORD_SIZE: usize = 4;
/// Default read buffer; keeps memory usage bounded regardless of file size.
const READ_BUFFER_SIZE: usize = 256 * 1024;
/// Maximum number of individual errors printed to the UCI console.
const MAX_PRINTED_ERRORS: usize = 100;

/// Everything that can be wrong with a 32-byte `PackedBoard` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderError {
    TooManyPieces {
        pieces: usize,
    },
    InvalidPieceCode {
        piece_index: usize,
        square: usize,
        nibble: u8,
    },
    CastlingRookOutsideCorner {
        piece_index: usize,
        square: usize,
    },
    CastlingRookWrongColor {
        piece_index: usize,
        square: usize,
        piece: u8,
    },
    MissingKing {
        color: Color,
    },
    MultipleKings {
        color: Color,
        count: u32,
    },
    CastlingKingNotHome {
        color: Color,
        square: Option<usize>,
    },
    InvalidEnPassantCode {
        code: u8,
    },
    EnPassantWrongRank {
        square: usize,
        side_to_move: Color,
    },
    EnPassantSquareOccupied {
        square: usize,
    },
    EnPassantPawnMissing {
        square: usize,
        expected_pawn: char,
    },
    InvalidWdl {
        wdl: u8,
    },
    InvalidFullmove {
        fullmove: u16,
    },
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyPieces { pieces } => write!(
                f,
                "occupancy has {pieces} pieces, but the packed piece array can only hold 32"
            ),
            Self::InvalidPieceCode {
                piece_index,
                square,
                nibble,
            } => write!(
                f,
                "piece #{piece_index} on square {square} has reserved nibble 0x{nibble:x}"
            ),
            Self::CastlingRookOutsideCorner {
                piece_index,
                square,
            } => write!(
                f,
                "castling rook #{piece_index} is on square {square}, which is not a1/h1/a8/h8"
            ),
            Self::CastlingRookWrongColor {
                piece_index,
                square,
                piece,
            } => write!(
                f,
                "castling rook #{piece_index} on square {square} has the wrong colour (piece '{}')",
                Piece::to_char(*piece)
            ),
            Self::MissingKing { color } => write!(f, "{color:?} has no king"),
            Self::MultipleKings { color, count } => {
                write!(f, "{color:?} has {count} kings")
            }
            Self::CastlingKingNotHome { color, square } => match square {
                Some(square) => write!(
                    f,
                    "{color:?} has castling rights but its king is on square {square}, not its home square"
                ),
                None => write!(f, "{color:?} has castling rights but no king was found"),
            },
            Self::InvalidEnPassantCode { code } => write!(
                f,
                "en-passant field is {code}, expected 0..=63 or 64 for no en-passant"
            ),
            Self::EnPassantWrongRank {
                square,
                side_to_move,
            } => write!(
                f,
                "en-passant square {square} is on the wrong rank for {side_to_move:?} to move"
            ),
            Self::EnPassantSquareOccupied { square } => {
                write!(f, "en-passant target square {square} is occupied")
            }
            Self::EnPassantPawnMissing {
                square,
                expected_pawn,
            } => write!(
                f,
                "en-passant double-pushed pawn '{expected_pawn}' is missing from square {square}"
            ),
            Self::InvalidWdl { wdl } => write!(
                f,
                "wdl field is {wdl}, expected 0 (black win), 1 (draw) or 2 (white win)"
            ),
            Self::InvalidFullmove { fullmove } => {
                write!(f, "fullmove clock is {fullmove}, expected at least 1")
            }
        }
    }
}

/// Everything that can be wrong with one packed move while replaying a game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveError {
    NullMoveEncoding {
        score: i16,
    },
    EmptyFromSquare {
        from: usize,
    },
    WrongColorPiece {
        from: usize,
        piece: u8,
        expected: Color,
    },
    OwnPieceCapture {
        from: usize,
        to: usize,
    },
    InvalidCastleTarget {
        target: usize,
    },
    CastlingWithNonKing {
        from: usize,
        piece: u8,
    },
    EnPassantWithNonPawn {
        from: usize,
        piece: u8,
    },
    EnPassantTargetMismatch {
        target: usize,
        expected: Option<u8>,
    },
    PromotionWithNonPawn {
        from: usize,
        piece: u8,
    },
    PromotionOffBackRank {
        from: usize,
        to: usize,
        expected_rank: usize,
    },
    NotPseudoLegal {
        from: usize,
        to: usize,
        flag: &'static str,
    },
    IllegalMove {
        from: usize,
        to: usize,
        flag: &'static str,
    },
}

impl fmt::Display for MoveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NullMoveEncoding { score } => write!(
                f,
                "move field is zero but score is {score}; the game terminator must be all zeroes"
            ),
            Self::EmptyFromSquare { from } => {
                write!(f, "there is no piece on the from square {from}")
            }
            Self::WrongColorPiece {
                from,
                piece,
                expected,
            } => write!(
                f,
                "piece '{}' on square {from} does not belong to {expected:?} (side to move)",
                Piece::to_char(*piece)
            ),
            Self::OwnPieceCapture { from, to } => {
                write!(f, "move {from}->{to} tries to capture a friendly piece")
            }
            Self::InvalidCastleTarget { target } => write!(
                f,
                "castling encoding targets square {target}, which is not a corner rook square"
            ),
            Self::CastlingWithNonKing { from, piece } => write!(
                f,
                "castling encoding used for non-king piece '{}' on square {from}",
                Piece::to_char(*piece)
            ),
            Self::EnPassantWithNonPawn { from, piece } => write!(
                f,
                "en-passant encoding used for non-pawn piece '{}' on square {from}",
                Piece::to_char(*piece)
            ),
            Self::EnPassantTargetMismatch { target, expected } => match expected {
                Some(expected) => write!(
                    f,
                    "en-passant target is {target}, but the board's en-passant square is {expected}"
                ),
                None => write!(
                    f,
                    "en-passant target is {target}, but the board has no en-passant square"
                ),
            },
            Self::PromotionWithNonPawn { from, piece } => write!(
                f,
                "promotion encoding used for non-pawn piece '{}' on square {from}",
                Piece::to_char(*piece)
            ),
            Self::PromotionOffBackRank {
                from,
                to,
                expected_rank,
            } => write!(
                f,
                "promotion {from}->{to} does not land on rank {expected_rank}"
            ),
            Self::NotPseudoLegal { from, to, flag } => write!(
                f,
                "move {from}->{to} ({flag}) is not generated as a pseudo-legal move"
            ),
            Self::IllegalMove { from, to, flag } => write!(
                f,
                "move {from}->{to} ({flag}) is pseudo-legal but illegal (leaves the king in check)"
            ),
        }
    }
}

/// A failure attached to a single game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    TruncatedHeader { bytes_read: usize, expected: usize },
    Header(HeaderError),
    TruncatedMove { bytes_read: usize, ply: usize },
    MissingTerminator { plies: usize },
    Move { packed: u16, error: MoveError },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader {
                bytes_read,
                expected,
            } => write!(f, "truncated header: read {bytes_read} of {expected} bytes"),
            Self::Header(error) => write!(f, "invalid header: {error}"),
            Self::TruncatedMove { bytes_read, ply } => write!(
                f,
                "truncated move record at ply {ply}: read {bytes_read} of {MOVE_RECORD_SIZE} bytes"
            ),
            Self::MissingTerminator { plies } => {
                write!(f, "missing 0u32 terminator after {plies} plies")
            }
            Self::Move { packed, error } => {
                write!(f, "invalid move 0x{packed:04x}: {error}")
            }
        }
    }
}

/// One located verification failure.
#[derive(Debug, Clone)]
pub struct GameError {
    pub game_idx: u64,
    pub byte_offset: u64,
    pub ply: Option<usize>,
    pub error: VerifyError,
}

impl fmt::Display for GameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "game {} at byte offset {} (0x{:x})",
            self.game_idx, self.byte_offset, self.byte_offset
        )?;
        if let Some(ply) = self.ply {
            write!(f, ", ply {ply}")?;
        }
        write!(f, ": {}", self.error)
    }
}

/// Aggregated result of verifying one `.vf` file.
#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub path: PathBuf,
    pub games_seen: u64,
    pub games_ok: u64,
    pub games_failed: u64,
    pub plies_verified: u64,
    pub bytes_read: u64,
    pub errors: Vec<GameError>,
    pub io_error: Option<String>,
}

impl VerifyReport {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            games_seen: 0,
            games_ok: 0,
            games_failed: 0,
            plies_verified: 0,
            bytes_read: 0,
            errors: Vec::new(),
            io_error: None,
        }
    }

    /// True when every game was read and replayed without any error.
    pub fn is_ok(&self) -> bool {
        self.io_error.is_none() && self.games_failed == 0
    }
}

/// Verify a `.vf` file and print a human readable report through the UCI
/// output stream.
pub fn run_verification(path: &str) -> VerifyReport {
    uci_print!("Verifying {path}");

    let report = verify_file(path);

    if let Some(error) = &report.io_error {
        uci_print!("Verification aborted: {error}");
        return report;
    }

    for error in report.errors.iter().take(MAX_PRINTED_ERRORS) {
        uci_print!("  {error}");
    }
    if report.errors.len() > MAX_PRINTED_ERRORS {
        uci_print!(
            "  ... {} more error(s) not shown",
            report.errors.len() - MAX_PRINTED_ERRORS
        );
    }

    let status = if report.is_ok() { "PASSED" } else { "FAILED" };
    uci_print!(
        "Verification {status}: file={} games={} ok={} failed={} plies={} bytes={} errors={}",
        report.path.display(),
        report.games_seen,
        report.games_ok,
        report.games_failed,
        report.plies_verified,
        report.bytes_read,
        report.errors.len(),
    );

    report
}

/// Read and verify a `.vf` file without printing anything.
pub fn verify_file<P: AsRef<Path>>(path: P) -> VerifyReport {
    let path = path.as_ref();
    let mut report = VerifyReport::new(path.to_path_buf());

    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            report.io_error = Some(error.to_string());
            return report;
        }
    };

    let mut reader = BufReader::with_capacity(READ_BUFFER_SIZE, file);
    let mut game_idx = 0u64;
    let mut offset = 0u64;

    loop {
        let game_start = offset;
        let mut header_bytes = [0u8; HEADER_SIZE];

        let header_read = match read_exact_or_eof(&mut reader, &mut header_bytes) {
            Ok(read) => read,
            Err(error) => {
                report.io_error = Some(error.to_string());
                break;
            }
        };

        // Clean EOF exactly between games.
        if header_read == 0 {
            break;
        }

        report.games_seen += 1;

        if header_read < HEADER_SIZE {
            report.games_failed += 1;
            report.errors.push(GameError {
                game_idx,
                byte_offset: game_start,
                ply: None,
                error: VerifyError::TruncatedHeader {
                    bytes_read: header_read,
                    expected: HEADER_SIZE,
                },
            });
            offset += header_read as u64;
            break;
        }

        offset += HEADER_SIZE as u64;
        let header = parse_header(&header_bytes);

        match header_to_board(&header) {
            Ok(mut board) => {
                let outcome = replay_game(&mut reader, &mut board);

                offset += outcome.bytes_consumed;
                report.plies_verified += outcome.plies;

                if let Some(error) = outcome.io_error {
                    report.io_error = Some(error);
                }

                if outcome.terminated && outcome.errors.is_empty() {
                    report.games_ok += 1;
                } else {
                    report.games_failed += 1;
                    for (ply, error) in outcome.errors {
                        report.errors.push(GameError {
                            game_idx,
                            byte_offset: game_start,
                            ply,
                            error,
                        });
                    }
                }
            }
            Err(error) => {
                // The header cannot be turned into a board, but the game's
                // move stream still has a terminator, so skip over it and
                // continue with the next game instead of aborting the file.
                report.games_failed += 1;

                let (bytes, found_terminator) = match skip_to_terminator(&mut reader) {
                    Ok(result) => result,
                    Err(error) => {
                        report.io_error = Some(error.to_string());
                        (0, false)
                    }
                };
                offset += bytes;

                report.errors.push(GameError {
                    game_idx,
                    byte_offset: game_start,
                    ply: None,
                    error: VerifyError::Header(error),
                });

                if !found_terminator && report.io_error.is_none() {
                    report.errors.push(GameError {
                        game_idx,
                        byte_offset: game_start,
                        ply: None,
                        error: VerifyError::MissingTerminator { plies: 0 },
                    });
                }
            }
        }

        report.bytes_read = offset;
        game_idx += 1;

        if report.io_error.is_some() {
            break;
        }
    }

    report.bytes_read = offset;
    report
}

fn parse_header(bytes: &[u8; HEADER_SIZE]) -> PackedBoard {
    let mut pcs = [0u8; 16];
    pcs.copy_from_slice(&bytes[8..24]);

    PackedBoard {
        occ: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
        pcs,
        stm_ep: bytes[24],
        halfmove: bytes[25],
        fullmove: u16::from_le_bytes([bytes[26], bytes[27]]),
        eval: i16::from_le_bytes([bytes[28], bytes[29]]),
        wdl: bytes[30],
        extra: bytes[31],
    }
}

/// Validate a packed header and rebuild the corresponding `Board`.
fn header_to_board(header: &PackedBoard) -> Result<Board, HeaderError> {
    let occ = u64::from_le(header.occ);
    let piece_count = occ.count_ones() as usize;

    if piece_count > 32 {
        return Err(HeaderError::TooManyPieces {
            pieces: piece_count,
        });
    }

    let side_to_move = if header.stm_ep & 0x80 == 0 {
        Color::White
    } else {
        Color::Black
    };
    let ep_code = header.stm_ep & 0x7F;

    if ep_code > 64 {
        return Err(HeaderError::InvalidEnPassantCode { code: ep_code });
    }
    if header.wdl > 2 {
        return Err(HeaderError::InvalidWdl { wdl: header.wdl });
    }
    if header.fullmove == 0 {
        return Err(HeaderError::InvalidFullmove {
            fullmove: header.fullmove,
        });
    }

    let mut squares = [None::<char>; 64];
    let mut castling = [false; 4]; // [white kingside, white queenside, black kingside, black queenside]
    let mut king_square = [None::<usize>; 2]; // [white, black]
    let mut king_count = [0u32; 2];

    let mut occ_iter = occ;
    let mut piece_index = 0usize;

    while let Some(square) = pop_lsb(&mut occ_iter) {
        let byte = header.pcs[piece_index / 2];
        let nibble = if piece_index % 2 == 0 {
            byte & 0x0F
        } else {
            byte >> 4
        };

        let piece_code = nibble & 0x07;
        let is_black = (nibble & 0x08) != 0;
        let color_idx = usize::from(is_black);

        let piece_char = match piece_code {
            0 => {
                if is_black {
                    'p'
                } else {
                    'P'
                }
            }
            1 => {
                if is_black {
                    'n'
                } else {
                    'N'
                }
            }
            2 => {
                if is_black {
                    'b'
                } else {
                    'B'
                }
            }
            3 => {
                if is_black {
                    'r'
                } else {
                    'R'
                }
            }
            4 => {
                if is_black {
                    'q'
                } else {
                    'Q'
                }
            }
            5 => {
                king_count[color_idx] += 1;
                king_square[color_idx] = Some(square);

                if is_black { 'k' } else { 'K' }
            }
            6 => {
                // A rook that still carries a castling right. It must sit on
                // the matching corner, otherwise the header is inconsistent.
                match square {
                    0 => {
                        if is_black {
                            return Err(HeaderError::CastlingRookWrongColor {
                                piece_index,
                                square,
                                piece: nibble,
                            });
                        }
                        castling[1] = true;
                    }
                    7 => {
                        if is_black {
                            return Err(HeaderError::CastlingRookWrongColor {
                                piece_index,
                                square,
                                piece: nibble,
                            });
                        }
                        castling[0] = true;
                    }
                    56 => {
                        if !is_black {
                            return Err(HeaderError::CastlingRookWrongColor {
                                piece_index,
                                square,
                                piece: nibble,
                            });
                        }
                        castling[3] = true;
                    }
                    63 => {
                        if !is_black {
                            return Err(HeaderError::CastlingRookWrongColor {
                                piece_index,
                                square,
                                piece: nibble,
                            });
                        }
                        castling[2] = true;
                    }
                    _ => {
                        return Err(HeaderError::CastlingRookOutsideCorner {
                            piece_index,
                            square,
                        });
                    }
                }

                if is_black { 'r' } else { 'R' }
            }
            7 => {
                return Err(HeaderError::InvalidPieceCode {
                    piece_index,
                    square,
                    nibble,
                });
            }
            _ => unreachable!(),
        };

        squares[square] = Some(piece_char);
        piece_index += 1;
    }

    for (color, count) in [(Color::White, king_count[0]), (Color::Black, king_count[1])] {
        if count == 0 {
            return Err(HeaderError::MissingKing { color });
        }
        if count > 1 {
            return Err(HeaderError::MultipleKings { color, count });
        }
    }

    // Castling rights are only meaningful if the king is still on its home
    // square. A header that disagrees would produce an impossible position.
    if (castling[0] || castling[1]) && king_square[0] != Some(WK_START_POS) {
        return Err(HeaderError::CastlingKingNotHome {
            color: Color::White,
            square: king_square[0],
        });
    }
    if (castling[2] || castling[3]) && king_square[1] != Some(BK_START_POS) {
        return Err(HeaderError::CastlingKingNotHome {
            color: Color::Black,
            square: king_square[1],
        });
    }

    // Validate the en-passant encoding before turning it into a FEN string.
    if ep_code < 64 {
        let ep_square = ep_code as usize;
        let ep_rank = ep_square / 8;

        // White to move => Black just double-pushed => target on rank 6 (idx 5).
        // Black to move => White just double-pushed => target on rank 3 (idx 2).
        let (expected_rank, pawn_square, expected_pawn) = if side_to_move == Color::White {
            (5, Some(ep_square.wrapping_sub(8)), 'p')
        } else {
            (2, Some(ep_square + 8), 'P')
        };

        if ep_rank != expected_rank {
            return Err(HeaderError::EnPassantWrongRank {
                square: ep_square,
                side_to_move,
            });
        }

        if squares[ep_square].is_some() {
            return Err(HeaderError::EnPassantSquareOccupied { square: ep_square });
        }

        if let Some(pawn_square) = pawn_square {
            if pawn_square >= 64 || squares[pawn_square] != Some(expected_pawn) {
                return Err(HeaderError::EnPassantPawnMissing {
                    square: pawn_square,
                    expected_pawn,
                });
            }
        }
    }

    // Build the equivalent FEN and let `Board` do the actual board setup.
    // Every field has already been range-checked above, so this cannot hit
    // any of `load_fen`'s panics.
    let mut fen = String::with_capacity(96);

    for rank in (0..8).rev() {
        let mut empty = 0u8;

        for file in 0..8 {
            match squares[rank * 8 + file] {
                Some(piece) => {
                    if empty > 0 {
                        fen.push((b'0' + empty) as char);
                        empty = 0;
                    }
                    fen.push(piece);
                }
                None => empty += 1,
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
    fen.push(if side_to_move == Color::White {
        'w'
    } else {
        'b'
    });

    fen.push(' ');
    let mut any_castling = false;
    for (right, piece) in castling.iter().zip(['K', 'Q', 'k', 'q']) {
        if *right {
            fen.push(piece);
            any_castling = true;
        }
    }
    if !any_castling {
        fen.push('-');
    }

    fen.push(' ');
    if ep_code < 64 {
        fen.push((b'a' + (ep_code % 8)) as char);
        fen.push((b'1' + (ep_code / 8)) as char);
    } else {
        fen.push('-');
    }

    fen.push(' ');
    fen.push_str(&header.halfmove.to_string());
    fen.push(' ');
    fen.push_str(&header.fullmove.to_string());

    Ok(Board::load_fen(&fen))
}

fn flag_name(flag: MoveFlag) -> &'static str {
    match flag {
        MoveFlag::QUIET => "quiet",
        MoveFlag::DOUBLE_PUSH => "double-push",
        MoveFlag::KING_CASTLE => "king-castle",
        MoveFlag::QUEEN_CASTLE => "queen-castle",
        MoveFlag::CAPTURE => "capture",
        MoveFlag::EN_PASSANT => "en-passant",
        MoveFlag::PROMO_CAP_KNIGHT => "promotion-capture-knight",
        MoveFlag::PROMO_CAP_BISHOP => "promotion-capture-bishop",
        MoveFlag::PROMO_CAP_ROOK => "promotion-capture-rook",
        MoveFlag::PROMO_CAP_QUEEN => "promotion-capture-queen",
        MoveFlag::PROMO_KNIGHT => "promotion-knight",
        MoveFlag::PROMO_BISHOP => "promotion-bishop",
        MoveFlag::PROMO_ROOK => "promotion-rook",
        MoveFlag::PROMO_QUEEN => "promotion-queen",
        _ => "unknown",
    }
}

/// Decode a packed viriformat move without panicking on malformed input.
fn unpack_move_checked(packed: u16, board: &Board) -> Result<Move, MoveError> {
    let from = (packed & 0x3F) as usize;
    let mut to = ((packed >> 6) & 0x3F) as usize;
    let promo = ((packed >> 12) & 0x3) as u8;
    let move_type = ((packed >> 14) & 0x3) as u8;

    let piece = board.piece_on(from);
    if piece == Piece::NONE {
        return Err(MoveError::EmptyFromSquare { from });
    }

    let side_to_move = board.side_to_move();
    let own_color = match side_to_move {
        Color::White => Piece::WHITE,
        Color::Black => Piece::BLACK,
    };
    if Piece::get_color(piece) != own_color {
        return Err(MoveError::WrongColorPiece {
            from,
            piece,
            expected: side_to_move,
        });
    }

    let is_capture = board.all_occ() & (1u64 << to) != 0;

    let flag = match move_type {
        0 => {
            if is_capture {
                if Piece::get_color(board.piece_on(to)) == own_color {
                    return Err(MoveError::OwnPieceCapture { from, to });
                }
                MoveFlag::CAPTURE
            } else if Piece::get_type(piece) == Piece::PAWN && from.abs_diff(to) == 16 {
                MoveFlag::DOUBLE_PUSH
            } else {
                MoveFlag::QUIET
            }
        }
        1 => {
            if Piece::get_type(piece) != Piece::PAWN {
                return Err(MoveError::EnPassantWithNonPawn { from, piece });
            }

            let expected_ep = board.get_en_passant();
            if expected_ep != Some(to as u8) {
                return Err(MoveError::EnPassantTargetMismatch {
                    target: to,
                    expected: expected_ep,
                });
            }

            MoveFlag::EN_PASSANT
        }
        2 => {
            if Piece::get_type(piece) != Piece::KING {
                return Err(MoveError::CastlingWithNonKing { from, piece });
            }

            match to {
                7 | 63 => {
                    to -= 1; // h1/h8 -> g1/g8
                    MoveFlag::KING_CASTLE
                }
                0 | 56 => {
                    to += 2; // a1/a8 -> c1/c8
                    MoveFlag::QUEEN_CASTLE
                }
                _ => return Err(MoveError::InvalidCastleTarget { target: to }),
            }
        }
        3 => {
            if Piece::get_type(piece) != Piece::PAWN {
                return Err(MoveError::PromotionWithNonPawn { from, piece });
            }

            let expected_rank = if Piece::get_color(piece) == Piece::WHITE {
                7
            } else {
                0
            };
            if to / 8 != expected_rank {
                return Err(MoveError::PromotionOffBackRank {
                    from,
                    to,
                    expected_rank,
                });
            }

            if is_capture {
                if Piece::get_color(board.piece_on(to)) == own_color {
                    return Err(MoveError::OwnPieceCapture { from, to });
                }
                match promo {
                    3 => MoveFlag::PROMO_CAP_QUEEN,
                    2 => MoveFlag::PROMO_CAP_ROOK,
                    1 => MoveFlag::PROMO_CAP_BISHOP,
                    0 => MoveFlag::PROMO_CAP_KNIGHT,
                    _ => unreachable!(),
                }
            } else {
                match promo {
                    3 => MoveFlag::PROMO_QUEEN,
                    2 => MoveFlag::PROMO_ROOK,
                    1 => MoveFlag::PROMO_BISHOP,
                    0 => MoveFlag::PROMO_KNIGHT,
                    _ => unreachable!(),
                }
            }
        }
        _ => unreachable!(),
    };

    Ok(Move::new(from, to, flag))
}

#[derive(Default)]
struct ReplayOutcome {
    plies: u64,
    errors: Vec<(Option<usize>, VerifyError)>,
    bytes_consumed: u64,
    terminated: bool,
    io_error: Option<String>,
}

fn replay_game<R: Read>(reader: &mut R, board: &mut Board) -> ReplayOutcome {
    let mut outcome = ReplayOutcome::default();

    loop {
        let ply = outcome.plies as usize;
        let mut move_bytes = [0u8; MOVE_RECORD_SIZE];

        let bytes_read = match read_exact_or_eof(reader, &mut move_bytes) {
            Ok(bytes_read) => bytes_read,
            Err(error) => {
                outcome.io_error = Some(error.to_string());
                return outcome;
            }
        };

        if bytes_read == 0 {
            outcome
                .errors
                .push((Some(ply), VerifyError::MissingTerminator { plies: ply }));
            return outcome;
        }

        if bytes_read < MOVE_RECORD_SIZE {
            outcome.bytes_consumed += bytes_read as u64;
            outcome
                .errors
                .push((Some(ply), VerifyError::TruncatedMove { bytes_read, ply }));
            return outcome;
        }

        outcome.bytes_consumed += MOVE_RECORD_SIZE as u64;

        let packed = u16::from_le_bytes([move_bytes[0], move_bytes[1]]);
        let score = i16::from_le_bytes([move_bytes[2], move_bytes[3]]);

        // The only legal terminator is a full 0u32.
        if packed == 0 && score == 0 {
            outcome.terminated = true;
            return outcome;
        }

        if packed == 0 {
            outcome.errors.push((
                Some(ply),
                VerifyError::Move {
                    packed,
                    error: MoveError::NullMoveEncoding { score },
                },
            ));
            finish_after_error(reader, &mut outcome);
            return outcome;
        }

        let mv = match unpack_move_checked(packed, board) {
            Ok(mv) => mv,
            Err(error) => {
                outcome
                    .errors
                    .push((Some(ply), VerifyError::Move { packed, error }));
                finish_after_error(reader, &mut outcome);
                return outcome;
            }
        };

        let mut moves = board.gen_moves();
        let is_pseudo_legal = moves.as_slice().contains(&mv);
        board.filter_illegal(&mut moves);
        let is_legal = moves.as_slice().contains(&mv);

        if !is_pseudo_legal {
            outcome.errors.push((
                Some(ply),
                VerifyError::Move {
                    packed,
                    error: MoveError::NotPseudoLegal {
                        from: mv.from(),
                        to: mv.to(),
                        flag: flag_name(mv.flag()),
                    },
                },
            ));
            finish_after_error(reader, &mut outcome);
            return outcome;
        }

        if !is_legal {
            outcome.errors.push((
                Some(ply),
                VerifyError::Move {
                    packed,
                    error: MoveError::IllegalMove {
                        from: mv.from(),
                        to: mv.to(),
                        flag: flag_name(mv.flag()),
                    },
                },
            ));
            finish_after_error(reader, &mut outcome);
            return outcome;
        }

        board.make_move(&mv);
        outcome.plies += 1;
    }
}

/// After the first bad move the board state can no longer be trusted, so scan
/// forward to the game terminator and keep the rest of the file verifiable.
fn finish_after_error<R: Read>(reader: &mut R, outcome: &mut ReplayOutcome) {
    match skip_to_terminator(reader) {
        Ok((bytes, found)) => {
            outcome.bytes_consumed += bytes;
            if found {
                outcome.terminated = true;
            } else {
                outcome.errors.push((
                    Some(outcome.plies as usize),
                    VerifyError::MissingTerminator {
                        plies: outcome.plies as usize,
                    },
                ));
            }
        }
        Err(error) => {
            outcome.io_error = Some(error.to_string());
        }
    }
}

/// Fill `buf` unless EOF is reached. Returns the number of bytes actually read.
fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;

    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }

    Ok(filled)
}

/// Consume 4-byte records until the `0u32` terminator.
///
/// Returns `(bytes_consumed, found_terminator)`.
fn skip_to_terminator<R: Read>(reader: &mut R) -> io::Result<(u64, bool)> {
    let mut consumed = 0u64;

    loop {
        let mut record = [0u8; MOVE_RECORD_SIZE];
        let bytes_read = read_exact_or_eof(reader, &mut record)?;

        consumed += bytes_read as u64;

        if bytes_read < MOVE_RECORD_SIZE {
            return Ok((consumed, false));
        }

        if record == [0u8; MOVE_RECORD_SIZE] {
            return Ok((consumed, true));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        datagen::viriformat::{ViriGame, pack_move},
        init_all,
        items::MoveFlag,
    };

    fn sample_game() -> ViriGame {
        let mut board = Board::start_pos();
        let moves = [
            Move::new(12, 28, MoveFlag::DOUBLE_PUSH), // e2e4
            Move::new(52, 36, MoveFlag::DOUBLE_PUSH), // e7e5
            Move::new(6, 21, MoveFlag::QUIET),        // Ng1f3
            Move::new(62, 45, MoveFlag::QUIET),       // Ng8f6
        ];

        let header = PackedBoard::from_board(&board);
        let mut packed = Vec::new();

        for mv in moves {
            packed.push((pack_move(mv), 0));
            board.make_move(&mv);
        }

        ViriGame {
            header,
            moves: packed,
        }
    }

    #[test]
    fn verifies_valid_game() {
        init_all();

        let game = sample_game();
        let bytes = game.to_bytes();
        let path = std::env::temp_dir().join("roxie_verify_valid.vf");
        std::fs::write(&path, &bytes).unwrap();

        let report = verify_file(&path);
        let _ = std::fs::remove_file(&path);

        assert!(report.is_ok(), "unexpected errors: {:?}", report.errors);
        assert_eq!(report.games_seen, 1);
        assert_eq!(report.games_ok, 1);
        assert_eq!(report.plies_verified, 4);
    }

    #[test]
    fn rejects_broken_header_but_continues() {
        init_all();

        let game = sample_game();
        let mut bytes = game.to_bytes();

        // Corrupt the wdl byte of the first game's header.
        bytes[30] = 7;

        let good = sample_game().to_bytes();
        bytes.extend_from_slice(&good);

        let path = std::env::temp_dir().join("roxie_verify_broken_header.vf");
        std::fs::write(&path, &bytes).unwrap();

        let report = verify_file(&path);
        let _ = std::fs::remove_file(&path);

        assert_eq!(report.games_seen, 2);
        assert_eq!(report.games_ok, 1);
        assert_eq!(report.games_failed, 1);
        assert!(matches!(
            report.errors[0].error,
            VerifyError::Header(HeaderError::InvalidWdl { wdl: 7 })
        ));
    }

    #[test]
    fn rejects_illegal_move_and_continues() {
        init_all();

        let mut game = sample_game();
        // Replace the first move with an impossible a1->h8 queen move.
        game.moves[0] = (pack_move(Move::new(0, 63, MoveFlag::QUIET)), 0);

        let mut bytes = game.to_bytes();
        bytes.extend_from_slice(&sample_game().to_bytes());

        let path = std::env::temp_dir().join("roxie_verify_illegal_move.vf");
        std::fs::write(&path, &bytes).unwrap();

        let report = verify_file(&path);
        let _ = std::fs::remove_file(&path);

        assert_eq!(report.games_seen, 2);
        assert_eq!(report.games_ok, 1);
        assert_eq!(report.games_failed, 1);
        assert_eq!(report.errors[0].ply, Some(0));
        assert!(matches!(
            report.errors[0].error,
            VerifyError::Move {
                error: MoveError::NotPseudoLegal { .. },
                ..
            }
        ));
    }

    #[test]
    fn detects_missing_terminator() {
        init_all();

        let game = sample_game();
        let mut bytes = game.to_bytes();
        bytes.truncate(bytes.len() - 4); // drop the 0u32 terminator

        let path = std::env::temp_dir().join("roxie_verify_missing_terminator.vf");
        std::fs::write(&path, &bytes).unwrap();

        let report = verify_file(&path);
        let _ = std::fs::remove_file(&path);

        assert_eq!(report.games_seen, 1);
        assert_eq!(report.games_failed, 1);
        assert!(matches!(
            report.errors[0].error,
            VerifyError::MissingTerminator { plies: 4 }
        ));
    }
}
