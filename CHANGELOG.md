## Unreleased

## 0.2.6-alpha.9 - 2026-12-18 (alpha)

Release v0.2.6-alpha.9

## 0.2.6-alpha.8 - 2026-12-18 (alpha)

Release v0.2.6-alpha.8

## 0.2.6-alpha.7 - 2026-12-18 (alpha)

Release v0.2.6-alpha.7

## 0.2.6-alpha.6 - 2026-12-18 (alpha)

Release v0.2.6-alpha.6

## 0.2.6-alpha.5 - 2026-12-18 (alpha)

Release v0.2.6-alpha.5

## 0.2.6-alpha.4 - 2026-12-18 (alpha)

Release v0.2.6-alpha.4

## 0.2.6-alpha.3 - 2026-12-18 (alpha)

Release v0.2.6-alpha.3

## 0.2.6-alpha.2 - 2026-12-18 (alpha)

Release v0.2.6-alpha.2

## 0.2.6-alpha.2 - 2026-12-18 (alpha)

Release v

## 0.2.6-alpha.1 - 2026-12-18 (alpha)

Release v0.2.6-alpha.1

## 0.2.5-alpha.3 - 2026-12-18 (alpha)

Release v0.2.5-alpha.3

## 0.2.5-alpha.2 - 2026-12-18 (alpha)

Release v0.2.5-alpha.2

## 0.2.5-alpha.1 - 2026-12-18 (alpha)

Release v0.2.5-alpha.1

## 0.2.4-alpha.6 - 2026-12-18 (alpha)

Release v0.2.4-alpha.6

## 0.2.4-alpha.5 - 2026-12-18 (alpha)

Release v0.2.4-alpha.5

## 0.2.4-alpha.4 - 2026-12-17 (alpha)

Release v0.2.4-alpha.4

## 0.2.4-alpha.3 - 2026-12-17 (alpha)

Release v0.2.4-alpha.3

## 0.2.4-alpha.3 - 2026-12-17 (alpha)

Release v0.2.4-alpha.3

## 0.2.4-alpha.2 - 2026-12-09 (alpha)

Release v0.2.4-alpha.2

## 0.2.4-alpha.1 - 2026-12-09 (alpha)

Release v0.2.4-alpha.1

## 0.2.3-alpha.3 - 2026-12-04 (alpha)

Release v0.2.3-alpha.3

## 0.2.3-alpha.2 - 2026-12-04 (alpha)

Release v0.2.3-alpha.2

## 0.2.3-alpha.1 - 2026-12-03 (alpha)

Release v0.2.3-alpha.1

## 0.2.2-alpha.1 - 2026-12-02 (alpha)

Release v0.2.2-alpha.1

## 0.2.2-beta.1 - 2026-12-02 (beta)

Release v0.2.2-beta.1

### Threading
- Interpreter: `spawn`/`await` now return worker values correctly, propagate worker errors/panics instead of swallowing them, and surface thread-creation failures as LPPO I/O errors.
- Interpreter: `random()` uses a thread-local generator (no global lock), so concurrent calls never contend or corrupt shared state.
- Native: `spawn` now uses real OS pthreads (previously blocks ran inline / were effectively sequential). `await` joins the thread and returns its value; resources are released on join.
- Native: `lppo_rt_random` uses a thread-local seed (no global lock).
- Added threading parity tests (single/multiple/repeated spawn, value return, concurrent random, worker errors, fire-and-forget, many concurrent tasks) verified identically in interpreter and native builds.
- Added reproducible threading benchmark (`benches/threading_bench.sh`) measuring median time, tasks/sec, speedup and scaling efficiency across 1/2/4/8/10/16 workers.
- Added builtins `sigfigs(n: Int64) -> Int64` (counts significant figures; zero → 1, negatives use absolute value) and `round(x: Float64) -> Float64` (rounds to nearest integer; both verified consistent between interpreter and native builds).
- Extended `round` to accept an optional second argument: `round(value, places)` rounds `value` to `places` decimal places (supports negative places for rounding to tens/hundreds). Single-argument `round(value)` remains backward compatible. Verified consistent between interpreter and native builds.
## 0.2.1-alpha.1 - 2026-12-01 (alpha)

Release v0.2.1-alpha.1

## 0.2.0-alpha.2 - 2026-11-30 (alpha)

Release v0.2.0-alpha.2

## 0.2.0-alpha.1 - 2026-11-30 (alpha)

Release v0.2.0-alpha.1

## 0.1.11-alpha.4 - 2026-11-20 (alpha)

Release v0.1.11-alpha.4

