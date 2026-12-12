use bin_serialize::{
	BinError, BinSerialize, BinVersioned, FixedSequenceAlgorithm,
	deserialize_vec_element, from_bytes, from_bytes_par, to_bytes,
};

#[derive(Debug, PartialEq, BinSerialize)]
struct LevelHeader {
	magic: [u8; 4],
	version: u16,
	name: String,
	layers: Vec<Layer>,
}

#[derive(Debug, PartialEq, BinSerialize)]
struct Layer {
	id: u32,
	visible: bool,
	tiles: Vec<u16>,
}

#[derive(Debug, PartialEq, BinSerialize)]
struct TilePos(i32, i32);

#[derive(Debug, PartialEq, BinSerialize)]
struct Empty;

#[test]
fn derives_named_structs_recursively() {
	let header = LevelHeader {
		magic: *b"DRLV",
		version: 1,
		name: String::from("demo"),
		layers: vec![
			Layer {
				id: 10,
				visible: true,
				tiles: vec![1, 2, 3],
			},
			Layer {
				id: 11,
				visible: false,
				tiles: vec![4, 5, 6],
			},
		],
	};

	let bytes = to_bytes(&header).unwrap();
	assert_eq!(from_bytes::<LevelHeader>(&bytes), Ok(header));
}

#[test]
fn rejects_invalid_utf8_strings() {
	assert_eq!(
		from_bytes::<String>(&[2, 0xc3, 0x28]),
		Err(BinError::InvalidUtf8)
	);
}

#[test]
fn derives_tuple_and_unit_structs() {
	let pos = TilePos(-4, 9);
	assert_eq!(from_bytes::<TilePos>(&to_bytes(&pos).unwrap()), Ok(pos));
	assert_eq!(from_bytes::<Empty>(&to_bytes(&Empty).unwrap()), Ok(Empty));
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedMessage {
	id: u32,
	visible: bool,
	tile: u16,
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedArrayMessage {
	values: [u16; 3],
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct NestedFixedMessage {
	header: FixedMessage,
	values: [u16; 2],
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct PackedFlags {
	flags: [bool; 10],
}

#[test]
fn derives_fixed_strategies_and_direct_field_accessors() {
	assert_eq!(FixedMessage::FIXED_WIDTH, Some(7));
	fn requires_fixed_sequence<
		T: BinSerialize<SequenceAlgorithm = FixedSequenceAlgorithm>,
	>() {
	}
	requires_fixed_sequence::<FixedMessage>();
	assert_eq!(FixedArrayMessage::FIXED_WIDTH, Some(6));

	let messages = vec![
		FixedMessage {
			id: 10,
			visible: false,
			tile: 2,
		},
		FixedMessage {
			id: 11,
			visible: true,
			tile: 3,
		},
	];
	let bytes = to_bytes(&messages).unwrap();

	assert_eq!(
		deserialize_vec_element::<FixedMessage>(&bytes, 1),
		Ok(FixedMessage {
			id: 11,
			visible: true,
			tile: 3,
		})
	);

	let second_offset = 1 + 7;
	assert_eq!(
		FixedMessage::deserialize_visible(&bytes[second_offset..]),
		Ok(true)
	);
	assert_eq!(
		FixedMessage::deserialize_tile(&bytes[second_offset..]),
		Ok(3)
	);
}

#[test]
fn vectors_of_bytes_use_the_bulk_sequence_path() {
	let values = vec![3u8, 7, 11];
	let bytes = to_bytes(&values).unwrap();
	assert_eq!(bytes, [3, 3, 7, 11]);
	assert_eq!(from_bytes::<Vec<u8>>(&bytes), Ok(values));
}

#[test]
fn deserializes_indexed_variable_sequence_element() {
	let values = vec![String::from("short"), String::from("longer value")];
	let bytes = to_bytes(&values).unwrap();
	assert_eq!(&bytes[..3], &[2, 5, 12]);
	assert_eq!(
		deserialize_vec_element::<String>(&bytes, 1),
		Ok(String::from("longer value"))
	);
}

#[test]
fn string_collections_validate_element_boundaries() {
	let split_utf8_character = [2, 1, 1, 0xc2, 0xa2];
	assert_eq!(
		from_bytes::<Vec<String>>(&split_utf8_character),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		deserialize_vec_element::<String>(&split_utf8_character, 0),
		Err(BinError::InvalidUtf8)
	);

	let values = [String::from("a"), String::from("bc")];
	let bytes = to_bytes(&values).unwrap();
	assert_eq!(bytes, [1, 2, b'a', b'b', b'c']);
	assert_eq!(from_bytes::<[String; 2]>(&bytes), Ok(values));
}

#[derive(Debug, PartialEq, BinSerialize)]
struct StringCollectionEnvelope {
	names: Vec<String>,
	note: String,
}

#[test]
fn string_sequence_size_traversal_supports_following_fields() {
	let value = StringCollectionEnvelope {
		names: vec![String::from("alpha"), String::from("beta")],
		note: String::from("after collection"),
	};
	let bytes = to_bytes(&value).unwrap();
	assert_eq!(
		StringCollectionEnvelope::deserialize_note(&bytes),
		Ok(String::from("after collection"))
	);
}

#[test]
fn array_walkers_compose_the_element_walker() {
	let arrays = vec![[1u32, 2], [3, 4]];
	let bytes = to_bytes(&arrays).unwrap();
	assert_eq!(deserialize_vec_element::<[u32; 2]>(&bytes, 1), Ok([3, 4]));
}

#[test]
fn fixed_serialization_composes_without_intermediate_buffers() {
	let value = NestedFixedMessage {
		header: FixedMessage {
			id: 10,
			visible: true,
			tile: 2,
		},
		values: [3, 4],
	};
	let mut buffer = vec![99; 128];
	value.serialize_into(&mut buffer).unwrap();

	assert_eq!(buffer.len(), 11);
	assert_eq!(from_bytes::<NestedFixedMessage>(&buffer), Ok(value));
}

#[test]
fn packs_boolean_arrays_and_propagates_their_fixed_size() {
	assert_eq!(PackedFlags::FIXED_WIDTH, Some(2));

	let flags = PackedFlags {
		flags: [
			true, false, true, true, false, false, false, true, true, false,
		],
	};
	let bytes = to_bytes(&flags).unwrap();
	assert_eq!(bytes, [0b1000_1101, 0b0000_0001]);
	assert_eq!(from_bytes::<PackedFlags>(&bytes), Ok(flags));
}

#[derive(Debug, PartialEq, BinSerialize)]
struct VariableMessage {
	name: String,
	value: u32,
}

#[derive(Debug, PartialEq, BinSerialize)]
struct FixedPrefixMessage {
	name: String,
	magic: [u8; 2],
	value: u32,
	flags: u16,
}

#[test]
fn variable_structs_write_fixed_fields_before_the_variable_tail() {
	assert_eq!(u32::FIXED_WIDTH, Some(4));
	let message = FixedPrefixMessage {
		name: String::from("ok"),
		magic: *b"AB",
		value: 0x0102_0304,
		flags: 0x0506,
	};
	let bytes = to_bytes(&message).unwrap();
	assert_eq!(bytes, [b'A', b'B', 4, 3, 2, 1, 6, 5, 2, b'o', b'k']);
	assert_eq!(
		FixedPrefixMessage::serialized_len_at(&bytes, 0),
		Ok(bytes.len())
	);
	assert_eq!(
		FixedPrefixMessage::deserialize_value(&bytes),
		Ok(0x0102_0304)
	);
	assert_eq!(
		FixedPrefixMessage::deserialize_name(&bytes),
		Ok(String::from("ok"))
	);
	assert_eq!(
		from_bytes_par::<FixedPrefixMessage>(&bytes),
		Ok(FixedPrefixMessage {
			name: String::from("ok"),
			magic: *b"AB",
			value: 0x0102_0304,
			flags: 0x0506,
		})
	);
	assert_eq!(from_bytes::<FixedPrefixMessage>(&bytes), Ok(message));
}

#[test]
fn direct_accessors_scan_only_preceding_variable_fields() {
	assert_eq!(VariableMessage::FIXED_WIDTH, None);

	let message = VariableMessage {
		name: String::from("variable width"),
		value: 42,
	};
	assert_eq!(
		VariableMessage::deserialize_value(&to_bytes(&message).unwrap()),
		Ok(42)
	);
}

#[test]
fn variable_types_use_exact_regions() {
	let message = VariableMessage {
		name: String::from("variable width"),
		value: 42,
	};
	let bytes = to_bytes(&message).unwrap();
	let mut destination = vec![0; bytes.len()];
	message
		.encode_region(&mut destination)
		.expect("encode variable region");
	assert_eq!(destination, bytes);
	assert_eq!(VariableMessage::decode_region(&bytes), Ok(message));

	let mut trailing = bytes;
	trailing.push(0);
	assert_eq!(
		VariableMessage::decode_region(&trailing),
		Err(BinError::InvalidRegionLength {
			expected: trailing.len() - 1,
			actual: trailing.len(),
		})
	);
}

#[derive(Debug, PartialEq, BinSerialize)]
enum TileEdit {
	None,
	Paint(u16, u16),
	Fill { tile: u16, elevation: i8 },
}

#[test]
fn derives_enums_with_stable_tags() {
	let edits = [
		TileEdit::None,
		TileEdit::Paint(4, 9),
		TileEdit::Fill {
			tile: 7,
			elevation: -2,
		},
	];

	for edit in edits {
		assert_eq!(from_bytes::<TileEdit>(&to_bytes(&edit).unwrap()), Ok(edit));
	}

	let invalid_tag = to_bytes(&99u32).unwrap();
	assert_eq!(
		from_bytes::<TileEdit>(&invalid_tag),
		Err(BinError::InvalidEnumTag {
			type_name: "derive::TileEdit",
			tag: 99,
		})
	);
}

#[derive(Debug, PartialEq, BinSerialize)]
struct LevelV1 {
	name: String,
}

#[derive(Debug, PartialEq, BinSerialize)]
struct LevelV2 {
	name: String,
	tile_size: u16,
}

#[derive(Debug, PartialEq, BinSerialize)]
struct LevelV3 {
	name: String,
	tile_size: u16,
	layer_count: u8,
}

impl From<LevelV1> for LevelV2 {
	fn from(value: LevelV1) -> Self {
		Self {
			name: value.name,
			tile_size: 16,
		}
	}
}

impl From<LevelV2> for LevelV3 {
	fn from(value: LevelV2) -> Self {
		Self {
			name: value.name,
			tile_size: value.tile_size,
			layer_count: 1,
		}
	}
}

#[derive(Debug, PartialEq, BinSerialize, BinVersioned)]
#[bin_versioned(latest = LevelV3)]
enum VersionedLevel {
	V1(LevelV1),
	V2(LevelV2),
	V3(LevelV3),
}

#[test]
fn derives_versioned_latest_with_adjacent_migrations() {
	let latest = VersionedLevel::V1(LevelV1 {
		name: String::from("old"),
	})
	.latest();

	assert_eq!(
		latest,
		LevelV3 {
			name: String::from("old"),
			tile_size: 16,
			layer_count: 1,
		}
	);

	let latest = VersionedLevel::V2(LevelV2 {
		name: String::from("middle"),
		tile_size: 32,
	})
	.latest();

	assert_eq!(
		latest,
		LevelV3 {
			name: String::from("middle"),
			tile_size: 32,
			layer_count: 1,
		}
	);
}
