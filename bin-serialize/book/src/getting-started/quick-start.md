# Quick Start

`bin-serialize` requires Rust 1.88+ (2024 edition).

## Adding `bin-serialize`

`bin-serialize` is not yet published to crates.io. Consume it via a local path or
git dependency alongside `bin-serialize-derive`:

```toml
[dependencies]
bin-serialize = { path = "../bin-serialize" }
```

Optional Cargo features:

- `parallel` — Rayon-backed parallel decoding (`#[bin_serialize(par)]`,
  `from_bytes_par`) and async range decoding (`spawn_deserialize_range`).
- `simd-utf8` — SIMD-accelerated UTF-8 validation via `simdutf8`.

## Your First Round-Trip

Derive `BinSerialize` on your types, encode with `to_bytes` (or `serialize`), and
decode with `from_bytes` or `from_bytes_prefix`:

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
Always match the decoder to what was encoded—for example, `Row::deserialize_id`
reads a single `Row`, while `Row::deserialize_column_id` reads the `id` column of
a serialized `Vec<Row>`.
