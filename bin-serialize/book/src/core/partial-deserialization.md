# Partial Deserialization

One of `bin-serialize`'s core features is reading a single field, a single column, or
a single sequence element straight from serialized bytes without decoding the rest of
the message.

## Field Accessors (`deserialize_<field>`)

For every active field of a named struct, `#[derive(BinSerialize)]` generates a pair
of associated functions:

- `T::deserialize_<field>(bytes: &[u8]) -> BinResult<FieldType>`
- `T::deserialize_<field>_with(bytes: &[u8], options: DecodeOptions) -> BinResult<FieldType>` (see [Untrusted Input & Resource Budgets](../advanced/untrusted-input.md) for `DecodeOptions`)

Each accessor inherits the narrower of the struct's visibility and the field's
visibility, so private fields never leak public accessors.

```rust
use bin_serialize::{BinSerialize, DecodeOptions, to_bytes};

#[derive(Debug, PartialEq, BinSerialize)]
struct Event {
	payload: String,
	id: u64,
	severity: u8,
	tags: Vec<String>,
}

let event = Event {
	payload: String::from("connection reset by peer"),
	id: 9001,
	severity: 3,
	tags: vec![String::from("net"), String::from("retry")],
};
let bytes = to_bytes(&event);

assert_eq!(Event::deserialize_id(&bytes), Ok(9001));
assert_eq!(Event::deserialize_severity(&bytes), Ok(3));
assert_eq!(Event::deserialize_tags(&bytes), Ok(event.tags.clone()));
assert_eq!(
	Event::deserialize_payload_with(&bytes, DecodeOptions::DEFAULT),
	Ok(event.payload.clone()),
);
```

Because default structs place all fixed-width fields before variable-width fields,
fixed-width field reads are **O(1)** in bytestream traversal and read only the target
field's bytes. A fixed-width field takes the same work to read whether the trailing
variable-width fields are 10 bytes or 10 megabytes:

```rust
use bin_serialize::{BinSerialize, to_bytes};

#[derive(BinSerialize)]
struct Envelope {
	body: Vec<u8>,
	message_id: u64,
	version: u16,
}

let small = to_bytes(&Envelope {
	body: vec![0u8; 8],
	message_id: 7,
	version: 2,
});
let large = to_bytes(&Envelope {
	body: vec![0u8; 64 * 1024],
	message_id: 7,
	version: 2,
});

// `message_id` (0..8) and `version` (8..10) precede `body` on the wire.
// Even slicing to the 10-byte fixed prefix is enough to read them.
assert_eq!(Envelope::deserialize_version(&small[..10]), Ok(2));
assert_eq!(Envelope::deserialize_version(&large[..10]), Ok(2));
```

Variable-width fields do *not* share this O(1) property: reading `tags` in `Event`
above skips the fixed prefix in O(1) and then structurally skips `payload` before
decoding `tags`.

## Column Accessors (`deserialize_column_<field>`)

Default (non-fixed) named structs serialize `Vec<Self>` in columnar layout—each active
field is stored contiguously across all rows. For these structs,
`#[derive(BinSerialize)]` also generates:

- `T::deserialize_column_<field>(bytes: &[u8]) -> BinResult<Vec<FieldType>>`
- `T::deserialize_column_<field>_with(bytes: &[u8], options: DecodeOptions) -> BinResult<Vec<FieldType>>`

Column accessors let you partially deserialize one column across an entire serialized
`Vec<T>` without allocating or decoding any of the other columns:

```rust
use bin_serialize::{BinSerialize, to_bytes};

#[derive(BinSerialize)]
struct MetricRow {
	host: String,
	timestamp_ms: u64,
	cpu_pct: f32,
	labels: Vec<String>,
}

let rows = vec![
	MetricRow {
		host: String::from("web-1"),
		timestamp_ms: 1_700_000_001,
		cpu_pct: 42.5,
		labels: vec![String::from("prod")],
	},
	MetricRow {
		host: String::from("web-2"),
		timestamp_ms: 1_700_000_002,
		cpu_pct: 17.25,
		labels: vec![String::from("prod"), String::from("canary")],
	},
];

let bytes = to_bytes(&rows);

// Read only `cpu_pct` across all rows without touching `host` or `labels`.
assert_eq!(MetricRow::deserialize_column_cpu_pct(&bytes), Ok(vec![42.5, 17.25]));

// Fixed columns (`timestamp_ms`, `cpu_pct`) come before variable columns (`host`, `labels`),
// so skipping past fixed columns is O(1) regardless of row count.
assert_eq!(
	MetricRow::deserialize_column_host(&bytes),
	Ok(vec![String::from("web-1"), String::from("web-2")]),
);
```

> **Note:** `#[bin_serialize(fixed)]` structs encode `Vec<Self>` row-by-row rather
> than column-by-column, so they generate scalar accessors only (no
> `deserialize_column_<field>`).

Always match the accessor to what was encoded: `MetricRow::deserialize_cpu_pct` reads
a single `MetricRow`, while `MetricRow::deserialize_column_cpu_pct` reads a serialized
`Vec<MetricRow>`.

## Indexing into Sequences (`deserialize_vec_element`)

To decode a single element at `index` from a serialized `Vec<T>` without materializing
the whole vector, use `deserialize_vec_element`
(or `deserialize_vec_element_with`):

```rust
use bin_serialize::{
	BinError, BinSerialize, DecodeOptions, deserialize_vec_element,
	deserialize_vec_element_with, to_bytes,
};

#[derive(Debug, Clone, PartialEq, BinSerialize)]
struct Entry {
	id: u32,
	name: String,
}

let entries = vec![
	Entry { id: 10, name: String::from("first") },
	Entry { id: 20, name: String::from("second") },
	Entry { id: 30, name: String::from("third") },
];
let bytes = to_bytes(&entries);

assert_eq!(deserialize_vec_element::<Entry>(&bytes, 1), Ok(entries[1].clone()));
assert_eq!(
	deserialize_vec_element_with::<Entry>(&bytes, 2, DecodeOptions::DEFAULT),
	Ok(entries[2].clone()),
);
assert_eq!(
	deserialize_vec_element::<Entry>(&bytes, 3),
	Err(BinError::IndexOutOfBounds { index: 3, len: 3 }),
);
```

How much of the wire buffer `deserialize_vec_element` touches depends on `T`'s
sequence algorithm:

- **Fixed-width types:** checks total column length, then jumps directly
  to element `index` in O(1).
- **Columnar types (`String`, `Option<T>`, `Result<T, E>`, `Vec<T>`, derived structs
  and enums):** reads column headers/lengths/bitmaps to locate row `index` and decodes
  only that row's slice of each column.
- **Other types:** skips elements `0..index`, then
  decodes element `index` and stops without reading the tail.

## Customizing Generated Accessors

Two field-level attributes control accessor generation on named structs:

- `#[bin_serialize(accessor = "name")]` — renames generated accessors to
  `deserialize_name` / `deserialize_name_with` (and `deserialize_column_name` /
  `deserialize_column_name_with` for non-fixed structs). Useful for resolving
  collisions (for example, between fields `column_x` and `x`) or exposing a cleaner
  API name.
- `#[bin_serialize(no_accessor)]` — suppresses accessor generation for that field
  while keeping the field in the wire format.

Neither attribute can be combined with `#[bin_serialize(skip)]` (skipped fields are
not on the wire) or used on tuple structs.

```rust
use bin_serialize::{BinSerialize, to_bytes};

#[derive(BinSerialize)]
struct Record {
	#[bin_serialize(accessor = "record_id")]
	id: u32,
	#[bin_serialize(no_accessor)]
	internal_tag: u16,
	r#type: u8, // raw identifiers strip `r#` -> `deserialize_type`
}

let bytes = to_bytes(&Record {
	id: 42,
	internal_tag: 7,
	r#type: 1,
});

assert_eq!(Record::deserialize_record_id(&bytes), Ok(42));
assert_eq!(Record::deserialize_type(&bytes), Ok(1));
```

## Partial Validation Caveat

Partial reads (`deserialize_<field>`, `deserialize_column_<field>`,
`deserialize_vec_element`, and `wire_len` / `wire_len_with`, which measure the
byte length of one value at the start of a slice by structurally skipping it)
validate **only** the bytes and structural framing they actually read or skip
through:

- Trailing bytes after the partially deserialized field or column are ignored.
- Unread fields, unread columns, and skipped leaf payloads (such as UTF-8, `bool`,
  `char`, `NonZero*`, or `Duration` invariants under `wire_len`) are **not**
  validated.
- Skipping `Vec<bool>` or `[bool; N]` uses the element count alone, so unused
  bits in the last byte are unchecked. Skipping an `Option` or `Result` column
  reads the tags to count payloads and checks the tag bitmap's padding.

When full-message integrity is required on untrusted input, decode the entire message
with `from_bytes` (or `from_bytes_with`) instead.
