//! DecodeOptions, recursion-depth limits, memory budgets, zero-width work limits,
//! and untrusted/malformed input DoS resistance tests.

#![deny(warnings)]
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;

use bin_serialize::{
	BinError, BinFormat, BinReader, BinReflect, BinReflectError, BinResult,
	BinSerialize, BinaryArrayAlgorithm, DEFAULT_MAX_DEPTH, DecodeOptions,
	FixedSequenceAlgorithm, FixedWidth, MAX_ZERO_WIDTH_ELEMENTS,
	ScanningSequenceAlgorithm, StandardArrayAlgorithm, WireWidth,
	deserialize_vec_element, deserialize_vec_element_with, from_bytes,
	from_bytes_par, from_bytes_par_with, from_bytes_with, to_bytes,
};

fn mem_budget(max_memory_bytes: usize) -> DecodeOptions {
	DecodeOptions::DEFAULT.with_max_memory_bytes(max_memory_bytes)
}

#[derive(
	Debug, Clone, PartialEq, Eq, Default, Hash, PartialOrd, Ord, BinSerialize,
)]
struct UnitVar;

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed)]
struct UnitFixed;

#[derive(Debug, Clone, PartialEq, Eq)]
struct BigPad([u8; 64]);
impl Default for BigPad {
	fn default() -> Self {
		Self([0; 64])
	}
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed)]
struct AllSkippedFixed {
	#[bin_serialize(skip)]
	_pad: BigPad,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct AllSkippedVar {
	#[bin_serialize(skip)]
	_pad: BigPad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManualZeroByteVar;
impl BinSerialize for ManualZeroByteVar {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;
	fn serialize(&self, _: &mut Vec<u8>) {}
	fn serialized_len(&self) -> usize {
		0
	}
	fn skip(_: &mut BinReader<'_>) -> BinResult<()> {
		Ok(())
	}
	fn deserialize(_: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManualOneByteVar(u8);
impl BinSerialize for ManualOneByteVar {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;
	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.push(self.0);
	}
	fn serialized_len(&self) -> usize {
		1
	}
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		u8::skip(reader)
	}
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self(u8::deserialize(reader)?))
	}
}

#[derive(Debug, Clone, PartialEq)]
struct CustomBudgetFixed(u8);
impl BinSerialize for CustomBudgetFixed {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(1);
	fn serialize(&self, out: &mut Vec<u8>) {
		out.push(self.0);
	}
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		let mut child = reader.enter_nested()?;
		child.charge_memory(3)?;
		Ok(Self(child.read()?))
	}
}
impl FixedWidth for CustomBudgetFixed {}

#[test]
fn trusted_options_keep_wire_validation_and_builders_compose() {
	let bytes = "hello".to_bytes();
	assert_eq!(
		String::from_bytes(&bytes),
		from_bytes_with::<String>(&bytes, DecodeOptions::DEFAULT)
	);
	assert_eq!(
		String::from_bytes_with(&bytes, DecodeOptions::Trusted),
		Ok("hello".into())
	);
	assert_eq!(
		String::from_bytes_par_with(&bytes, DecodeOptions::Trusted),
		Ok("hello".into())
	);

	let mut stream = bytes.clone();
	stream.push(42);
	assert_eq!(
		from_bytes_with::<String>(&stream, DecodeOptions::Trusted),
		Err(BinError::TrailingBytes(1))
	);
	assert_eq!(
		from_bytes_par_with::<String>(&stream, DecodeOptions::Trusted),
		Err(BinError::TrailingBytes(1))
	);
	assert_eq!(
		String::from_bytes_prefix_with(&stream, DecodeOptions::Trusted),
		Ok(("hello".into(), bytes.len()))
	);
	assert_eq!(
		String::from_bytes_prefix_with(&stream, mem_budget(4)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		bool::from_bytes_with(&[2], DecodeOptions::Trusted),
		Err(BinError::InvalidBool(2))
	);
	assert_eq!(
		String::from_bytes_with(&[1, 0xff], DecodeOptions::Trusted),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		Vec::<u8>::from_bytes_with(&[0x40, 0], DecodeOptions::Trusted),
		Err(BinError::NonCanonicalLength(0))
	);
	assert_eq!(
		BTreeMap::<u16, u32>::from_bytes_with(&[2, 0, 0, 0], DecodeOptions::Trusted),
		Err(BinError::UnexpectedEof {
			needed: 12,
			remaining: 3,
		})
	);

	// Narrowing depth on Trusted keeps zero-width and memory limits lifted.
	let shallow_trusted = DecodeOptions::Trusted.with_max_recursion_depth(1);
	let over_zw = vec![(); MAX_ZERO_WIDTH_ELEMENTS + 1].to_bytes();
	assert_eq!(
		Vec::<()>::from_bytes_with(&over_zw, shallow_trusted)
			.unwrap()
			.len(),
		MAX_ZERO_WIDTH_ELEMENTS + 1
	);
	assert_eq!(
		Vec::<Box<u8>>::from_bytes_with(
			&vec![Box::new(1u8)].to_bytes(),
			shallow_trusted
		),
		Err(BinError::MaxDepthExceeded)
	);

	// Unlimited memory still rejects overflowing allocation counts cleanly.
	for opts in [
		DecodeOptions::Trusted.with_max_zero_width_elements(100),
		DecodeOptions::DEFAULT.with_max_memory_bytes(usize::MAX),
	] {
		let reader = BinReader::with_options(&[], opts);
		assert_eq!(
			reader.alloc_vec::<u64>(usize::MAX),
			Err(BinError::AllocationFailed)
		);
		reader.charge_memory(usize::MAX).unwrap();
		reader.charge_memory(1).unwrap();
	}

	// Overflowing collection cost estimates under Trusted return AllocationFailed,
	// never MemoryLimitExceeded.
	let huge_count: Vec<u8> = if usize::BITS <= 32 {
		((0b11u64 << 62) | (usize::MAX as u64))
			.to_be_bytes()
			.to_vec()
	} else {
		vec![0xffu8; 9]
	};
	assert_eq!(
		from_bytes_with::<HashSet<()>>(&huge_count, DecodeOptions::Trusted),
		Err(BinError::AllocationFailed)
	);
	assert_eq!(
		from_bytes_with::<BTreeSet<()>>(&huge_count, DecodeOptions::Trusted),
		Err(BinError::AllocationFailed)
	);
	assert_eq!(
		from_bytes_with::<LinkedList<()>>(&huge_count, DecodeOptions::Trusted),
		Err(BinError::AllocationFailed)
	);
	assert_eq!(
		from_bytes_with::<HashMap<(), ()>>(&huge_count, DecodeOptions::Trusted),
		Err(BinError::AllocationFailed)
	);
	assert_eq!(
		from_bytes_with::<BTreeMap<(), ()>>(&huge_count, DecodeOptions::Trusted),
		Err(BinError::AllocationFailed)
	);
}

#[test]
fn memory_budget_enforcement_and_preservation_on_error() {
	// Empty payloads and scalar primitives succeed at 0 budget.
	let zero = mem_budget(0);
	assert_eq!(u32::from_bytes_with(&42u32.to_bytes(), zero), Ok(42));
	assert_eq!(Vec::<u32>::from_bytes_with(&[0], zero), Ok(Vec::new()));
	assert_eq!(Vec::<u32>::from_bytes_par_with(&[0], zero), Ok(Vec::new()));
	assert_eq!(String::from_bytes_with(&[0], zero), Ok(String::new()));

	// Exact byte boundaries for flat storage & owned string payloads.
	for decode in [String::from_bytes_with, String::from_bytes_par_with] {
		assert_eq!(
			decode(&"hello".to_bytes(), mem_budget(4)),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(
			decode(&"hello".to_bytes(), mem_budget(5)),
			Ok("hello".into())
		);
	}
	let nums = vec![10u64, 20, 30, 40];
	let num_bytes = nums.to_bytes();
	for decode in [Vec::<u64>::from_bytes_with, Vec::<u64>::from_bytes_par_with] {
		assert_eq!(
			decode(&num_bytes, mem_budget(31)),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(decode(&num_bytes, mem_budget(32)), Ok(nums.clone()));
	}

	// Containers, nested vectors, enums, and node/table collections enforce memory
	// limits.
	fn assert_enforced<T>(value: T, too_small: usize)
	where
		T: BinSerialize<DeserTarget = T> + PartialEq + std::fmt::Debug,
	{
		let wire = value.to_bytes();
		assert_eq!(
			T::from_bytes_with(&wire, mem_budget(too_small)),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(
			T::from_bytes_par_with(&wire, mem_budget(too_small)),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(T::from_bytes(&wire), Ok(value));
	}
	assert_enforced(vec![42u8; 20], 19);
	assert_enforced(vec![true; 17], 16);
	assert_enforced(Box::new(1u64), 7);
	assert_enforced(vec![String::from("a"), String::from("β")], 10);
	assert_enforced(vec![vec![42u16], vec![], vec![5, 6]], 10);
	assert_enforced(vec![None, Some(1u32)], 1);
	assert_enforced(vec![Ok::<u32, u32>(1), Err(2), Ok(3)], 1);
	assert_enforced(VecDeque::from([42u16, 1]), 3);
	assert_enforced(LinkedList::from([42u64]), 7);
	// A packed column still needs one node per decoded boolean.
	let rows = vec![LinkedList::from([true, false])];
	let bytes = rows.to_bytes();
	let charge = size_of::<LinkedList<bool>>()
		+ 2 * (size_of::<bool>() + 2 * size_of::<usize>());
	assert_eq!(
		from_bytes_with::<Vec<LinkedList<bool>>>(&bytes, mem_budget(charge)),
		Ok(rows.clone())
	);
	assert_enforced(rows, charge - 1);
	assert_enforced(HashSet::from([1u32]), 3);
	assert_enforced(HashMap::from([(1u32, 2u32)]), 7);
	assert_enforced(BTreeSet::from([1u32]), 3);
	assert_enforced(BTreeMap::from([(1u32, 2u32)]), 7);

	// Columnar payload enums stream from cursors without double-charging temporary
	// field Vecs.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum StreamedEnum {
		A { x: u64, y: u64, label: String },
		B(u64),
	}
	let enum_rows: Vec<StreamedEnum> = (0..16u64)
		.map(|i| StreamedEnum::A {
			x: i,
			y: i * 2,
			label: String::from("abcd"),
		})
		.collect();
	let enum_wire = enum_rows.to_bytes();
	let exact_enum_bytes =
		enum_rows.len() * std::mem::size_of::<StreamedEnum>() + enum_rows.len() * 4;
	assert_eq!(
		from_bytes_with::<Vec<StreamedEnum>>(
			&enum_wire,
			mem_budget(exact_enum_bytes - 1),
		),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		from_bytes_with::<Vec<StreamedEnum>>(
			&enum_wire,
			mem_budget(exact_enum_bytes),
		),
		Ok(enum_rows.clone())
	);
	assert_eq!(
		from_bytes_par_with::<Vec<StreamedEnum>>(
			&enum_wire,
			mem_budget(exact_enum_bytes),
		),
		Ok(enum_rows)
	);

	// Skipped large inline fields cannot bypass memory budgets on invalid inputs.
	#[derive(Debug, Clone, PartialEq, Eq)]
	struct HugePad([u8; 65_536]);
	impl Default for HugePad {
		fn default() -> Self {
			Self([0; 65_536])
		}
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct FixedWithHugeSkip {
		flag: bool,
		#[bin_serialize(skip)]
		_pad: HugePad,
	}
	let count = 16_384u32;
	let mut bad = (count | (0b10 << 30)).to_be_bytes().to_vec();
	bad.resize(4 + count as usize, 0xff);
	assert_eq!(
		from_bytes::<Vec<FixedWithHugeSkip>>(&bad),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		from_bytes::<Vec<FixedWithHugeSkip>>(&[1, 0xff]),
		Err(BinError::InvalidBool(0xff))
	);
	bad.resize(bad.len() + (count as usize).div_ceil(8), 0xff);
	assert_eq!(
		from_bytes::<Vec<Option<FixedWithHugeSkip>>>(&bad),
		Err(BinError::MemoryLimitExceeded)
	);

	// Rejected charges never wrap or consume the remaining reader budget.
	let reader = BinReader::with_options(&[], mem_budget(8));
	assert_eq!(
		reader.alloc_vec::<u64>(usize::MAX),
		Err(BinError::MemoryLimitExceeded)
	);
	reader.charge_memory(3).unwrap();
	assert_eq!(reader.charge_memory(6), Err(BinError::MemoryLimitExceeded));
	reader.charge_memory(5).unwrap();
	assert_eq!(reader.charge_memory(1), Err(BinError::MemoryLimitExceeded));

	// Fixed regions, nested fixed cursors, partial deserialization, accessors, and reflection
	// honor options.
	#[derive(Debug, Clone, PartialEq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct Pair {
		left: CustomBudgetFixed,
		right: CustomBudgetFixed,
	}
	let pair = Pair {
		left: CustomBudgetFixed(1),
		right: CustomBudgetFixed(2),
	};
	let pair_wire = pair.to_bytes();
	assert_eq!(
		CustomBudgetFixed::decode_region_with(&[7], mem_budget(2)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		CustomBudgetFixed::decode_region_with(&[7], mem_budget(3)),
		Ok(CustomBudgetFixed(7))
	);
	assert_eq!(
		Pair::deserialize_right_with(&pair_wire, mem_budget(2)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		Pair::deserialize_right_with(&pair_wire, mem_budget(3)),
		Ok(CustomBudgetFixed(2))
	);
	let nested_custom = vec![vec![CustomBudgetFixed(1), CustomBudgetFixed(2)]];
	let nested_wire = nested_custom.to_bytes();
	assert_eq!(
		Vec::<Vec<CustomBudgetFixed>>::from_bytes_with(
			&nested_wire,
			DecodeOptions::DEFAULT.with_max_recursion_depth(2),
		),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Vec::<Vec<CustomBudgetFixed>>::from_bytes(&nested_wire),
		Ok(nested_custom)
	);

	#[derive(Debug, PartialEq, BinFormat)]
	struct Packet {
		id: u32,
		label: String,
	}
	let pkt = Packet {
		id: 7,
		label: "abcdef".into(),
	};
	let pkt_wire = pkt.to_bytes();
	assert_eq!(
		Packet::deserialize_label_with(&pkt_wire, mem_budget(5)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		Packet::deserialize_label_with(&pkt_wire, mem_budget(6)),
		Ok("abcdef".into())
	);
	let rows_wire = vec![
		Packet {
			id: 1,
			label: "hello".into(),
		},
		Packet {
			id: 2,
			label: "world".into(),
		},
	]
	.to_bytes();
	assert_eq!(
		Packet::deserialize_column_id_with(&rows_wire, mem_budget(7)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		Packet::deserialize_column_id_with(&rows_wire, mem_budget(8)),
		Ok(vec![1, 2])
	);
	assert_eq!(
		Packet::deserialize_column_id_with(
			&[0],
			DecodeOptions::DEFAULT.with_max_recursion_depth(0),
		),
		Err(BinError::MaxDepthExceeded)
	);
	let str_vec_wire = vec![String::from("hello"), String::from("world")].to_bytes();
	assert_eq!(
		deserialize_vec_element_with::<String>(&str_vec_wire, 1, mem_budget(4)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		deserialize_vec_element_with::<String>(&str_vec_wire, 1, mem_budget(5)),
		Ok("world".into())
	);
	let mut target = Packet {
		id: 0,
		label: String::new(),
	};
	let label_bytes = to_bytes(&String::from("abcdef"));
	assert_eq!(
		target.set_field_with(1, &label_bytes, mem_budget(5)),
		Err(BinReflectError::Deserialize(BinError::MemoryLimitExceeded))
	);
	target
		.set_field_with(1, &label_bytes, mem_budget(6))
		.unwrap();
	assert_eq!(target.label, "abcdef");
}

#[test]
fn recursion_depth_limits_structural_skips_and_restoration() {
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum Chain {
		End,
		Next(Box<Chain>),
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum Tree {
		Leaf(u16),
		Branch(Box<Tree>, Box<Tree>),
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct RecursiveTree<T> {
		value: T,
		children: Vec<RecursiveTree<T>>,
	}

	// Exceeding DEFAULT_MAX_DEPTH returns MaxDepthExceeded; Trusted decodes it.
	let mut deep_chain = Chain::End;
	for _ in 0..=DEFAULT_MAX_DEPTH {
		deep_chain = Chain::Next(Box::new(deep_chain));
	}
	let deep_wire = deep_chain.to_bytes();
	assert_eq!(
		Chain::from_bytes(&deep_wire),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(Chain::wire_len(&deep_wire), Err(BinError::MaxDepthExceeded));
	assert_eq!(
		Chain::from_bytes_with(&deep_wire, DecodeOptions::Trusted),
		Ok(deep_chain)
	);

	// Columnar recursive Vec<Self> and parallel pre-scan / accessors enforce depth.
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
		from_bytes_par::<RecursiveTree<u8>>(&deep_tree),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		RecursiveTree::<u8>::wire_len(&deep_tree),
		Err(BinError::MaxDepthExceeded)
	);
	#[derive(Debug, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct Envelope {
		chain: Chain,
		note: String,
	}
	let mut env_bytes = deep_wire;
	String::from("tail").serialize(&mut env_bytes);
	assert_eq!(
		from_bytes_par::<Envelope>(&env_bytes),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Envelope::deserialize_note(&env_bytes),
		Err(BinError::MaxDepthExceeded)
	);

	// Exact depth boundary for Box tree + empty vs non-empty Vec<Vec<u8>> + O(1)
	// zero-width array skip.
	let tree = Tree::Branch(
		Box::new(Tree::Branch(
			Box::new(Tree::Leaf(1)),
			Box::new(Tree::Leaf(2)),
		)),
		Box::new(Tree::Leaf(3)),
	);
	let tree_bytes = tree.to_bytes();
	let d1 = DecodeOptions::DEFAULT.with_max_recursion_depth(1);
	let d2 = DecodeOptions::DEFAULT.with_max_recursion_depth(2);
	assert_eq!(Tree::from_bytes_with(&tree_bytes, d2), Ok(tree.clone()));
	assert_eq!(Tree::from_bytes_par_with(&tree_bytes, d2), Ok(tree));
	assert_eq!(
		Tree::from_bytes_with(&tree_bytes, d1),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Tree::wire_len_with(&tree_bytes, d1),
		Err(BinError::MaxDepthExceeded)
	);

	let empty_nested = vec![Vec::<u8>::new()].to_bytes();
	let nonempty_nested = vec![vec![42u8]].to_bytes();
	assert_eq!(
		Vec::<Vec<u8>>::from_bytes_with(&empty_nested, d1),
		Ok(vec![vec![]])
	);
	assert_eq!(
		Vec::<Vec<u8>>::from_bytes_with(&nonempty_nested, d1),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Vec::<Vec<u8>>::wire_len_with(&nonempty_nested, d1),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Vec::<Vec<u8>>::from_bytes_with(&nonempty_nested, d2),
		Ok(vec![vec![42u8]])
	);

	let d0 = DecodeOptions::DEFAULT.with_max_recursion_depth(0);
	assert_eq!(
		Option::<Option<u8>>::from_bytes_with(&[1, 1, 7], d0),
		Ok(Some(Some(7)))
	);
	assert_eq!(<[Box<()>; 1]>::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(
		<[Box<()>; 1]>::from_bytes_with(&[], d0),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(<[Box<()>; 1]>::wire_len_with(&[], d0), Ok(0));

	// Default BinaryArrayAlgorithm::skip preserves reader depth.
	struct VarArrayAlg;
	impl<const N: usize> BinaryArrayAlgorithm<Box<u8>, N> for VarArrayAlg {
		const WIRE_WIDTH: WireWidth = WireWidth::Variable;
		fn serialize(values: &[Box<u8>; N], buffer: &mut Vec<u8>) {
			for v in values {
				v.serialize(buffer);
			}
		}
		fn serialized_len(values: &[Box<u8>; N]) -> usize {
			values.iter().map(BinSerialize::serialized_len).sum()
		}
		fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[Box<u8>; N]> {
			let mut out = Vec::with_capacity(N);
			for _ in 0..N {
				out.push(Box::<u8>::deserialize(reader)?);
			}
			Ok(out.try_into().unwrap())
		}
	}
	let mut r0 = BinReader::with_max_depth(&[42], 0);
	assert_eq!(
		<VarArrayAlg as BinaryArrayAlgorithm<Box<u8>, 1>>::skip(&mut r0),
		Err(BinError::MaxDepthExceeded)
	);

	// Depth guard restores remaining_depth on decode/skip failure.
	let mut bad_utf8 = vec![String::from("ab")].to_bytes();
	*bad_utf8.last_mut().unwrap() = 0xFF;
	let mut reader = BinReader::with_options(&bad_utf8, d2);
	assert_eq!(
		Vec::<String>::deserialize(&mut reader),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(reader.remaining_depth(), 2);

	let mut reader = BinReader::with_options(&tree_bytes, d1);
	assert_eq!(Tree::skip(&mut reader), Err(BinError::MaxDepthExceeded));
	assert_eq!(reader.remaining_depth(), 1);
}

#[test]
fn zero_width_limits_undeclared_zero_width_and_non_capping() {
	// Default MAX_ZERO_WIDTH_ELEMENTS boundary across decode, wire_len, prefix, and
	// partial deserialization.
	let over_bytes = vec![(); MAX_ZERO_WIDTH_ELEMENTS + 1].to_bytes();
	let exact_bytes = vec![(); MAX_ZERO_WIDTH_ELEMENTS].to_bytes();
	assert_eq!(
		from_bytes::<Vec<()>>(&exact_bytes).unwrap().len(),
		MAX_ZERO_WIDTH_ELEMENTS
	);
	assert_eq!(
		from_bytes::<Vec<()>>(&over_bytes),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<()>::wire_len(&over_bytes),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		deserialize_vec_element::<()>(&over_bytes, 0),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		deserialize_vec_element_with::<()>(
			&over_bytes,
			MAX_ZERO_WIDTH_ELEMENTS,
			DecodeOptions::Trusted,
		),
		Ok(())
	);
	// Trailing bytes cannot make an over-budget zero-width prefix acceptable.
	let mut padded = over_bytes.clone();
	padded.extend_from_slice(&[0x55; 128]);
	assert_eq!(
		Vec::<()>::from_bytes_prefix(&padded),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<UnitVar>::from_bytes_prefix(&padded),
		Err(BinError::ZeroWidthLimitExceeded)
	);

	// Configurable limit bounds flat, nested, fixed-array, container, and parallel
	// zero-width decodes.
	let lim10 = DecodeOptions::DEFAULT.with_max_zero_width_elements(10);
	let lim9 = DecodeOptions::DEFAULT.with_max_zero_width_elements(9);
	assert_eq!(Vec::<()>::from_bytes_with(&[10], lim10), Ok(vec![(); 10]));
	assert_eq!(
		Vec::<()>::from_bytes_with(&[10], lim9),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	// Nested [(); 8] array amplification.
	assert_eq!(
		Vec::<[(); 8]>::from_bytes_with(&[2], lim10),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<[(); 8]>::from_bytes_par_with(&[2], lim10),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	// Nested Vec<Vec<()>> enforces total across rows even when partially deserializing row 0.
	let nested_zw = vec![vec![(); 5], vec![(); 5]].to_bytes();
	assert_eq!(
		Vec::<Vec<()>>::from_bytes_with(&nested_zw, lim10)
			.unwrap()
			.len(),
		2
	);
	for err in [
		Vec::<Vec<()>>::from_bytes_with(&nested_zw, lim9).unwrap_err(),
		Vec::<Vec<()>>::from_bytes_par_with(&nested_zw, lim9).unwrap_err(),
		Vec::<Vec<()>>::wire_len_with(&nested_zw, lim9).unwrap_err(),
		deserialize_vec_element_with::<Vec<()>>(&nested_zw, 0, lim9).unwrap_err(),
	] {
		assert_eq!(err, BinError::ZeroWidthLimitExceeded);
	}

	// Parallel pre-scan enforces zero-width limits without double-charging valid
	// inputs.
	#[derive(Debug, Clone, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParZeroFields {
		left: Vec<()>,
		right: Vec<()>,
	}
	let pzf = ParZeroFields {
		left: vec![(); 5],
		right: vec![(); 5],
	};
	let pzf_wire = pzf.to_bytes();
	assert_eq!(
		ParZeroFields::from_bytes_with(&pzf_wire, lim10),
		Ok(pzf.clone())
	);
	assert_eq!(
		ParZeroFields::from_bytes_par_with(&pzf_wire, lim10),
		Ok(pzf)
	);
	assert_eq!(
		ParZeroFields::from_bytes_par_with(&pzf_wire, lim9),
		Err(BinError::ZeroWidthLimitExceeded)
	);

	// Wrapped zero-width types propagate WireWidth::Zero; >u32::MAX limit stays
	// finite.
	let half_max = usize::MAX / 2 + 1;
	let huge_zst_nested = vec![vec![(); half_max], vec![(); half_max]];
	let huge_zst_wire = huge_zst_nested.to_bytes();
	assert_eq!(huge_zst_nested.serialized_len(), huge_zst_wire.len());
	assert_eq!(
		from_bytes::<Vec<Vec<()>>>(&huge_zst_wire),
		Err(BinError::LengthOverflow(half_max as u64))
	);
	assert_eq!(
		<(Rc<()>, Arc<UnitVar>, std::ops::Range<()>)>::WIRE_WIDTH,
		WireWidth::Zero
	);
	assert_eq!(
		Vec::<Box<()>>::from_bytes_with(&[10], lim9),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<[String; 0]>::from_bytes_with(&[10], lim9),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		VecDeque::<((),)>::from_bytes_with(&[10], lim9),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		LinkedList::<AllSkippedVar>::wire_len_with(&[10], lim9),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		VecDeque::<LinkedList<()>>::from_bytes_with(&[2, 4, 6], lim9),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	#[cfg(target_pointer_width = "64")]
	{
		// 8-byte QUIC varint for (1u64 << 32) + 1 = 0x0000_0001_0000_0001.
		let over_4g = [0xc0, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01];
		assert_eq!(
			Vec::<()>::wire_len_with(
				&over_4g,
				DecodeOptions::DEFAULT.with_max_zero_width_elements(1 << 32),
			),
			Err(BinError::ZeroWidthLimitExceeded)
		);
	}

	// Non-zero-width types (bit-packed bools, structs with zero-width siblings,
	// 1-byte var types) are NOT falsely capped by max_zero_width_elements.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct FlagWithZeroSiblings {
		b: bool,
		p: PhantomData<u8>,
		u: UnitVar,
		boxed: Box<()>,
	}
	let rows: Vec<_> = (0..32)
		.map(|i| FlagWithZeroSiblings {
			b: (i & 1) == 0,
			p: PhantomData,
			u: UnitVar,
			boxed: Box::new(()),
		})
		.collect();
	let rbytes = rows.to_bytes();
	assert_eq!(
		Vec::<FlagWithZeroSiblings>::from_bytes_with(&rbytes, lim9),
		Ok(rows.clone())
	);
	assert_eq!(
		Vec::<FlagWithZeroSiblings>::from_bytes_par_with(&rbytes, lim9),
		Ok(rows)
	);
	assert_eq!(
		FlagWithZeroSiblings::deserialize_column_u_with(&rbytes, lim9)
			.unwrap()
			.len(),
		32
	);
	let one_byte_vars: Vec<_> = (0..32u8).map(ManualOneByteVar).collect();
	assert_eq!(
		Vec::<ManualOneByteVar>::from_bytes_with(&one_byte_vars.to_bytes(), lim9),
		Ok(one_byte_vars)
	);

	// Undeclared zero-byte variable-width types are rejected on decode/partial deserialization.
	assert!(from_bytes::<Vec<ManualZeroByteVar>>(&[1]).is_err());
	assert!(from_bytes::<Vec<(ManualZeroByteVar, u8)>>(&[1, 7]).is_err());
	assert!(from_bytes::<Vec<std::ops::Range<ManualZeroByteVar>>>(&[1]).is_err());
	assert!(from_bytes::<Vec<[ManualZeroByteVar; 2]>>(&[1]).is_err());
	assert!(deserialize_vec_element::<ManualZeroByteVar>(&[1], 0).is_err());
}

#[test]
fn huge_varint_and_malformed_length_tables_do_not_oom_or_hang() {
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct BigInMemory {
		payload: [u8; 4096],
		label: String,
	}

	let max_quic_len = [0xffu8; 8];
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
		assert!(Vec::<String>::wire_len(&malicious).is_err());
		assert!(deserialize_vec_element::<String>(&malicious, 0).is_err());
		assert!(from_bytes::<Vec<()>>(&malicious).is_err());
		assert!(from_bytes::<Vec<UnitFixed>>(&malicious).is_err());
		assert!(from_bytes::<Vec<UnitVar>>(&malicious).is_err());
		assert!(from_bytes::<Vec<AllSkippedFixed>>(&malicious).is_err());
		assert!(from_bytes::<Vec<AllSkippedVar>>(&malicious).is_err());
		assert!(from_bytes::<HashMap<UnitVar, UnitVar>>(&malicious).is_err());
	}

	// Malicious nested inner length with no payload fails immediately.
	let mut crafted_nested = vec![1u8];
	crafted_nested
		.extend_from_slice(&(1_000_000_000u32 | (0b10 << 30)).to_be_bytes());
	assert!(deserialize_vec_element::<Vec<String>>(&crafted_nested, 0).is_err());
	assert!(deserialize_vec_element::<Vec<u32>>(&crafted_nested, 0).is_err());
	assert!(deserialize_vec_element::<Vec<bool>>(&crafted_nested, 0).is_err());
	assert!(deserialize_vec_element::<Vec<()>>(&crafted_nested, 0).is_err());

	// Length tables reject overflow and non-canonical suffixes before allocating.
	let mut overflow = vec![2, 1, 0xff];
	overflow.extend_from_slice(&u64::MAX.to_be_bytes());
	for (bytes, error) in [
		(overflow, BinError::LengthOverflow(u64::MAX)),
		(vec![2, 1, 0x40, 0], BinError::NonCanonicalLength(0)),
	] {
		assert_eq!(
			Vec::<String>::from_bytes_with(&bytes, mem_budget(0)),
			Err(error.clone())
		);
		assert_eq!(
			Vec::<String>::from_bytes_par_with(&bytes, DecodeOptions::Trusted),
			Err(error.clone())
		);
		assert_eq!(Vec::<Vec<u8>>::wire_len(&bytes), Err(error.clone()));
		assert_eq!(deserialize_vec_element::<String>(&bytes, 0), Err(error));
	}

	// Truncated variable-width collections fail with UnexpectedEof before charging.
	let huge_count = (1_000_000u32 | (0b10 << 30)).to_be_bytes();
	assert!(matches!(
		Vec::<Box<u32>>::from_bytes_with(&huge_count, mem_budget(0)),
		Err(BinError::UnexpectedEof { .. })
	));
	assert!(matches!(
		HashMap::<String, String>::from_bytes_with(&huge_count, mem_budget(0)),
		Err(BinError::UnexpectedEof { .. })
	));
	assert_eq!(
		Vec::<String>::from_bytes_with(&[1, 0x40, 100], mem_budget(0)),
		Err(BinError::UnexpectedEof {
			needed: 100,
			remaining: 0,
		})
	);
}
