//! Derive macro tests (`BinSerialize`, `BinReflect`, `BinFormat`, `BinVersioned`):
//! layouts, accessors, enums, versioning, reflection, hygiene, generic bounds, and
//! visibility.

#![deny(warnings)]
#![deny(unreachable_pub)]
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::error::Error;
use std::hash::RandomState;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{self, Arc, Mutex};
use std::time::Duration;

use bin_serialize::{
	BinError, BinFormat, BinReader, BinReflect, BinReflectError, BinResult,
	BinSerialize, BinVersioned, DecodeOptions, FixedSequenceAlgorithm, FixedWidth,
	ScanningSequenceAlgorithm, StandardArrayAlgorithm, WireWidth,
	deserialize_vec_element, from_bytes, from_bytes_par, to_bytes,
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct NonDefaultNonSerialize;

#[derive(Debug, Clone, PartialEq, Eq)]
struct NonSendValue(Rc<u32>);

impl FixedWidth for NonSendValue {
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		(*self.0).encode_region(destination)
	}

	fn decode_region(bytes: &[u8]) -> BinResult<Self> {
		Ok(Self(Rc::new(u32::decode_region(bytes)?)))
	}
}

impl BinSerialize for NonSendValue {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(4);

	fn serialize(&self, buffer: &mut Vec<u8>) {
		(*self.0).serialize(buffer);
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self(Rc::new(u32::deserialize(reader)?)))
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct BigSkipped([u8; 32]);

#[test]
fn struct_layouts_fixed_reordered_skipped_and_accessors() {
	// Named, tuple, unit, and reordered fixed-prefix structs.
	#[derive(Debug, PartialEq, BinSerialize)]
	struct Layer {
		id: u32,
		visible: bool,
		tiles: Vec<u16>,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	struct LevelHeader {
		magic: [u8; 4],
		name: String,
		layers: Vec<Layer>,
		version: u16,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	struct TilePos(i32, i32);
	#[derive(Debug, PartialEq, BinSerialize)]
	struct Empty;

	let header = LevelHeader {
		magic: *b"DRLV",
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
		version: 1,
	};
	let hbytes = to_bytes(&header);
	assert_eq!(from_bytes::<LevelHeader>(&hbytes), Ok(header));
	assert_eq!(LevelHeader::deserialize_version(&hbytes), Ok(1));
	assert_eq!(
		LevelHeader::deserialize_name(&hbytes),
		Ok(String::from("demo"))
	);
	assert_eq!(
		from_bytes::<TilePos>(&to_bytes(&TilePos(-4, 9))),
		Ok(TilePos(-4, 9))
	);
	assert_eq!(from_bytes::<Empty>(&to_bytes(&Empty)), Ok(Empty));

	// Reordered struct places fixed fields before variable fields.
	#[derive(Debug, PartialEq, BinSerialize)]
	struct FixedPrefixMessage {
		name: String,
		magic: [u8; 2],
		value: u32,
		flags: u16,
	}
	assert_eq!(FixedPrefixMessage::WIRE_WIDTH, WireWidth::Variable);
	let msg = FixedPrefixMessage {
		name: String::from("ok"),
		magic: *b"AB",
		value: 0x0102_0304,
		flags: 0x0506,
	};
	let bytes = to_bytes(&msg);
	assert_eq!(bytes, [b'A', b'B', 4, 3, 2, 1, 6, 5, 2, b'o', b'k']);
	assert_eq!(
		FixedPrefixMessage::deserialize_value(&bytes[..8]),
		Ok(0x0102_0304)
	);
	assert_eq!(
		FixedPrefixMessage::deserialize_name(&bytes),
		Ok(String::from("ok"))
	);

	// #[bin_serialize(fixed)] preserves declaration order and supports skip, unit,
	// and all-skipped structs.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed, par)]
	struct FixedWithSkip {
		id: u32,
		#[bin_serialize(skip)]
		cached_hash: u32,
		#[bin_serialize(skip)]
		runtime: Option<NonDefaultNonSerialize>,
		flags: u16,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed, par)]
	struct TupleFixedWithSkip(u32, #[bin_serialize(skip)] String, u16);
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct UnitFixed;
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct AllSkippedFixed {
		#[bin_serialize(skip)]
		data: BigSkipped,
	}

	assert_eq!(FixedWithSkip::WIRE_WIDTH, WireWidth::fixed(6));
	assert_eq!(TupleFixedWithSkip::WIRE_WIDTH, WireWidth::fixed(6));
	assert_eq!(UnitFixed::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(AllSkippedFixed::WIRE_WIDTH, WireWidth::Zero);

	let input = FixedWithSkip {
		id: 0x1122_3344,
		cached_hash: 999,
		runtime: Some(NonDefaultNonSerialize),
		flags: 0x5566,
	};
	let expected = FixedWithSkip {
		id: 0x1122_3344,
		cached_hash: 0,
		runtime: None,
		flags: 0x5566,
	};
	let fbytes = to_bytes(&input);
	assert_eq!(fbytes.len(), 6);
	assert_eq!(from_bytes::<FixedWithSkip>(&fbytes), Ok(expected.clone()));
	assert_eq!(
		from_bytes_par::<FixedWithSkip>(&fbytes),
		Ok(expected.clone())
	);
	assert_eq!(FixedWithSkip::decode_region(&fbytes), Ok(expected.clone()));
	assert_eq!(FixedWithSkip::deserialize_id(&fbytes), Ok(0x1122_3344));
	assert_eq!(FixedWithSkip::deserialize_flags(&fbytes), Ok(0x5566));
	let mut region = [0u8; 6];
	input.encode_region(&mut region).unwrap();
	assert_eq!(region, fbytes.as_slice());
	let mut trailing = fbytes.clone();
	trailing.push(0);
	assert_eq!(
		FixedWithSkip::decode_region(&trailing),
		Err(BinError::InvalidRegionLength {
			expected: 6,
			actual: 7,
		})
	);

	let tuple = TupleFixedWithSkip(10, String::from("ignored"), 20);
	assert_eq!(
		from_bytes_par::<TupleFixedWithSkip>(&to_bytes(&tuple)),
		Ok(TupleFixedWithSkip(10, String::new(), 20))
	);
	assert_eq!(from_bytes::<UnitFixed>(&[]), Ok(UnitFixed));
	assert_eq!(
		from_bytes::<AllSkippedFixed>(&[]),
		Ok(AllSkippedFixed {
			data: BigSkipped([0; 32]),
		})
	);

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct FixedTrailingUnit {
		head: u32,
		unit: (),
		tail: u16,
	}
	assert_eq!(
		FixedTrailingUnit::deserialize_unit(&[]),
		Err(BinError::UnexpectedEof {
			needed: 4,
			remaining: 0,
		})
	);
	assert_eq!(
		FixedTrailingUnit::deserialize_tail(&[0, 0]),
		Err(BinError::UnexpectedEof {
			needed: 6,
			remaining: 2,
		})
	);

	// Intermediate zero-width fields & debug_print attribute.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct IntermediateZeroWidth<T> {
		version: u32,
		unit: UnitFixed,
		marker: PhantomData<T>,
	}
	let iz = IntermediateZeroWidth::<String> {
		version: 7,
		unit: UnitFixed,
		marker: PhantomData,
	};
	let iz_bytes = to_bytes(&iz);
	assert_eq!(iz_bytes.len(), 4);
	assert_eq!(
		IntermediateZeroWidth::<String>::deserialize_version(&iz_bytes),
		Ok(7)
	);
	assert_eq!(
		IntermediateZeroWidth::<String>::deserialize_unit(&iz_bytes),
		Ok(UnitFixed)
	);

	#[derive(Debug, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(debug_print)]
	struct DebugPrinted {
		label: String,
		id: u32,
	}
	let dp = DebugPrinted {
		label: String::from("check"),
		id: 7,
	};
	assert_eq!(from_bytes::<DebugPrinted>(&to_bytes(&dp)), Ok(dp));

	// Fixed-struct sequence validation reports invalid bool/NonZero/char/Duration.
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct ValidatedFixed {
		flag: bool,
		nz: NonZeroU32,
		ch: char,
		dur: Duration,
		#[bin_serialize(skip)]
		cache: String,
	}
	let rows = vec![
		ValidatedFixed {
			flag: true,
			nz: NonZeroU32::new(1).unwrap(),
			ch: 'a',
			dur: Duration::new(1, 500),
			cache: String::new(),
		},
		ValidatedFixed {
			flag: false,
			nz: NonZeroU32::new(2).unwrap(),
			ch: 'b',
			dur: Duration::new(2, 1000),
			cache: String::new(),
		},
	];
	let encoded = to_bytes(&rows);
	assert_eq!(from_bytes::<Vec<ValidatedFixed>>(&encoded), Ok(rows));
	let w = ValidatedFixed::WIRE_WIDTH.as_fixed().unwrap();
	let mut bad_bool = encoded.clone();
	bad_bool[1 + w] = 5;
	assert_eq!(
		from_bytes::<Vec<ValidatedFixed>>(&bad_bool),
		Err(BinError::InvalidBool(5))
	);
	let mut bad_nz = encoded.clone();
	bad_nz[1 + 1..1 + 5].fill(0);
	assert!(matches!(
		from_bytes::<Vec<ValidatedFixed>>(&bad_nz),
		Err(BinError::InvalidValue { .. })
	));
	let mut bad_char = encoded.clone();
	bad_char[1 + 5..1 + 9].copy_from_slice(&0xD800u32.to_le_bytes());
	assert_eq!(
		from_bytes::<Vec<ValidatedFixed>>(&bad_char),
		Err(BinError::InvalidChar(0xD800))
	);
	let mut bad_dur = encoded;
	bad_dur[1 + 17..1 + 21].copy_from_slice(&1_000_000_000u32.to_le_bytes());
	assert!(matches!(
		from_bytes::<Vec<ValidatedFixed>>(&bad_dur),
		Err(BinError::InvalidValue { .. })
	));
}

#[test]
fn enum_payload_columns_follow_declaration_order_even_with_explicit_tags() {
	#[derive(Debug, PartialEq, BinSerialize)]
	#[repr(u8)]
	enum Old {
		A(u8) = 2,
		B(u8) = 1,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	#[repr(u8)]
	enum Extended {
		A(u8) = 2,
		Added(u16) = 64,
		B(u8) = 1,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	#[repr(u8)]
	enum Reordered {
		B(u8) = 1,
		A(u8) = 2,
	}

	let historical = [2, 2, 1, 7, 9];
	assert_eq!(vec![Old::A(7), Old::B(9)].to_bytes(), historical);
	let extended = vec![Extended::A(7), Extended::B(9)];
	assert_eq!(extended.to_bytes(), historical);
	assert_eq!(
		vec![Extended::B(9), Extended::Added(0x1234)].to_bytes(),
		[2, 1, 0x40, 0x40, 0x34, 0x12, 9]
	);
	assert_eq!(Vec::<Extended>::from_bytes(&historical), Ok(extended));
	assert_eq!(
		vec![Reordered::A(7), Reordered::B(9)].to_bytes(),
		[2, 2, 1, 9, 7]
	);
}

#[test]
fn enums_unit_columns_versioning_and_forward_compatibility() {
	// Explicit & auto-incrementing discriminants + invalid tag rejection.
	#[repr(u32)]
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum MixedDiscriminants {
		First = 1,
		Second,
		Tenth = 10,
		Eleventh(u16),
	}
	for (value, tag) in [
		(MixedDiscriminants::First, 1u8),
		(MixedDiscriminants::Second, 2),
		(MixedDiscriminants::Tenth, 10),
		(MixedDiscriminants::Eleventh(55), 11),
	] {
		let bytes = to_bytes(&value);
		assert_eq!(bytes[0], tag);
		assert_eq!(from_bytes::<MixedDiscriminants>(&bytes), Ok(value.clone()));
		assert_eq!(from_bytes_par::<MixedDiscriminants>(&bytes), Ok(value));
	}
	assert_eq!(
		from_bytes::<MixedDiscriminants>(&[0x40, 99]),
		Err(BinError::InvalidEnumTag {
			type_name: std::any::type_name::<MixedDiscriminants>(),
			tag: 99,
		})
	);

	// Empty enum compiles for BinFormat and validates tags.
	#[derive(Debug, PartialEq, Eq, BinFormat)]
	enum Empty {}
	assert_eq!(Empty::field_count(), 0);
	assert_eq!(from_bytes::<Vec<Empty>>(&[0]), Ok(Vec::new()));
	assert!(matches!(
		from_bytes::<Vec<Empty>>(&[1, 42]),
		Err(BinError::InvalidEnumTag { tag: 42, .. })
	));
	assert_eq!(
		Vec::<Empty>::wire_len(&[1, 0x40, 0x01]),
		Err(BinError::NonCanonicalLength(1))
	);

	// Columnar payload enums preserve order and reject bad tags.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum MultiVariantEnum {
		UnitA,
		UnitB,
		StructD { name: String, value: u32 },
		TupleE(u16, Option<String>),
	}
	let mixed: Vec<MultiVariantEnum> = (0..80u32)
		.map(|i| match i % 4 {
			0 => MultiVariantEnum::UnitA,
			1 => MultiVariantEnum::StructD {
				name: format!("item-{i}"),
				value: i,
			},
			2 => MultiVariantEnum::TupleE(
				i as u16,
				(i % 2 == 0).then(|| format!("opt-{i}")),
			),
			_ => MultiVariantEnum::UnitB,
		})
		.collect();
	let mbytes = to_bytes(&mixed);
	assert_eq!(
		from_bytes::<Vec<MultiVariantEnum>>(&mbytes),
		Ok(mixed.clone())
	);
	assert_eq!(from_bytes_par::<Vec<MultiVariantEnum>>(&mbytes), Ok(mixed));
	let mut bad_enum =
		to_bytes(&vec![MultiVariantEnum::UnitA, MultiVariantEnum::UnitB]);
	bad_enum[2] = 9;
	assert!(matches!(
		from_bytes::<Vec<MultiVariantEnum>>(&bad_enum),
		Err(BinError::InvalidEnumTag { tag: 9, .. })
	));

	// Unit enums: 1-byte dense, forward compatibility, multi-byte sparse, and tag
	// errors.
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum UnitOne {
		Only,
	}
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum UnitFour {
		A,
		B,
		C,
		D,
	}
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum SparseLargeUnit {
		Zero = 0,
		Mid = 70,
		Big = 20_000,
	}
	let one_bytes = to_bytes(&vec![UnitOne::Only; 8]);
	assert_eq!(one_bytes.len(), 9);
	assert_eq!(
		from_bytes::<Vec<UnitFour>>(&one_bytes),
		Ok(vec![UnitFour::A; 8])
	);

	let mut bad_unit = to_bytes(&vec![UnitFour::A, UnitFour::D]);
	bad_unit[2] = 4;
	assert!(matches!(
		from_bytes::<Vec<UnitFour>>(&bad_unit),
		Err(BinError::InvalidEnumTag { tag: 4, .. })
	));
	assert!(matches!(
		deserialize_vec_element::<UnitFour>(&[2, 0x40, 0x40], 1),
		Err(BinError::InvalidEnumTag { tag: 64, .. })
	));
	assert!(matches!(
		deserialize_vec_element::<SparseLargeUnit>(&[2, 5, 0], 1),
		Err(BinError::InvalidEnumTag { tag: 5, .. })
	));

	let nested_units = vec![
		vec![SparseLargeUnit::Zero, SparseLargeUnit::Mid],
		vec![],
		vec![
			SparseLargeUnit::Big,
			SparseLargeUnit::Zero,
			SparseLargeUnit::Mid,
		],
		vec![SparseLargeUnit::Big],
	];
	let nu_bytes = to_bytes(&nested_units);
	assert_eq!(
		nu_bytes,
		[
			4, 2, 0, 3, 1, 0, 0x40, 70, 0x80, 0x00, 0x4e, 0x20, 0, 0x40, 70, 0x80,
			0x00, 0x4e, 0x20,
		]
	);
	for (i, expected) in nested_units.iter().enumerate() {
		assert_eq!(
			deserialize_vec_element::<Vec<SparseLargeUnit>>(&nu_bytes, i).as_ref(),
			Ok(expected)
		);
	}

	// Golden enum sequence fixtures, forward-compatible variant additions, and
	// BinVersioned.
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
		fn from(v: LevelV1) -> Self {
			Self {
				name: v.name,
				tile_size: 16,
			}
		}
	}
	impl From<LevelV2> for LevelV3 {
		fn from(v: LevelV2) -> Self {
			Self {
				name: v.name,
				tile_size: v.tile_size,
				layer_count: 1,
			}
		}
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum VersionedV1 {
		V1(LevelV1),
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinVersioned)]
	#[bin_versioned(latest = LevelV3)]
	enum VersionedLevel {
		V1(LevelV1),
		V2(LevelV2),
		V3(LevelV3),
	}

	let v1_wire = to_bytes(&vec![
		VersionedV1::V1(LevelV1 {
			name: String::from("one"),
		}),
		VersionedV1::V1(LevelV1 {
			name: String::from("two"),
		}),
	]);
	let upgraded: Vec<LevelV3> = from_bytes::<Vec<VersionedLevel>>(&v1_wire)
		.unwrap()
		.into_iter()
		.map(BinVersioned::latest)
		.collect();
	assert_eq!(
		upgraded,
		vec![
			LevelV3 {
				name: String::from("one"),
				tile_size: 16,
				layer_count: 1,
			},
			LevelV3 {
				name: String::from("two"),
				tile_size: 16,
				layer_count: 1,
			},
		]
	);

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum Enum1 {
		A(u8),
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum Enum3 {
		A(u8),
		B(u8),
		C(()),
	}
	let e1 = to_bytes(&vec![Enum1::A(2), Enum1::A(7)]);
	assert_eq!(e1, [2, 0, 0, 2, 7]);
	assert_eq!(to_bytes(&vec![Enum3::A(7), Enum3::C(())]), [2, 0, 2, 7]);
	assert_eq!(
		from_bytes::<Vec<Enum3>>(&e1),
		Ok(vec![Enum3::A(2), Enum3::A(7)])
	);
}

#[test]
fn bin_reflect_and_bin_format_structs_and_enums() {
	#[derive(Debug, Clone, PartialEq, BinFormat)]
	struct ReflectSample {
		id: u32,
		name: String,
		#[bin_serialize(skip)]
		#[bin_reflect(skip)]
		transient: Option<String>,
	}
	#[derive(Debug, Clone, PartialEq, BinFormat)]
	struct TupleSkipReflect(
		u32,
		#[bin_serialize(skip)]
		#[bin_reflect(skip)]
		String,
		bool,
	);
	#[derive(Debug, Clone, PartialEq, BinFormat)]
	struct UnitReflected;

	let mut sample = ReflectSample {
		id: 7,
		name: String::from("alpha"),
		transient: Some(String::from("runtime")),
	};
	assert_eq!(ReflectSample::field_count(), 2);
	assert_eq!(ReflectSample::field_name(0), Some("id"));
	assert_eq!(ReflectSample::field_type_name(1), Some("String"));
	assert_eq!(ReflectSample::field_name(2), None);
	assert_eq!(sample.active_variant(), None);

	let mut field = Vec::new();
	sample.get_field(0, &mut field).unwrap();
	assert_eq!(from_bytes::<u32>(&field), Ok(7));
	sample.set_field(0, &to_bytes(&42u32)).unwrap();
	assert_eq!(sample.id, 42);

	assert_eq!(TupleSkipReflect::field_name(0), Some("0"));
	assert_eq!(TupleSkipReflect::field_name(1), Some("2"));
	let mut tuple = TupleSkipReflect(7, String::new(), true);
	assert_eq!(
		tuple.get_field(2, &mut field),
		Err(BinReflectError::InvalidField { index: 2 })
	);
	assert!(matches!(
		tuple.set_field(0, &[1, 2]),
		Err(BinReflectError::Deserialize(BinError::UnexpectedEof { .. }))
	));
	assert_eq!(UnitReflected::field_count(), 0);
	assert!(
		BinReflectError::InvalidField { index: 3 }
			.source()
			.is_none()
	);
	assert!(
		BinReflectError::from(BinError::InvalidUtf8)
			.source()
			.is_some()
	);

	// Reflected enum with unit, tuple, and named variants.
	#[derive(Debug, Clone, PartialEq, BinFormat)]
	enum PayloadEnum {
		Empty,
		Number(u32),
		Pair { left: u32, right: String },
	}
	assert_eq!(PayloadEnum::field_count(), 3);
	assert_eq!(PayloadEnum::field_name(0), Some("Empty"));
	let ty0 = PayloadEnum::field_type_name(0).unwrap();
	assert!(ty0.ends_with("PayloadEnum::Empty") && ty0.contains("::"));

	let mut value = PayloadEnum::Empty;
	assert_eq!(value.active_variant(), Some(0));
	let mut payload = Vec::new();
	value.get_field(0, &mut payload).unwrap();
	assert!(payload.is_empty());
	assert!(matches!(
		value.get_field(1, &mut payload),
		Err(BinReflectError::InactiveVariant { index: 1 })
	));

	value.set_field(1, &to_bytes(&7u32)).unwrap();
	assert_eq!(value, PayloadEnum::Number(7));
	assert_eq!(value.active_variant(), Some(1));
	value.get_field(1, &mut payload).unwrap();
	assert_eq!(from_bytes::<u32>(&payload), Ok(7));

	let mut pair = to_bytes(&5u32);
	pair.extend_from_slice(&to_bytes(&String::from("hi")));
	value.set_field(2, &pair).unwrap();
	assert_eq!(
		value,
		PayloadEnum::Pair {
			left: 5,
			right: String::from("hi"),
		}
	);
	let mut trailing = pair;
	trailing.push(0);
	assert!(matches!(
		value.set_field(2, &trailing),
		Err(BinReflectError::Deserialize(BinError::TrailingBytes(1)))
	));

	// Custom error propagation through derives and reflection.
	#[derive(Debug, PartialEq)]
	struct AlwaysFail;
	impl BinSerialize for AlwaysFail {
		type DeserTarget = Self;
		type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
		type SequenceAlgorithm = ScanningSequenceAlgorithm;
		const WIRE_WIDTH: WireWidth = WireWidth::Variable;
		fn serialize(&self, buffer: &mut Vec<u8>) {
			buffer.push(0);
		}
		fn serialized_len(&self) -> usize {
			1
		}
		fn skip(_: &mut BinReader<'_>) -> BinResult<()> {
			Err(BinError::LengthOverflow(u64::MAX))
		}
		fn deserialize(_: &mut BinReader<'_>) -> BinResult<Self> {
			Err(BinError::LengthOverflow(u64::MAX))
		}
	}
	#[derive(Debug, PartialEq, BinFormat)]
	struct FailingHost {
		id: u32,
		bad: AlwaysFail,
	}
	let mut host = FailingHost {
		id: 1,
		bad: AlwaysFail,
	};
	let host_bytes = to_bytes(&host);
	assert_eq!(
		from_bytes::<FailingHost>(&host_bytes),
		Err(BinError::LengthOverflow(u64::MAX))
	);
	assert_eq!(
		FailingHost::wire_len(&host_bytes),
		Err(BinError::LengthOverflow(u64::MAX))
	);
	assert_eq!(
		host.set_field(1, &[0]),
		Err(BinReflectError::Deserialize(BinError::LengthOverflow(
			u64::MAX
		)))
	);
}

#[test]
fn hygiene_shadowed_prelude_raw_idents_and_accessor_attributes() {
	// Enum named fields matching internal macro variable names.
	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	enum HygieneEnum {
		Fields {
			buffer: Vec<u8>,
			reader: u32,
			data: String,
			bytes: u16,
			cursor: u8,
			offset: u64,
			tag: bool,
		},
	}
	let mut hy = HygieneEnum::Fields {
		buffer: vec![1, 2, 3],
		reader: 4,
		data: String::from("ok"),
		bytes: 5,
		cursor: 6,
		offset: 7,
		tag: true,
	};
	assert_eq!(from_bytes::<HygieneEnum>(&to_bytes(&hy)), Ok(hy.clone()));
	let mut refl = Vec::new();
	hy.get_field(0, &mut refl).unwrap();
	hy.set_field(0, &refl).unwrap();

	// Accessor rename, raw-ident rename, and no_accessor collision suppression.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct AccessorAttrs {
		x: u8,
		#[bin_serialize(accessor = "r#type")]
		column_x: u32,
		#[bin_serialize(no_accessor)]
		suppressed: u16,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct FixedRawAccessor {
		#[bin_serialize(accessor = "r#match")]
		code: u16,
		flags: u8,
	}
	let a = AccessorAttrs {
		x: 7,
		column_x: 99,
		suppressed: 3,
	};
	let a_bytes = to_bytes(&a);
	assert_eq!(AccessorAttrs::deserialize_x(&a_bytes), Ok(7));
	assert_eq!(AccessorAttrs::deserialize_type(&a_bytes), Ok(99));
	assert_eq!(
		AccessorAttrs::deserialize_column_type(&to_bytes(&vec![a])),
		Ok(vec![99])
	);
	let f = FixedRawAccessor {
		code: 0x1234,
		flags: 5,
	};
	assert_eq!(
		FixedRawAccessor::deserialize_match_with(
			&to_bytes(&f),
			DecodeOptions::DEFAULT
		),
		Ok(0x1234)
	);

	// Shadowed prelude variants (Ok/Err/Some/None).
	mod shadowed_prelude {
		#![allow(dead_code, non_upper_case_globals, unused_imports)]
		use bin_serialize::{BinFormat, BinSerialize, BinVersioned};
		enum Shadow {
			Ok,
			Err,
			Some,
			None,
		}
		use Shadow::*;
		#[derive(Debug, PartialEq, BinFormat)]
		pub(super) struct VarStruct {
			pub(super) s: String,
			pub(super) n: u32,
		}
		#[derive(Debug, PartialEq, BinFormat)]
		#[bin_serialize(fixed)]
		pub(super) struct FixedStruct {
			pub(super) a: u32,
			pub(super) b: u16,
		}
		#[derive(Debug, PartialEq, BinFormat)]
		pub(super) enum TestEnum {
			Unit,
			Tuple(u32),
			Named { x: u32 },
		}
		#[derive(Debug, PartialEq, BinSerialize)]
		pub(super) struct V1(pub(super) u32);
		#[derive(Debug, PartialEq, BinSerialize)]
		pub(super) struct V2(pub(super) u32);
		impl From<V1> for V2 {
			fn from(v: V1) -> Self {
				Self(v.0)
			}
		}
		#[derive(Debug, PartialEq, BinSerialize, BinVersioned)]
		#[bin_versioned(latest = V2)]
		pub(super) enum Versioned {
			V1(V1),
			V2(V2),
		}
	}
	let v = shadowed_prelude::VarStruct {
		s: String::from("hi"),
		n: 3,
	};
	assert_eq!(
		from_bytes::<shadowed_prelude::VarStruct>(&to_bytes(&v)),
		Ok(v)
	);
	let f = shadowed_prelude::FixedStruct { a: 1, b: 2 };
	assert_eq!(
		from_bytes::<shadowed_prelude::FixedStruct>(&to_bytes(&f)),
		Ok(f)
	);
	let e = shadowed_prelude::TestEnum::Named { x: 9 };
	assert_eq!(
		from_bytes::<shadowed_prelude::TestEnum>(&to_bytes(&e)),
		Ok(e)
	);
	assert_eq!(
		shadowed_prelude::Versioned::V1(shadowed_prelude::V1(5)).latest(),
		shadowed_prelude::V2(5)
	);

	// Custom crate path + raw identifiers.
	mod custom_crate {
		use bin_serialize as custom_bin;
		use custom_bin::{BinReflect, BinSerialize, BinVersioned};
		#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinReflect)]
		#[bin_serialize(crate = custom_bin)]
		#[bin_reflect(crate = "custom_bin")]
		pub(super) struct RawIdentRecord {
			pub(super) r#type: u32,
			pub(super) r#match: String,
		}
		#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinVersioned)]
		#[bin_serialize(crate = custom_bin)]
		#[bin_versioned(crate = custom_bin)]
		pub(super) enum RawVersioned {
			V1(RawIdentRecord),
		}
	}
	let mut rec = custom_crate::RawIdentRecord {
		r#type: 42,
		r#match: String::from("ok"),
	};
	let rbytes = to_bytes(&rec);
	assert_eq!(
		custom_crate::RawIdentRecord::deserialize_type(&rbytes),
		Ok(42)
	);
	assert_eq!(custom_crate::RawIdentRecord::field_name(0), Some("type"));
	rec.set_field(0, &to_bytes(&77u32)).unwrap();
	assert_eq!(custom_crate::RawVersioned::V1(rec.clone()).latest(), rec);
}

pub mod private_generic_wrappers {
	use bin_serialize::{BinFormat, BinSerialize, to_bytes};

	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	struct PrivateWrapper<T>(T);

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct PrivateFixed<T>(T);

	#[derive(Debug, Clone, PartialEq, Eq)]
	struct PrivateCache<T>(Option<T>);

	impl<T> Default for PrivateCache<T> {
		fn default() -> Self {
			Self(None)
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	pub struct PublicGeneric<T, U> {
		pub id: u32,
		inner: PrivateWrapper<T>,
		#[bin_serialize(skip)]
		#[bin_reflect(skip)]
		cache: PrivateCache<U>,
	}

	impl<T, U> PublicGeneric<T, U> {
		pub fn new(id: u32, inner: T) -> Self {
			Self {
				id,
				inner: PrivateWrapper(inner),
				cache: PrivateCache(None),
			}
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	pub struct PublicParGeneric<T> {
		pub id: u32,
		inner: PrivateWrapper<T>,
	}

	impl<T> PublicParGeneric<T> {
		pub fn new(id: u32, inner: T) -> Self {
			Self {
				id,
				inner: PrivateWrapper(inner),
			}
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	pub struct PublicFixedGeneric<T> {
		pub magic: u32,
		inner: PrivateFixed<T>,
	}

	impl<T> PublicFixedGeneric<T> {
		pub fn new(magic: u32, inner: T) -> Self {
			Self {
				magic,
				inner: PrivateFixed(inner),
			}
		}
	}

	mod restricted {
		use bin_serialize::BinSerialize;

		#[derive(Debug, PartialEq, Eq, BinSerialize)]
		pub(super) struct SuperStruct {
			pub(crate) crate_field: u32,
			pub(super) super_field: u16,
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct PrivateStructWithPubField {
		#[allow(unreachable_pub)]
		pub x: u32,
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	pub(crate) struct CrateStructWithPubField {
		#[allow(unreachable_pub)]
		pub x: u32,
		pub(crate) r#type: u16,
	}

	pub(crate) fn check_visibility_capping() {
		let p = PrivateStructWithPubField { x: 99 };
		assert_eq!(
			PrivateStructWithPubField::deserialize_x(&to_bytes(&p)),
			Ok(99)
		);
		let c = CrateStructWithPubField { x: 7, r#type: 12 };
		let cbytes = to_bytes(&c);
		assert_eq!(CrateStructWithPubField::deserialize_x(&cbytes), Ok(7));
		assert_eq!(CrateStructWithPubField::deserialize_type(&cbytes), Ok(12));
		let s = restricted::SuperStruct {
			crate_field: 11,
			super_field: 22,
		};
		let sbytes = to_bytes(&s);
		assert_eq!(
			restricted::SuperStruct::deserialize_crate_field(&sbytes),
			Ok(11)
		);
		assert_eq!(
			restricted::SuperStruct::deserialize_super_field(&sbytes),
			Ok(22)
		);
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PubConditionalDefault<U>(pub U);

#[derive(Debug, BinSerialize)]
pub struct PublicSkippedStdWrappers<T, U, S = RandomState> {
	pub id: u8,
	#[bin_serialize(skip)]
	boxed: Box<T>,
	#[bin_serialize(skip)]
	boxed_slice: Box<[U]>,
	#[bin_serialize(skip)]
	shared: Arc<Mutex<T>>,
	#[bin_serialize(skip)]
	submod_mutex: sync::Mutex<T>,
	#[bin_serialize(skip)]
	empty_arr: [U; 0],
	#[bin_serialize(skip)]
	map_default_hasher: HashMap<U, u32>,
	#[bin_serialize(skip)]
	map_custom_hasher: HashMap<U, u32, S>,
}

#[derive(Debug, PartialEq, Eq, BinSerialize)]
#[bin_serialize(par)]
pub struct ParGenericArcAndBorrow<'a, T> {
	pub id: u64,
	pub shared: Arc<T>,
	pub slice: Arc<[T]>,
	pub marker: PhantomData<&'a T>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
pub struct PublicSkippedPubWrapper<T> {
	pub id: u8,
	#[bin_serialize(skip)]
	pub cache: PubConditionalDefault<T>,
}

#[test]
fn generic_bounds_visibility_non_send_recursive_and_custom_bounds() {
	private_generic_wrappers::check_visibility_capping();

	// Private generic field types & fixed leading-field accessor without trailing
	// bound.
	use private_generic_wrappers::{
		PublicFixedGeneric, PublicGeneric, PublicParGeneric,
	};
	let pg = PublicGeneric::<String, NonDefaultNonSerialize>::new(
		11,
		String::from("hello"),
	);
	let pg_bytes = to_bytes(&pg);
	assert_eq!(
		from_bytes::<PublicGeneric<String, NonDefaultNonSerialize>>(&pg_bytes),
		Ok(pg)
	);
	assert_eq!(
		PublicGeneric::<String, NonDefaultNonSerialize>::deserialize_id(&pg_bytes),
		Ok(11)
	);
	let pp = PublicParGeneric::new(5, String::from("par"));
	let pp_bytes = to_bytes(&pp);
	assert_eq!(
		from_bytes_par::<PublicParGeneric<String>>(&pp_bytes),
		Ok(pp)
	);
	assert_eq!(
		PublicParGeneric::<NonSendValue>::deserialize_id(&pp_bytes),
		Ok(5)
	);
	let pf = PublicFixedGeneric::new(0x1234, 42u16);
	let pf_bytes = to_bytes(&pf);
	assert_eq!(
		PublicFixedGeneric::<NonDefaultNonSerialize>::deserialize_magic(&pf_bytes),
		Ok(0x1234)
	);

	// Non-Send structs/enums work by default; single-field par skips Send; par
	// propagates.
	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	struct GenericMultiField<A, B> {
		a: A,
		b: B,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct SingleActivePar<T, U> {
		value: T,
		#[bin_serialize(skip)]
		cached: Option<U>,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParInner {
		left: String,
		right: Vec<u32>,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct OuterWrappingPar {
		header: u32,
		inner: ParInner,
	}
	#[derive(Debug, PartialEq, Eq, BinSerialize)]
	enum GenericNonSendEnum<T> {
		Value(T),
	}

	let gns = GenericMultiField {
		a: NonSendValue(Rc::new(3)),
		b: NonSendValue(Rc::new(4)),
	};
	assert_eq!(
		from_bytes_par::<GenericMultiField<NonSendValue, NonSendValue>>(&to_bytes(
			&gns
		)),
		Ok(gns)
	);
	let single: SingleActivePar<NonSendValue, NonDefaultNonSerialize> =
		SingleActivePar {
			value: NonSendValue(Rc::new(9)),
			cached: None,
		};
	assert_eq!(
		from_bytes_par::<SingleActivePar<NonSendValue, NonDefaultNonSerialize>>(
			&to_bytes(&single)
		),
		Ok(single)
	);
	let outer = OuterWrappingPar {
		header: 77,
		inner: ParInner {
			left: String::from("hello"),
			right: vec![1, 2, 3],
		},
	};
	assert_eq!(
		from_bytes_par::<OuterWrappingPar>(&to_bytes(&outer)),
		Ok(outer)
	);
	let nse = GenericNonSendEnum::Value(NonSendValue(Rc::new(123)));
	assert_eq!(
		from_bytes::<GenericNonSendEnum<NonSendValue>>(&to_bytes(&nse)),
		Ok(nse)
	);

	// Recursive enums & generic recursive structs (with tuple & par).
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum RecursiveExpr {
		Lit(i32),
		Neg(Box<RecursiveExpr>),
		All(Vec<RecursiveExpr>),
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	struct RecursiveTupleTree<T> {
		children: Vec<(T, RecursiveTupleTree<T>)>,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParRecursiveTree<T> {
		value: T,
		children: Vec<ParRecursiveTree<T>>,
	}
	let expr = RecursiveExpr::All(vec![
		RecursiveExpr::Lit(1),
		RecursiveExpr::Neg(Box::new(RecursiveExpr::Lit(2))),
	]);
	assert_eq!(from_bytes_par::<RecursiveExpr>(&to_bytes(&expr)), Ok(expr));
	let tree = RecursiveTupleTree {
		children: vec![(
			String::from("leaf"),
			RecursiveTupleTree {
				children: Vec::new(),
			},
		)],
	};
	assert_eq!(
		from_bytes::<RecursiveTupleTree<String>>(&to_bytes(&tree)),
		Ok(tree)
	);
	let ptree = ParRecursiveTree {
		value: 1u32,
		children: vec![ParRecursiveTree {
			value: 2u32,
			children: Vec::new(),
		}],
	};
	assert_eq!(
		from_bytes_par::<ParRecursiveTree<u32>>(&to_bytes(&ptree)),
		Ok(ptree)
	);

	// Associated types & associated-item-named enum variants.
	trait Config {
		type Id;
		type Tag;
	}
	struct NonSerializableConfig;
	impl Config for NonSerializableConfig {
		type Id = u64;
		type Tag = String;
	}
	#[derive(BinFormat)]
	struct AssocPacket<C: Config> {
		id: C::Id,
		tags: Vec<<C as Config>::Tag>,
	}
	#[derive(Debug, PartialEq, Eq, BinFormat)]
	enum AssociatedItemNameCollision<T> {
		DeserTarget(T),
		SequenceAlgorithm,
	}
	let pkt = AssocPacket::<NonSerializableConfig> {
		id: 42,
		tags: vec![String::from("a")],
	};
	let pkt_bytes = to_bytes(&pkt);
	assert_eq!(
		AssocPacket::<NonSerializableConfig>::deserialize_id(&pkt_bytes),
		Ok(42)
	);
	let coll = AssociatedItemNameCollision::DeserTarget(123u32);
	assert_eq!(
		from_bytes::<AssociatedItemNameCollision<u32>>(&to_bytes(&coll)),
		Ok(coll)
	);

	// Skipped generic fields: bare params, PhantomData, Option/Box/Arc<Mutex>,
	// HashMap, and custom wrappers.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct SkippedGenericVariety<T, U, V> {
		id: u32,
		value: T,
		#[bin_serialize(skip)]
		bare_default: U,
		#[bin_serialize(skip)]
		opt_non_default: Option<V>,
		#[bin_serialize(skip)]
		marker: PhantomData<V>,
	}
	let sgv: SkippedGenericVariety<u16, String, NonDefaultNonSerialize> =
		SkippedGenericVariety {
			id: 5,
			value: 10,
			bare_default: String::from("ignored"),
			opt_non_default: Some(NonDefaultNonSerialize),
			marker: PhantomData,
		};
	let sgv_bytes = to_bytes(&sgv);
	assert_eq!(
		from_bytes::<SkippedGenericVariety<u16, String, NonDefaultNonSerialize>>(
			&sgv_bytes
		),
		Ok(SkippedGenericVariety {
			id: 5,
			value: 10,
			bare_default: String::new(),
			opt_non_default: None,
			marker: PhantomData,
		})
	);
	assert_eq!(
		SkippedGenericVariety::<
			u16,
			NonDefaultNonSerialize,
			NonDefaultNonSerialize,
		>::deserialize_id(&sgv_bytes),
		Ok(5)
	);

	let std_wrapped: PublicSkippedStdWrappers<u32, NonDefaultNonSerialize> =
		PublicSkippedStdWrappers {
			id: 7,
			boxed: Box::new(99),
			boxed_slice: Box::new([NonDefaultNonSerialize]),
			shared: Arc::new(Mutex::new(55)),
			submod_mutex: sync::Mutex::new(11),
			empty_arr: [],
			map_default_hasher: HashMap::new(),
			map_custom_hasher: HashMap::new(),
		};
	let wrapped_bytes = to_bytes(&std_wrapped);
	let decoded =
		from_bytes::<PublicSkippedStdWrappers<u32, NonDefaultNonSerialize>>(
			&wrapped_bytes,
		)
		.unwrap();
	assert_eq!(
		(
			decoded.id,
			*decoded.boxed,
			decoded.boxed_slice.is_empty(),
			*decoded.shared.lock().unwrap(),
			*decoded.submod_mutex.lock().unwrap(),
			decoded.empty_arr.len(),
			decoded.map_default_hasher.is_empty(),
			decoded.map_custom_hasher.is_empty(),
		),
		(7, 0, true, 0, 0, 0, true, true)
	);
	let par_arc = ParGenericArcAndBorrow {
		id: 42,
		shared: Arc::new(String::from("arc")),
		slice: Arc::from([String::from("x"), String::from("y")]),
		marker: PhantomData,
	};
	assert_eq!(
		from_bytes_par::<ParGenericArcAndBorrow<'_, String>>(&to_bytes(&par_arc)),
		Ok(par_arc)
	);
	assert_eq!(
		PublicSkippedStdWrappers::<
			NonDefaultNonSerialize,
			NonDefaultNonSerialize,
			NonDefaultNonSerialize,
		>::deserialize_id(&wrapped_bytes),
		Ok(7)
	);
	let pub_wrap = PublicSkippedPubWrapper {
		id: 3,
		cache: PubConditionalDefault(42u16),
	};
	assert_eq!(
		from_bytes::<PublicSkippedPubWrapper<u16>>(&to_bytes(&pub_wrap)),
		Ok(PublicSkippedPubWrapper {
			id: 3,
			cache: PubConditionalDefault(0),
		})
	);

	// Custom bounds (empty & explicit), const generics, lifetimes, and generic
	// BinVersioned.
	#[derive(Debug, Clone, PartialEq, Eq)]
	struct AlwaysSerializableWrapper<T> {
		tag: u32,
		_marker: PhantomData<T>,
	}
	impl<T> FixedWidth for AlwaysSerializableWrapper<T> {
		fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
			self.tag.encode_region(destination)
		}
		fn decode_region(bytes: &[u8]) -> BinResult<Self> {
			Ok(Self {
				tag: u32::decode_region(bytes)?,
				_marker: PhantomData,
			})
		}
	}
	impl<T> BinSerialize for AlwaysSerializableWrapper<T> {
		type DeserTarget = Self;
		type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
		type SequenceAlgorithm = FixedSequenceAlgorithm;
		const WIRE_WIDTH: WireWidth = WireWidth::fixed(4);
		fn serialize(&self, buffer: &mut Vec<u8>) {
			self.tag.serialize(buffer);
		}
		fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
			Ok(Self {
				tag: u32::deserialize(reader)?,
				_marker: PhantomData,
			})
		}
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	#[bin_serialize(bound = "")]
	#[bin_reflect(bound = "")]
	struct CustomEmptyBoundStruct<T> {
		wrapped: AlwaysSerializableWrapper<T>,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(
		bound = "T: bin_serialize::BinSerialize<DeserTarget = T>, U: Default"
	)]
	struct CustomExplicitBoundStruct<T, U> {
		value: T,
		#[bin_serialize(skip)]
		cached: PubConditionalDefault<U>,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct FixedWithConstAndLifetime<'a, T = u32, const N: usize = 2> {
		items: [T; N],
		#[bin_serialize(skip)]
		_marker: PhantomData<&'a ()>,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct VerV1<T>(T);
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct VerV2<T> {
		value: T,
		revision: u32,
	}
	impl<T> From<VerV1<T>> for VerV2<T> {
		fn from(v: VerV1<T>) -> Self {
			Self {
				value: v.0,
				revision: 2,
			}
		}
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinVersioned)]
	enum GenericVersioned<T> {
		V1(VerV1<T>),
		V2(VerV2<T>),
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinVersioned)]
	#[bin_versioned(latest = (u32, T), bound = "")]
	enum TupleLatestVersioned<T> {
		Latest((u32, T)),
	}

	let eb = CustomEmptyBoundStruct::<NonDefaultNonSerialize> {
		wrapped: AlwaysSerializableWrapper {
			tag: 88,
			_marker: PhantomData,
		},
	};
	assert_eq!(
		from_bytes::<CustomEmptyBoundStruct<NonDefaultNonSerialize>>(&to_bytes(&eb)),
		Ok(eb)
	);
	let ex = CustomExplicitBoundStruct {
		value: 12u32,
		cached: PubConditionalDefault(99u16),
	};
	assert_eq!(
		from_bytes::<CustomExplicitBoundStruct<u32, u16>>(&to_bytes(&ex)),
		Ok(CustomExplicitBoundStruct {
			value: 12,
			cached: PubConditionalDefault(0),
		})
	);
	let fcl: FixedWithConstAndLifetime<'_> = FixedWithConstAndLifetime {
		items: [1, 2],
		_marker: PhantomData,
	};
	assert_eq!(
		<FixedWithConstAndLifetime<'_>>::WIRE_WIDTH,
		WireWidth::fixed(8)
	);
	assert_eq!(
		from_bytes::<FixedWithConstAndLifetime<'_>>(&to_bytes(&fcl)),
		Ok(fcl)
	);
	let gv = GenericVersioned::V1(VerV1(String::from("migrated")));
	assert_eq!(
		from_bytes::<GenericVersioned<String>>(&to_bytes(&gv))
			.unwrap()
			.latest(),
		VerV2 {
			value: String::from("migrated"),
			revision: 2,
		}
	);
	let tl = TupleLatestVersioned::Latest((7, NonSendValue(Rc::new(3))));
	assert_eq!(
		from_bytes::<TupleLatestVersioned<NonSendValue>>(&to_bytes(&tl))
			.unwrap()
			.latest(),
		(7, NonSendValue(Rc::new(3)))
	);
}
