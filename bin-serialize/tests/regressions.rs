//! Regression tests for wire-format edge cases, DoS limits, and concurrency invariants.

use std::marker::PhantomData;

use bin_serialize::{
	BinError, BinReader, BinResult, BinSerialize, BinVersioned, MAX_ZERO_WIDTH_BYTES,
	MAX_ZERO_WIDTH_ELEMENTS, ScanningSequenceAlgorithm, StandardArrayAlgorithm,
	check_zero_width_collection_len, deserialize_vec_element, from_bytes,
	from_bytes_par, from_bytes_prefix, max_zero_width_collection_len, to_bytes,
};

// ---------------------------------------------------------------------------
// Optional nested vectors inside derived rows
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
enum TwoWayUnit {
	A,
	B,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
enum FiveWayUnit {
	V0,
	V1,
	V2,
	V3,
	V4,
}

#[test]
fn option_nested_vecs_in_derived_rows() {
	// Single-row Option<Vec<String>> in a derived struct.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct StringRow {
		names: Option<Vec<String>>,
	}

	let single = vec![StringRow {
		names: Some(vec!["abc".into(), "xy".into()]),
	}];
	assert_eq!(single.serialized_len(), Ok(10));
	let single_bytes = single.to_bytes().expect("encode Option<Vec<String>> row");
	assert_eq!(single_bytes.len(), 10);
	assert_eq!(
		from_bytes::<Vec<StringRow>>(&single_bytes),
		Ok(single.clone())
	);
	assert_eq!(from_bytes_par::<Vec<StringRow>>(&single_bytes), Ok(single));

	// Single-row Option<Vec<bool>> in a derived struct.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct BoolRow {
		flags: Option<Vec<bool>>,
	}
	let bool_single = vec![BoolRow {
		flags: Some(vec![true, false]),
	}];
	let bool_bytes = bool_single
		.to_bytes()
		.expect("encode Option<Vec<bool>> row");
	assert_eq!(
		bool_single.serialized_len(),
		Ok(bool_bytes.len()),
		"serialized_len mismatch for Option<Vec<bool>>"
	);
	assert_eq!(
		from_bytes::<Vec<BoolRow>>(&bool_bytes),
		Ok(bool_single.clone())
	);
	assert_eq!(from_bytes_par::<Vec<BoolRow>>(&bool_bytes), Ok(bool_single));

	// Exercise fallback vs direct-eligible nested option/vec types across
	// empty, None, empty-inner-vec, and 0, 1, 63, 64, 65 rows (tile boundaries).
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct DirectOptionVecRow {
		nums: Option<Vec<u32>>,
		tags: Option<Vec<FiveWayUnit>>,
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct FallbackOptionVecRow {
		names: Option<Vec<String>>,
		flags: Option<Vec<bool>>,
		two_way: Option<Vec<TwoWayUnit>>,
		nested: Option<Vec<Vec<u16>>>,
		opt_opt: Option<Option<String>>,
	}

	for row_count in [0usize, 1, 63, 64, 65] {
		// Compare single-field derived row bytes against standalone Vec<Option<Vec<String>>>.
		let standalone_strings: Vec<Option<Vec<String>>> = (0..row_count)
			.map(|i| match i % 4 {
				0 => None,
				1 => Some(Vec::new()),
				2 => Some(vec![format!("s{i}")]),
				_ => Some(vec![format!("a{i}"), format!("bb{i}"), String::new()]),
			})
			.collect();
		let derived_strings: Vec<StringRow> = standalone_strings
			.iter()
			.cloned()
			.map(|names| StringRow { names })
			.collect();
		let expected_bytes = to_bytes(&standalone_strings).unwrap();
		let actual_bytes = to_bytes(&derived_strings).unwrap();
		assert_eq!(actual_bytes, expected_bytes, "rows={row_count}");
		assert_eq!(
			derived_strings.serialized_len(),
			Ok(actual_bytes.len()),
			"rows={row_count}"
		);
		assert_eq!(
			<Vec<StringRow> as BinSerialize>::serialized_len_at(&actual_bytes, 0),
			Ok(actual_bytes.len())
		);
		assert_eq!(
			from_bytes::<Vec<StringRow>>(&actual_bytes),
			Ok(derived_strings.clone())
		);
		assert_eq!(
			from_bytes_par::<Vec<StringRow>>(&actual_bytes),
			Ok(derived_strings)
		);

		// Same byte-equivalence check for Option<Vec<bool>>.
		let standalone_bools: Vec<Option<Vec<bool>>> = (0..row_count)
			.map(|i| match i % 4 {
				0 => None,
				1 => Some(Vec::new()),
				2 => Some(vec![true, false]),
				_ => Some((0..(i % 11)).map(|b| (i + b) % 2 == 0).collect()),
			})
			.collect();
		let derived_bools: Vec<BoolRow> = standalone_bools
			.iter()
			.cloned()
			.map(|flags| BoolRow { flags })
			.collect();
		let expected_bool_bytes = to_bytes(&standalone_bools).unwrap();
		let actual_bool_bytes = to_bytes(&derived_bools).unwrap();
		assert_eq!(actual_bool_bytes, expected_bool_bytes, "rows={row_count}");
		assert_eq!(derived_bools.serialized_len(), Ok(actual_bool_bytes.len()));
		assert_eq!(
			from_bytes::<Vec<BoolRow>>(&actual_bool_bytes),
			Ok(derived_bools)
		);

		// Direct-eligible Option<Vec<u32>> + Option<Vec<FiveWayUnit>>.
		let direct_rows: Vec<DirectOptionVecRow> = (0..row_count)
			.map(|i| DirectOptionVecRow {
				nums: match i % 3 {
					0 => None,
					1 => Some(Vec::new()),
					_ => Some((0..(i % 5) as u32).map(|x| x + i as u32).collect()),
				},
				tags: match i % 3 {
					0 => Some(vec![FiveWayUnit::V0, FiveWayUnit::V4]),
					1 => Some(Vec::new()),
					_ => None,
				},
			})
			.collect();
		let direct_bytes = to_bytes(&direct_rows).unwrap();
		assert_eq!(direct_rows.serialized_len(), Ok(direct_bytes.len()));
		assert_eq!(
			from_bytes::<Vec<DirectOptionVecRow>>(&direct_bytes),
			Ok(direct_rows.clone())
		);
		assert_eq!(
			from_bytes_par::<Vec<DirectOptionVecRow>>(&direct_bytes),
			Ok(direct_rows)
		);

		// Mixed fallback Option<Vec<...>> row.
		let fallback_rows: Vec<FallbackOptionVecRow> = (0..row_count)
			.map(|i| FallbackOptionVecRow {
				names: (i % 3 != 0)
					.then(|| (0..(i % 4)).map(|k| format!("n-{i}-{k}")).collect()),
				flags: (i % 2 == 0)
					.then(|| (0..(i % 9)).map(|k| (i + k) % 2 == 0).collect()),
				two_way: (i % 4 != 1).then(|| {
					(0..(i % 5))
						.map(|k| {
							if (i + k) % 2 == 0 {
								TwoWayUnit::A
							} else {
								TwoWayUnit::B
							}
						})
						.collect()
				}),
				nested: (i % 3 == 2)
					.then(|| vec![vec![i as u16], Vec::new(), vec![1, 2]]),
				opt_opt: match i % 3 {
					0 => None,
					1 => Some(None),
					_ => Some(Some(format!("oo-{i}"))),
				},
			})
			.collect();
		let fallback_bytes = to_bytes(&fallback_rows).unwrap();
		assert_eq!(fallback_rows.serialized_len(), Ok(fallback_bytes.len()));
		assert_eq!(
			<Vec<FallbackOptionVecRow> as BinSerialize>::serialized_len_at(
				&fallback_bytes,
				0
			),
			Ok(fallback_bytes.len())
		);
		assert_eq!(
			from_bytes::<Vec<FallbackOptionVecRow>>(&fallback_bytes),
			Ok(fallback_rows.clone())
		);
		assert_eq!(
			from_bytes_par::<Vec<FallbackOptionVecRow>>(&fallback_bytes),
			Ok(fallback_rows)
		);
	}
}

// ---------------------------------------------------------------------------
// Packed columns, suffix-independence, and zero-width budgets
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
struct Flag {
	b: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
struct FlagWithPhantom {
	b: bool,
	p: PhantomData<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
struct EmptyDerived;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManualZeroByteVar;

impl BinSerialize for ManualZeroByteVar {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, _buffer: &mut Vec<u8>) -> BinResult<()> {
		Ok(())
	}
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(0)
	}
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		if offset > bytes.len() {
			return Err(BinError::UnexpectedEof {
				needed: 0,
				remaining: 0,
			});
		}
		Ok(0)
	}
	fn deserialize(_reader: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManualOneByteVar(u8);

impl BinSerialize for ManualOneByteVar {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.push(self.0);
		Ok(())
	}
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(1)
	}
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		u8::serialized_len_at(bytes, offset)
	}
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self(u8::deserialize(reader)?))
	}
}

#[test]
fn packed_bool_column_1_2m_rows_and_suffix_independence() {
	let n = 1_200_000usize;
	let rows: Vec<Flag> = (0..n).map(|i| Flag { b: (i & 1) == 0 }).collect();
	let bytes = to_bytes(&rows).expect("encode 1.2M Flag rows");
	assert_eq!(bytes.len(), 150_004);
	assert_eq!(rows.serialized_len(), Ok(150_004));
	assert_eq!(
		<Vec<Flag> as BinSerialize>::serialized_len_at(&bytes, 0),
		Ok(150_004)
	);

	let decoded = from_bytes::<Vec<Flag>>(&bytes).expect("decode 1.2M Flag rows");
	assert_eq!(decoded.len(), n);
	assert_eq!(decoded[0], Flag { b: true });
	assert_eq!(decoded[n - 1], Flag { b: false });

	let decoded_par =
		from_bytes_par::<Vec<Flag>>(&bytes).expect("par decode 1.2M Flag rows");
	assert_eq!(decoded_par.len(), n);

	let col_b = Flag::deserialize_column_b(&bytes).expect("column projection");
	assert_eq!(col_b.len(), n);

	// Appending unrelated suffix bytes must not change prefix validity or consumed length.
	let mut with_suffix = bytes.clone();
	with_suffix.extend_from_slice(&[0xAA; 2_000]);
	let (prefixed, used) =
		from_bytes_prefix::<Vec<Flag>>(&with_suffix).expect("prefix with suffix");
	assert_eq!(used, 150_004);
	assert_eq!(prefixed.len(), n);

	// Struct combining a packed bool column with a zero-width PhantomData field.
	let phantom_rows: Vec<FlagWithPhantom> = (0..n)
		.map(|i| FlagWithPhantom {
			b: (i % 3) == 0,
			p: PhantomData,
		})
		.collect();
	let p_bytes = to_bytes(&phantom_rows).expect("encode FlagWithPhantom");
	assert_eq!(p_bytes.len(), 150_004);
	assert_eq!(
		from_bytes::<Vec<FlagWithPhantom>>(&p_bytes)
			.expect("decode FlagWithPhantom")
			.len(),
		n
	);
}

#[test]
fn zero_width_limits_symmetry_and_suffix_independence() {
	assert_eq!(
		max_zero_width_collection_len::<()>(),
		MAX_ZERO_WIDTH_ELEMENTS
	);
	assert_eq!(
		max_zero_width_collection_len::<[u8; 64]>(),
		MAX_ZERO_WIDTH_BYTES / 64
	);
	assert!(check_zero_width_collection_len::<()>(MAX_ZERO_WIDTH_ELEMENTS).is_ok());
	assert!(
		check_zero_width_collection_len::<()>(MAX_ZERO_WIDTH_ELEMENTS + 1).is_err()
	);

	// Encode/decode symmetry: exceeding the limit fails at encode time too.
	let over_limit = vec![(); MAX_ZERO_WIDTH_ELEMENTS + 1];
	assert!(over_limit.serialized_len().is_err());
	assert!(over_limit.to_bytes().is_err());

	let over_empty = vec![EmptyDerived; MAX_ZERO_WIDTH_ELEMENTS + 1];
	assert!(over_empty.serialized_len().is_err());
	assert!(over_empty.to_bytes().is_err());

	// At the exact limit, encode + decode both succeed.
	let at_limit = vec![(); MAX_ZERO_WIDTH_ELEMENTS];
	let at_bytes = at_limit.to_bytes().expect("exact zero-width limit encodes");
	assert_eq!(
		from_bytes::<Vec<()>>(&at_bytes)
			.expect("exact limit decodes")
			.len(),
		MAX_ZERO_WIDTH_ELEMENTS
	);

	// Crafted over-limit zero-width wire buffer must be rejected BOTH alone AND
	// when unrelated trailing bytes are appended (suffix independence).
	let mut crafted_over = Vec::new();
	// 4-byte QUIC varint for (MAX_ZERO_WIDTH_ELEMENTS + 1 = 1_048_577 = 0x10_0001).
	let over_u32 = ((MAX_ZERO_WIDTH_ELEMENTS as u32) + 1) | (0b10 << 30);
	crafted_over.extend_from_slice(&over_u32.to_be_bytes());
	let mut crafted_with_suffix = crafted_over.clone();
	crafted_with_suffix.extend_from_slice(&[0x55; 10_000]);

	assert!(from_bytes::<Vec<()>>(&crafted_over).is_err());
	assert!(from_bytes_prefix::<Vec<()>>(&crafted_with_suffix).is_err());
	assert!(from_bytes::<Vec<EmptyDerived>>(&crafted_over).is_err());
	assert!(from_bytes_prefix::<Vec<EmptyDerived>>(&crafted_with_suffix).is_err());
	assert!(from_bytes::<Vec<ManualZeroByteVar>>(&crafted_over).is_err());
	assert!(
		from_bytes_prefix::<Vec<ManualZeroByteVar>>(&crafted_with_suffix).is_err()
	);
	assert!(
		<Vec<ManualZeroByteVar> as BinSerialize>::serialized_len_at(&crafted_over, 0)
			.is_err()
	);
	assert!(
		<Vec<ManualZeroByteVar> as BinSerialize>::serialized_len_at(
			&crafted_with_suffix,
			0
		)
		.is_err()
	);

	// Real >=1-byte unknown-width types are NOT falsely capped by MAX_ZERO_WIDTH_ELEMENTS.
	let large_var_count = MAX_ZERO_WIDTH_ELEMENTS + 128;
	let large_var: Vec<ManualOneByteVar> = (0..large_var_count)
		.map(|i| ManualOneByteVar((i & 0xFF) as u8))
		.collect();
	let large_bytes = to_bytes(&large_var).expect("encode >1M 1-byte var items");
	assert_eq!(
		from_bytes::<Vec<ManualOneByteVar>>(&large_bytes)
			.expect("decode >1M 1-byte var items")
			.len(),
		large_var_count
	);
}

#[test]
fn nested_zero_width_vecs_encode_decode_symmetry() {
	// Combined flattened count = 524_288 + 524_289 = 1_048_577 (MAX_ZERO_WIDTH_ELEMENTS + 1).
	let nested_over = vec![vec![(); 524_288], vec![(); 524_289]];
	assert!(nested_over.serialized_len().is_err());
	assert!(nested_over.to_bytes().is_err());

	let mut buf = vec![0xAAu8];
	assert!(nested_over.serialize(&mut buf).is_err());
	assert_eq!(
		buf,
		vec![0xAAu8],
		"failed serialize must not leave partial bytes"
	);

	// Crafted wire encoding of [vec![(); 524_288], vec![(); 524_289]].
	let mut crafted = vec![2u8];
	crafted.extend_from_slice(&(524_288u32 | (0b10 << 30)).to_be_bytes());
	crafted.extend_from_slice(&(524_289u32 | (0b10 << 30)).to_be_bytes());
	assert!(<Vec<Vec<()>> as BinSerialize>::serialized_len_at(&crafted, 0).is_err());
	assert!(from_bytes::<Vec<Vec<()>>>(&crafted).is_err());
	assert!(from_bytes_par::<Vec<Vec<()>>>(&crafted).is_err());
	assert!(deserialize_vec_element::<Vec<()>>(&crafted, 0).is_err());
	assert!(deserialize_vec_element::<Vec<()>>(&crafted, 1).is_err());

	// Exact boundary (524_288 + 524_288 = MAX_ZERO_WIDTH_ELEMENTS) succeeds across all ops.
	let nested_exact = vec![vec![(); 524_288], vec![(); 524_288]];
	assert_eq!(nested_exact.serialized_len(), Ok(9));
	let exact_bytes = nested_exact.to_bytes().expect("exact nested limit encodes");
	assert_eq!(exact_bytes.len(), 9);
	assert_eq!(
		<Vec<Vec<()>> as BinSerialize>::serialized_len_at(&exact_bytes, 0),
		Ok(9)
	);
	assert_eq!(
		from_bytes::<Vec<Vec<()>>>(&exact_bytes)
			.expect("exact nested decodes")
			.iter()
			.map(Vec::len)
			.collect::<Vec<_>>(),
		vec![524_288, 524_288]
	);
	assert_eq!(
		deserialize_vec_element::<Vec<()>>(&exact_bytes, 1)
			.expect("exact nested element")
			.len(),
		524_288
	);

	// 3-level nesting, non-fixed empty derived structs, and direct-scatter struct rows.
	let deep_over = vec![vec![vec![(); 524_288], vec![(); 524_289]]];
	assert!(deep_over.serialized_len().is_err());
	assert!(deep_over.to_bytes().is_err());

	let empty_over = vec![vec![EmptyDerived; 524_288], vec![EmptyDerived; 524_289]];
	assert!(empty_over.serialized_len().is_err());
	assert!(empty_over.to_bytes().is_err());

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct DirectZeroVecRow {
		v: Vec<()>,
	}
	let row_over = vec![
		DirectZeroVecRow {
			v: vec![(); 524_288],
		},
		DirectZeroVecRow {
			v: vec![(); 524_289],
		},
	];
	assert!(row_over.serialized_len().is_err());
	assert!(row_over.to_bytes().is_err());
}

#[test]
fn zero_width_fields_projection_consistency() {
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum OneVariantUnit {
		Only,
	}

	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	struct FlagAllZeroFields {
		b: bool,
		p: PhantomData<u8>,
		empty: EmptyDerived,
		one: OneVariantUnit,
	}

	let n = MAX_ZERO_WIDTH_ELEMENTS + 1; // 1_048_577
	let rows: Vec<FlagAllZeroFields> = (0..n)
		.map(|i| FlagAllZeroFields {
			b: (i & 1) == 0,
			p: PhantomData,
			empty: EmptyDerived,
			one: OneVariantUnit::Only,
		})
		.collect();

	let bytes = rows.to_bytes().expect("encode 1_048_577 FlagAllZeroFields");
	assert_eq!(rows.serialized_len(), Ok(bytes.len()));
	assert_eq!(
		<Vec<FlagAllZeroFields> as BinSerialize>::serialized_len_at(&bytes, 0),
		Ok(bytes.len())
	);
	assert_eq!(
		from_bytes::<Vec<FlagAllZeroFields>>(&bytes)
			.expect("full decode")
			.len(),
		n
	);
	assert_eq!(
		from_bytes_par::<Vec<FlagAllZeroFields>>(&bytes)
			.expect("par decode")
			.len(),
		n
	);
	assert_eq!(
		FlagAllZeroFields::deserialize_column_b(&bytes)
			.expect("deserialize_column_b")
			.len(),
		n
	);
	assert_eq!(
		FlagAllZeroFields::deserialize_column_p(&bytes)
			.expect("deserialize_column_p")
			.len(),
		n
	);
	assert_eq!(
		FlagAllZeroFields::deserialize_column_empty(&bytes)
			.expect("deserialize_column_empty")
			.len(),
		n
	);
	assert_eq!(
		FlagAllZeroFields::deserialize_column_one(&bytes)
			.expect("deserialize_column_one")
			.len(),
		n
	);
	assert_eq!(
		deserialize_vec_element::<FlagAllZeroFields>(&bytes, 0),
		Ok(rows[0])
	);
	assert_eq!(
		deserialize_vec_element::<FlagAllZeroFields>(&bytes, n - 1),
		Ok(rows[n - 1])
	);

	// Contrast: a genuinely zero-width struct must reject 1_048_577 rows across ALL ops.
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	struct PureZeroStruct {
		p: PhantomData<u8>,
		empty: EmptyDerived,
		one: OneVariantUnit,
	}

	let pure_over = vec![
		PureZeroStruct {
			p: PhantomData,
			empty: EmptyDerived,
			one: OneVariantUnit::Only,
		};
		n
	];
	assert!(pure_over.serialized_len().is_err());
	assert!(pure_over.to_bytes().is_err());

	let over_wire = ((n as u32) | (0b10 << 30)).to_be_bytes();
	assert!(
		<Vec<PureZeroStruct> as BinSerialize>::serialized_len_at(&over_wire, 0)
			.is_err()
	);
	assert!(from_bytes::<Vec<PureZeroStruct>>(&over_wire).is_err());
	assert!(from_bytes_par::<Vec<PureZeroStruct>>(&over_wire).is_err());
	assert!(deserialize_vec_element::<PureZeroStruct>(&over_wire, 0).is_err());
	assert!(PureZeroStruct::deserialize_column_p(&over_wire).is_err());
	assert!(PureZeroStruct::deserialize_column_empty(&over_wire).is_err());
	assert!(PureZeroStruct::deserialize_column_one(&over_wire).is_err());
}

#[test]
fn wrapped_zero_byte_items_encode_decode_symmetry() {
	use std::collections::VecDeque;

	let over = MAX_ZERO_WIDTH_ELEMENTS + 1;
	let exact = MAX_ZERO_WIDTH_ELEMENTS;

	// 1. Vec<Box<()>>
	let over_box: Vec<Box<()>> = (0..over).map(|_| Box::new(())).collect();
	assert!(over_box.serialized_len().is_err());
	assert!(over_box.to_bytes().is_err());
	let mut buf = vec![0xBBu8];
	assert!(over_box.serialize(&mut buf).is_err());
	assert_eq!(buf, vec![0xBBu8]);

	let exact_box: Vec<Box<()>> = (0..exact).map(|_| Box::new(())).collect();
	let exact_box_bytes = exact_box.to_bytes().expect("exact Vec<Box<()>> encodes");
	assert_eq!(exact_box.serialized_len(), Ok(exact_box_bytes.len()));
	assert_eq!(
		from_bytes::<Vec<Box<()>>>(&exact_box_bytes)
			.expect("exact Vec<Box<()>> decodes")
			.len(),
		exact
	);

	// Nested Vec<Vec<Box<()>>> exceeding combined limit.
	let nested_box_over = vec![
		(0..524_288).map(|_| Box::new(())).collect::<Vec<_>>(),
		(0..524_289).map(|_| Box::new(())).collect::<Vec<_>>(),
	];
	assert!(nested_box_over.serialized_len().is_err());
	assert!(nested_box_over.to_bytes().is_err());

	// 2. Vec<[String; 0]>
	let over_empty_arr: Vec<[String; 0]> = vec![[]; over];
	assert!(over_empty_arr.serialized_len().is_err());
	assert!(over_empty_arr.to_bytes().is_err());

	let exact_empty_arr: Vec<[String; 0]> = vec![[]; exact];
	let exact_arr_bytes = exact_empty_arr
		.to_bytes()
		.expect("exact Vec<[String; 0]> encodes");
	assert_eq!(exact_empty_arr.serialized_len(), Ok(exact_arr_bytes.len()));
	assert_eq!(
		from_bytes::<Vec<[String; 0]>>(&exact_arr_bytes)
			.expect("exact Vec<[String; 0]> decodes")
			.len(),
		exact
	);

	// 3. VecDeque<((),)>
	let over_deque: VecDeque<((),)> = std::iter::repeat_n(((),), over).collect();
	assert!(over_deque.serialized_len().is_err());
	assert!(over_deque.to_bytes().is_err());
	let mut dbuf = vec![0xCCu8];
	assert!(over_deque.serialize(&mut dbuf).is_err());
	assert_eq!(dbuf, vec![0xCCu8]);

	let exact_deque: VecDeque<((),)> = std::iter::repeat_n(((),), exact).collect();
	let exact_deque_bytes = exact_deque
		.to_bytes()
		.expect("exact VecDeque<((),)> encodes");
	assert_eq!(exact_deque.serialized_len(), Ok(exact_deque_bytes.len()));
	assert_eq!(
		from_bytes::<VecDeque<((),)>>(&exact_deque_bytes)
			.expect("exact VecDeque<((),)> decodes")
			.len(),
		exact
	);

	// 4. Manual FIXED_WIDTH = None zero-byte type.
	let over_manual = vec![ManualZeroByteVar; over];
	assert!(over_manual.serialized_len().is_err());
	assert!(over_manual.to_bytes().is_err());
}

// ---------------------------------------------------------------------------
// Golden enum sequence fixtures & batch-level versioning
// ---------------------------------------------------------------------------

#[test]
fn enum_sequence_golden_fixtures_and_batch_versioning() {
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum Enum1 {
		A(u8),
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum Enum2 {
		A(u8),
		B(u8),
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum Enum3 {
		A(u8),
		B(u8),
		C(()),
	}

	// Golden fixtures across 1 -> 2 -> 3 variant tag width transitions.
	assert_eq!(
		to_bytes(&vec![Enum1::A(2), Enum1::A(7)]).unwrap(),
		vec![2, 2, 7]
	);
	assert_eq!(
		to_bytes(&vec![Enum2::A(2), Enum2::A(7)]).unwrap(),
		vec![2, 0, 2, 7]
	);
	assert_eq!(
		to_bytes(&vec![Enum3::A(7), Enum3::C(())]).unwrap(),
		vec![2, 0, 2, 7]
	);

	// Recommended migration pattern: version the whole batch rather than Vec<VersionedEnum>.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct BatchV1(Vec<Enum2>);

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct BatchV2(Vec<Enum3>);

	impl From<BatchV1> for BatchV2 {
		fn from(v1: BatchV1) -> Self {
			Self(
				v1.0.into_iter()
					.map(|item| match item {
						Enum2::A(x) => Enum3::A(x),
						Enum2::B(x) => Enum3::B(x),
					})
					.collect(),
			)
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinVersioned)]
	#[bin_versioned(latest = BatchV2)]
	enum VersionedBatch {
		V1(BatchV1),
		V2(BatchV2),
	}

	let old_wire =
		to_bytes(&VersionedBatch::V1(BatchV1(vec![Enum2::A(2), Enum2::A(7)])))
			.unwrap();
	let upgraded = from_bytes::<VersionedBatch>(&old_wire).unwrap().latest();
	assert_eq!(upgraded, BatchV2(vec![Enum3::A(2), Enum3::A(7)]));
}

// ---------------------------------------------------------------------------
// Rayon worker calling spawn_deserialize_range + wait must not deadlock
// ---------------------------------------------------------------------------

#[cfg(feature = "parallel")]
#[test]
fn rayon_worker_spawn_and_wait_does_not_deadlock() {
	use std::sync::{Arc, mpsc};
	use std::time::Duration;

	let encoded: Arc<[u8]> = Arc::from(to_bytes(&42u8).unwrap());

	// 1-worker pool with an external 2-second timeout.
	let (tx, rx) = mpsc::channel();
	let bytes_1 = Arc::clone(&encoded);
	std::thread::spawn(move || {
		let pool = rayon::ThreadPoolBuilder::new()
			.num_threads(1)
			.build()
			.expect("build 1-worker pool");
		let res = pool.install(|| {
			let promise = bin_serialize::spawn_deserialize_range::<u8>(bytes_1, 0..1);
			promise.wait()
		});
		let _ = tx.send(res);
	});
	let outcome = rx
		.recv_timeout(Duration::from_secs(2))
		.expect("1-worker Rayon pool deadlocked on spawn_deserialize_range + wait");
	assert_eq!(outcome, Ok(42u8));

	// Saturated 2-worker pool where BOTH workers spawn and wait simultaneously.
	let (tx2, rx2) = mpsc::channel();
	let bytes_2 = Arc::clone(&encoded);
	std::thread::spawn(move || {
		let pool = rayon::ThreadPoolBuilder::new()
			.num_threads(2)
			.build()
			.expect("build 2-worker pool");
		let results = pool.install(|| {
			let mut r0 = None;
			let mut r1 = None;
			rayon::scope(|s| {
				let b0 = Arc::clone(&bytes_2);
				let b1 = Arc::clone(&bytes_2);
				let r0_ref = &mut r0;
				let r1_ref = &mut r1;
				s.spawn(move |_| {
					let p = bin_serialize::spawn_deserialize_range::<u8>(b0, 0..1);
					*r0_ref = Some(p.wait());
				});
				s.spawn(move |_| {
					let p = bin_serialize::spawn_deserialize_range::<u8>(b1, 0..1);
					*r1_ref = Some(p.wait());
				});
			});
			(r0.unwrap(), r1.unwrap())
		});
		let _ = tx2.send(results);
	});
	let (r0, r1) = rx2
		.recv_timeout(Duration::from_secs(2))
		.expect("saturated 2-worker Rayon pool deadlocked");
	assert_eq!(r0, Ok(42u8));
	assert_eq!(r1, Ok(42u8));
}

// ---------------------------------------------------------------------------
// Nested vector indexed lookup O(N+k) & pre-reserve DoS validation
// ---------------------------------------------------------------------------

#[test]
fn nested_vec_element_lookup_is_safe_and_accurate() {
	// Malicious buffer claiming 1 outer vec with 1_000_000_000 inner elements
	// and no payload bytes must fail immediately without OOMing.
	let mut crafted = vec![1u8]; // outer count = 1
	let huge_inner_len: u32 = 1_000_000_000 | (0b10 << 30);
	crafted.extend_from_slice(&huge_inner_len.to_be_bytes());
	assert!(deserialize_vec_element::<Vec<String>>(&crafted, 0).is_err());
	assert!(deserialize_vec_element::<Vec<u32>>(&crafted, 0).is_err());
	assert!(deserialize_vec_element::<Vec<bool>>(&crafted, 0).is_err());
	assert!(deserialize_vec_element::<Vec<()>>(&crafted, 0).is_err());

	// Multi-row Vec<Vec<String>> including a 4,000-string row (previously quadratic).
	let nested: Vec<Vec<String>> = vec![
		(0..4_000)
			.map(|i| format!("{}", (b'a' + (i % 26) as u8) as char))
			.collect(),
		Vec::new(),
		(0..250).map(|i| format!("row2-{i}-🦀")).collect(),
		vec![String::from("tail")],
	];
	let encoded = to_bytes(&nested).unwrap();
	for (idx, expected) in nested.iter().enumerate() {
		assert_eq!(
			deserialize_vec_element::<Vec<String>>(&encoded, idx),
			Ok(expected.clone())
		);
	}
	assert_eq!(
		deserialize_vec_element::<Vec<String>>(&encoded, 4),
		Err(BinError::IndexOutOfBounds { index: 4, len: 4 })
	);

	// Split UTF-8 codepoint inside selected row must still return InvalidUtf8.
	// outer count=1, inner len=2, string lens=[1, 3], payload="🦀" (4 bytes).
	let bad_utf8 = [1u8, 2, 1, 3, 0xF0, 0x9F, 0xA6, 0x80];
	assert_eq!(
		deserialize_vec_element::<Vec<String>>(&bad_utf8, 0),
		Err(BinError::InvalidUtf8)
	);
}

// ---------------------------------------------------------------------------
// Accessor collision resolution via accessor="..." / no_accessor
// ---------------------------------------------------------------------------

#[test]
fn accessor_rename_and_suppress_resolve_collisions() {
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct RecordRenamed {
		x: u8,
		#[bin_serialize(accessor = "col_x_field")]
		column_x: u32,
	}

	let r = RecordRenamed {
		x: 7,
		column_x: 999,
	};
	let bytes = to_bytes(&r).unwrap();
	assert_eq!(RecordRenamed::deserialize_x(&bytes), Ok(7));
	assert_eq!(RecordRenamed::deserialize_col_x_field(&bytes), Ok(999));

	let rows = vec![
		r,
		RecordRenamed {
			x: 8,
			column_x: 1000,
		},
	];
	let col_bytes = to_bytes(&rows).unwrap();
	assert_eq!(
		RecordRenamed::deserialize_column_x(&col_bytes),
		Ok(vec![7, 8])
	);
	assert_eq!(
		RecordRenamed::deserialize_column_col_x_field(&col_bytes),
		Ok(vec![999, 1000])
	);

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct RecordSuppressed {
		x: u8,
		#[bin_serialize(no_accessor)]
		column_x: u32,
	}

	let s = vec![
		RecordSuppressed { x: 1, column_x: 10 },
		RecordSuppressed { x: 2, column_x: 20 },
	];
	let s_bytes = to_bytes(&s).unwrap();
	assert_eq!(
		RecordSuppressed::deserialize_column_x(&s_bytes),
		Ok(vec![1, 2])
	);
	assert_eq!(from_bytes::<Vec<RecordSuppressed>>(&s_bytes), Ok(s));
}

#[test]
fn zero_width_is_explicit_and_uses_the_whole_row_budget() {
	use std::collections::LinkedList;
	use std::ops::Range;
	use std::rc::Rc;
	use std::sync::Arc;

	#[derive(Clone, BinSerialize)]
	struct Cached {
		payload: Box<()>,
		#[bin_serialize(skip)]
		_cache: [u8; 32],
	}
	#[derive(BinSerialize)]
	struct Empty {
		#[bin_serialize(skip)]
		_cache: [u8; 32],
	}
	#[derive(BinSerialize)]
	struct Mixed {
		empty: Empty,
		value: Box<u8>,
	}

	assert_eq!(EmptyDerived::FIXED_WIDTH, Some(0));
	assert_eq!(Cached::FIXED_WIDTH, Some(0));
	assert_eq!(Mixed::FIXED_WIDTH, None);
	assert_eq!(
		<(Rc<()>, Arc<EmptyDerived>, Range<()>)>::FIXED_WIDTH,
		Some(0)
	);
	assert_eq!(<[String; 0]>::FIXED_WIDTH, Some(0));
	assert_eq!(<[Vec<u8>; 0]>::FIXED_WIDTH, Some(0));
	assert_eq!(from_bytes::<[Vec<u8>; 0]>(&[]), Ok([]));
	assert_eq!(<[Vec<u8>; 0]>::decode_region(&[]), Ok([]));

	let limit = max_zero_width_collection_len::<Cached>();
	let rows = vec![
		Cached {
			payload: Box::new(()),
			_cache: [0; 32]
		};
		limit + 1
	];
	assert!(rows.to_bytes().is_err());
	assert!(rows.serialized_len().is_err());
	let count = (((limit + 1) as u32) | (2 << 30)).to_be_bytes();
	assert!(from_bytes::<Vec<Cached>>(&count).is_err());
	assert!(from_bytes_par::<Vec<Cached>>(&count).is_err());
	assert!(Vec::<Cached>::serialized_len_at(&count, 0).is_err());
	let mixed_count = (((max_zero_width_collection_len::<Empty>() + 1) as u32)
		| (2 << 30))
		.to_be_bytes();
	assert!(Mixed::deserialize_column_empty(&mixed_count).is_err());
	assert!(from_bytes::<Vec<Mixed>>(&mixed_count).is_err());
	let count = ((limit as u32) | (2 << 30)).to_be_bytes();
	assert!(LinkedList::<Cached>::serialized_len_at(&count, 0).is_err());
	assert!(from_bytes::<LinkedList<Cached>>(&count).is_err());
	assert!(vec![ManualZeroByteVar].to_bytes().is_err());
	assert!(from_bytes::<Vec<ManualZeroByteVar>>(&[1]).is_err());
}

#[test]
fn failing_appends_and_zero_width_fast_paths_preserve_errors() {
	use bin_serialize::{BinReflect, FixedSequenceAlgorithm};
	#[derive(Clone)]
	struct Reject;
	impl BinSerialize for Reject {
		type DeserTarget = Self;
		type SequenceAlgorithm = FixedSequenceAlgorithm;
		type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
		const FIXED_WIDTH: Option<usize> = Some(0);

		fn serialize(&self, _: &mut Vec<u8>) -> BinResult<()> {
			Err(BinError::InvalidValue {
				type_name: "Reject",
				detail: "invalid",
			})
		}
		fn deserialize(_: &mut BinReader<'_>) -> BinResult<Self> {
			Ok(Self)
		}
	}
	#[derive(BinSerialize)]
	struct Record {
		id: u8,
		bad: Reject,
	}
	#[derive(BinSerialize)]
	struct Fallback {
		bad: Reject,
		other: Box<u8>,
	}
	#[derive(BinSerialize, BinReflect)]
	enum Event {
		Data(u8, Reject),
	}

	fn check(value: impl BinSerialize) {
		let mut buf = vec![90, 91];
		assert!(matches!(
			value.serialize(&mut buf),
			Err(BinError::InvalidValue {
				type_name: "Reject",
				..
			})
		));
		assert_eq!(buf, [90, 91]);
		assert!(value.serialize_into(&mut buf).is_err());
		assert!(buf.is_empty());
	}
	check(Record { id: 7, bad: Reject });
	check(vec![Fallback {
		bad: Reject,
		other: Box::new(1),
	}]);
	check((7u8, Reject));
	check(std::collections::BTreeMap::from([(1u8, Reject)]));
	check(std::collections::VecDeque::from([Record {
		id: 7,
		bad: Reject,
	}]));
	check([Record { id: 7, bad: Reject }]);
	check(Some(Reject));
	check(Err::<u8, _>(Reject));
	check(vec![Reject]);
	check(vec![Some(Reject)]);
	check(vec![Some(Reject); 8]);
	let mut sparse = vec![None; 16];
	sparse[15] = Some(Reject);
	check(sparse);
	check(vec![Ok::<_, u8>(Reject)]);
	check(vec![(Some(Reject), Box::new(1u8))]);
	let mut buf = vec![90];
	let event = Event::Data(7, Reject);
	assert!(event.get_field(0, &mut buf).is_err());
	assert_eq!(buf, [90]);
	check(event);
}

#[test]
fn zero_width_options_preserve_every_bitmap_and_partial_tail() {
	for mask in 0..=u8::MAX {
		let mut values: Vec<_> = (0..8)
			.map(|bit| (mask & (1 << bit) != 0).then_some(()))
			.collect();
		values.extend([Some(()), None, Some(())]);
		let bytes = to_bytes(&values).unwrap();
		assert_eq!(bytes, [11, mask, 0b101]);
		assert_eq!(from_bytes::<Vec<Option<()>>>(&bytes), Ok(values));
	}
}

#[test]
fn scanning_reservation_is_bounded_for_an_outlier() {
	let mut rows = vec![Box::new(String::new()); 4096];
	*rows[0] = "x".repeat(65536);
	let bytes = rows.to_bytes().unwrap();
	assert!(bytes.capacity() < 1024 * 1024);
	assert_eq!(from_bytes::<Vec<Box<String>>>(&bytes), Ok(rows));
}

#[test]
fn nested_projection_only_constructs_selected_rows() {
	use std::sync::atomic::{AtomicUsize, Ordering};
	static DEFAULTS: AtomicUsize = AtomicUsize::new(0);
	#[derive(Debug, PartialEq)]
	struct Cache;
	impl Default for Cache {
		fn default() -> Self {
			DEFAULTS.fetch_add(1, Ordering::Relaxed);
			Self
		}
	}
	#[derive(BinSerialize, Debug, PartialEq)]
	struct Row {
		label: String,
		id: u32,
		#[bin_serialize(skip)]
		_cache: Cache,
	}
	fn row(id: u32) -> Row {
		Row {
			id,
			label: "ą".repeat(id as usize % 70),
			_cache: Cache,
		}
	}
	#[derive(BinSerialize, Debug, PartialEq)]
	enum Entry {
		A(Row),
		B,
		C { value: Row },
	}
	fn check<T: BinSerialize<DeserTarget = T> + PartialEq + std::fmt::Debug>(
		data: Vec<Vec<T>>,
		expected: usize,
	) {
		let bytes = data.to_bytes().unwrap();
		DEFAULTS.store(0, Ordering::Relaxed);
		assert_eq!(
			deserialize_vec_element::<Vec<T>>(&bytes, 1).unwrap(),
			data[1]
		);
		assert_eq!(DEFAULTS.load(Ordering::Relaxed), expected);
	}
	check(
		vec![
			(0..100).map(row).collect(),
			vec![row(100), row(101)],
			vec![row(102)],
		],
		2,
	);
	check(
		vec![
			vec![(Box::new(row(1)), 4u8)],
			vec![(Box::new(row(2)), 5u8)],
			vec![(Box::new(row(3)), 6u8)],
		],
		1,
	);
	check(
		vec![
			vec![Some(row(1)), None, Some(row(2))],
			vec![None, Some(row(3)), Some(row(4))],
			vec![Some(row(5))],
		],
		2,
	);
	check(vec![vec![Some(row(1))], vec![None], vec![Some(row(2))]], 0);
	check(
		vec![
			vec![Ok(row(1))],
			vec![Err(row(2)), Ok(row(3))],
			vec![Err(row(4))],
		],
		2,
	);
	check(
		vec![
			vec![vec![row(1)]],
			vec![vec![], vec![row(2)]],
			vec![vec![row(3)]],
		],
		1,
	);
	check(
		vec![
			vec![(row(1), false)],
			vec![(row(2), true)],
			vec![(row(3), true)],
		],
		1,
	);
	check(
		vec![
			vec![Entry::A(row(1)), Entry::C { value: row(2) }],
			vec![Entry::B, Entry::A(row(3))],
			vec![Entry::C { value: row(4) }],
		],
		1,
	);
}
