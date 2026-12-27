# Performance & Benchmarking

`bin-serialize` is designed so you can pick the right wire layout and execution
strategy for your workload without sacrificing safety or readability.

## Running the Benchmark Suite

Benchmarks use [`divan`](https://docs.rs/divan) with allocation profiling enabled:

```sh
cargo bench --all-features
```

You can run a single benchmark target or filter by benchmark name:

```sh
cargo bench --bench serialization --all-features -- encode
cargo bench --bench zero_copy --all-features
cargo bench --bench parallel_and_macro --all-features
```

To measure the impact of `simd-utf8` or `parallel`, compare default features against
targeted feature flags:

```sh
cargo bench --bench serialization -- strings
cargo bench --bench serialization --features simd-utf8 -- strings
```

### Benchmark Targets in `benches/`

- **`serialization`** — core encode/decode throughput and wire-size comparisons
  against `bitcode`, `bincode` (fixed, varint, and serde), `postcard`, and `rkyv`
  across fixed messages, bit-packed bool arrays, small counters, sparse option
  records, and short/long ASCII/UTF-8 strings.
- **`zero_copy`** — selective field/column reads, random collection indexing
  (`deserialize_vec_element`), map lookups, and borrowed decoding compared against
  `rkyv` and `postcard`.
- **`scaling`** — working-set scaling across cache tiers, bulk primitive throughput
  compared against `zerocopy`, reallocation behavior above `MAX_PREALLOC_BYTES`
  (1 MiB), and single small-packet latency.
- **`adversarial`** — wire-format trade-offs, internal heuristics, and cliff
  boundaries (bit-packed `Vec<bool>`, small enums, multi-variant event streams,
  sparse `Option<u64>`, signed deltas, high-entropy `u64`s, and columnar tuples).
- **`parallel_and_macro`** — `#[bin_serialize(par)]` (both ideal heavy-bundle and
  adversarial pre-scan-heavy / small-element cases), `spawn_deserialize_range`,
  `BinReflect`, `from_bytes_prefix`, and realistic composite macro-datasets (3D mesh,
  HTTP access logs, game world snapshot, recursive AST).

## Profiling Walkthrough

`Cargo.toml` configures `[profile.release]` with `debug = true`, `lto = "fat"`, and
`codegen-units = 1`, so release binaries carry full DWARF symbols for profiling.

### Using `examples/profile.rs`

`examples/profile.rs` provides tight, reproducible loops for CPU and cache profiling.
Pass any of the following workload names as the first CLI argument:

| Workload | What it exercises |
| --- | --- |
| `encode` *(default)* / `decode` | `Vec<FixedMessage>` (256 fixed structs) |
| `partial` | `FixedMessage::deserialize_value` single-field partial deserialization |
| `bool-encode` / `bool-decode` | `Vec<BoolFlags>` (`[bool; 16]` bit-packing, 4,096 rows) |
| `small-encode` / `small-decode` | `Vec<SmallCounters>` (4,096 fixed structs) |
| `sparse-encode` / `sparse-decode` | `Vec<SparseRecord>` (columnar structs with sparse `Option`s) |
| `strings-encode` / `strings-decode` | `Vec<RepeatedStrings>` (columnar `String` batches) |

On Linux with `perf` and `hotspot`, `Makefile` provides two ready-made targets for the
default workload:

```sh
make perf
make perf-cache
```

To profile a specific workload (for example `sparse-decode`), build with frame
pointers and pass the workload argument directly:

```sh
RUSTFLAGS='-C force-frame-pointers=y' cargo build --example profile --release
perf record --call-graph dwarf -g target/release/examples/profile sparse-decode
hotspot perf.data
```

### Quick Per-Field Timing with `#[bin_serialize(debug_print)]`

For coarse per-field decode timings during development without launching a profiler,
temporarily add `#[bin_serialize(debug_print)]` to a struct or enum. Each active
field will log its decode duration to `stderr`:

```text
[bin_serialize] Packet::id deserialized in 120ns
[bin_serialize] Packet::label deserialized in 840ns
```

Remove the attribute before shipping—printing to `stderr` adds synchronization and I/O
overhead on every decode.

## Eliminating Allocations on Hot Paths

Two low-effort API choices often matter more than layout tweaks on tight loops:

- **Reuse output buffers with `serialize_into`:** Instead of allocating a fresh
  `Vec<u8>` per message with `to_bytes`, keep one buffer and call
  `value.serialize_into(&mut buf)` (which clears and reuses its capacity).
- **Use `encode_region` / `decode_region` for `#[bin_serialize(fixed)]` packets:**
  Encode directly into a stack array `[u8; N]` or preallocated ring-buffer slot with
  zero heap allocations.

```rust
use bin_serialize::{BinSerialize, FixedWidth, WireWidth};

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct FrameHeader {
	seq: u64,
	len: u32,
	flags: [bool; 8],
}

const HEADER_BYTES: usize = FrameHeader::WIRE_WIDTH.as_fixed().unwrap();
assert_eq!(HEADER_BYTES, 13);

let header = FrameHeader {
	seq: 1,
	len: 512,
	flags: [true, false, false, false, false, false, false, false],
};

// Zero-allocation encode/decode on the stack:
let mut slot = [0u8; HEADER_BYTES];
header.encode_region(&mut slot).unwrap();
assert_eq!(FrameHeader::decode_region(&slot), Ok(header));

// Reusing a Vec<u8> across variable-width messages:
let mut reusable = Vec::with_capacity(64);
for i in 0..4u32 {
	format!("msg-{i}").serialize_into(&mut reusable);
	assert!(!reusable.is_empty());
}
```

## Choosing the Right Layout

| Choice | Best suited for | Watch out for |
| --- | --- | --- |
| **Default struct (partitioned + columnar)** | Mixed fixed + variable fields; `Vec<T>` analytics and `deserialize_column_<field>` partial deserialization; sparse `Option<T>`, `bool`, and `String` columns. | `Vec<T>` scatters/gathers fields across columns; for tiny 1–2 element vectors of all-fixed structs, row-major is slightly simpler. |
| **`#[bin_serialize(fixed)]`** | All-fixed-width structs needing declaration-order wire stability, row-major `Vec<T>` locality, `FixedWidth` composability, zero-alloc `encode_region`/`decode_region`, and constant-offset scalar accessors. | No `deserialize_column_<field>` accessors; every active field must be `FixedWidth`. |
| **`#[bin_serialize(par)]` + `parallel`** | Single large messages with 2+ independent heavy fields whose boundaries `skip` cheaply (`Vec<Fixed>`, `Vec<String>`), or columnar `Vec<Row>` batches with `>= 512` rows and `>= 128 KiB` wire size. | Pre-scanning heavy `HashMap` fields happens sequentially before workers spawn; parallel column decode can temporarily charge more memory budget than sequential decode; avoid on tiny structs stored in non-columnar containers. |
| **`spawn_deserialize_range` + `parallel`** | Decoding many independent framed byte ranges from one shared `Arc<[u8]>` concurrently without oversubscribing Rayon. | Requires caller-supplied byte offsets (`Range<usize>`). |
| **`simd-utf8`** | Payloads with strings `>= 32` bytes or large columnar `Vec<String>` buffers (all strings in a column are validated in a single contiguous pass). | No benefit for isolated short strings (`< 32` bytes); pulls in the `simdutf8` crate. |
