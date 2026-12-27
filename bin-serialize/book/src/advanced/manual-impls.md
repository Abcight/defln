# Manual Implementations & Algorithms

## Prefer `#[derive(BinSerialize)]` Whenever Possible

Before writing a manual `BinSerialize` implementation, check whether you can avoid it:

- Wrap foreign or validated fields in a small derived struct, or validate after
  decoding a derived raw representation.
- Use `#[bin_serialize(skip)]` for transient runtime state that reconstructs via
  `Default`.
- Use `#[bin_serialize(bound = "...")]` when generic bounds are the only friction.

Manual implementations come with a big cost: **you own every wire and budgeting invariant by hand.** Every method (`WIRE_WIDTH`,
   `serialize`, `serialized_len`, `skip`, `deserialize`, and optionally `FixedWidth`)
   must stay in lockstep as the type evolves.

Reach for a manual impl only when you genuinely need custom wire encoding or
type-level invariants enforced during deserialization (for example, a domain-validated
newtype or a custom container).

## Breaking a Contract Is Not `unsafe`

Both `bin-serialize` and `bin-serialize-derive` enforce `#![forbid(unsafe_code)]`, so
`BinSerialize` and `FixedWidth` are safe traits. Breaking one of their contracts will
**not** cause undefined behavior or memory unsafety.

Instead, a broken contract introduces **silent bugs and corrupted decode paths** that
can be much harder to spot than a crash:

- If `skip` advances by a different number of bytes than `deserialize`, field
  accessors (`deserialize_<field>`), `wire_len`, `deserialize_vec_element`, and
  `#[bin_serialize(par)]` pre-scans will read from the wrong offset—either failing
  with baffling errors or silently decoding unrelated bytes as valid values.
- If `WIRE_WIDTH` claims `WireWidth::fixed(n)` but `serialize` writes `m != n` bytes,
  struct partitioning, fixed region decoding, and bulk encoders will misalign or
  reject valid payloads.
- If `deserialize` reads nested bytes via `from_bytes_prefix(reader.rest())` instead
  of reading through `reader`, the caller's recursion depth, memory budget, and
  zero-width limit are silently bypassed.
- If a custom `FixedWidth` type overrides `decode_region` with logic that differs
  from `deserialize`, `from_bytes` and `decode_region_with` (which route through
  `deserialize`) will behave differently from `decode_region`.

## Contracts & Invariants to Uphold

1. **`WIRE_WIDTH` must be exact:**
   - `WireWidth::Zero` iff every serialized value writes `0` bytes.
   - `WireWidth::Fixed(n)` (constructed via `WireWidth::fixed(width)` for non-zero
     `width`) iff every serialized value writes *exactly* `width` bytes.
   - `WireWidth::Variable` otherwise. Every variable-width value **must** consume at
     least 1 byte on decode and skip; consuming 0 bytes in a scanning sequence fails
     with `BinError::InvalidValue` (`"zero-byte values require WIRE_WIDTH = WireWidth::Zero"`).
   - Every `FixedWidth` impl must set `WIRE_WIDTH = WireWidth::fixed(n)`. Setting
     `WireWidth::Variable` on a `FixedWidth` type causes a compile-time error.
2. **Choose the right algorithm associated types:**
   - `BinarySequenceAlgorithm` is sealed; manual `BinSerialize` implementations pick
     one of the two public choices:
     - `type SequenceAlgorithm = FixedSequenceAlgorithm;` for `FixedWidth` types, or
     - `type SequenceAlgorithm = ScanningSequenceAlgorithm;` for variable-width types.
   - `type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;`
3. **Keep `serialize`, `serialized_len`, `skip`, and `deserialize` consistent:**
   - `serialize(&self, buffer)` must be infallible and **append** to `buffer` without
     clearing existing bytes.
   - `serialized_len(&self)` must return the exact byte count `serialize` writes.
     Fixed-width types inherit an O(1) default; **variable-width types should always
     override `serialized_len`**, because the default allocates a temporary `Vec<u8>`
     and serializes into it.
   - `skip(reader)` must consume the exact same bytes as `deserialize(reader)` while
     enforcing recursion depth and zero-width limits. Fixed-width types inherit an
     O(1) default; for variable-width types, **omitting `skip` is a compile-time
     error**.
   - For `FixedWidth`, `encode_region` must produce byte-for-byte identical output to
     `serialize`, and you should put your decode logic in `BinSerialize::deserialize`
     (leaving `decode_region` / `decode_region_with` at their defaults).
4. **Respect the reader's `DecodeOptions` budget:**
   - Always decode nested fields through the provided `reader: &mut BinReader<'_>`.
   - Wrap recursive or container decoding in `let mut guard = reader.enter_nested()?;`
     and read through `&mut guard`.
   - Charge memory **before** allocating with `reader.charge_memory(bytes)?` or
     `reader.alloc_vec::<T>(count)?`.
   - For custom length-prefixed sequences, prefer delegating serialization and
     deserialization to `Vec<T>` or `[T]` so canonical varint framing stays in sync.
     When decoding an existing `bin-serialize` sequence stream directly, read its
     count with `reader.read_collection_len::<T>()?`, which checks minimum remaining
     wire bytes, charges zero-width work, and returns a `SafeCount` (exposing
     `.len()` and `.initial_capacity()`).

## Tricks That Make Manual Impls Manageable

- **Delegate to an existing wire type:** Serialize/deserialize through an underlying
  `FixedWidth` primitive, tuple, or private `#[derive(BinSerialize)]` helper struct,
  then apply your domain validation on decode. This automatically guarantees that
  `serialize`, `serialized_len`, `skip`, and `WIRE_WIDTH` agree.
- **Let `FixedWidth` inherit its defaults:** When `WIRE_WIDTH` is `WireWidth::fixed(n)`,
  `BinSerialize::serialized_len`, `BinSerialize::skip`, `FixedWidth::encode_region`,
  and `FixedWidth::decode_region` all have correct default implementations.
- **Use `reader.read()` for type inference:** `BinReader::read::<T>()` decodes any
  `T: BinSerialize<DeserTarget = T>` with less boilerplate, and `DepthGuard` derefs
  to `BinReader` so you can call `guard.read()` directly.

## Example 1: Validated Fixed-Width Newtype

Delegating to `u8` keeps a fixed-width manual impl minimal while still enforcing a
domain invariant (`0..=100`) and working inside `#[bin_serialize(fixed)]` structs and
`Vec<Percent>`:

```rust
use bin_serialize::{
	BinError, BinReader, BinResult, BinSerialize, FixedSequenceAlgorithm, FixedWidth,
	StandardArrayAlgorithm, WireWidth, from_bytes, to_bytes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Percent(u8);

impl Percent {
	fn new(value: u8) -> Option<Self> {
		(value <= 100).then_some(Self(value))
	}
}

impl BinSerialize for Percent {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = u8::WIRE_WIDTH; // WireWidth::fixed(1)

	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.0.serialize(buffer);
	}

	// `serialized_len` and `skip` are inherited in O(1) from WIRE_WIDTH.

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		let raw: u8 = reader.read()?;
		Self::new(raw).ok_or(BinError::InvalidValue {
			type_name: std::any::type_name::<Self>(),
			detail: "percent must be in 0..=100",
		})
	}
}

// `encode_region`, `decode_region`, and `decode_region_with` are inherited.
impl FixedWidth for Percent {}

#[derive(Debug, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed)]
struct Progress {
	task_id: u32,
	done: Percent,
}

let p = Progress {
	task_id: 7,
	done: Percent::new(85).unwrap(),
};
let bytes = to_bytes(&p);
assert_eq!(from_bytes::<Progress>(&bytes), Ok(p));

// Invalid domain values fail cleanly on decode (including inside Vec and regions).
assert!(matches!(
	from_bytes::<Percent>(&[101]),
	Err(BinError::InvalidValue { .. })
));
assert!(matches!(
	Percent::decode_region(&[255]),
	Err(BinError::InvalidValue { .. })
));
```

## Example 2: Variable-Width Custom Container

A variable-width type must implement `skip`, should override `serialized_len`, and
must participate in `BinReader`'s recursion and memory budgets. Notice how delegating
to `String` and `Vec<u16>` (via `reader.read()` and `enter_nested()`) keeps the wire
layout and budgeting clean:

```rust
use bin_serialize::{
	BinError, BinReader, BinResult, BinSerialize, DecodeOptions,
	ScanningSequenceAlgorithm, StandardArrayAlgorithm, WireWidth, from_bytes,
	from_bytes_with, to_bytes, wire_len,
};

/// A tag that must have a non-empty name and sorted, deduplicated IDs.
#[derive(Debug, PartialEq, Eq)]
struct TagGroup {
	name: String,
	ids: Vec<u16>,
}

impl BinSerialize for TagGroup {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.name.serialize(buffer);
		self.ids.serialize(buffer);
	}

	fn serialized_len(&self) -> usize {
		self.name.serialized_len() + self.ids.serialized_len()
	}

	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		let mut guard = reader.enter_nested()?;
		String::skip(&mut guard)?;
		Vec::<u16>::skip(&mut guard)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		let mut guard = reader.enter_nested()?;
		let name: String = guard.read()?;
		if name.is_empty() {
			return Err(BinError::InvalidValue {
				type_name: std::any::type_name::<Self>(),
				detail: "tag group name must not be empty",
			});
		}
		let mut ids: Vec<u16> = guard.read()?;
		ids.sort_unstable();
		ids.dedup();
		Ok(Self { name, ids })
	}
}

let group = TagGroup {
	name: String::from("critical"),
	ids: vec![1, 4, 9],
};
let bytes = to_bytes(&group);

// `serialized_len`, `wire_len`, and round-trip all agree.
assert_eq!(group.serialized_len(), bytes.len());
assert_eq!(wire_len::<TagGroup>(&bytes), Ok(bytes.len()));
assert_eq!(from_bytes::<TagGroup>(&bytes), Ok(group));

// Budgets propagate into the nested String and Vec reads automatically.
assert_eq!(
	from_bytes_with::<TagGroup>(&bytes, DecodeOptions::DEFAULT.with_max_memory_bytes(4)),
	Err(BinError::MemoryLimitExceeded),
);
assert_eq!(
	from_bytes_with::<TagGroup>(&bytes, DecodeOptions::DEFAULT.with_max_recursion_depth(0)),
	Err(BinError::MaxDepthExceeded),
);

// Domain validation rejects empty names.
let bad = [0u8, 0u8]; // empty String + empty Vec<u16>
assert!(matches!(
	from_bytes::<TagGroup>(&bad),
	Err(BinError::InvalidValue { .. })
));
```
