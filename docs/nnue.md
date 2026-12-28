# Roxie NNUE Architecture (Blaze)

Roxie evaluates chess positions using an efficiently updatable neural network (NNUE) quantized to integer arithmetic for fast CPU inference. Weights are stored in a raw binary file (`blaze.nnue`).

## Network Topology

Roxie uses a **16-bucket mirrored 768** architecture with **8 output buckets** selected by piece count:

`(16 * 768) -> 1024x2 -> 8`

- **Input Layer (12,288):** 16 king buckets * 12 piece types * 64 squares, with horizontal mirroring applied based on king file.
- **Hidden Layer 1 (HL1):** 1,024 neurons per perspective (2,048 concatenated: side to move first, then opponent). Updated incrementally via a deferred accumulator.
- **Output Layer (8 buckets):** Direct linear projection from the activated HL1 state to 1 scalar evaluation, indexed by `min(saturating_sub(piece_count, 2) / 4, 7)`.

Each feature index is computed relative to that side's king bucket and mirror mask:

`Feature Index = (King Bucket * 768) + (Piece Index * 64) + Mirrored Square`

## Deferred (Lazy) Accumulator Evaluation

To avoid computing accumulator updates for nodes pruned before static evaluation (e.g., beta cutoffs or TT hits), Roxie defers updates until evaluation is actually requested. Each search thread owns an `Accumulators` instance containing:

- **`table` (`[[[i16; HL1]; 2]; MAX_PLY]`):** Per-ply HL1 accumulator buffers for White and Black.
- **`computed` (`[[bool; 2]; MAX_PLY]`):** Tracks whether each perspective is valid at a given ply.
- **`dirty` (`[DirtyPiece; MAX_PLY]`):** Pending feature diffs (`subs`, `adds`, counts, and per-color `refresh` flags).
- **`finny_table` (`FinnyTable`):** Cached accumulators for fast bucket/mirror refreshes.

### Recording Moves

During search, `update_nnue` and `update_nnue_null_move` only store a `DirtyPiece` at `ply + 1` and mark `computed[ply + 1] = [false, false]`—no weight reads occur:

- **Null move (`0, 0`):** Empty `DirtyPiece` (copies ancestor on materialize).
- **Quiet move / promotion (`1, 1`):** Subtract moved piece at `from` (or pawn if promoting), add resulting piece at `to`.
- **Capture / en passant (`2, 1`):** Same as above, plus subtract the captured piece (at `to - 8` / `to + 8` for en passant).
- **King bucket or mirror change:** Sets `refresh[side] = true` for the moving side while still populating `subs`/`adds` so the opponent's perspective can update incrementally.
- **Castling:** Sets `refresh = [true, true]` and skips `subs`/`adds` so both perspectives refresh via the Finny Table.

`reset_root` refreshes both perspectives at ply `0` via the Finny Table and marks `computed[0] = [true, true]`.

### Materializing Updates

When `ensure_updated(ply, nn, board)` is called before evaluation, each uncomputed perspective is updated independently by walking backward from `ply` until hitting either a computed ancestor or a forced refresh (`dirty[base].refresh[color] || base == 0`):

- **Forced refresh:** Refreshes directly into `table[ply][color]` using the Finny Table and marks `computed[ply][color] = true`, skipping intermediate dirty plies.
- **Incremental replay:** Because no refresh occurred in `(base + 1)..=ply`, the king bucket and mirror mask are constant across the range. `apply_delta` (dispatched over const-generic `(SUBS, ADDS)` counts using wrapping 16-bit arithmetic) replays `(base + 1)..=ply` sequentially and marks every intermediate ply valid so sibling branches can reuse them.

## Finny Tables

Full accumulator refreshes use a per-thread `FinnyTable` rather than rebuilding from `b1` across all pieces on the board.

- **Layout:** `64` entries (`2 colors * 2 mirror states * 16 king buckets`), indexed by `(color * 2 + mirror) * 16 + bucket`.
- **Entry (`FinnyEntry`, 64-byte aligned):** Stores the cached accumulator (`acc: [i16; HL1]`), the piece placement snapshot (`bitboards: [u64; 12]`) that produced it, and an `initialized` flag. Entries initialize lazily from `b1` with empty bitboards on first use.
- **Bitboard Diffing:** On refresh, each of the 12 current bitboards is diffed against `entry.bitboards` (`cur & !prev` to add, `prev & !cur` to remove), collecting feature indices into stack buffers (`BUF_CAP = 32`).
- **Batched Update:** `Network::apply_batch_update` applies all added and removed feature rows in a single pass—updating `entry.acc` in place and writing the final result into the target ply's accumulator simultaneously. If no bits differ, it copies `entry.acc` directly.

## Quantization & Evaluation

All accumulator updates (`apply_delta`, `apply_batch_update`, `apply_single_update`) and inference (`screlu_dot`) run in integer arithmetic using SIMD (**AVX2** / **NEON**) with a scalar fallback. `apply_batch_update` unrolls across 8 SIMD registers per loop iteration (`128` `i16`s on AVX2, `64` `i16`s on NEON) to cut weight-sweep overhead during refreshes.

- **Constants:** `QA = 255`, `QB = 64`, `QAB = QA * QB`, `SCALE = 400`
- **Activation:** Squared Clipped ReLU (`SCReLU`) clamped to `[0, QA]`, computed during the output dot product (`screlu_dot`).
- **Scoring:** The accumulated `i64` dot product is dequantized with the active output bucket bias and scaled to centipawns:

$$Score = \frac{\left(\frac{Dot}{QA} + b_2\right) \times SCALE}{QA \times QB}$$

## Binary Format (`blaze.nnue`)

1. **Magic Header:** 8-byte header (`BLAZE_V$`) to validate format and architecture compatibility.
2. **HL1 Weights:** `12288 * 1024` (`i16`)
3. **HL1 Biases:** `1024` (`i16`)
4. **Output Weights:** `2048 * 8` (`i16`)
5. **Output Biases:** `8` (`i16`)

## Build & Asset Management

`*.nnue` files are excluded from Git. `build.rs` handles fetching and verifying `blaze.nnue` via `curl` and SHA-256 checksum on build:

- **Default / `embed-nnue`:** Downloads and verifies `blaze.nnue` if missing or mismatched, then embeds it into the binary.
- **External loading (`--no-default-features`):** Verifies `blaze.nnue` beside the repository root for runtime loading.
