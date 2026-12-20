# Roxie NNUE Architecture (Blaze)

Roxie evaluates chess positions using an efficiently updatable neural network (NNUE) quantized to integer arithmetic for fast CPU inference. Weights are stored in a raw binary file (`blaze.nnue`).

## Network Topology

Roxie uses a **16-bucket mirrored 768** architecture with **8 output buckets** selected by piece count:

`(16 * 768) -> 1024x2 -> 8`

- **Input Layer (12,288):** 16 king buckets * 12 piece types * 64 squares, with horizontal mirroring applied based on king file.
- **Hidden Layer 1 (HL1):** 1,024 neurons per perspective (2,048 concatenated: side to move first, then opponent). Updated incrementally via an accumulator.
- **Output Layer (8 buckets):** Direct linear projection from the activated HL1 state to 1 scalar evaluation, indexed by the active output bucket (`piece_count`).

## Incremental Accumulator

To avoid recomputing the input layer at every search node, Roxie maintains the HL1 accumulator state per ply:

- **Quiet move:** Subtract `from` feature, add `to` feature.
- **Capture:** Subtract `from` and `captured` features, add `to` feature.

Each feature index is computed relative to that side's king bucket and mirror mask:

`Feature Index = (King Bucket * 768) + (Piece Index * 64) + Mirrored Square`

A full accumulator refresh for a side is only triggered when its king moves to a different bucket or crosses the mirroring boundary.

## Quantization & Evaluation

All inference runs in integer arithmetic using SIMD (AVX2 / NEON) with a scalar fallback.

- **Constants:** `QA = 255`, `QB = 64`, `SCALE = 400`
- **Activation:** Squared Clipped ReLU (`SCReLU`) applied to HL1 values during the output dot product (`screlu_dot`).
- **Scoring:** The accumulated integer output is scaled to centipawns:

$$Score = \frac{Output \times SCALE}{QA \times QB}$$

## Binary Format (`blaze.nnue`)

1. **Magic Header:** 8-byte header to validate format and architecture compatibility.
2. **HL1 Weights:** `12288 * 1024` (`i16`)
3. **HL1 Biases:** `1024` (`i16`)
4. **Output Weights:** `2048 * 8` (`i16`)
5. **Output Biases:** `8` (`i16`)

## Build & Asset Management

`*.nnue` files are excluded from Git. `build.rs` handles fetching and verifying `blaze.nnue` via `curl` and SHA-256 checksum on build:

- **Default / `embed-nnue`:** Downloads and verifies `blaze.nnue` if missing or mismatched, then embeds it into the binary.
- **External loading (`--no-default-features`):** Verifies `blaze.nnue` beside the repository root for runtime loading.
