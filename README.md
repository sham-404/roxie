# ♜ Roxie

<p align="center">
A modern UCI chess engine written from scratch in <b>Rust</b>.
</p>

| Version | CCRL | CEDR |
| :--- | :---: | :---: |
| **0.6.3** | ~2680 | — |
| **0.6.4** | 2896 | 3132 |
| **0.7.0** | TBD | 3141 |

---

## About

**Roxie** is a hobby chess engine written entirely from scratch in **Rust**, focusing on modern search techniques, efficient evaluation, and clean engineering.

Tho the project began as a way to learn rust and how chess engines work, over time, it evolved into a serious long-term project through continuous experimentation, profiling, tuning, and thousands of self-play and engine-vs-engine games.

Version **0.6.4** reached **2896 Elo on the CCRL rating list**, reflecting a major step forward in Roxie's playing strength.

---

## Highlights

- ♟️ UCI compatible
- ⚡ Written entirely in Rust
- 🧠 Quantized, bucketed NNUE evaluation (`(16 * 768) -> 1024x2 -> 8`)
- 🚀 Magic Bitboard move generation
- 🔍 Modern alpha-beta search with ProbCut, singular extensions, and history-based move ordering
- 📈 Continuously tuned through thousands of self-play and engine matches
- 💻 Optimized builds for Native, AVX2 and AVX-512 processors
- ⚙️ SIMD acceleration for faster evaluation

---

## Performance

Roxie is tested through engine matches and self-play. Version **0.6.4** combines SIMD-accelerated NNUE inference with magic-bitboard move generation and search additions such as ProbCut, singular extensions, and Late Move Pruning.

---

## Features

### ♟️ Search

Roxie uses a modern alpha-beta search framework designed to search deeper while minimizing unnecessary work.

- Principal Variation Search (PVS)
- Iterative Deepening
- Aspiration Windows
- Quiescence Search
- Transposition Tables
- Advanced pruning and reduction techniques
- Efficient move ordering heuristics

### 🧠 Evaluation

- Quantized **16-bucket mirrored 768** NNUE with 8 output buckets (`(16 * 768) -> 1024x2 -> 8`)
- Incremental accumulators and AVX2 / NEON SIMD inference

### ⚡ Move Generation

- Magic Bitboards
- Optimized make/unmake move implementation
- Zobrist hashing for transposition and repetition detection

### 🚀 Performance

- Native CPU optimizations
- AVX2 and AVX-512 optimized builds

---

## Building

### Requirements

- Rust (stable toolchain)
- Cargo
- GNU Make
- `curl` (and `sha256sum` / `shasum` / `certutil`) for automatic NNUE fetching

Clone the repository:

```bash
git clone [https://github.com/sham-404/roxie.git](https://github.com/sham-404/roxie.git)
cd roxie
```

### NNUE Weights

`*.nnue` files are excluded from Git. `build.rs` automatically downloads `blaze.nnue` and verifies its SHA-256 checksum during the build:

- **Default / `cargo run` / `make release`:** Downloads and embeds `blaze.nnue` (`embed-nnue`).
- **Other `make` targets:** Builds with `--no-default-features` and loads `blaze.nnue` at runtime.

### Make Targets

```bash
make              # Auto-detect host CPU and build
make native       # Optimized for your current CPU
make avx2         # Optimized for AVX2 + BMI2 + POPCNT processors
make avx512       # Optimized for AVX-512 capable processors
make neon         # Optimized for ARM NEON
make pgo          # Profile-Guided Optimization build
make spsa         # Build with SPSA UCI options enabled
make release      # Build Linux & Windows release binaries with embedded NNUE
make win-all      # Cross-compile all Windows .exe targets
```

Run `make help` for the full list of targets. To remove build artifacts:

```bash
make clean
```

---

## Usage

After building, the engine executable will be available in the project directory (the filename depends on the selected build target).

```text
./roxie*
```

### Running from the Terminal

Roxie implements the **Universal Chess Interface (UCI)** protocol.

```bash
./roxie*
```

Example session:

```text
uci
isready
ucinewgame
position startpos
go depth 12
```

Or search a custom position:

```text
position startpos moves e2e4 e7e5 g1f3
go movetime 5000
```

### Using a Chess GUI

Roxie works with any UCI-compatible GUI, including:

- Arena
- Cute Chess
- Banksia GUI
- Nibbler

Simply add the compiled executable as a new UCI engine.

### Engine Matches

Roxie can also be used with tournament managers such as **cutechess-cli** for engine matches and automated self-play testing.

---

## Acknowledgements

Roxie was developed independently from scratch, but several resources and projects encouraged and inspired me throughout its development.

Special thanks to:

- **[Sebastian Lague](https://www.youtube.com/@SebastianLague)** for the *Coding Adventure: Chess* series, which inspired me to begin writing my own chess engine.
- The **[Chess Programming Wiki](https://www.chessprogramming.org/)** for providing an excellent introduction to many chess programming concepts and serving as a handy reference during development.
- **[Lambergar](https://github.com/jabolcni/Lambergar)**, whose impressive playing strength and steady progress motivated me to keep pushing Roxie further whenever I felt like stopping.
- The many authors of open-source chess engines whose work and discussions continue to advance the chess programming community.

---

## Development

Roxie is actively developed, with every significant improvement documented through version history, testing, and benchmarking.

For additional information, see:

- **CHANGELOG.md** for the complete development history.
- **docs/nnue.md** for details about Roxie's NNUE architecture and implementation.

---

## License

This project is licensed under the **MIT License**.

See the [LICENSE](LICENSE) file for details.
