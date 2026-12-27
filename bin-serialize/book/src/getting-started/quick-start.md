# Quick Start

`bin-serialize` requires Rust 1.88+ (2024 edition).

## Adding `bin-serialize`

`bin-serialize` is not yet published to crates.io. Consume it via a local path or
git dependency (keep `bin-serialize-derive` alongside it for local path
dependencies; `bin-serialize` re-exports the derive macros so you do not need to
list `bin-serialize-derive` in your `Cargo.toml`):

```toml
[dependencies]
bin-serialize = { path = "../bin-serialize" }
```

Optional Cargo features:

- `parallel` — Rayon-backed parallel decoding (`#[bin_serialize(par)]`,
  `from_bytes_par`) and async range decoding (`spawn_deserialize_range`).
- `simd-utf8` — SIMD-accelerated UTF-8 validation via `simdutf8`.

## Your First Round-Trip

Derive `BinSerialize` on your types, encode with `to_bytes` (or `serialize`, which
appends to an existing `Vec<u8>`, or `serialize_into`, which clears and reuses its
capacity), and decode with `from_bytes` or `from_bytes_prefix` (both returning
`BinResult<T> = Result<T, BinError>`).

> **Note on turbofish (`from_bytes::<T>`):** Because `from_bytes<T>` returns
> `BinResult<T::DeserTarget>` (for example `str` decodes to `String`, and `[T]`
> decodes to `Vec<T::DeserTarget>`), Rust cannot infer `T` from the left-hand
> binding type. Specify `T` explicitly with `from_bytes::<T>(&bytes)`. `from_bytes`
> rejects unconsumed trailing bytes with `BinError::TrailingBytes`.

```rust
use bin_serialize::{BinSerialize, from_bytes, from_bytes_prefix};

#[derive(Debug, PartialEq, BinSerialize)]
struct Packet {
	id: u64,
	label: String,
	flags: [bool; 4],
}

let packet = Packet {
	id: 42,
	label: String::from("alpha"),
	flags: [true, false, true, false],
};

let bytes = packet.to_bytes();
assert_eq!(from_bytes::<Packet>(&bytes), Ok(packet));

// Fixed-width fields are laid out upfront so generated accessors can read them
// directly without decoding variable-width fields like `label`.
assert_eq!(
	Packet::deserialize_flags(&bytes),
	Ok([true, false, true, false]),
);

// Decode a single value from the start of a concatenated stream.
let mut stream = bytes.clone();
99u32.serialize(&mut stream);
let (_, used) = from_bytes_prefix::<Packet>(&stream).unwrap();
assert_eq!(from_bytes::<u32>(&stream[used..]), Ok(99));
```

## Choosing a Decoder

The wire format carries no schema or framing metadata; the caller supplies both.
Always match the decoder to what was encoded, for example:

```rust
use bin_serialize::{BinSerialize, from_bytes, to_bytes};

#[derive(Debug, PartialEq, BinSerialize)]
struct Row {
	id: u32,
	label: String,
}

let single = to_bytes(&Row {
	id: 7,
	label: String::from("alpha"),
});
let batch = to_bytes(&vec![
	Row { id: 7, label: String::from("alpha") },
	Row { id: 8, label: String::from("beta") },
]);

// Match single-value accessors to a single encoded value, and column accessors
// to an encoded Vec<Row>.
assert_eq!(Row::deserialize_id(&single), Ok(7));
assert_eq!(Row::deserialize_column_id(&batch), Ok(vec![7, 8]));

// Decoding with the wrong schema or framing can silently produce unrelated
// values instead of failing—for example, reading a single u32 from a Row reads
// its first 4 bytes (the `id` field), and `from_bytes::<u32>` on a 4-byte fixed
// payload succeeds regardless of whether it originally encoded `u32` or `f32`.
assert_eq!(from_bytes::<f32>(&to_bytes(&0u32)), Ok(0.0));
```
