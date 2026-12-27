# Parallel & Asynchronous Decoding

`bin-serialize` supports opt-in Rayon parallelism for heavy messages and large
columnar batches, as well as background decoding of byte ranges onto a Rayon thread
pool.

## Enabling `parallel` and `simd-utf8`

Both performance features are opt-in in `Cargo.toml`:

```toml
[dependencies]
bin-serialize = { path = "../bin-serialize", features = ["parallel", "simd-utf8"] }
```

Here is what changes when each feature is enabled:

- **`parallel` (off by default):**
  - `#[bin_serialize(par)]`, `from_bytes_par`, and `from_bytes_par_with` always
    compile even when `parallel` is disabled: without the feature, they execute
    sequentially with zero Rayon dependency.
  - Enabling `parallel` pulls in `rayon` and activates:
    1. Parallel field decoding for `#[bin_serialize(par)]` structs (with at least 2
       active fields).
    2. Parallel row-chunk decoding for `Vec<T>` when `T` is a `#[bin_serialize(par)]`
       struct (with at least 2 active fields) or `String` (as well as columnar
       `Option`, `Result`, `Vec`, and single-field struct wrappers containing
       `String`).
    3. Background range decoding APIs: `spawn_deserialize_range`,
       `spawn_deserialize_range_with`, and `BinDeserializePromise`.
  - Default `from_bytes` / `from_bytes_with` calls remain sequential even when
    `parallel` is enabled; you opt in per call site with `from_bytes_par` /
    `from_bytes_par_with` (or `spawn_deserialize_range`).
- **`simd-utf8` (off by default):**
  - Transparently switches UTF-8 validation for slices of `>= 32` bytes (both scalar
    strings and contiguous `Vec<String>` columns) to `simdutf8::basic::from_utf8`
    instead of `std::str::from_utf8`.
  - No API or wire-format behavior changes. Note that while `bin-serialize` and
    `bin-serialize-derive` themselves use `#![forbid(unsafe_code)]`, `simdutf8` uses
    SIMD intrinsics internally.

## Parallel Struct & Column Decoding (`#[bin_serialize(par)]`)

Annotate a struct with `#[bin_serialize(par)]` and decode with `from_bytes_par` (or
`from_bytes_par_with`) to enable parallel decoding. All active field types on a
`#[bin_serialize(par)]` struct (with 2+ active fields) must be `Send`; the derive
adds `Send` bounds automatically for generic parameters.

### How Parallel Field Decoding Works

When decoding a single `#[bin_serialize(par)]` struct via `from_bytes_par`:

1. **Pre-scan:** For variable-width structs, a read-only `Scan` snapshot locates each
   field's `[start..end]` slice. For `#[bin_serialize(fixed, par)]` structs, offsets are compile-time
   constants and no scan is needed.
2. **Inline fast path:** Fixed-width fields with `WIRE_WIDTH <= 64` bytes are decoded
   inline instead of spawning a Rayon task, and the final active field always runs on
   the current thread. If all earlier fields are tiny fixed-width fields, no Rayon
   scope is entered at all.
3. **Scoped parallel decode:** Remaining fields run concurrently inside
   `rayon::scope`, each with a child `BinReader` over its exact slice.

### How Parallel Columnar Decoding Works & Thresholds

When decoding `Vec<Row>` (for a non-fixed `#[bin_serialize(par)]` struct with at
least 2 active fields) or `Vec<String>` via `from_bytes_par`, `bin-serialize` opens
splittable column cursors and splits rows into chunks across Rayon workers **only
when all thresholds are met**:

- `parallel` feature is enabled,
- `count >= 512` rows,
- `wire_bytes >= 128 KiB` (`128 * 1024` bytes), and
- `rayon::current_num_threads() > 1` with chunk size `< count` (chunks are rounded up
  to multiples of 64 rows, with a minimum of 256 rows per chunk, to stay aligned with
  64-bit bitmap words).

Smaller batches automatically fall back to a single-allocation sequential decode so
Rayon scheduling overhead never penalizes small messages.

### Shared `DecodeOptions` Budgets

All Rayon workers borrow the root reader's atomic `DecodeOptions` counters. A tight
memory or recursion budget is enforced across the entire parallel decode just as in
sequential decoding.

> **Why parallel decoding can charge more memory:** Sequential columnar decoding
> allocates one output `Vec<T>` upfront. Parallel columnar decoding allocates a
> `Vec<T>` per chunk plus the chunk-handle vector, and then merges the finished chunks
> into the final `Vec<T>`. Because memory charges are cumulative and never refunded,
> a parallel batch decode can temporarily charge roughly `2x` the final `Vec<T>`
> element array size compared to sequential decoding.

### Example

```rust
use bin_serialize::{
	BinError, BinSerialize, DecodeOptions, from_bytes_par, from_bytes_par_with,
	to_bytes,
};

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(par)]
struct Snapshot {
	ids: Vec<u64>,
	labels: Vec<String>,
	weights: Vec<f32>,
}

let snap = Snapshot {
	ids: (0..256).collect(),
	labels: (0..256).map(|i| format!("node-{i}")).collect(),
	weights: vec![1.5; 256],
};
let wire = to_bytes(&snap);

// Decodes independent fields concurrently when `parallel` is enabled.
assert_eq!(from_bytes_par::<Snapshot>(&wire), Ok(snap));

// Shared DecodeOptions budgets still apply across all worker tasks.
let tight = DecodeOptions::DEFAULT.with_max_memory_bytes(512);
assert_eq!(
	from_bytes_par_with::<Snapshot>(&wire, tight),
	Err(BinError::MemoryLimitExceeded),
);
```

### When to Avoid `#[bin_serialize(par)]`

- **Tiny structs inside `Vec`:** `#[bin_serialize(par)]` is great for a single large
  bundle with heavy fields (like `Snapshot` above) or a large `Vec<Row>` of columnar
  rows, but avoid putting a tiny variable-width `#[bin_serialize(par)]` struct inside
  a non-columnar container like `HashMap` or `VecDeque` where each element would enter
  a Rayon scope.
- **Pre-scan-heavy fields:** A struct containing several large `HashMap` fields forces
  `deserialize_par` to sequentially `skip` every map entry before spawning parallel
  work, which can erase parallel speedup. Prefer `Vec` / fixed-width / columnar fields
  whose `skip` cost is O(1) or linear in a compact length table.

## Asynchronous Range Decoding

When the `parallel` feature is enabled, `spawn_deserialize_range` and
`spawn_deserialize_range_with` let you offload decoding of a byte subslice
`&bytes[range]` onto the current Rayon thread pool (or the global pool if called
outside Rayon) and receive a `BinDeserializePromise<T::DeserTarget>`.

Key details:

- Accepts an `Arc<[u8]>` so multiple ranges of the same framed buffer can be decoded
  concurrently with zero copying.
- Each spawned task decodes sequentially, avoiding thread-pool
  oversubscription when you fan out many ranges at once.
- Poll without blocking via `promise.try_take()` (returns `Ok(BinResult<T>)` when
  ready, or `Err(promise)` if still running), or block via `promise.wait()`.
- `wait()` is Rayon-aware: if called from inside a Rayon worker thread, it cooperates
  with `rayon::yield_now()` so even a 1-worker thread pool will not deadlock.
- Requires `T::DeserTarget: Send + 'static`. Dropping a `BinDeserializePromise`
  does not cancel the spawned Rayon task; it runs to completion and discards its
  result.
- Invalid ranges fail cleanly without panicking: `start > end` produces
  `BinError::IndexOutOfBounds`, `end > bytes.len()` produces `BinError::UnexpectedEof`,
  and a disconnected/panicked worker produces `BinError::PromiseCanceled`.

```rust
# #[cfg(feature = "parallel")]
# fn main() {
use std::sync::Arc;
use bin_serialize::{
	BinError, BinSerialize, DecodeOptions, spawn_deserialize_range,
	spawn_deserialize_range_with, to_bytes,
};

let chunk_a = to_bytes(&vec![10u32, 20, 30]);
let chunk_b = to_bytes(&vec![String::from("alpha"), String::from("beta")]);

// Concatenate two framed chunks into one shared buffer.
let mut framed = Vec::new();
let range_a = 0..chunk_a.len();
framed.extend_from_slice(&chunk_a);
let range_b = framed.len()..framed.len() + chunk_b.len();
framed.extend_from_slice(&chunk_b);

let shared: Arc<[u8]> = Arc::from(framed);

let p_a = spawn_deserialize_range::<Vec<u32>>(Arc::clone(&shared), range_a);
let p_b = spawn_deserialize_range::<Vec<String>>(Arc::clone(&shared), range_b.clone());

// Block until ready with `wait()`, or poll non-blockingly with `try_take()`.
assert_eq!(p_a.wait(), Ok(vec![10, 20, 30]));
let mut pending = p_b;
let decoded_b = loop {
	match pending.try_take() {
		Ok(result) => break result,
		Err(still_running) => {
			pending = still_running;
			std::thread::yield_now();
		}
	}
};
assert_eq!(decoded_b, Ok(vec![String::from("alpha"), String::from("beta")]));

// Custom DecodeOptions work the same way via `spawn_deserialize_range_with`.
let tight = DecodeOptions::DEFAULT.with_max_memory_bytes(4);
assert_eq!(
	spawn_deserialize_range_with::<Vec<String>>(shared, range_b, tight).wait(),
	Err(BinError::MemoryLimitExceeded),
);
# }
# #[cfg(not(feature = "parallel"))]
# fn main() {}
```
