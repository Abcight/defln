# bin-serialize

Compact, deterministic binary serialization for Rust with direct field accessors,
and parallel deserialization.

> [!NOTE]
> This crate is not yet published to crates.io. For now, consume it via a local
> path or git dependency alongside [`bin-serialize-derive`](../bin-serialize-derive).

## Features

- **Compact wire format (deterministic for ordered types)** — little-endian
  primitives, canonical QUIC varint length prefixes (RFC 9000 §16), bit-packed
  `[bool; N]` arrays, and columnar encoding for `Vec<String>`, `[String]`, and
  derived struct/enum sequences. Note that `HashMap` / `HashSet` serialize in
  their hasher's iteration order; use `BTreeMap` / `BTreeSet` when byte-for-byte
  determinism is required.
- **Direct field & column projection accessors** — generates
  `Type::deserialize_<field>(&bytes)` and `Type::deserialize_column_<field>(&bytes)`
  accessors that read fixed fields/columns directly without decoding unrelated
  fields. These perform partial projection (validating only the requested
  field/column and any preceding fields needed to locate it), not full-message
  validation.
- **Fixed-width fast paths** — `#[bin_serialize(fixed)]` enforces compile-time
  fixed widths in declaration order.
- **Opt-in parallel decoding** — `#[bin_serialize(par)]` decodes struct fields
  and large columnar batches in parallel via Rayon; `spawn_deserialize_range` /
  `BinDeserializePromise::wait` are worker-aware and safe to call from inside a
  Rayon pool.
- **Reflection & schema migrations** — `#[derive(BinReflect)]` (or
  `#[derive(BinFormat)]` for both) exposes field/variant inspection and
  serialized field updates, and `#[derive(BinVersioned)]` chains `From`
  migrations. For persistent `Vec<T>` batches, wrap the **entire batch** in an
  outer versioned enum (e.g. `enum Batch { V1(Vec<RowV1>), V2(Vec<RowV2>) }`)
  because adding variants to an enum changes the dense tag-column layout of
  `Vec<Enum>`.
- **100% safe Rust** — `#![forbid(unsafe_code)]` across both crates, with
  explicit zero-width collection limits (`MAX_ZERO_WIDTH_ELEMENTS`,
  `MAX_ZERO_WIDTH_BYTES`, `max_zero_width_collection_len`) enforced symmetrically
  at encode and decode time.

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

let bytes = packet.to_bytes().unwrap();
assert_eq!(from_bytes::<Packet>(&bytes), Ok(packet));

// Fixed-width fields are placed upfront, so generated accessors read them
// directly without decoding variable-width fields like `label`.
assert_eq!(Packet::deserialize_flags(&bytes), Ok([true, false, true, false]));

// Decode a single value from the start of a concatenated stream.
let mut stream = bytes.clone();
99u32.serialize(&mut stream).unwrap();
let (_, used) = from_bytes_prefix::<Packet>(&stream).unwrap();
assert_eq!(from_bytes::<u32>(&stream[used..]), Ok(99));
```

For full wire-format details and trait docs, build the crate documentation with
`cargo doc --no-deps --open`.

## Derive Attributes

| Attribute | Target | Effect |
| --- | --- | --- |
| `#[bin_serialize(fixed)]` | Struct | Require fixed-width fields, preserve declaration order |
| `#[bin_serialize(par)]` | Struct | Decode active fields and large columns in parallel |
| `#[bin_serialize(skip)]` | Struct field | Omit from wire format; restore via `Default::default()` |
| `#[bin_serialize(no_accessor)]` | Struct field | Suppress generated `deserialize_*` accessors for this field |
| `#[bin_serialize(accessor = "name")]` | Struct field | Rename generated `deserialize_<name>` / `deserialize_column_<name>` |
| `#[bin_serialize(debug_print)]` | Struct / Enum | Print per-field deserialization timing diagnostics |
| `#[bin_reflect(skip)]` | Struct field | Omit from `BinReflect` metadata and field access |
| `#[bin_versioned(latest = T)]` | Enum | Chain sequential `From` upgrades from older variants into `T` |
| `#[bin_*(bound = "...")]` | Struct / Enum | Replace auto-inferred `where` bounds |
| `#[bin_*(crate = path)]` | Struct / Enum | Override the path to `bin_serialize` (default: `::bin_serialize`) |

## Cargo Features

- `parallel` *(enabled by default)* — enables Rayon-backed parallel field
  decoding (`#[bin_serialize(par)]`) and `spawn_deserialize_range`. Disabling
  default features removes the `rayon` dependency and runs `deserialize_par`
  sequentially.
- `simd-utf8` — enables SIMD-accelerated UTF-8 validation via `simdutf8`.

## Development

Requires Rust (2024 edition).

```sh
cargo test --all-targets
cargo test --doc
cargo bench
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
