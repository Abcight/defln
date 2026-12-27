# Schema Evolution & Reflection

`bin-serialize` intentionally omits field names and schema descriptors from the wire
to stay compact. When you need forward-compatible schema upgrades or runtime field
inspection, two opt-in derive macros, `BinVersioned` and `BinReflect` (plus the
combined `BinFormat` derive), cover those use cases without bloating the wire format.

## Schema Evolution with `#[derive(BinVersioned)]`

The idiomatic way to evolve a persisted schema in `bin-serialize` is to wrap schema
revisions in a versioned enum and derive both `BinSerialize` and `BinVersioned`:

- Each variant must be a single-field tuple variant holding one version payload
  (`V1(SchemaV1)`, `V2(SchemaV2)`, `V3(SchemaV3)`).
- `#[derive(BinVersioned)]` generates `BinVersioned::latest(self) -> Self::Latest`
  by chaining `From` conversions sequentially from each variant to the next
  (`V1 -> V2 -> V3`).
- `type Latest` defaults to the last variant's payload type, or can be asserted
  explicitly with `#[bin_versioned(latest = SchemaV3)]`.
- Generic enums also support `#[bin_versioned(bound = "...")]` and
  `#[bin_versioned(crate = path)]`.

### Why Appending Variants Is Wire-Compatible

Single enum values encode `[varint tag][payload]`, and `Vec<Enum>` sequences encode
`[count][tags...][variant 0 columns (if count > 0)][variant 1 columns (if count > 0)]...`
in declaration order. Variants with zero occurrences write zero bytes.

As long as you:

1. Never renumber or remove existing variant tags,
2. Never change the wire layout of historical version structs, and
3. Only **append** new variants at the end (preserving the relative declaration order
   of payload variants),

bytes written by an older version, both single records and `Vec<Versioned>` batches, decode
cleanly into the newer enum and upgrade in one call to `.latest()`.

### End-to-End Migration Example

```rust
use bin_serialize::{BinSerialize, BinVersioned, from_bytes, to_bytes};

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct LevelV1 {
	name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct LevelV2 {
	name: String,
	tile_size: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct LevelV3 {
	name: String,
	tile_size: u16,
	layer_count: u8,
}

impl From<LevelV1> for LevelV2 {
	fn from(v1: LevelV1) -> Self {
		Self {
			name: v1.name,
			tile_size: 16,
		}
	}
}

impl From<LevelV2> for LevelV3 {
	fn from(v2: LevelV2) -> Self {
		Self {
			name: v2.name,
			tile_size: v2.tile_size,
			layer_count: 1,
		}
	}
}

// Historical writer only knew about V1.
#[derive(BinSerialize)]
enum OldLevel {
	V1(LevelV1),
}

// Current reader appends V2 and V3 and derives BinVersioned.
#[derive(Debug, PartialEq, Eq, BinSerialize, BinVersioned)]
#[bin_versioned(latest = LevelV3)]
enum VersionedLevel {
	V1(LevelV1),
	V2(LevelV2),
	V3(LevelV3),
}

// Migrate a single historical value.
let old_single = to_bytes(&OldLevel::V1(LevelV1 {
	name: String::from("intro"),
}));

let upgraded: LevelV3 = from_bytes::<VersionedLevel>(&old_single)
	.unwrap()
	.latest();

assert_eq!(
	upgraded,
	LevelV3 {
		name: String::from("intro"),
		tile_size: 16,
		layer_count: 1,
	}
);

// Migrate a whole columnar Vec written by the historical schema.
let old_batch = to_bytes(&vec![
	OldLevel::V1(LevelV1 { name: String::from("one") }),
	OldLevel::V1(LevelV1 { name: String::from("two") }),
]);

let upgraded_batch: Vec<LevelV3> = from_bytes::<Vec<VersionedLevel>>(&old_batch)
	.unwrap()
	.into_iter()
	.map(BinVersioned::latest)
	.collect();

assert_eq!(upgraded_batch.len(), 2);
assert_eq!(upgraded_batch[1].name, "two");
assert_eq!(upgraded_batch[1].tile_size, 16);
assert_eq!(upgraded_batch[1].layer_count, 1);
```

## Runtime Reflection with `BinReflect` and `BinFormat`

`#[derive(BinReflect)]` implements the `BinReflect` trait, giving you indexed
field/variant metadata and binary get/set access without writing boilerplate match
arms. `#[derive(BinFormat)]` is a convenience macro that derives both `BinSerialize`
and `BinReflect` (matching the `BinFormat: BinSerialize + BinReflect` supertrait).

`BinReflect` provides:

- `T::field_count() -> usize` — number of reflected fields (structs) or variants
  (enums).
- `T::field_name(index) -> Option<&'static str>` — field or variant name (raw
  identifiers strip `r#`; tuple struct fields use `"0"`, `"1"`, ...).
- `T::field_type_name(index) -> Option<&'static str>` — stringified Rust field type
  for structs, or qualified `module::Enum::Variant` path for enums.
- `self.active_variant() -> Option<usize>` — `None` for structs, `Some(variant_index)`
  for enums.
- `self.get_field(index, &mut buffer)` — appends the serialized field (or active
  variant's fields) to `buffer` **without clearing** existing bytes.
- `self.set_field(index, data)` / `self.set_field_with(index, data, options)` —
  decodes `data` and updates the struct field (or switches an enum to that variant).

### Struct Reflection Example

Use `#[bin_reflect(skip)]` on struct fields you want to hide from reflection. Skipped
fields are omitted from `field_count()` and compact the indices of subsequent fields.
`#[bin_reflect(skip)]` is independent of `#[bin_serialize(skip)]` (even under
`#[derive(BinFormat)]`), so omit a field from both when it does not implement
`BinSerialize`. Like the other derives, `#[bin_reflect(...)]` also supports
`bound = "..."` and `crate = path` (see rustdoc for details).

```rust
use bin_serialize::{
	BinError, BinFormat, BinReflect, BinReflectError, DecodeOptions, from_bytes,
	to_bytes,
};

#[derive(Debug, PartialEq, BinFormat)]
struct Player {
	id: u32,
	name: String,
	#[bin_serialize(skip)]
	#[bin_reflect(skip)]
	session_token: Option<String>,
}

assert_eq!(Player::field_count(), 2);
assert_eq!(Player::field_name(0), Some("id"));
assert_eq!(Player::field_name(1), Some("name"));
assert_eq!(Player::field_type_name(0), Some("u32"));
assert_eq!(Player::field_name(2), None);

let mut player = Player {
	id: 7,
	name: String::from("alice"),
	session_token: None,
};
assert_eq!(player.active_variant(), None);

// Read field 1 ("name") into a byte buffer.
let mut buf = Vec::new();
player.get_field(1, &mut buf).unwrap();
assert_eq!(from_bytes::<String>(&buf), Ok(String::from("alice")));

// Patch field 1 in place from serialized bytes
let replacement = to_bytes(&String::from("bob"));
assert_eq!(
	player.set_field_with(1, &replacement, DecodeOptions::DEFAULT.with_max_memory_bytes(2)),
	Err(BinReflectError::Deserialize(BinError::MemoryLimitExceeded)),
);
player.set_field(1, &replacement).unwrap();
assert_eq!(player.name, "bob");

// Out-of-bounds indices return BinReflectError::InvalidField.
assert_eq!(
	player.get_field(99, &mut buf),
	Err(BinReflectError::InvalidField { index: 99 }),
);
```

### Enum Reflection Example

For enums, `BinReflect` indexes variants in declaration order:

- `active_variant()` returns the currently active variant index.
- `get_field(index, &mut buf)` serializes the active variant's fields back-to-back
  (with no discriminant tag), or returns `BinReflectError::InactiveVariant { index }`
  if `index` is not the active variant.
- `set_field(index, data)` decodes the fields for variant `index` (rejecting trailing
  bytes) and replaces `*self` with that variant.

```rust
use bin_serialize::{BinFormat, BinReflect, BinReflectError, to_bytes};

#[derive(Debug, PartialEq, BinFormat)]
enum Action {
	Idle,
	Move { x: i32, y: i32 },
}

let mut action = Action::Idle;
assert_eq!(Action::field_count(), 2);
assert_eq!(Action::field_name(1), Some("Move"));
assert_eq!(action.active_variant(), Some(0));

// Reading an inactive variant fails with InactiveVariant.
let mut buf = Vec::new();
assert_eq!(
	action.get_field(1, &mut buf),
	Err(BinReflectError::InactiveVariant { index: 1 }),
);

// Switch the enum to `Move { x: 10, y: -5 }` by supplying its concatenated fields.
let mut move_fields = to_bytes(&10i32);
move_fields.extend_from_slice(&to_bytes(&-5i32));
action.set_field(1, &move_fields).unwrap();
assert_eq!(action, Action::Move { x: 10, y: -5 });
assert_eq!(action.active_variant(), Some(1));

// Reading the active variant reproduces those exact field bytes.
action.get_field(1, &mut buf).unwrap();
assert_eq!(buf, move_fields);
```
