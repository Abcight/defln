# Wire Format Specification

`bin-serialize` uses a compact, **schema-driven** binary wire format:

- **No self-describing metadata:** bytes contain no field names, type tags, alignment
  padding, or message framing. Both encoder and decoder must agree on the schema and
  sequence algorithm.
- **Numeric endianness:** all integer and floating-point primitives are **little-endian**.
- **Length and enum-tag varints:** big-endian **extended canonical QUIC varints**.
- **Bit-packing:** **LSB-first** (`bit i` is `(byte[i / 8] >> (i % 8)) & 1`), with
  unused high bits in the final byte required to be `0`.

## 1. Extended Canonical QUIC Varints

Collection counts, string byte lengths, and derived enum discriminant tags use a
canonical extended QUIC varint covering the full `u64` range infallibly on encode:

| Value range | Width | Bit layout (big-endian) | First byte |
| --- | --- | --- | --- |
| `0 ..= 63` (`0x3f`) | 1 byte | `00xxxxxx` | `0x00 ..= 0x3f` |
| `64 ..= 16_383` (`0x3fff`) | 2 bytes | `01xxxxxx xxxxxxxx` | `0x40 ..= 0x7f` |
| `16_384 ..= 1_073_741_823` (`0x3fff_ffff`) | 4 bytes | `10xxxxxx [3 bytes]` | `0x80 ..= 0xbf` |
| `1_073_741_824 ..= 0x3eff_ffff_ffff_ffff` | 8 bytes | `11xxxxxx [7 bytes]` | `0xc0 ..= 0xfe` |
| `0x3f00_0000_0000_0000 ..= u64::MAX` | 9 bytes | `11111111 [8-byte BE u64]` | `0xff` |

**Canonicality:** Every value must use its shortest encoding. Any overlong encoding
(such as `[0x40, 0x01]` for `1`, or `[0xff, 0x3e, 0xff, ...]` for `0x3eff_ffff_ffff_ffff`)
is rejected on decode with `BinError::NonCanonicalLength(value)`.

```rust
use bin_serialize::{BinError, BinSerialize, from_bytes, to_bytes};

// 1-, 2-, 4-, and 8-byte varint encodings verified through enum discriminants.
#[repr(u32)]
#[derive(Debug, PartialEq, BinSerialize)]
enum TagSample {
	Zero = 0,
	Max1B = 63,
	Min2B = 64,
	Max2B = 16_383,
	Min4B = 16_384,
	Max4B = 0x3fff_ffff,
	Min8B = 0x4000_0000,
}

assert_eq!(to_bytes(&TagSample::Zero), [0x00]);
assert_eq!(to_bytes(&TagSample::Max1B), [0x3f]);
assert_eq!(to_bytes(&TagSample::Min2B), [0x40, 0x40]);
assert_eq!(to_bytes(&TagSample::Max2B), [0x7f, 0xff]);
assert_eq!(to_bytes(&TagSample::Min4B), [0x80, 0x00, 0x40, 0x00]);
assert_eq!(to_bytes(&TagSample::Max4B), [0xbf, 0xff, 0xff, 0xff]);
assert_eq!(
	to_bytes(&TagSample::Min8B),
	[0xc0, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00],
);

// Non-canonical encodings across every multi-byte tier are rejected.
assert_eq!(
	from_bytes::<Vec<u8>>(&[0x40, 0x01]),
	Err(BinError::NonCanonicalLength(1)),
);
assert_eq!(
	from_bytes::<Vec<u8>>(&[0x80, 0x00, 0x3f, 0xff]),
	Err(BinError::NonCanonicalLength(0x3fff)),
);
assert_eq!(
	from_bytes::<Vec<u8>>(&[0xc0, 0, 0, 0, 0x3f, 0xff, 0xff, 0xff]),
	Err(BinError::NonCanonicalLength(0x3fff_ffff)),
);
assert_eq!(
	from_bytes::<Vec<u8>>(&[0xff, 0x3e, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
	Err(BinError::NonCanonicalLength(0x3eff_ffff_ffff_ffff)),
);
```

## 2. Primitives & Fixed-Width Standard Types

| Type | Width (bytes) | Wire Layout |
| --- | --- | --- |
| `()`, `PhantomData<T>`, `RangeFull` | `0` | Empty |
| `u8`, `i8` | `1` | Single byte |
| `u16`, `i16` | `2` | Little-endian two's complement |
| `u32`, `i32`, `f32` | `4` | Little-endian (`to_le_bytes`) |
| `u64`, `i64`, `f64`, `usize`, `isize` | `8` | Little-endian (`usize` as `u64`, `isize` as `i64`) |
| `u128`, `i128` | `16` | Little-endian |
| `NonZero*` | Same as inner | Same as inner integer; `0` rejected with `InvalidValue` |
| `bool` (scalar) | `1` | `0x00` (`false`) or `0x01` (`true`); others -> `InvalidBool` |
| `char` | `4` | `u32` LE Unicode scalar; surrogates / `> 0x10FFFF` -> `InvalidChar` |
| `Duration` | `12` | `[secs: u64 LE (8 B)][subsec_nanos: u32 LE (4 B)]`; `nanos >= 10^9` -> `InvalidValue` |
| `Ipv4Addr` | `4` | 4 octets `[a, b, c, d]` |
| `Ipv6Addr` | `16` | 16 octets in network order |
| `SocketAddrV4` | `6` | `[Ipv4Addr (4 B)][port: u16 LE (2 B)]` |
| `SocketAddrV6` | `26` | `[Ipv6Addr (16 B)][port: u16 LE][flowinfo: u32 LE][scope_id: u32 LE]` |
| `Range<T>`, `RangeInclusive<T>` | `2 * width(T)` | `[start: T][end: T]` |
| `RangeFrom<T>`, `RangeTo<T>`, `RangeToInclusive<T>` | `width(T)` | `[bound: T]` |
| `(A, B, ...)` (arity `1..=12`) | `sum(widths)` | `[field_0][field_1]...` |
| `[T; N]` (`T != bool, String`) | `N * width(T)` | `[elem_0][elem_1]...[elem_{N-1}]` (no length prefix) |

```text
Duration(0x0102_0304_0506_0708, 0x1122_3344):
+-----------------------------------------+---------------------+
| 08 07 06 05 04 03 02 01 (secs: u64 LE)  | 44 33 22 11 (ns LE) |
+-----------------------------------------+---------------------+

SocketAddrV4(10.20.30.40:8080):
+-----------------+------------+
| 0a 14 1e 28     | 90 1f      |
| Ipv4Addr (4 B)  | u16 LE     |
+-----------------+------------+
```

```rust
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;
use bin_serialize::{from_bytes, to_bytes};

let dur = Duration::new(0x0102_0304_0506_0708, 0x1122_3344);
assert_eq!(
	to_bytes(&dur),
	[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x44, 0x33, 0x22, 0x11],
);
assert_eq!(
	to_bytes(&SocketAddrV4::new(Ipv4Addr::new(10, 20, 30, 40), 0x1f90)),
	[10, 20, 30, 40, 0x90, 0x1f],
);
assert_eq!(to_bytes(&'🦀'), 0x0001_f980u32.to_le_bytes());
assert_eq!(from_bytes::<Duration>(&to_bytes(&dur)), Ok(dur));
```

## 3. Bit-Packed Booleans & Bitmaps

`[bool; N]`, `Vec<bool>`, and the tag bitmaps of `Vec<Option<T>>` and
`Vec<Result<T, E>>` pack 8 bits per byte, LSB-first:

```text
bits[0..N] packed into ceil(N / 8) bytes:

Byte 0:  [ b7 | b6 | b5 | b4 | b3 | b2 | b1 | b0 ]   (bit 0 is LSB)
Byte 1:  [  0 |  0 |  0 |  0 |  0 |  0 | b9 | b8 ]   (for N = 10; bits 10..15 MUST be 0)

[bool; N]:  [ bitmap (ceil(N / 8) bytes) ]                  (no length prefix)
Vec<bool>:  [ varint count ][ bitmap (ceil(count / 8) B) ]
```

Non-zero unused high bits in the final byte are rejected with `BinError::InvalidValue`.

```rust
use bin_serialize::{BinError, from_bytes, to_bytes};

let bits = [true, false, false, true, false, true, false, false, true];
assert_eq!(to_bytes(&bits), [0b0010_1001, 0b0000_0001]);
assert_eq!(to_bytes(&bits.to_vec()), [9, 0b0010_1001, 0b0000_0001]);

// Setting unused bit 9 (0b0000_0010 in byte 1) is rejected.
assert!(matches!(
	from_bytes::<Vec<bool>>(&[9, 0b0010_1001, 0b0000_0011]),
	Err(BinError::InvalidValue { .. })
));
```

## 4. Strings, Raw Bytes, Smart Pointers & `Cow`

```text
String / str / Box<str> / Arc<str> / Rc<str> / Cow<'_, str>:
+-------------------+----------------------+
| varint byte_len   | UTF-8 bytes          |
+-------------------+----------------------+

Vec<u8> / [u8] / Box<[u8]> / Arc<[u8]> / Rc<[u8]> / Cow<'_, [u8]>:
+-------------------+----------------------+
| varint count      | raw bytes            |
+-------------------+----------------------+

Vec<String> (columnar):
+--------------+--------------------------+--------------------------+
| varint count | varint len_0 .. len_{n-1}| concatenated UTF-8 bytes |
+--------------+--------------------------+--------------------------+

[String; N] (columnar, no outer count):
+--------------------------+--------------------------+
| varint len_0 .. len_{N-1}| concatenated UTF-8 bytes |
+--------------------------+--------------------------+
```

Standalone `Box<T>`, `Arc<T>`, and `Rc<T>` values serialize identically to `T` with
zero framing bytes. However, non-zero-width smart pointers classify as
`WireWidth::Variable` (so derived structs place them after fixed fields), and
`Vec<Box<T>>`, `Vec<Arc<T>>`, `Vec<Rc<T>>`, `Vec<Cow<'_, str>>`, and
`Vec<Cow<'_, [T]>>` encode row-by-row (`[varint count][elem_0]...[elem_{n-1}]`)
rather than using `T`'s columnar layout.

```rust
use bin_serialize::{from_bytes, to_bytes};

assert_eq!(to_bytes("hi"), [2, b'h', b'i']);
assert_eq!(
	to_bytes(&vec![String::from("ab"), String::new(), String::from("z")]),
	[3, 2, 0, 1, b'a', b'b', b'z'],
);
assert_eq!(
	to_bytes(&[String::from("ab"), String::from("z")]),
	[2, 1, b'a', b'b', b'z'],
);
assert_eq!(
	from_bytes::<Vec<String>>(&[3, 2, 0, 1, b'a', b'b', b'z']),
	Ok(vec![String::from("ab"), String::new(), String::from("z")]),
);
```

## 5. Tagged Standard Types (`Option`, `Result`, `IpAddr`, `SocketAddr`)

### Single Values

```text
Option<T>:
  None    => [ 0x00 ]
  Some(v) => [ 0x01 ][ v ]

Result<T, E>:
  Ok(v)   => [ 0x00 ][ v ]
  Err(e)  => [ 0x01 ][ e ]

IpAddr:
  V4(ip)  => [ 0x00 ][ Ipv4Addr (4 B) ]
  V6(ip)  => [ 0x01 ][ Ipv6Addr (16 B) ]

SocketAddr:
  V4(s4)  => [ 0x00 ][ SocketAddrV4 (6 B) ]
  V6(s6)  => [ 0x01 ][ SocketAddrV6 (26 B) ]
```

### Columnar Sequences (`Vec<Option<T>>`, `Vec<Result<T, E>>`)

```text
Vec<Option<T>>:
+--------------+------------------------------+------------------------------------+
| varint count | presence bitmap (ceil(n/8)B) | T column for Some items only       |
|              | bit i: 0 = None, 1 = Some    | (no inner count prefix)            |
+--------------+------------------------------+------------------------------------+

Vec<Result<T, E>>:
+--------------+------------------------------+-------------------+----------------+
| varint count | tag bitmap (ceil(n/8) B)     | T column (Ok)     | E column (Err) |
|              | bit i: 0 = Ok, 1 = Err       | (omitted if 0 Ok) | (omitted if 0) |
+--------------+------------------------------+-------------------+----------------+
```

```rust
use std::net::{IpAddr, Ipv4Addr};
use bin_serialize::{from_bytes, to_bytes};

assert_eq!(to_bytes(&Option::<u16>::None), [0]);
assert_eq!(to_bytes(&Some(0x0201u16)), [1, 1, 2]);
assert_eq!(to_bytes(&Ok::<u8, u16>(7)), [0, 7]);
assert_eq!(to_bytes(&Err::<u8, u16>(0x0201)), [1, 1, 2]);
assert_eq!(to_bytes(&IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))), [0, 1, 2, 3, 4]);

// Vec<Result<u8, u16>>: [Ok(5), Err(0x0201), Ok(9)]
// bitmap: bit0=0 (Ok), bit1=1 (Err), bit2=0 (Ok) => 0b0000_0010 = 0x02
let results = vec![Ok::<u8, u16>(5), Err(0x0201), Ok(9)];
let wire = to_bytes(&results);
assert_eq!(wire, [3, 0b0000_0010, 5, 9, 0x01, 0x02]);
assert_eq!(from_bytes::<Vec<Result<u8, u16>>>(&wire), Ok(results));
```

## 6. Nested Sequences & Standard Collections

Every `Vec` in the sequence layouts can also be a `VecDeque` or `LinkedList`.
For example, `Vec<VecDeque<LinkedList<T>>>` has the same bytes as
`Vec<Vec<Vec<T>>>` with the same elements and row boundaries.

```text
Vec<Vec<T>> (columnar):
+--------------------+-------------------------------+-------------------------------+
| varint outer_count | varint len_0 .. len_{outer-1} | flattened T column            |
|                    |                               | for sum(len_i) elements       |
+--------------------+-------------------------------+-------------------------------+

HashSet<T, S> / BTreeSet<T>:
+--------------+----------+----------+-----+--------------+
| varint count | elem_0   | elem_1   | ... | elem_{n-1}   |
+--------------+----------+----------+-----+--------------+

HashMap<K, V, S> / BTreeMap<K, V>:
+--------------+-------+-------+-------+-------+-----+
| varint count | key_0 | val_0 | key_1 | val_1 | ... |
+--------------+-------+-------+-------+-------+-----+
```

```rust
use std::collections::BTreeMap;
use bin_serialize::{from_bytes, to_bytes};

let nested = vec![vec![10u16, 20], vec![], vec![30]];
assert_eq!(to_bytes(&nested), [3, 2, 0, 1, 10, 0, 20, 0, 30, 0]);
assert_eq!(from_bytes::<Vec<Vec<u16>>>(&to_bytes(&nested)), Ok(nested));

let map = BTreeMap::from([(String::from("a"), 7u16), (String::from("bc"), 9u16)]);
assert_eq!(to_bytes(&map), [2, 1, b'a', 7, 0, 2, b'b', b'c', 9, 0]);
```

## 7. Structs & Tuples

Code declaration order versus wire layout:

```rust
# use bin_serialize::{BinSerialize, to_bytes};
// Default (partitioned + columnar):
#[derive(BinSerialize)]
struct Row {
	name: String, // variable (declared 1st, wire 3rd)
	id: u16,      // fixed    (declared 2nd, wire 1st)
	active: bool, // fixed    (declared 3rd, wire 2nd)
}

// Fixed (declaration order + row-major):
#[derive(BinSerialize)]
#[bin_serialize(fixed)]
struct FixedRow {
	id: u16,      // fixed    (wire 1st)
	active: bool, // fixed    (wire 2nd)
}
# let _ = (to_bytes(&Row { name: "x".into(), id: 1, active: true }), to_bytes(&FixedRow { id: 1, active: true }));
```

```text
Single Row (partitioned: fixed fields first, then variable fields):
+------------+--------------+------------------+
| id: u16 LE | active: bool | name: String     |
| 2 B        | 1 B          | [len][UTF-8]     |
+------------+--------------+------------------+

Vec<Row> (columnar, same partitioned field order, no inner count prefixes):
+--------------+------------------+-----------------------+-----------------------------+
| varint count | id col (2*n B)   | active bitmap         | name col                    |
|              | [id_0..id_{n-1}] | (ceil(n/8) B, packed) | [len_0..len_{n-1}][UTF-8]   |
+--------------+------------------+-----------------------+-----------------------------+

Vec<FixedRow> (row-major, declaration order):
+--------------+------------------------+------------------------+
| varint count | row 0: [id_0][act_0]   | row 1: [id_1][act_1]   | ...
+--------------+------------------------+------------------------+

Vec<(A, B)> (columnar, tuple element order):
+--------------+------------------+------------------+
| varint count | A column (n)     | B column (n)     |
+--------------+------------------+------------------+
```

```rust
use bin_serialize::{BinSerialize, from_bytes, to_bytes};

#[derive(Debug, PartialEq, BinSerialize)]
struct Row {
	name: String,
	id: u16,
	active: bool,
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedRow {
	id: u16,
	active: bool,
}

// Single Row: id=0x0001, active=true, name="hi"
let r0 = Row { name: String::from("hi"), id: 1, active: true };
let r1 = Row { name: String::from("z"), id: 2, active: false };
assert_eq!(to_bytes(&r0), [1, 0, 1, 2, b'h', b'i']);

// Vec<Row>: [count=2] [id: 1, 2] [active bitmap: 0b01] [name lens: 2, 1] [b"hiz"]
let rows = vec![r0, r1];
assert_eq!(
	to_bytes(&rows),
	[2, 1, 0, 2, 0, 0b0000_0001, 2, 1, b'h', b'i', b'z'],
);
assert_eq!(from_bytes::<Vec<Row>>(&to_bytes(&rows)), Ok(rows));

// Vec<FixedRow>: [count=2] [row0: id=1, act=1] [row1: id=2, act=0]
let fixed = vec![
	FixedRow { id: 1, active: true },
	FixedRow { id: 2, active: false },
];
assert_eq!(to_bytes(&fixed), [2, 1, 0, 1, 2, 0, 0]);
assert_eq!(from_bytes::<Vec<FixedRow>>(&to_bytes(&fixed)), Ok(fixed));
```

## 8. Derived Enums

### Single Value

```text
Enum variant:
+---------------+----------+----------+-----+
| varint tag    | field_0  | field_1  | ... |
+---------------+----------+----------+-----+
```

### Sequences (`Vec<Enum>`)

```text
Vec<UnitEnum>:
+--------------+-------------------------------+
| varint count | varint tag_0 .. tag_{count-1} |
+--------------+-------------------------------+

Vec<PayloadEnum>:
+--------------+-----------------------+---------------------------+---------------------------+
| varint count | tag_0 .. tag_{n-1}    | variant 0 field columns   | variant 1 field columns   |
|              | (varints)             | (omitted if count_0 == 0) | (omitted if count_1 == 0) |
+--------------+-----------------------+---------------------------+---------------------------+
```

Within each payload variant that occurs `k > 0` times, each of its fields is encoded
as a contiguous column of length `k` (with no inner count prefix) in the variant's
declaration order. Variants with `0` occurrences emit no payload bytes.

```rust
use bin_serialize::{BinSerialize, from_bytes, to_bytes};

#[repr(u8)]
#[derive(Debug, PartialEq, BinSerialize)]
enum Event {
	Start(u8) = 2,
	// Explicit tag 64 encodes as 2-byte varint [0x40, 0x40].
	Resize { w: u16, h: u16 } = 64,
	Stop = 1,
}

// Single values:
assert_eq!(to_bytes(&Event::Start(7)), [2, 7]);
assert_eq!(to_bytes(&Event::Resize { w: 10, h: 20 }), [0x40, 0x40, 10, 0, 20, 0]);
assert_eq!(to_bytes(&Event::Stop), [1]);

// Vec<Event>: tags appear in row order; payload columns follow DECLARATION order
// (Start first, then Resize::w, Resize::h). Stop has no payload column.
let events = vec![
	Event::Stop,
	Event::Resize { w: 10, h: 20 },
	Event::Start(7),
	Event::Resize { w: 30, h: 40 },
];
let wire = to_bytes(&events);
assert_eq!(
	wire,
	[
		4,                  // count = 4
		1, 0x40, 0x40, 2, 0x40, 0x40, // tags: Stop(1), Resize(64), Start(2), Resize(64)
		7,                  // Start.0 column (1 item)
		10, 0, 30, 0,       // Resize.w column (2 items)
		20, 0, 40, 0,       // Resize.h column (2 items)
	],
);
assert_eq!(from_bytes::<Vec<Event>>(&wire), Ok(events));
```
