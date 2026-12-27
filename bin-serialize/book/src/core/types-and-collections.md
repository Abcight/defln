# Enums, Collections & Standard Types

`bin-serialize` provides built-in `BinSerialize` implementations for Rust's standard
primitives, arrays, tuples, enums, smart pointers, ranges, networking types, and
collections.

## Primitives, Fixed-Width Types & Arrays

Every type below implements `FixedWidth` (for compound
types like arrays, tuples, and ranges, when their element types also implement
`FixedWidth`). Numeric primitives use little-endian byte order.

| Category | Supported types | Wire representation |
| --- | --- | --- |
| Zero-width (`0` B) | `()`, `PhantomData<T>` (`T: ?Sized`), `RangeFull` (`..`) | 0 bytes |
| Unsigned integers | `u8`, `u16`, `u32`, `u64`, `u128`, `usize` | 1, 2, 4, 8, 16, 8 bytes LE (`usize` encoded as `u64`) |
| Signed integers | `i8`, `i16`, `i32`, `i64`, `i128`, `isize` | 1, 2, 4, 8, 16, 8 bytes LE (`isize` encoded as `i64`) |
| Floats | `f32`, `f64` | 4, 8 bytes IEEE 754 LE (`to_le_bytes`) |
| Non-zero integers | `NonZeroU8`..`NonZeroU128`, `NonZeroUsize`, `NonZeroI8`..`NonZeroI128`, `NonZeroIsize` | Same width as inner integer; `0` rejected on decode |
| Booleans & chars | `bool`, `char` | `bool`: 1 byte (`0`/`1`); `char`: 4-byte LE Unicode scalar |
| Time | `Duration` | 12 bytes: `u64` secs LE + `u32` nanos LE (`nanos < 1_000_000_000`) |
| Networking (fixed) | `Ipv4Addr` (4 B), `Ipv6Addr` (16 B), `SocketAddrV4` (6 B), `SocketAddrV6` (26 B) | IP octets in network order, followed by LE port / flowinfo / scope ID |
| Ranges | `Range<T>`, `RangeInclusive<T>`, `RangeFrom<T>`, `RangeTo<T>`, `RangeToInclusive<T>` | `(start, end)` for double-bound; single bound otherwise |
| Tuples | `(A,)` through 12-element tuples `(A, ..., L)` | Elements concatenated in order (fixed if all elements are `FixedWidth`) |
| Arrays | `[T; N]` | `[bool; N]`: LSB-first bit-packed (`N.div_ceil(8)` B); `[String; N]`: length table + UTF-8; others: `N` elements back-to-back |

> **Note on `RangeInclusive<T>`:** `RangeInclusive` serializes its `(start, end)`
> bounds and reconstructs via `RangeInclusive::new(start, end)`. Exhausted inclusive
> ranges cannot be recreated generically on stable Rust.

```rust
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU16;
use std::time::Duration;
use bin_serialize::{
	BinError, BinSerialize, FixedWidth, WireWidth, from_bytes, to_bytes,
};

// Primitives, NonZero*, Duration, SocketAddrV4, and bit-packed [bool; N]:
assert_eq!(to_bytes(&0x0102_0304u32), [0x04, 0x03, 0x02, 0x01]);
assert_eq!(to_bytes(&NonZeroU16::new(258).unwrap()), [0x02, 0x01]);
assert_eq!(
	to_bytes(&Duration::new(1, 500)),
	[1, 0, 0, 0, 0, 0, 0, 0, 0xf4, 0x01, 0, 0]
);
assert_eq!(
	to_bytes(&SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 8080)),
	[127, 0, 0, 1, 0x90, 0x1f]
);

// [bool; 10] packs into 2 bytes LSB-first; unused high bits (bits 10..15) must be 0.
let flags = [true, false, true, false, false, false, false, false, true, false];
let flag_bytes = to_bytes(&flags);
assert_eq!(flag_bytes, [0b0000_0101, 0b0000_0001]);
assert_eq!(<[bool; 10]>::WIRE_WIDTH, WireWidth::fixed(2));
assert_eq!(<[bool; 10]>::decode_region(&flag_bytes), Ok(flags));

// Non-zero trailing padding bits are rejected on decode.
assert!(matches!(
	from_bytes::<[bool; 10]>(&[0b0000_0101, 0b1000_0001]),
	Err(BinError::InvalidValue { .. })
));
```

## Strings, Smart Pointers & `Cow`

- `str` and `String` serialize as a canonical QUIC varint byte length followed by
  UTF-8 bytes. Decoding validates UTF-8 (`BinError::InvalidUtf8`).
- `Box<T>`, `Arc<T>`, and `Rc<T>` serialize identically to `T` as standalone values
  (and `Box<str>` / `Arc<str>` / `Rc<str>` match `str`; `Box<[T]>` / `Arc<[T]>` /
  `Rc<[T]>` match `[T]`). Decoding decrements recursion depth (for `Box<T>` /
  `Arc<T>` / `Rc<T>` and slice wrappers) and charges heap storage to the reader's
  budget. However, non-zero-width smart pointers report `WireWidth::Variable` (they
  do not implement `FixedWidth`, so derived structs place them in the
  variable-width partition), and `Vec<Box<T>>` / `Vec<Arc<T>>` / `Vec<Rc<T>>` use
  row-major `ScanningSequenceAlgorithm` rather than `T`'s columnar layout.
- `Cow<'_, str>` and `Cow<'_, [T]>` serialize identically to `str` and `[T]` as
  standalone values, and always deserialize to `Cow::Owned`
  (`DeserTarget = Cow<'static, _>`). Inside `Vec` or `[_; N]`, they use row-major
  `ScanningSequenceAlgorithm` / `StandardArrayAlgorithm` rather than columnar
  string or nested-`Vec` layout.
- `IpAddr` and `SocketAddr` encode as a 1-byte tag (`0` for V4, `1` for V6) followed
  by the corresponding fixed-width V4 or V6 address.

## Enums

Derived enums use canonical extended QUIC varint discriminant tags (`1` byte for tags
`0..=63`). Explicit `u32` literal discriminants are supported and auto-increment from
the previous variant:

```rust
use bin_serialize::{BinSerialize, from_bytes, to_bytes};

#[repr(u32)]
#[derive(Debug, PartialEq, BinSerialize)]
enum Command {
	Ping = 1,
	Pong,             // tag 2
	Set { key: u16, val: String } = 10,
}

assert_eq!(to_bytes(&Command::Ping), [1]);
assert_eq!(to_bytes(&Command::Pong), [2]);
assert_eq!(
	to_bytes(&Command::Set { key: 5, val: String::from("hi") }),
	[10, 5, 0, 2, b'h', b'i']
);

// In Vec<Command>, tags come first, followed by payload columns grouped by
// variant in declaration order (only for variants that actually appear).
let batch = vec![
	Command::Ping,
	Command::Set { key: 1, val: String::from("a") },
	Command::Set { key: 2, val: String::from("bc") },
	Command::Pong,
];
let wire = to_bytes(&batch);
assert_eq!(
	wire,
	[
		4,                // count = 4
		1, 10, 10, 2,     // tag column
		1, 0, 2, 0,       // Set::key column (two u16s)
		1, 2,             // Set::val lengths
		b'a', b'b', b'c', // Set::val UTF-8 bytes
	]
);
assert_eq!(from_bytes::<Vec<Command>>(&wire), Ok(batch));
```

Unit-only enums (no variant fields) use a specialized tag-only sequence layout,
storing just the length prefix followed by the packed tag stream.

> **Wire-compatibility rule for evolving enums:** Because `Vec<Enum>` groups payload
> columns by variant in **declaration order**, reading historical bytes requires
> preserving existing tags, existing variant field layouts, and the relative
> declaration order of payload variants—even if you assign explicit numeric tags.
> Appending new variants at the end always preserves compatibility.

## Columnar Sequences

`Vec<T>` and `[T]` automatically pick a specialized sequence layout based on `T`:

- **`Vec<u8>` (raw byte bulk copy):** length prefix + raw bytes.
- **`Vec<bool>` (bit-packed):** length prefix + LSB-first packed bitmap
  (`count.div_ceil(8)` bytes) with trailing high-bit padding validated as `0`.
- **`Vec<String>` (columnar strings):** length prefix + table of `count` varint
  byte lengths + single contiguous UTF-8 byte buffer (validated in one pass, and
  SIMD-accelerated when `simd-utf8` is enabled).
- **`Vec<Option<T>>` (columnar options):** length prefix + presence bitmap
  (`0 = None`, `1 = Some`, zero-padded high bits) + columnar payload for only the
  `Some` elements.
- **`Vec<Result<T, E>>` (columnar results):** length prefix + tag bitmap
  (`0 = Ok`, `1 = Err`, zero-padded high bits) + `Ok` column + `Err` column.
- **`Vec<Vec<T>>` (flattened columnar):** outer count + table of inner lengths +
  flattened columnar encoding of all inner elements.
- **`Vec<Struct>` (non-fixed), `Vec<(A, B, ...)>`, and `Vec<Range*<T>>` (columnar):**
  row count + one column per active field or bound (in wire order for structs,
  element order for tuples, and `(start, end)` order for double-bound ranges).

```rust
use bin_serialize::{from_bytes, to_bytes};

// Vec<Option<u16>>: [count=4] [bitmap=0b0101] [Some payloads: 10u16, 20u16]
let opts = vec![Some(10u16), None, Some(20), None];
let opt_bytes = to_bytes(&opts);
assert_eq!(opt_bytes, [4, 0b0000_0101, 10, 0, 20, 0]);
assert_eq!(from_bytes::<Vec<Option<u16>>>(&opt_bytes), Ok(opts));

// Vec<Vec<u8>>: [outer=3] [lens: 2, 0, 1] [flattened bytes: 1, 2, 9]
let nested = vec![vec![1u8, 2], vec![], vec![9]];
let nested_bytes = to_bytes(&nested);
assert_eq!(nested_bytes, [3, 2, 0, 1, 1, 2, 9]);
assert_eq!(from_bytes::<Vec<Vec<u8>>>(&nested_bytes), Ok(nested));

// Vec<(u16, bool)>: [count=2] [u16 col: 1, 2] [bool bitmap: 0b10]
let pairs = vec![(1u16, false), (2u16, true)];
let pair_bytes = to_bytes(&pairs);
assert_eq!(pair_bytes, [2, 1, 0, 2, 0, 0b0000_0010]);
assert_eq!(from_bytes::<Vec<(u16, bool)>>(&pair_bytes), Ok(pairs));
```

## Collections & Determinism

`Vec<T>`, `VecDeque<T>`, and `LinkedList<T>` share the same wire format.
A standalone sequence writes its length followed by one column of elements
in iteration order, even when a deque wraps across two slices. Nested sequences
write all row lengths together, followed by one flattened element column.

Sets and maps serialize as a canonical varint length prefix followed by each
item (or `(key, value)` pair) in iteration order:

- Sets: `HashSet<T, S>`, `BTreeSet<T>`.
- Maps: `HashMap<K, V, S>`, `BTreeMap<K, V>`.

Key details:

- **Determinism:** `HashMap` and `HashSet` serialize in iteration order, which is
  non-deterministic under the default `RandomState` hasher. Use `BTreeMap` /
  `BTreeSet` (or a deterministic `BuildHasher`) when byte-for-byte reproducibility is
  required.
- **Custom hashers:** `HashMap<K, V, S>` and `HashSet<T, S>` work for any
  `S: BuildHasher + Default` and share the exact same wire format as `RandomState`
  maps/sets.
- **Duplicate keys:** Map and set decoders insert entries sequentially, so duplicate
  keys in a hand-crafted stream use **last-wins** semantics.

```rust
use std::collections::{BTreeMap, HashMap};
use bin_serialize::{from_bytes, to_bytes};

// BTreeMap encodes keys in sorted order, guaranteeing deterministic bytes.
let ordered = BTreeMap::from([(1u16, 10u8), (2u16, 20u8)]);
let bytes = to_bytes(&ordered);
assert_eq!(bytes, [2, 1, 0, 10, 2, 0, 20]);

// A BTreeMap wire buffer can also be decoded into a HashMap, and vice versa.
let as_hash = from_bytes::<HashMap<u16, u8>>(&bytes).unwrap();
assert_eq!(as_hash.get(&1), Some(&10));
assert_eq!(as_hash.get(&2), Some(&20));

// Duplicate keys use last-wins semantics on decode.
let dup_wire = [2, 1, 0, 10, 1, 0, 99];
let decoded = from_bytes::<BTreeMap<u16, u8>>(&dup_wire).unwrap();
assert_eq!(decoded, BTreeMap::from([(1, 99)]));
```
