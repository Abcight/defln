# bin-serialize

Compact, deterministic binary serialization for Rust with direct field accessors,
and parallel deserialization.

> [!NOTE]
> This crate is not yet published to crates.io. For now, consume it via a local
> path or git dependency alongside [`bin-serialize-derive`](../bin-serialize-derive).

## Features

- **Deterministic, compact wire format** — little-endian primitives, canonical
  QUIC varint length prefixes (RFC 9000 §16), bit-packed `[bool; N]` arrays,
  and columnar encoding for `Vec<String>` / `[String]`.
- **Direct field accessors** — generates `Type::deserialize_<field>(&bytes)`
  accessors that read fixed fields in O(1) without decoding the rest of the
  payload.
- **Fixed-width fast paths** — `#[bin_serialize(fixed)]` enforces compile-time
  fixed widths in declaration order.
- **Opt-in parallel decoding** — `#[bin_serialize(par)]` decodes struct fields
  in parallel via Rayon.
- **Reflection & schema migrations** — `#[derive(BinReflect)]` (or
  `#[derive(BinFormat)]` for both) exposes field/variant inspection and
  serialized field updates.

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

// Fixed-width fields are placed upfront, so generated accessors read them
// directly without decoding variable-width fields like `label`.
assert_eq!(Packet::deserialize_flags(&bytes), Ok([true, false, true, false]));

// Decode a single value from the start of a concatenated stream.
let mut stream = bytes.clone();
99u32.serialize(&mut stream);
let (_, used) = from_bytes_prefix::<Packet>(&stream).unwrap();
assert_eq!(from_bytes::<u32>(&stream[used..]), Ok(99));
```

For full wire-format details and trait docs, build the crate documentation with
`cargo doc --no-deps --open`.

## Derive Attributes

| Attribute | Target | Effect |
| --- | --- | --- |
| `#[bin_serialize(fixed)]` | Struct | Require fixed-width fields, preserve declaration order |
| `#[bin_serialize(par)]` | Struct | Decode active fields in parallel |
| `#[bin_serialize(skip)]` | Struct field | Omit from wire format; restore via `Default::default()` |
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
