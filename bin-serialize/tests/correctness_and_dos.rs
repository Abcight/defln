#![deny(warnings)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
use std::marker::PhantomData;
#[cfg(feature = "parallel")]
use std::sync::Arc;

use bin_serialize::{
	BinError, BinFormat, BinReader, BinReflect, BinResult, BinSerialize,
	BinVersioned, FixedSequenceAlgorithm, FixedWidth, StandardArrayAlgorithm,
	WireWidth, deserialize_vec_element, from_bytes, from_bytes_par, to_bytes,
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct NotSerializable(u32);

#[derive(Debug, Clone, PartialEq, Eq)]
struct BigSkipped([u8; 64]);

impl Default for BigSkipped {
	fn default() -> Self {
		Self([0; 64])
	}
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed, par)]
struct FixedWithSkip {
	id: u32,
	#[bin_serialize(skip)]
	cached_hash: u32,
	#[bin_serialize(skip)]
	runtime: Option<NotSerializable>,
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

#[test]
fn fixed_struct_with_skip_round_trips_consistently() {
	assert_eq!(FixedWithSkip::WIRE_WIDTH, WireWidth::fixed(6));
	assert_eq!(TupleFixedWithSkip::WIRE_WIDTH, WireWidth::fixed(6));
	assert_eq!(UnitFixed::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(AllSkippedFixed::WIRE_WIDTH, WireWidth::Zero);

	let input = FixedWithSkip {
		id: 0x1122_3344,
		cached_hash: 999,
		runtime: Some(NotSerializable(7)),
		flags: 0x5566,
	};
	let expected = FixedWithSkip {
		id: 0x1122_3344,
		cached_hash: 0,
		runtime: None,
		flags: 0x5566,
	};

	let bytes = to_bytes(&input);
	assert_eq!(bytes.len(), 6);
	assert_eq!(input.serialized_len(), 6);
	assert_eq!(FixedWithSkip::serialized_len_at(&bytes, 0), Ok(6));
	assert_eq!(from_bytes::<FixedWithSkip>(&bytes), Ok(expected.clone()));
	assert_eq!(
		from_bytes_par::<FixedWithSkip>(&bytes),
		Ok(expected.clone())
	);
	assert_eq!(FixedWithSkip::decode_region(&bytes), Ok(expected.clone()));
	assert_eq!(FixedWithSkip::deserialize_id(&bytes), Ok(0x1122_3344));
	assert_eq!(FixedWithSkip::deserialize_flags(&bytes), Ok(0x5566));

	let mut region = [0u8; 6];
	input.encode_region(&mut region).expect("encode_region");
	assert_eq!(region, bytes.as_slice());

	let vec_bytes = to_bytes(&vec![input.clone(), input]);
	assert_eq!(
		from_bytes::<Vec<FixedWithSkip>>(&vec_bytes),
		Ok(vec![expected.clone(), expected])
	);

	let tuple = TupleFixedWithSkip(10, String::from("ignored"), 20);
	let tuple_expected = TupleFixedWithSkip(10, String::new(), 20);
	let tuple_bytes = to_bytes(&tuple);
	assert_eq!(tuple_bytes.len(), 6);
	assert_eq!(
		from_bytes::<TupleFixedWithSkip>(&tuple_bytes),
		Ok(tuple_expected.clone())
	);
	assert_eq!(
		from_bytes_par::<TupleFixedWithSkip>(&tuple_bytes),
		Ok(tuple_expected.clone())
	);
	assert_eq!(
		from_bytes::<Vec<TupleFixedWithSkip>>(&to_bytes(&vec![tuple])),
		Ok(vec![tuple_expected])
	);

	assert_eq!(
		from_bytes::<UnitFixed>(&to_bytes(&UnitFixed)),
		Ok(UnitFixed)
	);
	assert_eq!(
		from_bytes_par::<UnitFixed>(&to_bytes(&UnitFixed)),
		Ok(UnitFixed)
	);
	let all_skipped = AllSkippedFixed {
		data: BigSkipped([7; 64]),
	};
	assert_eq!(to_bytes(&all_skipped), Vec::<u8>::new());
	assert_eq!(
		from_bytes::<AllSkippedFixed>(&[]),
		Ok(AllSkippedFixed {
			data: BigSkipped([0; 64]),
		})
	);
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(par)]
struct ReorderedWithSkip {
	name: String,
	id: u32,
	#[bin_serialize(skip)]
	transient: Option<NotSerializable>,
	tag: u16,
	notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(par)]
struct TupleReorderedWithSkip(
	String,
	u32,
	#[bin_serialize(skip)] Option<NotSerializable>,
	u16,
);

#[test]
fn parallel_deserialize_respects_reordered_layout_with_skipped_fields() {
	let input = ReorderedWithSkip {
		name: String::from("alpha"),
		id: 42,
		transient: Some(NotSerializable(1)),
		tag: 9,
		notes: vec![String::from("one"), String::from("two")],
	};
	let expected = ReorderedWithSkip {
		transient: None,
		..input.clone()
	};
	let bytes = to_bytes(&input);
	assert_eq!(
		from_bytes::<ReorderedWithSkip>(&bytes),
		Ok(expected.clone())
	);
	assert_eq!(from_bytes_par::<ReorderedWithSkip>(&bytes), Ok(expected));
	assert_eq!(ReorderedWithSkip::deserialize_id(&bytes), Ok(42));
	assert_eq!(ReorderedWithSkip::deserialize_tag(&bytes), Ok(9));
	assert_eq!(
		ReorderedWithSkip::deserialize_name(&bytes),
		Ok(String::from("alpha"))
	);

	let tuple = TupleReorderedWithSkip(
		String::from("hello"),
		77,
		Some(NotSerializable(2)),
		12,
	);
	let tuple_expected = TupleReorderedWithSkip(String::from("hello"), 77, None, 12);
	let tuple_bytes = to_bytes(&tuple);
	assert_eq!(
		from_bytes::<TupleReorderedWithSkip>(&tuple_bytes),
		Ok(tuple_expected.clone())
	);
	assert_eq!(
		from_bytes_par::<TupleReorderedWithSkip>(&tuple_bytes),
		Ok(tuple_expected)
	);
}

#[repr(u32)]
#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
enum MixedDiscriminants {
	First = 1,
	Second,
	Tenth = 10,
	Eleventh(u16),
}

#[test]
fn enum_discriminants_increment_from_previous_explicit_value() {
	let cases = [
		(MixedDiscriminants::First, 1u32),
		(MixedDiscriminants::Second, 2u32),
		(MixedDiscriminants::Tenth, 10u32),
		(MixedDiscriminants::Eleventh(55), 11u32),
	];
	for (value, expected_tag) in cases {
		let bytes = to_bytes(&value);
		assert_eq!(bytes[0], expected_tag as u8);
		assert_eq!(
			MixedDiscriminants::serialized_len_at(&bytes, 0),
			Ok(bytes.len())
		);
		assert_eq!(from_bytes::<MixedDiscriminants>(&bytes), Ok(value.clone()));
		assert_eq!(from_bytes_par::<MixedDiscriminants>(&bytes), Ok(value));
	}
}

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

#[test]
fn enum_named_fields_do_not_collide_with_macro_locals() {
	let mut value = HygieneEnum::Fields {
		buffer: vec![1, 2, 3],
		reader: 4,
		data: String::from("ok"),
		bytes: 5,
		cursor: 6,
		offset: 7,
		tag: true,
	};
	let encoded = to_bytes(&value);
	assert_eq!(from_bytes::<HygieneEnum>(&encoded), Ok(value.clone()));
	assert_eq!(from_bytes_par::<HygieneEnum>(&encoded), Ok(value.clone()));

	let mut reflected = Vec::new();
	value
		.get_field(0, &mut reflected)
		.expect("get_field on HygieneEnum");
	value
		.set_field(0, &reflected)
		.expect("set_field on HygieneEnum");
	assert_eq!(value.active_variant(), Some(0));
}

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
	pub struct VarStruct {
		pub s: String,
		pub n: u32,
	}

	#[derive(Debug, PartialEq, BinFormat)]
	#[bin_serialize(fixed)]
	pub struct FixedStruct {
		pub a: u32,
		pub b: u16,
	}

	#[derive(Debug, PartialEq, BinFormat)]
	pub enum TestEnum {
		Unit,
		Tuple(u32),
		Named { x: u32 },
	}

	#[derive(Debug, PartialEq, BinSerialize)]
	pub struct V1(pub u32);
	#[derive(Debug, PartialEq, BinSerialize)]
	pub struct V2(pub u32);
	impl From<V1> for V2 {
		fn from(v: V1) -> Self {
			Self(v.0)
		}
	}

	#[derive(Debug, PartialEq, BinSerialize, BinVersioned)]
	#[bin_versioned(latest = V2)]
	pub enum Versioned {
		V1(V1),
		V2(V2),
	}
}

#[test]
fn derives_compile_when_prelude_variants_are_shadowed() {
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
}

mod private_fields {
	use bin_serialize::BinFormat;

	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	struct PrivateInner(u32);

	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	pub struct PublicOuter {
		pub id: u16,
		inner: PrivateInner,
	}

	impl PublicOuter {
		pub fn new(id: u16, inner: u32) -> Self {
			Self {
				id,
				inner: PrivateInner(inner),
			}
		}
	}
}

#[test]
fn public_struct_with_private_field_type_compiles_and_round_trips() {
	let outer = private_fields::PublicOuter::new(7, 42);
	let bytes = to_bytes(&outer);
	assert_eq!(
		from_bytes::<private_fields::PublicOuter>(&bytes),
		Ok(outer.clone())
	);
	assert_eq!(
		from_bytes_par::<private_fields::PublicOuter>(&bytes),
		Ok(outer)
	);
	assert_eq!(private_fields::PublicOuter::deserialize_id(&bytes), Ok(7));
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
enum RecursiveExpr {
	Lit(i32),
	Neg(Box<RecursiveExpr>),
	All(Vec<RecursiveExpr>),
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct RecursiveTree<T> {
	value: T,
	children: Vec<RecursiveTree<T>>,
}

#[test]
fn derives_on_recursive_enum_and_generic_recursive_struct() {
	let expr = RecursiveExpr::All(vec![
		RecursiveExpr::Lit(1),
		RecursiveExpr::Neg(Box::new(RecursiveExpr::Lit(2))),
	]);
	let expr_bytes = to_bytes(&expr);
	assert_eq!(
		RecursiveExpr::serialized_len_at(&expr_bytes, 0),
		Ok(expr_bytes.len())
	);
	assert_eq!(from_bytes::<RecursiveExpr>(&expr_bytes), Ok(expr.clone()));
	assert_eq!(from_bytes_par::<RecursiveExpr>(&expr_bytes), Ok(expr));

	let tree = RecursiveTree {
		value: String::from("root"),
		children: vec![RecursiveTree {
			value: String::from("leaf"),
			children: Vec::new(),
		}],
	};
	let tree_bytes = to_bytes(&tree);
	assert_eq!(
		from_bytes::<RecursiveTree<String>>(&tree_bytes),
		Ok(tree.clone())
	);
	assert_eq!(
		from_bytes_par::<RecursiveTree<String>>(&tree_bytes),
		Ok(tree)
	);
}

#[derive(Debug, PartialEq, Eq, BinSerialize)]
struct GenericWithSkipped<T, U> {
	value: T,
	#[bin_serialize(skip)]
	cached: U,
}

#[derive(Debug, PartialEq, Eq, BinSerialize)]
struct GenericWithPhantom<T> {
	id: u32,
	#[bin_serialize(skip)]
	marker: PhantomData<T>,
}

#[derive(Debug, PartialEq, Eq)]
struct NonDefaultNonSerialize;

#[derive(Debug, PartialEq, Eq)]
struct NonSendValue(std::rc::Rc<u32>);

impl FixedWidth for NonSendValue {
	const WIDTH: usize = 4;

	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		(*self.0).encode_region(destination)
	}

	fn decode_region(bytes: &[u8]) -> BinResult<Self> {
		Ok(Self(std::rc::Rc::new(u32::decode_region(bytes)?)))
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
		Ok(Self(std::rc::Rc::new(u32::deserialize(reader)?)))
	}
}

#[derive(Debug, PartialEq, Eq, BinSerialize)]
enum GenericNonSendEnum<T> {
	Value(T),
}

#[test]
fn generic_bounds_support_skipped_default_phantom_and_non_send_enums() {
	let item = GenericWithSkipped {
		value: 9u32,
		cached: String::from("discarded"),
	};
	assert_eq!(
		from_bytes::<GenericWithSkipped<u32, String>>(&to_bytes(&item)),
		Ok(GenericWithSkipped {
			value: 9,
			cached: String::new(),
		})
	);

	let phantom: GenericWithPhantom<NonDefaultNonSerialize> = GenericWithPhantom {
		id: 5,
		marker: PhantomData,
	};
	assert_eq!(
		from_bytes::<GenericWithPhantom<NonDefaultNonSerialize>>(&to_bytes(&phantom)),
		Ok(GenericWithPhantom {
			id: 5,
			marker: PhantomData,
		})
	);

	let non_send = GenericNonSendEnum::Value(NonSendValue(std::rc::Rc::new(123)));
	assert_eq!(
		from_bytes::<GenericNonSendEnum<NonSendValue>>(&to_bytes(&non_send)),
		Ok(non_send)
	);
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct BigInMemory {
	payload: [u8; 4096],
	label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, BinSerialize)]
struct UnitVar;

#[test]
fn huge_varint_lengths_do_not_oom_or_hang() {
	// Encodes 0x3fff_ffff_ffff_ffff (max 8-byte QUIC varint) in 8 bytes.
	let max_quic_len = [0xffu8; 8];
	// Encodes 0x0000_0001_0000_0000 (4 GiB) in 8 bytes.
	let four_gib_len = [0xc0, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00];

	for malicious in [max_quic_len, four_gib_len] {
		assert!(from_bytes::<Vec<u8>>(&malicious).is_err());
		assert!(from_bytes::<Vec<u32>>(&malicious).is_err());
		assert!(from_bytes::<Vec<String>>(&malicious).is_err());
		assert!(from_bytes::<Vec<Vec<u8>>>(&malicious).is_err());
		assert!(from_bytes::<Vec<BigInMemory>>(&malicious).is_err());
		assert!(from_bytes::<VecDeque<u32>>(&malicious).is_err());
		assert!(from_bytes::<LinkedList<u32>>(&malicious).is_err());
		assert!(from_bytes::<HashMap<u32, u32>>(&malicious).is_err());
		assert!(from_bytes::<BTreeMap<u32, u32>>(&malicious).is_err());
		assert!(from_bytes::<HashSet<u32>>(&malicious).is_err());
		assert!(from_bytes::<BTreeSet<u32>>(&malicious).is_err());
		assert!(from_bytes::<String>(&malicious).is_err());
		assert!(Vec::<String>::serialized_len_at(&malicious, 0).is_err());
		assert!(deserialize_vec_element::<String>(&malicious, 0).is_err());
	}

	// Non-zero remaining bytes with large struct element size still stays bounded.
	let mut padded = four_gib_len.to_vec();
	padded.extend_from_slice(&[0u8; 64]);
	assert!(from_bytes::<Vec<BigInMemory>>(&padded).is_err());

	// Zero-wire-width collections (both ZST and non-ZST all-skipped types) also
	// reject huge malicious counts without OOMing or hanging.
	for malicious in [max_quic_len, four_gib_len] {
		assert!(from_bytes::<Vec<()>>(&malicious).is_err());
		assert!(from_bytes::<Vec<Tag>>(&malicious).is_err());
		assert!(from_bytes::<Vec<UnitFixed>>(&malicious).is_err());
		assert!(from_bytes_par::<Vec<UnitFixed>>(&malicious).is_err());
		assert!(from_bytes::<Vec<UnitVar>>(&malicious).is_err());
		assert!(from_bytes_par::<Vec<UnitVar>>(&malicious).is_err());
		assert!(from_bytes::<Vec<AllSkippedFixed>>(&malicious).is_err());
		assert!(from_bytes::<Vec<AllSkippedVar>>(&malicious).is_err());
		assert!(from_bytes::<VecDeque<Tag>>(&malicious).is_err());
		assert!(from_bytes::<VecDeque<AllSkippedFixed>>(&malicious).is_err());
		assert!(from_bytes::<LinkedList<()>>(&malicious).is_err());
		assert!(from_bytes::<LinkedList<Tag>>(&malicious).is_err());
		assert!(from_bytes::<HashSet<()>>(&malicious).is_err());
		assert!(from_bytes::<HashSet<Tag>>(&malicious).is_err());
		assert!(from_bytes::<BTreeSet<()>>(&malicious).is_err());
		assert!(from_bytes::<BTreeSet<Tag>>(&malicious).is_err());
		assert!(from_bytes::<HashMap<(), ()>>(&malicious).is_err());
		assert!(from_bytes::<HashMap<Tag, Tag>>(&malicious).is_err());
		assert!(from_bytes::<BTreeMap<(), ()>>(&malicious).is_err());
		assert!(from_bytes::<BTreeMap<Tag, Tag>>(&malicious).is_err());
		assert!(Vec::<UnitFixed>::serialized_len_at(&malicious, 0).is_err());
		assert!(Vec::<UnitVar>::serialized_len_at(&malicious, 0).is_err());
		assert!(HashMap::<Tag, Tag>::serialized_len_at(&malicious, 0).is_err());
		assert!(deserialize_vec_element::<UnitVar>(&malicious, 0).is_err());
		assert!(from_bytes::<Vec<IntermediateZeroWidth<u64>>>(&malicious).is_err());
	}

	// Trailing padding bytes cannot bypass fixed zero-width caps either.
	let mut padded_zero = four_gib_len.to_vec();
	padded_zero.extend_from_slice(&[0u8; 64]);
	assert!(from_bytes::<Vec<AllSkippedFixed>>(&padded_zero).is_err());
	assert!(from_bytes::<Vec<UnitVar>>(&padded_zero).is_err());

	// Legitimate zero-width collections and structs containing zero-width fields round-trip cleanly.
	let units = vec![UnitFixed; 70_000];
	assert_eq!(from_bytes::<Vec<UnitFixed>>(&to_bytes(&units)), Ok(units));
	let tags = vec![Tag; 70_000];
	assert_eq!(from_bytes::<Vec<Tag>>(&to_bytes(&tags)), Ok(tags));
	let skipped_items = vec![
		AllSkippedFixed {
			data: BigSkipped::default()
		};
		1_024
	];
	assert_eq!(
		from_bytes::<Vec<AllSkippedFixed>>(&to_bytes(&skipped_items)),
		Ok(skipped_items)
	);
}

#[test]
fn serialized_len_at_rejects_out_of_bounds_offset_without_panicking() {
	assert_eq!(
		MixedDiscriminants::serialized_len_at(&[], 5),
		Err(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})
	);
	assert_eq!(
		UnitVar::serialized_len_at(&[], 5),
		Err(BinError::UnexpectedEof {
			needed: 0,
			remaining: 0,
		})
	);
	assert_eq!(
		UnitFixed::serialized_len_at(&[], 5),
		Err(BinError::UnexpectedEof {
			needed: 0,
			remaining: 0,
		})
	);
	assert_eq!(
		<[u8; 0] as BinSerialize>::serialized_len_at(&[], 5),
		Err(BinError::UnexpectedEof {
			needed: 0,
			remaining: 0,
		})
	);
}

#[cfg(feature = "parallel")]
#[test]
fn spawn_deserialize_range_rejects_invalid_ranges() {
	use bin_serialize::spawn_deserialize_range;
	let encoded: Arc<[u8]> = Arc::from(to_bytes(&0x1234_5678u32));

	let inverted = spawn_deserialize_range::<u32>(
		Arc::clone(&encoded),
		std::ops::Range { start: 4, end: 2 },
	);
	assert_eq!(
		inverted.wait(),
		Err(BinError::IndexOutOfBounds { index: 4, len: 2 })
	);

	let oob = spawn_deserialize_range::<u32>(Arc::clone(&encoded), 2..10);
	assert_eq!(
		oob.wait(),
		Err(BinError::UnexpectedEof {
			needed: 8,
			remaining: 2,
		})
	);
}

#[test]
fn bit_packed_bitmaps_reject_nonzero_padding_bits() {
	fn assert_dirty<T: BinSerialize>(bytes: &[u8]) {
		assert!(matches!(
			from_bytes::<T>(bytes),
			Err(BinError::InvalidValue { .. })
		));
		assert!(matches!(
			from_bytes_par::<T>(bytes),
			Err(BinError::InvalidValue { .. })
		));
	}
	let expected = [
		false, true, false, true, false, true, false, true, true, true,
	];
	let clean = [0b1010_1010u8, 0b0000_0011u8];
	let dirty = [0b1010_1010u8, 0b1111_1111u8];
	assert_eq!(from_bytes::<[bool; 10]>(&clean), Ok(expected));
	assert_dirty::<[bool; 10]>(&dirty);
	assert!(matches!(
		<[bool; 10] as FixedWidth>::decode_region(&dirty),
		Err(BinError::InvalidValue { .. })
	));
	assert_dirty::<Vec<bool>>(&[3, 0b0000_1101]);
	assert_dirty::<Vec<Option<u8>>>(&[3, 0b0000_1001, 42]);
	assert_dirty::<Vec<Result<u8, u8>>>(&[3, 0b0000_1001, 1, 2, 3]);
	assert!(matches!(
		Vec::<Option<u8>>::serialized_len_at(&[3, 0b0000_1001, 42], 0),
		Err(BinError::InvalidValue { .. })
	));
}

#[test]
fn empty_enum_compiles_for_serialize_and_reflect_and_validates_tags() {
	#[derive(Debug, PartialEq, Eq, bin_serialize::BinFormat)]
	enum Empty {}

	assert_eq!(<Empty as bin_serialize::BinReflect>::field_count(), 0);
	assert_eq!(to_bytes(&Vec::<Empty>::new()), vec![0]);
	assert_eq!(from_bytes::<Vec<Empty>>(&[0]), Ok(Vec::new()));
	assert_eq!(from_bytes_par::<Vec<Empty>>(&[0]), Ok(Vec::new()));
	for (input, is_eof) in [(&[1][..], true), (&[1, 42][..], false)] {
		let res = from_bytes::<Vec<Empty>>(input);
		if is_eof {
			assert!(matches!(
				res,
				Err(BinError::UnexpectedEof {
					needed: 1,
					remaining: 0
				})
			));
		} else {
			assert!(matches!(res, Err(BinError::InvalidEnumTag { tag: 42, .. })));
		}
	}
	assert_eq!(
		Vec::<Empty>::serialized_len_at(&[1, 0x40, 0x01], 0),
		Err(BinError::NonCanonicalLength(1))
	);
}

#[derive(Debug, PartialEq, Eq, BinSerialize)]
#[bin_serialize(debug_print)]
struct DebugPrintedReordered {
	label: String,
	id: u32,
}

#[test]
fn debug_print_on_reordered_struct_round_trips() {
	let value = DebugPrintedReordered {
		label: String::from("check"),
		id: 7,
	};
	let bytes = to_bytes(&value);
	assert_eq!(from_bytes::<DebugPrintedReordered>(&bytes), Ok(value));
}

#[derive(
	Debug, Clone, PartialEq, Eq, Default, Hash, PartialOrd, Ord, BinSerialize,
)]
pub struct Tag;

#[derive(Debug, Clone, PartialEq, Eq, Default, BinSerialize)]
struct AllSkippedVar {
	#[bin_serialize(skip)]
	payload: BigSkipped,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct IntermediateZeroWidth<T> {
	pub version: u32,
	pub tag: Tag,
	pub marker: PhantomData<T>,
}

#[test]
fn intermediate_zero_width_struct_round_trips_and_supports_accessors() {
	let item = IntermediateZeroWidth::<String> {
		version: 7,
		tag: Tag,
		marker: PhantomData,
	};
	let bytes = to_bytes(&item);
	assert_eq!(bytes.len(), 4);
	assert_eq!(
		from_bytes::<IntermediateZeroWidth<String>>(&bytes),
		Ok(item.clone())
	);
	assert_eq!(
		IntermediateZeroWidth::<String>::deserialize_version(&bytes),
		Ok(7)
	);
	assert_eq!(
		IntermediateZeroWidth::<String>::deserialize_tag(&bytes),
		Ok(Tag)
	);

	let items = vec![item; 128];
	let vec_bytes = to_bytes(&items);
	assert_eq!(vec_bytes.len(), 2 + 128 * 4);
	assert_eq!(
		from_bytes::<Vec<IntermediateZeroWidth<String>>>(&vec_bytes),
		Ok(items)
	);
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed, par)]
struct GenericFixedPar<T> {
	id: u32,
	value: T,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed)]
struct BorrowedFixed<'a> {
	marker: PhantomData<&'a u8>,
	id: u32,
}

#[test]
fn generic_fixed_par_and_borrowed_fixed_work() {
	let value = GenericFixedPar {
		id: 12,
		value: 34u64,
	};
	let bytes = to_bytes(&value);
	assert_eq!(bytes.len(), 12);
	assert_eq!(
		from_bytes::<GenericFixedPar<u64>>(&bytes),
		Ok(value.clone())
	);
	assert_eq!(from_bytes_par::<GenericFixedPar<u64>>(&bytes), Ok(value));
	assert_eq!(GenericFixedPar::<u64>::deserialize_value(&bytes), Ok(34));

	let borrowed = BorrowedFixed {
		marker: PhantomData,
		id: 99,
	};
	let bbytes = to_bytes(&borrowed);
	assert_eq!(bbytes.len(), 4);
	assert_eq!(from_bytes::<BorrowedFixed<'_>>(&bbytes), Ok(borrowed));
}

mod custom_crate_and_raw_idents {
	use bin_serialize as custom_bin;
	use custom_bin::{BinReflect, BinSerialize, BinVersioned};

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinReflect)]
	#[bin_serialize(crate = custom_bin)]
	#[bin_reflect(crate = "custom_bin")]
	pub struct RawIdentRecord {
		pub r#type: u32,
		pub r#match: String,
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinVersioned)]
	#[bin_serialize(crate = custom_bin)]
	#[bin_versioned(latest = RawIdentRecord, crate = custom_bin)]
	pub enum RawVersioned {
		V1(RawIdentRecord),
	}

	#[test]
	fn renamed_crate_path_and_raw_identifiers_work() {
		let mut rec = RawIdentRecord {
			r#type: 42,
			r#match: String::from("ok"),
		};
		let bytes = custom_bin::to_bytes(&rec);
		assert_eq!(
			custom_bin::from_bytes::<RawIdentRecord>(&bytes),
			Ok(rec.clone())
		);
		assert_eq!(RawIdentRecord::deserialize_type(&bytes), Ok(42));
		assert_eq!(
			RawIdentRecord::deserialize_match(&bytes),
			Ok(String::from("ok"))
		);
		assert_eq!(RawIdentRecord::field_name(0), Some("type"));
		assert_eq!(RawIdentRecord::field_name(1), Some("match"));

		rec.set_field(0, &custom_bin::to_bytes(&77u32))
			.expect("set r#type");
		assert_eq!(rec.r#type, 77);
		assert_eq!(RawVersioned::V1(rec.clone()).latest(), rec);
	}
}

mod restricted_visibility_check {
	#![deny(unreachable_pub)]

	mod inner {
		use bin_serialize::BinSerialize;

		#[derive(Debug, PartialEq, Eq, BinSerialize)]
		pub(super) struct SuperStruct {
			pub(crate) crate_field: u32,
			pub(super) super_field: u16,
		}
	}

	#[test]
	fn super_struct_with_crate_field_caps_accessor_without_unreachable_pub() {
		let bytes = bin_serialize::to_bytes(&inner::SuperStruct {
			crate_field: 11,
			super_field: 22,
		});
		assert_eq!(inner::SuperStruct::deserialize_crate_field(&bytes), Ok(11));
		assert_eq!(inner::SuperStruct::deserialize_super_field(&bytes), Ok(22));
	}
}

#[test]
fn deeply_nested_payloads_return_max_depth_exceeded_instead_of_stack_overflow() {
	// Construct a deeply nested RecursiveExpr::Neg chain exceeding DEFAULT_MAX_DEPTH (128).
	// Tag 1 = Neg(Box<RecursiveExpr>), tag 0 = Lit(i32).
	let mut deep_bytes = vec![1u8; 200];
	deep_bytes.push(0u8);
	deep_bytes.extend_from_slice(&42i32.to_le_bytes());
	assert_eq!(
		from_bytes::<RecursiveExpr>(&deep_bytes),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		RecursiveExpr::serialized_len_at(&deep_bytes, 0),
		Err(BinError::MaxDepthExceeded)
	);

	// Columnar Vec<Self> recursion (RecursiveExpr::All and RecursiveTree) also enforces depth.
	let mut deep_all = Vec::with_capacity(405);
	for _ in 0..200 {
		deep_all.extend_from_slice(&[2u8, 1u8]);
	}
	deep_all.push(0u8);
	deep_all.extend_from_slice(&7i32.to_le_bytes());
	assert_eq!(
		from_bytes::<RecursiveExpr>(&deep_all),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		from_bytes_par::<RecursiveExpr>(&deep_all),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		RecursiveExpr::serialized_len_at(&deep_all, 0),
		Err(BinError::MaxDepthExceeded)
	);

	let mut deep_tree = Vec::with_capacity(402);
	for _ in 0..200 {
		deep_tree.extend_from_slice(&[1u8, 1u8]);
	}
	deep_tree.extend_from_slice(&[0u8, 0u8]);
	assert_eq!(
		from_bytes::<RecursiveTree<u8>>(&deep_tree),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		RecursiveTree::<u8>::serialized_len_at(&deep_tree, 0),
		Err(BinError::MaxDepthExceeded)
	);
	let mut deep_tree_vec = vec![1u8];
	deep_tree_vec.extend_from_slice(&deep_tree);
	assert_eq!(
		deserialize_vec_element::<RecursiveTree<u8>>(&deep_tree_vec, 0),
		Err(BinError::MaxDepthExceeded)
	);

	// Parallel pre-scan and accessors past recursive fields also enforce depth.
	#[derive(Debug, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct Envelope {
		expr: RecursiveExpr,
		note: String,
	}
	let mut env_bytes = deep_bytes;
	String::from("tail").serialize(&mut env_bytes);
	assert_eq!(
		from_bytes_par::<Envelope>(&env_bytes),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Envelope::deserialize_note(&env_bytes),
		Err(BinError::MaxDepthExceeded)
	);
	let mut env_col = vec![1u8];
	env_col.extend_from_slice(&env_bytes);
	assert_eq!(
		Envelope::deserialize_column_note(&env_col),
		Err(BinError::MaxDepthExceeded)
	);

	// Custom max depth via BinReader::with_max_depth works cleanly.
	let shallow_expr = RecursiveExpr::Neg(Box::new(RecursiveExpr::Neg(Box::new(
		RecursiveExpr::Lit(7),
	))));
	let shallow_bytes = to_bytes(&shallow_expr);
	let mut tight_reader = BinReader::with_max_depth(&shallow_bytes, 1);
	assert_eq!(
		RecursiveExpr::deserialize(&mut tight_reader),
		Err(BinError::MaxDepthExceeded)
	);
	let mut ok_reader = BinReader::with_max_depth(&shallow_bytes, 4);
	assert_eq!(RecursiveExpr::deserialize(&mut ok_reader), Ok(shallow_expr));
	assert_eq!(ok_reader.remaining(), 0);
}
