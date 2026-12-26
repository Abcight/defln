# Performance & Benchmarking

> **TODO:** Expand this chapter with profiling walkthroughs and layout guidance.

## Running the Benchmark Suite

```sh
cargo bench --all-features
```

Benchmark targets in `benches/`:

- `serialization` — general encode/decode throughput comparisons.
- `zero_copy` — direct field and column projection comparisons.
- `scaling` — throughput across payload sizes.
- `adversarial` — malformed and DoS-oriented input behavior.
- `parallel_and_macro` — Rayon parallel decoding and derive overhead.

## Profiling

On Linux with `perf` and `hotspot`, use the targets in `Makefile`:

```sh
make perf
make perf-cache
```

## Choosing the Right Layout

Guidelines for choosing between default columnar structs,
`#[bin_serialize(fixed)]`, `#[bin_serialize(par)]`, and `simd-utf8`.
