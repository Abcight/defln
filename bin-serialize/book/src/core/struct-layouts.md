# Struct Layouts & Attributes

`#[derive(BinSerialize)]` supports named structs, tuple structs, and unit structs.
How a struct's fields are ordered on the wire, and how `Vec<Self>` is laid out, depends
on whether the struct uses the default layout or `#[bin_serialize(fixed)]`.

## Default Struct Partitioning

Every `BinSerialize` type classifies its scalar wire size with
`const WIRE_WIDTH: WireWidth` (`WireWidth::Zero`, `WireWidth::Fixed`, or
`WireWidth::Variable`). By default, `#[derive(BinSerialize)]` partitions active
(non-skipped) fields into two groups on the wire:

1. All active **fixed-width** fields (`WIRE_WIDTH.is_fixed()`, including zero-width
   fields like `()` and `PhantomData<T>`), in declaration order.
2. All active **variable-width** fields (`WIRE_WIDTH == WireWidth::Variable`), in
   declaration order.

Placing fixed-width fields upfront guarantees that every fixed-width field sits at a
constant byte offset from the start of a serialized struct, even when variable-width
fields like `String` or `Vec<T>` are declared ahead of it in Rust.

### Worked Example & Byte-Offset Walkthrough

Consider a struct that declares a variable-width `String` before three fixed-width
fields:

```rust
use bin_serialize::{BinSerialize, WireWidth, from_bytes, to_bytes};

#[derive(Debug, PartialEq, BinSerialize)]
struct Header {
	name: String,   // variable-width
	magic: [u8; 2], // fixed: 2 bytes
	value: u32,     // fixed: 4 bytes (little-endian)
	flags: u16,     // fixed: 2 bytes (little-endian)
}

let header = Header {
	name: String::from("ok"),
	magic: *b"AB",
	value: 0x0102_0304,
	flags: 0x0506,
};

let bytes = to_bytes(&header);

// Byte offsets on the wire:
//   0..2  : magic = b"AB"         -> [0x41, 0x42]
//   2..6  : value = 0x0102_0304   -> [0x04, 0x03, 0x02, 0x01]
//   6..8  : flags = 0x0506        -> [0x06, 0x05]
//   8..9  : name.len() = 2        -> [0x02]
//   9..11 : name bytes = b"ok"    -> [0x6f, 0x6b]
assert_eq!(
	bytes,
	[b'A', b'B', 0x04, 0x03, 0x02, 0x01, 0x06, 0x05, 0x02, b'o', b'k']
);

// Fixed-width fields can be partially deserialized from just the 8-byte fixed prefix.
assert_eq!(Header::deserialize_value(&bytes[..8]), Ok(0x0102_0304));
assert_eq!(Header::deserialize_flags(&bytes[..8]), Ok(0x0506));
assert_eq!(Header::deserialize_name(&bytes), Ok(String::from("ok")));
assert_eq!(from_bytes::<Header>(&bytes), Ok(header));
assert_eq!(Header::WIRE_WIDTH, WireWidth::Variable);
```

Notice two properties of default structs:

- **Columnar sequences:** `Vec<Header>` stores each active field in its own contiguous
  column (in the same partitioned wire order: `magic`, `value`, `flags`, then `name`).
  Named structs therefore get both `deserialize_<field>` and
  `deserialize_column_<field>` accessors.
- **`WIRE_WIDTH`:** A default struct only reports `WireWidth::Zero` if *every* active
  field is zero-width (for example, a unit struct or a struct containing only
  `PhantomData`). Otherwise, it reports `WireWidth::Variable`, even if all of its
  fields happen to be fixed-width, so that `Vec<Self>` can use columnar storage. Add
  `#[bin_serialize(fixed)]` when you want a struct itself to implement `FixedWidth`.

## Fixed-Width Structs (`#[bin_serialize(fixed)]`)

Annotating a struct with `#[bin_serialize(fixed)]` opts into a strictly fixed-width
layout:

- Requires every active field to implement `FixedWidth`
  (checked at compile time) and implements `FixedWidth` for the struct itself.
- Preserves **declaration order** on the wire—no partitioning occurs.
- Sets `WIRE_WIDTH` to `WireWidth::fixed(sum_of_active_field_widths)` (or
  `WireWidth::Zero` if there are no non-zero active fields).
- Uses row-major storage algorithm for `Vec<Self>` rather than
  columnar storage, and generates scalar `deserialize_<field>` accessors only (no
  `deserialize_column_<field>`).

### Worked Example

```rust
use bin_serialize::{BinSerialize, FixedWidth, WireWidth, from_bytes, to_bytes};

#[derive(Debug, Clone, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct Telemetry {
	id: u32,          // offset 0..4
	#[bin_serialize(skip)]
	cached: u64,      // omitted from wire; restored via Default::default()
	flags: [bool; 4], // offset 4..5 (bit-packed into 1 byte)
	seq: u16,         // offset 5..7
}

assert_eq!(Telemetry::WIRE_WIDTH, WireWidth::fixed(7));

let sample = Telemetry {
	id: 0x1122_3344,
	cached: 999,
	flags: [true, false, true, false], // 0b0000_0101 = 0x05
	seq: 0x0708,
};

let bytes = to_bytes(&sample);
assert_eq!(bytes, [0x44, 0x33, 0x22, 0x11, 0x05, 0x08, 0x07]);

// Zero-allocation region encode/decode on an exact-sized slice.
let mut slot = [0u8; 7];
sample.encode_region(&mut slot).unwrap();
assert_eq!(slot, bytes.as_slice());

let decoded = Telemetry::decode_region(&slot).unwrap();
assert_eq!(decoded.cached, 0); // skipped field reset to Default::default()
assert_eq!(Telemetry::deserialize_seq(&bytes), Ok(0x0708));

// Vec<Telemetry> is row-major: [count=2][row 0 (7 B)][row 1 (7 B)].
let batch = to_bytes(&vec![sample.clone(), sample]);
assert_eq!(batch.len(), 1 + 2 * 7);
assert_eq!(from_bytes::<Vec<Telemetry>>(&batch).unwrap().len(), 2);
```

## Tuple & Unit Structs

Tuple structs and unit structs follow the exact same partitioning and `fixed` rules as
named structs, except that field accessors (`deserialize_<field>`,
`deserialize_column_<field>`) are only generated for named structs:

```rust
use bin_serialize::{BinSerialize, WireWidth, from_bytes, to_bytes};

#[derive(Debug, PartialEq, BinSerialize)]
struct LabelledId(String, u32); // wire order: u32 first, then String

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct Point(i32, i32); // wire order: i32, i32 (8 bytes)

#[derive(Debug, PartialEq, BinSerialize)]
struct Empty; // 0 bytes

let bytes = to_bytes(&LabelledId(String::from("a"), 7));
assert_eq!(bytes, [7, 0, 0, 0, 1, b'a']);
assert_eq!(Point::WIRE_WIDTH, WireWidth::fixed(8));
assert_eq!(Empty::WIRE_WIDTH, WireWidth::Zero);
assert_eq!(from_bytes::<Empty>(&[]), Ok(Empty));
```

## Attribute Reference

| Attribute | Target | Effect |
| --- | --- | --- |
| `#[bin_serialize(fixed)]` | Struct | Require `FixedWidth` on all active fields; keep declaration order; row-major `Vec<Self>` and scalar accessors only. |
| `#[bin_serialize(par)]` | Struct | Opt into parallel field and columnar batch decoding under `from_bytes_par` (see [Parallel & Asynchronous Decoding](../advanced/parallel.md)). |
| `#[bin_serialize(skip)]` | Struct field | Omit field from the wire format and restore via `Default::default()` on decode. |
| `#[bin_serialize(no_accessor)]` | Named struct field | Suppress generated `deserialize_<field>` / `deserialize_column_<field>` accessors. |
| `#[bin_serialize(accessor = "name")]` | Named struct field | Rename generated accessors to `deserialize_name` / `deserialize_column_name` (and their `_with` counterparts). |
| `#[bin_serialize(bound = "...")]` | Struct / Enum | Replace automatically inferred `where` predicates on the generated `impl` blocks. |
| `#[bin_serialize(crate = path)]` | Struct / Enum | Override the path to `bin_serialize` (default: `::bin_serialize`), useful when re-exporting from another crate or macro. |
| `#[bin_serialize(debug_print)]` | Struct / Enum | Emit per-field deserialization timings to `stderr` via `eprintln!`. |

### Skipping Fields and Custom Generic Bounds

Skipped fields do not need to implement `BinSerialize`; they only need `Default`.
When deriving on a generic type whose bounds differ from what the macro infers (for
example, an associated type projection or a non-serializable phantom type), override
them with `bound = "..."`:

```rust
use std::marker::PhantomData;
use bin_serialize::{BinSerialize, from_bytes, to_bytes};

trait Family {
	type Value;
}

#[derive(Debug, PartialEq)]
struct U32Family;
impl Family for U32Family {
	type Value = u32;
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(bound = "F::Value: bin_serialize::BinSerialize<DeserTarget = F::Value>")]
struct BoxedFamily<F: Family> {
	value: F::Value,
	#[bin_serialize(skip)]
	_marker: PhantomData<F>,
}

let item = BoxedFamily::<U32Family> {
	value: 42,
	_marker: PhantomData,
};
let bytes = to_bytes(&item);
assert_eq!(from_bytes::<BoxedFamily<U32Family>>(&bytes), Ok(item));
```
