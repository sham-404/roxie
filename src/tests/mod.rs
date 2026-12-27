mod corr_hash_test;
mod syzygy_tests;

use crate::r#const::{BLACK, WHITE};
use crate::items::Color;
use crate::network::{Accumulators, FinnyTable};
use crate::{
    board::Board, engine::Engine, items::Move, network::NETWORK, perft::perft, search::SearchLimits,
};
use std::time::Instant;

use std::{
    fs::File,
    io::{BufRead, BufReader},
};

use crate::init_all;

#[test]
fn move_gen() {
    init_all();

    let mut engine: Engine = Engine::new();
    engine.setup_pos("r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - ");

    let start = Instant::now();
    let nodes = perft(&mut engine.board, 5);
    let duration = start.elapsed();

    let secs = duration.as_secs_f64();
    let nps = (nodes as f64 / secs) as u64;

    println!("perft depth 5 (kiwipete): nodes={} time={:.5}s nps={}", nodes, secs, nps);
    assert_eq!(nodes, 193_690_690);
}

#[test]
fn search() {
    init_all();
    let mut engine = Engine::new();
    engine.setup_pos("r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - ");

    let depth = 15;
    let start = Instant::now();
    let data = engine.search_without_uci(&SearchLimits::with_depth(depth), |_| {});
    let duration = start.elapsed();

    let secs = duration.as_secs_f64();
    let nps = (data.nodes as f64 / secs) as u64;

    println!(
        "search depth {} (kiwipete): nodes searched={} time={:.5}s nps={}",
        depth, data.nodes, secs, nps
    );
}

#[test]
fn split_mv_gen() {
    init_all();

    let file = File::open("src/tests/sample_positions.csv").unwrap();
    let reader = BufReader::new(file);

    for (idx, line) in reader.lines().enumerate() {
        let line = line.unwrap();

        if idx == 0 {
            continue;
        }

        let (fen, _) = line.rsplit_once(',').unwrap();
        let mut board = Board::load_fen(fen);

        let mut total_moves = board.gen_moves();
        let mut quiet_moves = board.gen_quiet_moves();
        let mut tactic_moves = board.gen_tactical_moves();

        board.filter_illegal(&mut total_moves);
        board.filter_illegal(&mut quiet_moves);
        board.filter_illegal(&mut tactic_moves);

        assert_eq!(total_moves.len(), quiet_moves.len() + tactic_moves.len());
    }
}

#[test]
fn nn_eval_correctness_with_acc() {
    init_all();

    let fens = [
        // Full material (32 pcs, output bucket 7) & Kiwipete
        "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
        "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
        // Bare kings (2 pcs, bucket 0), corners & flipped stm
        "7k/8/8/8/8/8/8/K7 w - - 0 1",
        "k7/8/8/8/8/8/8/7K b - - 0 1",
        // Low endgame (3 pcs, bucket 0)
        "8/8/8/8/4P3/8/4K3/7k b - - 0 1",
        // Swapped king ranks (e8 vs e1 -> high king bucket 14)
        "4K3/8/8/3r4/3R4/8/8/4k3 b - - 0 1",
        // Double check (4 pcs, bucket 0)
        "4k3/8/8/8/1b2r3/8/8/4K3 w - - 0 1",
        // White en passant + opposite king mirroring (d1 vs e8, 5 pcs, bucket 0)
        "4k3/8/8/2pPp3/8/8/8/3K4 w - c6 0 1",
        // All 4 corners occupied + central kings (d6 vs e3, 6 pcs, bucket 1)
        "r6r/8/3K4/8/8/4k3/8/R6R w - - 0 1",
        // Different king buckets & mirrors (d4 vs g5, 6 pcs, bucket 1)
        "8/8/8/6k1/3K4/2p2B2/1P4p1/8 w - - 0 1",
        // Extreme material imbalance (6 queens vs bare king, 8 pcs, bucket 1)
        "QQQ5/QQQ5/8/8/8/8/8/K4k2 b - - 0 1",
        // Asymmetric kings & pins (10 pcs, bucket 2)
        "8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1",
        // Pending promotions on both sides (12 pcs, bucket 2)
        "n1n5/PPPk4/8/8/8/8/4Kppp/5N1N b - - 0 1",
        // Output bucket 3 (17 pcs)
        "3r2k1/1p3pp1/p2q3p/8/3Q4/P1N4P/1P3PP1/4R1K1 w - - 0 24",
        // Black en passant + 3 queens (21 pcs, bucket 4)
        "r3k2r/1ppn3p/2q1q1n1/8/2q1Pp2/6R1/p1p2PPP/1R4K1 b kq e3 0 23",
        // Output bucket 5 (24 pcs)
        "2rq1rk1/pp3ppp/2n1pn2/8/3P4/2NB4/PP3PPP/R2QR1K1 b - - 0 14",
        // Output bucket 6 (26 pcs) & Perft pos 5 (27 pcs)
        "r2q1rk1/ppp2ppp/4b3/3pp3/3PP3/4B3/PPP2PPP/R2Q1RK1 w - - 0 10",
        "rnbq1k1r/pp1Pbppp/2p5/8/2B5/8/PPP1NnPP/RNBQK2R w KQ - 1 8",
    ];

    let nn = NETWORK.get().unwrap();
    let mut finny = FinnyTable::new();
    let mut acc = Accumulators::new();

    let mut eval_time = 0u128;
    let mut acc_time = 0u128;

    for fen in fens {
        let board = Board::load_fen(fen);

        let start = Instant::now();
        let eval = nn.evaluate(&board);
        let elapsed = start.elapsed().as_nanos();
        eval_time += elapsed;

        let acc_start = Instant::now();
        acc.reset_root(nn, &board, &mut finny);
        let (stm_acc, opp_acc) = if board.side_to_move() == Color::White {
            (&acc.get(0)[WHITE], &acc.get(0)[BLACK])
        } else {
            (&acc.get(0)[BLACK], &acc.get(0)[WHITE])
        };
        let acc_eval = nn.eval_with_acc(stm_acc, opp_acc, board.piece_count());
        let acc_elapsed = acc_start.elapsed().as_nanos();
        acc_time += acc_elapsed;

        assert_eq!(
            eval.to_bits(),
            acc_eval.to_bits(),
            "NNUE mismatch on fen: {fen} (evaluate={eval}, eval_with_acc={acc_eval})"
        );

        println!("fen: {fen}");
        println!("  evaluate     : {eval} ({elapsed}ns)");
        println!("  eval_with_acc: {acc_eval} ({acc_elapsed}ns)");
        println!();
    }

    println!("Total evaluate time     : {eval_time}ns");
    println!("Total eval_with_acc time: {acc_time}ns");
}

#[test]
fn repetition_draw() {
    init_all();
    let mut engine = Engine::new();

    // 1.Nf3 Nf6 2.Ng1 Ng8 -> back to the start position (2-fold)
    for mv_str in ["g1f3", "g8f6", "f3g1", "f6g8"] {
        let mv = Move::from_uci(mv_str, &mut engine.board).unwrap();
        engine.board.make_move(&mv);
        engine.game_history.push(engine.board.get_hash());
    }

    assert!(engine.board.is_repetition(engine.game_history.as_slice()));
    assert!(engine.board.is_draw(engine.game_history.as_slice()));
}

#[test]
fn no_repetition_without_history() {
    init_all();

    // A board with no recorded history can never be a repetition,
    // even if it is the start position.
    let empty: &[u64] = &[];
    let board = Board::start_pos();
    assert!(!board.is_repetition(empty));
    assert!(!board.is_draw(empty));
}

#[test]
fn pawn_move_resets_halfmove_clock() {
    init_all();
    let mut engine = Engine::new();

    // 4 quiet moves -> halfmove_clock = 4
    for mv_str in ["g1f3", "g8f6", "f3g1", "f6g8"] {
        let mv = Move::from_uci(mv_str, &mut engine.board).unwrap();
        engine.board.make_move(&mv);
        engine.game_history.push(engine.board.get_hash());
    }
    assert_eq!(engine.board.halfmove_clock(), 4);

    // captures must reset repetition count
    let mv = Move::from_uci("e2e4", &mut engine.board).unwrap();
    engine.board.make_move(&mv);
    assert_eq!(engine.board.halfmove_clock(), 0);

    // so must a capture too
    let mv = Move::from_uci("e7e5", &mut engine.board).unwrap();
    engine.board.make_move(&mv);
    assert_eq!(engine.board.halfmove_clock(), 0);

    let mv = Move::from_uci("d2d4", &mut engine.board).unwrap();
    engine.board.make_move(&mv);
    assert_eq!(engine.board.halfmove_clock(), 0);

    let mv = Move::from_uci("e5d4", &mut engine.board).unwrap();
    engine.board.make_move(&mv);
    assert_eq!(engine.board.halfmove_clock(), 0);
}

#[test]
fn make_unmake_restores_state_and_stack() {
    init_all();
    let mut engine = Engine::new();
    let start_hash = engine.board.get_hash();
    let start_len = engine.game_history.len();

    let mut undos = Vec::new();
    for mv_str in ["e2e4", "e7e5", "g1f3", "b8c6", "f1b5"] {
        let mv = Move::from_uci(mv_str, &mut engine.board).unwrap();
        let undo = engine.board.make_move(&mv);
        engine.game_history.push(engine.board.get_hash());
        undos.push((mv, undo));
    }
    assert_eq!(engine.game_history.len(), start_len + 5);

    while let Some((mv, undo)) = undos.pop() {
        engine.board.unmake_move(&mv, &undo);
        engine.game_history.pop();
    }

    assert_eq!(engine.board.get_hash(), start_hash);
    assert_eq!(engine.game_history.len(), start_len);
}
