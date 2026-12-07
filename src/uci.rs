use std::{
    io::{self, BufRead},
    iter::Peekable,
    str::SplitWhitespace,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use crate::{
    board::Board,
    r#const::{MAX_PLY, TB_WIN_IN_MAX_PLY},
    datagen::game_play::{DatagenConfig, run_datagen},
    engine::{Engine, SharedState},
    items::Move,
    network::NETWORK,
    param,
    perft::perft_divide,
    search::{SearchInfo, SearchLimits},
    syzygy::tbprobe,
    tt::TranspositionTable,
};

pub const MAX_DEPTH: u16 = MAX_PLY as u16;
pub const MAX_THREADS: u16 = 1024;

#[macro_export]
macro_rules! uci_print {
    ($($arg:tt)*) => {{
        use std::io::{self, Write};
        let mut stdout = io::stdout();
        writeln!(stdout, $($arg)*).unwrap();
        stdout.flush().unwrap();
    }};
}

pub struct UCI {
    engine: Arc<Mutex<Box<Engine>>>,
    helpers: Arc<Mutex<Vec<Engine>>>,
    stop_signal: Arc<AtomicBool>,
    search_handle: Option<JoinHandle<()>>,

    num_threads: u16,
    debug: bool,
    stats: bool,
}

impl UCI {
    pub fn new() -> Self {
        let engine = Arc::new(Mutex::new(Box::new(Engine::new())));
        let stop_signal = engine.lock().unwrap().shared.abort.clone();
        Self {
            engine,
            helpers: Arc::new(Mutex::new(Vec::new())),
            stop_signal,
            search_handle: None,
            num_threads: 1,
            debug: false,
            stats: false,
        }
    }

    fn options() {
        uci_print!("option name Hash type spin default 16 min 1 max 1048576");
        uci_print!("option name Clear Hash type button");
        uci_print!("option name Threads type spin default 1 min 1 max 1024");
        uci_print!("option name SyzygyPath type string default <empty>");

        #[cfg(feature = "spsa")]
        for option in crate::params::spin_options() {
            uci_print!(
                "option name {} type spin default {} min {} max {}",
                option.name(),
                option.default(),
                option.min(),
                option.max()
            );
        }
    }

    pub fn uci_loop(&mut self) {
        self.engine.lock().unwrap().info();

        let stdin = io::stdin();

        for line in stdin.lock().lines() {
            let line = line.unwrap();
            let mut words = line.split_whitespace();

            if let Some(cmd) = words.next() {
                match cmd {
                    "uci" => {
                        uci_print!("id name Roxie {}", env!("CARGO_PKG_VERSION"));
                        uci_print!("id author Sham Sujith");
                        uci_print!();

                        UCI::options();

                        uci_print!("uciok");
                    }

                    "debug" => {
                        let cmd = words.next();
                        if cmd == Some("on") {
                            uci_print!("Executing in debug mode");
                            self.debug = true;
                        } else if cmd == Some("off") {
                            uci_print!("Executing in normal mode");
                            self.debug = false;
                        }
                    }

                    "d" => {
                        let engine = self.engine.lock().unwrap();
                        engine.board.print();
                        uci_print!("\nFen: {}", engine.board.to_fen());
                        uci_print!(
                            "Raw evaluation: {} cp",
                            NETWORK.get().unwrap().evaluate(&engine.board).round() as i32
                        );
                    }

                    "datagen" => {
                        self.stop_search();
                        self.handle_datagen(&mut words);
                    }

                    "eval" => {
                        let eval =
                            NETWORK.get().unwrap().evaluate(&self.engine.lock().unwrap().board);
                        uci_print!("Raw Evaluation Score: {} cp", eval);
                    }

                    "stats" => {
                        let cmd = words.next();
                        if cmd == Some("on") {
                            uci_print!("Turning on stats");
                            self.stats = true;
                        } else if cmd == Some("off") {
                            uci_print!("Turning off stats");
                            self.stats = false;
                        }
                    }

                    "isready" => {
                        uci_print!("readyok");
                    }

                    "ucinewgame" => {
                        self.stop_search();
                        self.engine.lock().unwrap().reset();
                        for helper_engine in self.helpers.lock().unwrap().iter_mut() {
                            helper_engine.reset();
                        }
                    }

                    "setoption" => self.handle_setoption(&mut words),

                    "position" => {
                        self.stop_search();
                        self.handle_position(&mut words)
                    }

                    "stop" => self.stop_signal.store(true, Ordering::Relaxed),

                    "go" => {
                        self.stop_search();
                        self.handle_go(&mut words)
                    }

                    "quit" => {
                        self.stop_search();
                        break;
                    }

                    _ => {}
                }
            }
        }
    }

    fn handle_go<'a>(&mut self, commands: &mut SplitWhitespace<'a>) {
        let mut args = commands.peekable();

        if let Some(&"perft") = args.peek() {
            args.next(); // consuming "perft"
            let depth = args.next().and_then(|val| val.parse().ok()).unwrap_or(1);
            let mut engine_guard = self.engine.lock().unwrap();
            perft_divide(&mut engine_guard.board, depth);
            return;
        }

        let go_ctrl = GoControl::parse(&mut args);
        let (stm, game_phase) = {
            let engine_guard = self.engine.lock().unwrap();
            (engine_guard.board.side_to_move(), engine_guard.board.get_game_phase())
        };

        let limits = SearchLimits::from_go(&go_ctrl, stm, game_phase);

        let thread_engine = Arc::clone(&self.engine);
        let thread_helper_engines = Arc::clone(&self.helpers);
        let debug = self.debug;
        let stats = self.stats;
        let num_threads = self.num_threads;

        self.search_handle = Some(thread::spawn(move || {
            // root engine, handles time and actual search (idx = 0)
            let mut base_engine = thread_engine.lock().unwrap();
            let mut helper_engines = thread_helper_engines.lock().unwrap();

            // Helpers are spawned before thread 0 enters search_ids(), which is
            // the only place that normally clears the abort flag. Clear it here
            // so helpers cannot observe a stale `true` from the previous search.
            // Also update the other shared states of the [`Engine`] before starting
            // the search
            base_engine.prepare_for_go();

            let data = thread::scope(|s| {
                let mut helper_handles =
                    Vec::with_capacity((num_threads.min(MAX_THREADS) as usize) - 1);

                // worker threads (idx = 1..num_threads)
                for helper_engine in helper_engines.iter_mut() {
                    helper_engine.inherit_game(&base_engine);

                    helper_handles.push(s.spawn(move || helper_engine.search_ids(&limits, |_| {})))
                }

                // main engine search (idx = 0)
                let main_info = base_engine.search_ids(&limits, |info| {
                    info.print();
                    if debug {
                        info.stats.describe();
                    }
                });

                base_engine.shared.abort.store(true, Ordering::Release);

                let mut all_threads_info =
                    Vec::with_capacity(num_threads.min(MAX_THREADS) as usize);
                all_threads_info.push(main_info);

                for handle in helper_handles {
                    all_threads_info.push(handle.join().unwrap());
                }

                let result_idx = best_thread_result(&all_threads_info);
                let mut best = all_threads_info[result_idx].clone();

                best.tb_hits = all_threads_info.iter().map(|i| i.tb_hits).sum();
                if result_idx != 0 {
                    best.print();
                }

                best
            });

            if stats {
                data.stats.print_stats();
            }

            uci_print!("bestmove {}", data.best_move.to_coord());
        }));
    }

    fn handle_position<'a>(&self, commands: &mut SplitWhitespace<'a>) {
        let mut engine = self.engine.lock().unwrap();
        if let Some(cmd) = commands.next() {
            match cmd {
                "startpos" => {
                    engine.board = Board::start_pos();
                    let start_hash = engine.board.get_hash();
                    engine.game_history.clear();
                    engine.game_history.push(start_hash);

                    if let Some("moves") = commands.next() {
                        for mv_str in commands {
                            if let Some(mv) = Move::from_uci(mv_str, &mut engine.board) {
                                engine.board.make_move(&mv);
                                let hash = engine.board.get_hash();
                                engine.game_history.push(hash);
                            } else {
                                uci_print!("info string ignoring illegal move: {}", mv_str);
                                return;
                            }
                        }
                    }
                }

                "fen" => {
                    let mut fen_parts = Vec::new();
                    let mut has_moves = false;

                    // Collecting parts till it ends, or if we have "moves" command
                    for part in commands.by_ref() {
                        if part == "moves" {
                            has_moves = true;
                            break;
                        }
                        fen_parts.push(part);
                    }

                    let fen = fen_parts.join(" ");
                    engine.setup_pos(&fen);

                    // if we broke out of the loop because we hit "moves",
                    // the remaining items in `commands` are the actual moves.
                    if has_moves {
                        for mv_str in commands {
                            if let Some(mv) = Move::from_uci(mv_str, &mut engine.board) {
                                engine.board.make_move(&mv);
                                let hash = engine.board.get_hash();
                                engine.game_history.push(hash);
                            } else {
                                uci_print!("info string ignoring illegal move: {}", mv_str);
                                return;
                            }
                        }
                    }
                }

                _ => {}
            }
        }
    }

    fn handle_setoption<'a>(&mut self, commands: &mut SplitWhitespace<'a>) {
        // Stopping the search if it is running
        self.stop_search();

        // checking whether the next arg is "name"
        if commands.next() != Some("name") {
            uci_print!("Incomplete setoption parameters");
            return;
        }

        // NOTE: Do not return inside this `match` if you changed or modified the
        // engine.shared struct (so that after the match statement, the helpers
        // can update their local shared state in multithreaded search)
        match commands.next() {
            //// Option: Hash
            Some(cmd) if cmd.eq_ignore_ascii_case("hash") => {
                // checking whether the next arg is "value"
                if commands.next() != Some("value") {
                    uci_print!("Incomplete setoption parameters");
                    return;
                }

                let val = match commands.next().and_then(|v| v.parse::<usize>().ok()) {
                    Some(val) => val,
                    None => {
                        uci_print!("Invalid option");
                        return;
                    }
                }
                .clamp(1, 1_048_576);

                let mut engine = self.engine.lock().unwrap();
                engine.shared = SharedState {
                    tt: Arc::new(TranspositionTable::new(val)),
                    abort: Arc::clone(&engine.shared.abort),
                    nodes: Arc::clone(&engine.shared.nodes),
                    searched_depths: Arc::clone(&engine.shared.searched_depths),
                };

                engine.shared.tt.info();
            }

            //// Option: Threads
            Some(cmd) if cmd.eq_ignore_ascii_case("threads") => {
                // checking whether the next arg is "value"
                if commands.next() != Some("value") {
                    uci_print!("Incomplete setoption parameters");
                    return;
                }

                self.num_threads = match commands.next().and_then(|v| v.parse::<u16>().ok()) {
                    Some(val) => val,
                    None => {
                        uci_print!("Invalid option");
                        return;
                    }
                }
                .clamp(1, 1024);
            }

            //// Option: SyzygyPath
            Some(cmd) if cmd.eq_ignore_ascii_case("syzygypath") => {
                // checking whether the next arg is "value"
                if commands.next() != Some("value") {
                    tbprobe::init_tb("<empty>");
                    uci_print!("info string Syzygy paths cleared");
                    return;
                }

                // File paths can contain spaces, so we must collect the rest of the iterator
                let path = commands.collect::<Vec<&str>>().join(" ");

                if path.is_empty() {
                    tbprobe::init_tb("<empty>");
                    uci_print!("info string Syzygy paths cleared");
                } else {
                    tbprobe::init_tb(&path);
                    uci_print!("info string Syzygy paths updated to: {}", path);
                }

                return;
            }

            //// Option: Clear Hash
            Some(cmd) if cmd.eq_ignore_ascii_case("clear") => match commands.next() {
                Some(cmd) if cmd.eq_ignore_ascii_case("hash") => {
                    let engine = self.engine.lock().unwrap();
                    engine.shared.tt.clear();
                }

                Some(_) | None => {
                    uci_print!("Invalid option type");
                    return;
                }
            },

            Some(cmd) => {
                #[cfg(feature = "spsa")]
                if self.handle_spsa_option(cmd, commands) {
                    return;
                }

                #[cfg(not(feature = "spsa"))]
                let _ = cmd;

                uci_print!("Invalid option");
                return;
            }

            None => {
                uci_print!("No options specified");
                return;
            }
        }

        // Updating the helpers so that any changes in the shared states reflect directly here
        let engine = self.engine.lock().unwrap();
        *self.helpers.lock().unwrap() = (1..self.num_threads).map(|id| engine.child(id)).collect();
    }

    /// Returns true if there is a valid option name available
    /// from the vec of SpinOption returned from
    /// spin_options()
    #[cfg(feature = "spsa")]
    fn handle_spsa_option<'a>(&self, name: &str, commands: &mut SplitWhitespace<'a>) -> bool {
        let Some(option) = crate::params::spin_options()
            .into_iter()
            .find(|option| option.name().eq_ignore_ascii_case(name))
        else {
            return false;
        };

        if commands.next() != Some("value") {
            uci_print!("Incomplete setoption parameters");
            return true;
        }

        match commands.next().and_then(|val| val.parse::<i64>().ok()) {
            Some(value) => option.set(value),
            None => uci_print!("Invalid option"),
        }

        true
    }

    fn handle_datagen(&mut self, commands: &mut SplitWhitespace) {
        match commands.clone().next() {
            Some("verify") => {
                commands.next(); // consume the subcommand

                let Some(path) = commands.next() else {
                    uci_print!("Usage: datagen verify <path/to/file.vf>");
                    return;
                };
                let path = path.to_owned();

                self.search_handle = Some(thread::spawn(move || {
                    crate::datagen::verify::run_verification(&path);
                }));
                return;
            }
            Some("help" | "info") => {
                DatagenConfig::help();
                return;
            }
            _ => {}
        }

        let cfg = DatagenConfig::parse(commands, self.num_threads);

        self.stop_signal.store(false, Ordering::Relaxed);
        let stop_signal = Arc::clone(&self.stop_signal);

        {
            let games = match cfg.games {
                Some(game) => format!("games={} ", game),
                None => String::new(),
            };

            let time = match cfg.time {
                Some(sec) => format!("time={}s ", sec.as_secs()),
                None => String::new(),
            };

            let out_display = if cfg.threads > 1 {
                format!("{} .. {}", cfg.path_for_thread(0), cfg.path_for_thread(cfg.threads - 1))
            } else {
                cfg.out.clone()
            };

            uci_print!(
                "Starting datagen: nodes={} {}{}threads={} hash={}MB random_plies={} seed={} out={}",
                cfg.nodes,
                games,
                time,
                cfg.threads,
                cfg.hash,
                cfg.random_plies,
                cfg.seed,
                out_display,
            );
        }

        self.search_handle = Some(thread::spawn(move || {
            run_datagen(cfg, stop_signal);
        }));
    }

    fn stop_search(&mut self) {
        if let Some(handle) = self.search_handle.take() {
            self.stop_signal.store(true, Ordering::Relaxed);
            let _ = handle.join();
        }
    }
}

fn best_thread_result(infos: &[SearchInfo]) -> usize {
    if infos.len() <= 1 {
        return 0;
    }

    let done = |i: &SearchInfo| i.depth > 0;
    let is_win = |s: i16| s >= TB_WIN_IN_MAX_PLY;
    let is_loss = |s: i16| s <= -TB_WIN_IN_MAX_PLY;

    // Proven win (forced mate or Syzygy TB win) picks the highest score
    // ordered as shortest mate > root DTZ win > shallowest WDL win.
    // Ties are handled by chosing the lowest index
    let mut best_win: Option<(usize, i16)> = None;
    for (idx, info) in infos.iter().enumerate() {
        if done(info) && is_win(info.score) && best_win.is_none_or(|(_, score)| info.score > score)
        {
            best_win = Some((idx, info.score));
        }
    }

    if let Some((idx, _)) = best_win {
        return idx;
    }

    // Computing voting floor.
    // floor ignores the proven loss (mated scores and TB losses)
    // If all scores are loss, it picks the lowest score among them
    let Some(floor) = infos
        .iter()
        .filter(|i| done(i) && !is_loss(i.score))
        .map(|i| i.score)
        .min()
        .or_else(|| infos.iter().filter(|i| done(i)).map(|i| i.score).min())
    else {
        return 0;
    };
    let floor = floor as i64;

    // weight of the score is clamped with the floor, while a THREAD_VOTING_OFFSET is added
    // in the calc so that the actual floor score doesn't get ignored (zeroed out)
    let weight = |i: &SearchInfo| {
        ((i.score as i64).max(floor) - floor + param!(THREAD_VOTING_OFFSET) as i64) * i.depth as i64
    };

    let vote =
        |m| -> i64 { infos.iter().filter(|i| done(i) && i.best_move == m).map(weight).sum() };

    // Choosing the best idx by considering cumulative move vote (O(N) pass per move),
    // depth of the search, has ponder moves in pv, and then individual thread weight
    // with the above calc. Ties choose the lowest index
    let mut best_idx = 0;
    let mut best_key: Option<(i64, u16, bool, i64)> = None;
    for (idx, info) in infos.iter().enumerate() {
        if !done(info) {
            continue;
        }

        let key = (vote(info.best_move), info.depth, info.pv.len() >= 2, weight(info));

        if best_key.is_none_or(|k| key > k) {
            best_key = Some(key);
            best_idx = idx;
        }
    }

    best_idx
}

impl Default for UCI {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default, Debug)]
pub struct GoControl {
    pub wtime: Option<u64>,
    pub btime: Option<u64>,
    pub winc: Option<u64>,
    pub binc: Option<u64>,
    pub movestogo: Option<u64>,
    pub depth: Option<u16>,
    pub movetime: Option<u64>,
    pub nodes: Option<u64>,
    pub mate: Option<u64>,
    pub infinite: bool,
}

impl GoControl {
    fn parse(commands: &mut Peekable<&mut SplitWhitespace>) -> Self {
        let mut ctrl = Self::default();
        while let Some(arg) = commands.next() {
            match arg {
                "wtime" => ctrl.wtime = commands.next().and_then(|s| s.parse().ok()),
                "btime" => ctrl.btime = commands.next().and_then(|s| s.parse().ok()),
                "winc" => ctrl.winc = commands.next().and_then(|s| s.parse().ok()),
                "binc" => ctrl.binc = commands.next().and_then(|s| s.parse().ok()),
                "movestogo" => ctrl.movestogo = commands.next().and_then(|s| s.parse().ok()),
                "depth" => ctrl.depth = commands.next().and_then(|s| s.parse().ok()),
                "nodes" => ctrl.nodes = commands.next().and_then(|s| s.parse().ok()),
                "mate" => ctrl.mate = commands.next().and_then(|s| s.parse().ok()),
                "movetime" => ctrl.movetime = commands.next().and_then(|s| s.parse().ok()),
                "infinite" => ctrl.infinite = true,
                _ => {}
            }
        }
        ctrl
    }
}
