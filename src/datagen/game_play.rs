use std::{
    fs::File,
    io::{BufWriter, Write},
    str::SplitWhitespace,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    datagen::viriformat::{PackedBoard, ViriGame, pack_move},
    engine::Engine,
    items::{Color, Move},
    search::SearchLimits,
    tt::TranspositionTable,
    uci_print,
    zobrist::Rng,
};

#[derive(Debug, Clone)]
pub struct DatagenConfig {
    pub nodes: u64,
    pub games: Option<u64>,
    pub time: Option<Duration>,
    pub threads: u16,
    pub hash: usize,
    pub random_plies: u8,
    pub max_plies: u32,
    pub seed: u64,
    pub out: String,
}

impl DatagenConfig {
    pub fn parse(commands: &mut SplitWhitespace, default_threads: u16) -> Self {
        let mut nodes = 5000u64;
        let mut games = None;
        let mut time = None;
        let mut hash = 2;
        let mut threads = default_threads;
        let mut random_plies = 8u8;
        let mut max_plies = 400u32;
        let mut seed = None;
        let mut custom_out = None;

        while let Some(arg) = commands.next() {
            match arg {
                "nodes" => {
                    if let Some(n) = commands.next().and_then(|s| s.parse().ok()) {
                        nodes = n;
                    }
                }
                "games" => games = commands.next().and_then(|s| s.parse().ok()),
                "time" => {
                    time = commands
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                        .map(Duration::from_secs);
                }
                "threads" => {
                    if let Some(t) = commands.next().and_then(|s| s.parse::<u16>().ok()) {
                        threads = t.clamp(1, 1024);
                    }
                }
                "hash" => {
                    if let Some(h) = commands.next().and_then(|s| s.parse::<usize>().ok()) {
                        hash = h.clamp(1, 1024);
                    }
                }
                "random_plies" => {
                    if let Some(p) = commands.next().and_then(|s| s.parse().ok()) {
                        random_plies = p;
                    }
                }
                "max_plies" => {
                    if let Some(m) = commands.next().and_then(|s| s.parse().ok()) {
                        max_plies = m;
                    }
                }
                "seed" => seed = commands.next().and_then(|s| s.parse().ok()),
                "out" => custom_out = commands.next().map(str::to_owned),
                _ => {}
            }
        }

        let seed = seed.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x23948C3E7C15)
        });

        let out = custom_out.unwrap_or_else(|| match (games, time) {
            (Some(g), _) => format!("roxie_{g}g_{seed}.vf"),
            (None, Some(d)) => format!("roxie_{}s_{seed}.vf", d.as_secs()),
            (None, None) => format!("roxie_{seed}.vf"),
        });

        Self {
            nodes,
            games,
            time,
            threads,
            hash,
            random_plies,
            max_plies,
            seed,
            out,
        }
    }

    pub fn help() {
        uci_print!(concat!(
            "\nUsage: datagen [<options> <value> ...]\n\n",
            "Options:\n",
            "  nodes <u64>         Soft node limit per move (default: 5000)\n",
            "  games <u64>         Max total games to generate (default: unlimited)\n",
            "  time <u64>          Max runtime in seconds (default: unlimited)\n",
            "  threads <u16>       Worker threads, 1..1024 (default: UCI Threads)\n",
            "  hash <usize>        TT size in MB per worker, 1..1024 (default: 2)\n",
            "  random_plies <u8>   Random opening plies before recording (default: 8)\n",
            "  max_plies <u32>     Max plies per game before draw (default: 400)\n",
            "  seed <u64>          Base PRNG seed (default: current timestamp)\n",
            "  out <path>          Output .vf path (default: roxie_[<games>g|<time>s]_<seed>.vf)\n",
            "                      Appends _t<id> per worker when threads > 1\n",
            "\n",
            "Commands:\n",
            "  datagen verify <path>  Verify a .vf file (header + move legality)\n",
        ));
    }

    pub fn path_for_thread(&self, tid: u16) -> String {
        if self.threads <= 1 {
            return self.out.clone();
        }
        match self.out.rsplit_once('.') {
            Some((stem, ext)) => format!("{stem}_t{tid}.{ext}"),
            None => format!("{}_t{tid}.vf", self.out),
        }
    }
}

pub fn run_datagen(cfg: DatagenConfig, stop_signal: Arc<AtomicBool>) {
    let start_time = Instant::now();
    let next_game_idx = AtomicU64::new(0);
    let saved_games = AtomicU64::new(0);
    let total_positions = AtomicU64::new(0);
    let wdl_counts = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]; // [Black, Draw, White]

    let limits = SearchLimits::with_nodes(cfg.nodes);

    thread::scope(|s| {
        for tid in 0..cfg.threads {
            let cfg = &cfg;
            let stop_signal = &stop_signal;
            let next_game_idx = &next_game_idx;
            let saved_games = &saved_games;
            let total_positions = &total_positions;
            let wdl_counts = &wdl_counts;
            let limits = &limits;

            s.spawn(move || {
                let path = cfg.path_for_thread(tid);
                let file = match File::create(&path) {
                    Ok(f) => f,
                    Err(e) => {
                        uci_print!("Datagen worker {tid} failed to create {path}: {e}");
                        return;
                    }
                };

                // 256 KB buffer per worker keeps syscalls rare and RAM usage tiny
                let mut writer = BufWriter::with_capacity(256 * 1024, file);
                let mut byte_buf = Vec::with_capacity(4096);

                let mut engine = Engine::new();
                engine.shared.tt = Arc::new(TranspositionTable::new(cfg.hash));

                loop {
                    if stop_signal.load(Ordering::Relaxed) {
                        break;
                    }

                    if let Some(max_time) = cfg.time {
                        if start_time.elapsed() >= max_time {
                            break;
                        }
                    }

                    if let Some(max_games) = cfg.games {
                        if saved_games.load(Ordering::Relaxed) >= max_games {
                            break;
                        }
                    }

                    let game_idx = next_game_idx.fetch_add(1, Ordering::Relaxed);

                    // Using golden ratio in seeding so that adjucant numbers 
                    // of seed get totally differend games
                    let game_seed = cfg
                        .seed
                        .wrapping_add(game_idx.wrapping_mul(0x9E37_79B9_7F4A_7C15));

                    let Some(game) = play_game(
                        &mut engine,
                        limits,
                        cfg.random_plies,
                        cfg.max_plies,
                        game_seed,
                        stop_signal,
                    ) else {
                        continue;
                    };

                    // Claim a save slot so multi-threaded runs stop at the exact games count
                    let total_saved = match cfg.games {
                        Some(limit) => {
                            match saved_games.try_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |cur| (cur < limit).then_some(cur + 1),
                            ) {
                                Ok(prev) => prev + 1,
                                Err(_) => break,
                            }
                        }
                        None => saved_games.fetch_add(1, Ordering::Relaxed) + 1,
                    };

                    byte_buf.clear();
                    game.write_bytes(&mut byte_buf);
                    if let Err(e) = writer.write_all(&byte_buf) {
                        uci_print!("Datagen worker {tid} write error: {e}");
                        break;
                    }

                    let pos_count =
                        total_positions.fetch_add(game.moves.len() as u64, Ordering::Relaxed)
                            + game.moves.len() as u64;
                    wdl_counts[game.header.wdl as usize].fetch_add(1, Ordering::Relaxed);

                    if total_saved % 100 == 0 {
                        let _ = writer.flush();

                        let elapsed = start_time.elapsed().as_secs_f64().max(0.001);
                        let games_per_sec = total_saved as f64 / elapsed;
                        let pos_per_sec = pos_count as f64 / elapsed;

                        let b_wins = wdl_counts[0].load(Ordering::Relaxed);
                        let draws = wdl_counts[1].load(Ordering::Relaxed);
                        let w_wins = wdl_counts[2].load(Ordering::Relaxed);
                        let wdl_total = (b_wins + draws + w_wins).max(1) as f64;

                        uci_print!(
                            "Datagen: games={} pos={} ({:.1} g/s, {:.0} pos/s) W/D/L={:.1}%/{:.1}%/{:.1}% elapsed={:.1}s",
                            total_saved,
                            pos_count,
                            games_per_sec,
                            pos_per_sec,
                            (w_wins as f64 * 100.0) / wdl_total,
                            (draws as f64 * 100.0) / wdl_total,
                            (b_wins as f64 * 100.0) / wdl_total,
                            elapsed,
                        );
                    }
                }

                let _ = writer.flush();
            });
        }
    });

    let final_games = saved_games.load(Ordering::Relaxed);
    let final_pos = total_positions.load(Ordering::Relaxed);
    let elapsed = start_time.elapsed().as_secs_f64().max(0.001);

    let b_wins = wdl_counts[0].load(Ordering::Relaxed);
    let draws = wdl_counts[1].load(Ordering::Relaxed);
    let w_wins = wdl_counts[2].load(Ordering::Relaxed);

    let out_display = if cfg.threads > 1 {
        format!(
            "{} .. {}",
            cfg.path_for_thread(0),
            cfg.path_for_thread(cfg.threads - 1)
        )
    } else {
        cfg.out.clone()
    };

    uci_print!(
        "Datagen finished: games={} pos={} ({:.1} g/s, {:.0} pos/s) W={}/D={}/L={} elapsed={:.1}s out={}",
        final_games,
        final_pos,
        final_games as f64 / elapsed,
        final_pos as f64 / elapsed,
        w_wins,
        draws,
        b_wins,
        elapsed,
        out_display,
    );
}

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

fn play_random_opening(engine: &mut Engine, random_plies: u8, rng: &mut Rng) -> bool {
    for _ in 0..random_plies {
        let mut legal_moves = engine.board.gen_moves();
        engine.board.filter_illegal(&mut legal_moves);
        if legal_moves.is_empty() {
            return false;
        }
        let idx = ((rng.rand64() as u128 * legal_moves.len() as u128) >> 64) as usize;
        engine.make_mv(&legal_moves.moves[idx]);
    }

    engine.board.halfmove_clock() < 100
        && !engine.board.is_repetition(engine.game_history.as_slice())
}

pub fn play_game(
    engine: &mut Engine,
    limits: &SearchLimits,
    random_plies: u8,
    max_plies: u32,
    game_seed: u64,
    stop_signal: &AtomicBool,
) -> Option<ViriGame> {
    // plays a single game, returns None if stop signal is declared,
    // random plies returned None, or if random plies made the game
    // swing so much in one direction
    engine.reset();

    let mut rng = Rng::new(game_seed);
    if !play_random_opening(engine, random_plies, &mut rng) {
        return None;
    }

    let mut header = PackedBoard::from_board(&engine.board);
    let mut moves: Vec<(u16, i16)> = Vec::with_capacity(max_plies as usize);

    let mut ply = 0u32;
    let mut resign_count = [0u8; 2];

    let result = loop {
        if stop_signal.load(Ordering::Relaxed) {
            return None;
        }

        if ply >= max_plies || engine.board.is_draw(engine.game_history.as_slice()) {
            break GameResult::Draw;
        }

        let stm = engine.board.side_to_move();
        let worker_abort = std::sync::Arc::clone(&engine.shared.abort);
        let res = engine.search_ids(limits, |_| {
            if stop_signal.load(Ordering::Relaxed) {
                worker_abort.store(true, Ordering::Relaxed);
            }
        });

        if stop_signal.load(Ordering::Relaxed) {
            return None;
        }

        if res.best_move == Move::NULL {
            break if engine.board.in_check() {
                GameResult::win_for(stm.opponent())
            } else {
                GameResult::Draw
            };
        }

        if ply == 0 && res.score.abs() > 600 {
            return None;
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

    if moves.is_empty() {
        return None;
    }

    header.wdl = result as u8;
    Some(ViriGame { header, moves })
}
