# bin-serialize

Compact binary serialization for Rust with partial deserialization of fields
and columns, opt-in parallel decoding, and built-in limits for untrusted input.

> [!NOTE]
> This crate is not yet published to crates.io. For now, consume it via a local
> path or git dependency alongside [`bin-serialize-derive`](../bin-serialize-derive).

## Highlights

- **Compact, schema-driven wire format** — little-endian primitives, canonical
  varint lengths covering the full `u64`/`usize` range, bit-packed booleans,
  and columnar storage for sequences of structs, enums, strings, and nested
  containers. `HashMap`/`HashSet` serialize in iteration order; use
  `BTreeMap`/`BTreeSet` when byte-for-byte reproducibility matters.
- **Partial deserialization** — `#[derive(BinSerialize)]` generates
  `deserialize_<field>` and `deserialize_column_<field>` accessors so you can
  read one field or column without decoding the rest of a message.
  `#[bin_serialize(fixed)]` structs keep fields in declaration order with
  row-major sequences and scalar-only accessors. Partial deserialization
  validates only what it reads; use `from_bytes` when you need full-message
  validation.
- **Opt-in parallel decoding** — annotate structs with `#[bin_serialize(par)]`
  to decode fields and large columnar batches in parallel with Rayon, or decode
  byte ranges asynchronously with `spawn_deserialize_range`.
- **Reflection & schema migrations** — `#[derive(BinReflect)]` (or
  `#[derive(BinFormat)]` for both) provides field/variant inspection and
  in-place serialized field updates, while `#[derive(BinVersioned)]` chains
  `From` migrations across enum versions without breaking wire compatibility
  when appending variants.
- **Safe by default** — `#![forbid(unsafe_code)]` across both crates' own
  source, infallible serialization, and default recursion, memory, and
  zero-width limits on decode (`DecodeOptions`). (Enabling the optional
  `simd-utf8` feature delegates UTF-8 validation to `simdutf8`.)

## Quick Start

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

// Read a fixed field directly without decoding `label`.
assert_eq!(Packet::deserialize_flags(&bytes), Ok([true, false, true, false]));

// Decode a single value from the start of a concatenated stream.
let mut stream = bytes.clone();
99u32.serialize(&mut stream);
let (_, used) = from_bytes_prefix::<Packet>(&stream).unwrap();
assert_eq!(from_bytes::<u32>(&stream[used..]), Ok(99));
```


## Derive Attributes

| Attribute | Target | Effect |
| --- | --- | --- |
| `#[bin_serialize(fixed)]` | Struct | Require fixed-width fields in declaration order (scalar accessors only) |
| `#[bin_serialize(par)]` | Struct | Decode active fields and large columns in parallel |
| `#[bin_serialize(skip)]` | Struct field | Omit from wire format; restore via `Default::default()` |
| `#[bin_serialize(no_accessor)]` | Struct field | Suppress generated accessors for this field |
| `#[bin_serialize(accessor = "name")]` | Struct field | Rename generated accessors |
| `#[bin_serialize(debug_print)]` | Struct / Enum | Print per-field deserialization timing diagnostics |
| `#[bin_reflect(skip)]` | Struct field | Omit from `BinReflect` metadata and field access |
| `#[bin_versioned(latest = T)]` | Enum | Optional explicit target for sequential `From` upgrades. Defaults to the last variant's payload |
| `#[bin_*(bound = "...")]` | Struct / Enum | Replace auto-inferred `where` bounds |
| `#[bin_*(crate = path)]` | Struct / Enum | Override the path to `bin_serialize` (default: `::bin_serialize`) |

## Cargo Features

- `parallel` *(opt-in)* — Rayon-backed parallel decoding and async range
  decoding. Enable with `features = ["parallel"]`.
- `simd-utf8` *(opt-in)* — SIMD-accelerated UTF-8 validation via `simdutf8`.

## Development

Requires Rust 1.88+ (2024 edition).

```sh
cargo test --all-targets
cargo test --all-features --all-targets
cargo test --doc
cargo bench --all-features
cargo doc --no-deps --open
```

## Issues & Feedback

Please report any issues or feedback on the
[Issues](https://maws.gay/abcight/defln/issues) page.

## Contributing

See the repository-wide [contribution guidelines](../CONTRIBUTING). All
contributions require a signed-off commit (`git commit -s`) under the
repository [DCO](../DCO) and [CLA](../CLA).

## License

This project is licensed under the GNU Affero General Public License v3.0 only
(`AGPL-3.0-only`). See [LICENSE](LICENSE) for the full license text.
