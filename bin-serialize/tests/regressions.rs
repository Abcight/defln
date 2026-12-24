//! Regression tests for wire-format edge cases, DoS limits, and concurrency invariants.

use std::marker::PhantomData;

use bin_serialize::{
	BinError, BinReader, BinResult, BinSerialize, BinVersioned,
	MAX_ZERO_WIDTH_ELEMENTS, ScanningSequenceAlgorithm, StandardArrayAlgorithm,
	WireWidth, deserialize_vec_element, from_bytes, from_bytes_par,
	from_bytes_prefix, to_bytes,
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
fn nested_empty_lengths_append_canonical_zeroes() {
	for (count, prefix) in [
		(0, &[0][..]),
		(1, &[1]),
		(63, &[63]),
		(64, &[0x40, 0x40]),
		(4096, &[0x50, 0]),
	] {
		let rows = vec![Vec::<(u32, String)>::new(); count];
		let mut expected = vec![0x77];
		expected.extend_from_slice(prefix);
		expected.resize(expected.len() + count, 0);
		for capacity in [0, expected.len()] {
			let mut bytes = Vec::with_capacity(capacity);
			bytes.push(0x77);
			rows.serialize(&mut bytes);
			assert_eq!(bytes, expected);
		}
	}
}

#[test]
fn row_bitmaps_follow_unaligned_ranges_and_parallel_chunks() {
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct Row {
		present: bool,
		code: Option<u32>,
		nested: Option<Option<bool>>,
		payload: Vec<u8>,
	}
	let rows: Vec<_> = (0..1031u32)
		.map(|i| Row {
			present: i % 3 == 1,
			code: (i % 7 == 0).then_some(i),
			nested: (i % 5 != 0).then_some((i % 4 != 0).then_some(i % 3 == 2)),
			payload: vec![i as u8; 128],
		})
		.collect();
	let bytes = rows.to_bytes();
	assert_eq!(Vec::<Row>::from_bytes(&bytes).unwrap(), rows);
	let parallel = || Vec::<Row>::from_bytes_par(&bytes).unwrap();
	#[cfg(feature = "parallel")]
	let parallel = rayon::ThreadPoolBuilder::new()
		.num_threads(2)
		.build()
		.unwrap()
		.install(parallel);
	#[cfg(not(feature = "parallel"))]
	let parallel = parallel();
	assert_eq!(parallel, rows);
	for i in [1, 7, 8, 63, 65, 575, 576, 577, 1030] {
		assert_eq!(deserialize_vec_element::<Row>(&bytes, i).unwrap(), rows[i]);
	}
}

#[test]
fn nested_length_tables_split_at_the_same_row_as_the_payload() {
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct Row {
		labels: Vec<String>,
	}
	let rows: Vec<_> = (0..1024)
		.map(|i| Row {
			labels: match i {
				511 => vec![format!("left-{i}"); 64],
				512 => Vec::new(),
				513 => vec!["right".repeat(4_000)],
				_ => vec![format!("row-{i}"), "é".repeat(64)],
			},
		})
		.collect();
	let bytes = rows.to_bytes();
	for (i, row) in rows.iter().enumerate().skip(510).take(5) {
		assert_eq!(deserialize_vec_element::<Row>(&bytes, i).as_ref(), Ok(row));
	}
	#[cfg(feature = "parallel")]
	let decoded = rayon::ThreadPoolBuilder::new()
		.num_threads(2)
		.build()
		.unwrap()
		.install(|| Vec::<Row>::from_bytes_par(&bytes));
	#[cfg(not(feature = "parallel"))]
	let decoded = Vec::<Row>::from_bytes_par(&bytes);
	assert_eq!(decoded.unwrap(), rows);
}

#[test]
fn nested_option_runs_ignore_bits_outside_the_selected_rows() {
	// The first row ends inside a byte containing values for the next row.
	// The final byte has nonzero padding, which must never consume a value.
	let bytes = [3, 3, 5, 2, 0b1001_1101, 0b1111_1110, 1, 2, 3, 4, 5, 6];
	let expected = vec![
		vec![Some(1u8), None, Some(2)],
		vec![Some(3), Some(4), None, None, Some(5)],
		vec![None, Some(6)],
	];
	type Rows = Vec<Vec<Option<u8>>>;
	assert_eq!(Rows::from_bytes(&bytes).unwrap(), expected);
	assert_eq!(Rows::from_bytes_par(&bytes).unwrap(), expected);
	for (i, row) in expected.iter().enumerate() {
		assert_eq!(
			deserialize_vec_element::<Vec<Option<u8>>>(&bytes, i).as_ref(),
			Ok(row)
		);
	}
}

#[test]
fn nested_result_projection_tracks_each_payload_bitmap() {
	type Row = Vec<Result<Option<bool>, u8>>;
	let mut index = 0u8;
	let rows: Vec<Row> = [0, 3, 64, 1, 0, 65, 7]
		.into_iter()
		.map(|len| {
			(0..len)
				.map(|_| {
					index += 1;
					match index % 4 {
						0 => Err(index),
						1 => Ok(None),
						_ => Ok(Some(index.is_multiple_of(2))),
					}
				})
				.collect()
		})
		.collect();
	let bytes = rows.to_bytes();
	assert_eq!(Vec::<Row>::serialized_len_at(&bytes, 0), Ok(bytes.len()));
	assert_eq!(Vec::<Row>::from_bytes(&bytes).unwrap(), rows);
	assert_eq!(Vec::<Row>::from_bytes_par(&bytes).unwrap(), rows);
	for (i, row) in rows.iter().enumerate() {
		assert_eq!(deserialize_vec_element::<Row>(&bytes, i).as_ref(), Ok(row));
	}
}

#[test]
fn nested_rows_share_one_bitmap_across_empty_and_multibyte_lengths() {
	let mut middle = vec![None; 64];
	middle[0] = Some(3u16);
	middle[63] = Some(4);
	let rows = vec![
		vec![Some(1), None, Some(2)],
		vec![],
		middle,
		vec![None, Some(5)],
	];
	let bytes = [
		4, 3, 0, 0x40, 0x40, 2, // four lengths, including a two-byte 64
		0x0d, 0, 0, 0, 0, 0, 0, 0, 0x14, // set bits 0, 2, 3, 66, 68
		1, 0, 2, 0, 3, 0, 4, 0, 5, 0,
	];
	type Rows = Vec<Vec<Option<u16>>>;
	assert_eq!(rows.to_bytes(), bytes);
	assert_eq!(rows.serialized_len(), bytes.len());
	assert_eq!(Rows::from_bytes(&bytes).unwrap(), rows);
	assert_eq!(Rows::from_bytes_par(&bytes).unwrap(), rows);
	for (index, row) in rows.iter().enumerate() {
		let projected = deserialize_vec_element::<Vec<Option<u16>>>(&bytes, index);
		assert_eq!(projected.as_ref().unwrap(), row);
	}
	for end in 0..bytes.len() {
		assert!(Rows::from_bytes(&bytes[..end]).is_err());
		assert!(Rows::from_bytes_par(&bytes[..end]).is_err());
	}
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
	assert_eq!(single.serialized_len(), 10);
	let single_bytes = single.to_bytes();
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
	let bool_bytes = bool_single.to_bytes();
	assert_eq!(
		bool_single.serialized_len(),
		bool_bytes.len(),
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
		let expected_bytes = to_bytes(&standalone_strings);
		let actual_bytes = to_bytes(&derived_strings);
		assert_eq!(actual_bytes, expected_bytes, "rows={row_count}");
		assert_eq!(
			derived_strings.serialized_len(),
			actual_bytes.len(),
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
		let expected_bool_bytes = to_bytes(&standalone_bools);
		let actual_bool_bytes = to_bytes(&derived_bools);
		assert_eq!(actual_bool_bytes, expected_bool_bytes, "rows={row_count}");
		assert_eq!(derived_bools.serialized_len(), actual_bool_bytes.len());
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
		let direct_bytes = to_bytes(&direct_rows);
		assert_eq!(direct_rows.serialized_len(), direct_bytes.len());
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
		let fallback_bytes = to_bytes(&fallback_rows);
		assert_eq!(fallback_rows.serialized_len(), fallback_bytes.len());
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
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, _buffer: &mut Vec<u8>) {}
	fn serialized_len(&self) -> usize {
		0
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
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.push(self.0);
	}
	fn serialized_len(&self) -> usize {
		1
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
	let bytes = to_bytes(&rows);
	assert_eq!(bytes.len(), 150_004);
	assert_eq!(rows.serialized_len(), 150_004);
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
	let p_bytes = to_bytes(&phantom_rows);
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
	// Encoding is infallible, while decoding rejects counts above the zero-width budget.
	let over_limit = vec![(); MAX_ZERO_WIDTH_ELEMENTS + 1];
	let over_bytes = over_limit.to_bytes();
	assert_eq!(over_limit.serialized_len(), over_bytes.len());
	assert_eq!(
		from_bytes::<Vec<()>>(&over_bytes),
		Err(BinError::ZeroWidthLimitExceeded)
	);

	let over_empty = vec![EmptyDerived; MAX_ZERO_WIDTH_ELEMENTS + 1];
	let over_empty_bytes = over_empty.to_bytes();
	assert_eq!(over_empty.serialized_len(), over_empty_bytes.len());
	assert_eq!(
		from_bytes::<Vec<EmptyDerived>>(&over_empty_bytes),
		Err(BinError::ZeroWidthLimitExceeded)
	);

	// At the exact limit, encode + decode both succeed.
	let at_limit = vec![(); MAX_ZERO_WIDTH_ELEMENTS];
	let at_bytes = at_limit.to_bytes();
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
	let large_bytes = to_bytes(&large_var);
	assert_eq!(
		from_bytes::<Vec<ManualOneByteVar>>(&large_bytes)
			.expect("decode >1M 1-byte var items")
			.len(),
		large_var_count
	);
}

#[test]
fn nested_zero_width_vecs_decode_budget_enforcement() {
	// Combined flattened count = 524_288 + 524_289 = 1_048_577 (MAX_ZERO_WIDTH_ELEMENTS + 1).
	let nested_over = vec![vec![(); 524_288], vec![(); 524_289]];
	let over_bytes = nested_over.to_bytes();
	assert_eq!(nested_over.serialized_len(), over_bytes.len());
	assert!(from_bytes::<Vec<Vec<()>>>(&over_bytes).is_err());

	// Crafted wire encoding of [vec![(); 524_288], vec![(); 524_289]].
	let mut crafted = vec![2u8];
	crafted.extend_from_slice(&(524_288u32 | (0b10 << 30)).to_be_bytes());
	crafted.extend_from_slice(&(524_289u32 | (0b10 << 30)).to_be_bytes());
	assert_eq!(over_bytes, crafted);
	assert!(<Vec<Vec<()>> as BinSerialize>::serialized_len_at(&crafted, 0).is_err());
	assert!(from_bytes::<Vec<Vec<()>>>(&crafted).is_err());
	assert!(from_bytes_par::<Vec<Vec<()>>>(&crafted).is_err());
	assert!(deserialize_vec_element::<Vec<()>>(&crafted, 0).is_err());
	assert!(deserialize_vec_element::<Vec<()>>(&crafted, 1).is_err());

	// Exact boundary (524_288 + 524_288 = MAX_ZERO_WIDTH_ELEMENTS) succeeds across all ops.
	let nested_exact = vec![vec![(); 524_288], vec![(); 524_288]];
	assert_eq!(nested_exact.serialized_len(), 9);
	let exact_bytes = nested_exact.to_bytes();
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
	assert!(from_bytes::<Vec<Vec<Vec<()>>>>(&deep_over.to_bytes()).is_err());

	let empty_over = vec![vec![EmptyDerived; 524_288], vec![EmptyDerived; 524_289]];
	assert!(from_bytes::<Vec<Vec<EmptyDerived>>>(&empty_over.to_bytes()).is_err());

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
	assert!(from_bytes::<Vec<DirectZeroVecRow>>(&row_over.to_bytes()).is_err());
}

#[test]
fn zero_width_fields_projection_consistency() {
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum OneVariantUnit {
		Only,
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct FlagAllZeroFields {
		b: bool,
		p: PhantomData<u8>,
		empty: EmptyDerived,
		one: OneVariantUnit,
		boxed: Box<()>,
		range: std::ops::Range<()>,
		empty_strings: [String; 0],
	}

	let n = MAX_ZERO_WIDTH_ELEMENTS + 1; // 1_048_577
	let rows: Vec<FlagAllZeroFields> = (0..n)
		.map(|i| FlagAllZeroFields {
			b: (i & 1) == 0,
			p: PhantomData,
			empty: EmptyDerived,
			one: OneVariantUnit::Only,
			boxed: Box::new(()),
			range: ()..(),
			empty_strings: [],
		})
		.collect();

	let bytes = rows.to_bytes();
	assert_eq!(rows.serialized_len(), bytes.len());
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
		FlagAllZeroFields::deserialize_column_boxed(&bytes)
			.expect("deserialize_column_boxed")
			.len(),
		n
	);
	assert_eq!(
		FlagAllZeroFields::deserialize_column_range(&bytes)
			.expect("deserialize_column_range")
			.len(),
		n
	);
	assert_eq!(
		FlagAllZeroFields::deserialize_column_empty_strings(&bytes)
			.expect("deserialize_column_empty_strings")
			.len(),
		n
	);
	assert_eq!(
		deserialize_vec_element::<FlagAllZeroFields>(&bytes, 0),
		Ok(rows[0].clone())
	);
	assert_eq!(
		deserialize_vec_element::<FlagAllZeroFields>(&bytes, n - 1),
		Ok(rows[n - 1].clone())
	);

	// Even a single-variant enum consumes a tag. Only use zero-wire fields here.
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	struct PureZeroStruct {
		p: PhantomData<u8>,
		empty: EmptyDerived,
	}

	assert_eq!(PureZeroStruct::WIRE_WIDTH, WireWidth::Zero);
	let at_limit = ((MAX_ZERO_WIDTH_ELEMENTS as u32) | (2 << 30)).to_be_bytes();
	assert_eq!(
		Vec::<PureZeroStruct>::serialized_len_at(&at_limit, 0),
		Ok(4)
	);
	let over_wire = ((n as u32) | (0b10 << 30)).to_be_bytes();
	let expected = BinError::ZeroWidthLimitExceeded;
	for error in [
		Vec::<PureZeroStruct>::serialized_len_at(&over_wire, 0).unwrap_err(),
		from_bytes::<Vec<PureZeroStruct>>(&over_wire).unwrap_err(),
		from_bytes_par::<Vec<PureZeroStruct>>(&over_wire).unwrap_err(),
		deserialize_vec_element::<PureZeroStruct>(&over_wire, 0).unwrap_err(),
		PureZeroStruct::deserialize_column_p(&over_wire).unwrap_err(),
		PureZeroStruct::deserialize_column_empty(&over_wire).unwrap_err(),
	] {
		assert_eq!(error, expected);
	}
}

#[test]
fn wrapped_zero_byte_items_enforce_decode_budgets() {
	use std::collections::VecDeque;

	let over = MAX_ZERO_WIDTH_ELEMENTS + 1;
	let exact = MAX_ZERO_WIDTH_ELEMENTS;

	// 1. Vec<Box<()>>
	let over_box: Vec<Box<()>> = (0..over).map(|_| Box::new(())).collect();
	assert!(from_bytes::<Vec<Box<()>>>(&over_box.to_bytes()).is_err());

	let exact_box: Vec<Box<()>> = (0..exact).map(|_| Box::new(())).collect();
	let exact_box_bytes = exact_box.to_bytes();
	assert_eq!(exact_box.serialized_len(), exact_box_bytes.len());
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
	assert!(from_bytes::<Vec<Vec<Box<()>>>>(&nested_box_over.to_bytes()).is_err());

	// 2. Vec<[String; 0]>
	let over_empty_arr: Vec<[String; 0]> = vec![[]; over];
	assert!(from_bytes::<Vec<[String; 0]>>(&over_empty_arr.to_bytes()).is_err());

	let exact_empty_arr: Vec<[String; 0]> = vec![[]; exact];
	let exact_arr_bytes = exact_empty_arr.to_bytes();
	assert_eq!(exact_empty_arr.serialized_len(), exact_arr_bytes.len());
	assert_eq!(
		from_bytes::<Vec<[String; 0]>>(&exact_arr_bytes)
			.expect("exact Vec<[String; 0]> decodes")
			.len(),
		exact
	);

	// 3. VecDeque<((),)>
	let over_deque: VecDeque<((),)> = std::iter::repeat_n(((),), over).collect();
	assert!(from_bytes::<VecDeque<((),)>>(&over_deque.to_bytes()).is_err());

	let exact_deque: VecDeque<((),)> = std::iter::repeat_n(((),), exact).collect();
	let exact_deque_bytes = exact_deque.to_bytes();
	assert_eq!(exact_deque.serialized_len(), exact_deque_bytes.len());
	assert_eq!(
		from_bytes::<VecDeque<((),)>>(&exact_deque_bytes)
			.expect("exact VecDeque<((),)> decodes")
			.len(),
		exact
	);

	// 4. Manual WIRE_WIDTH = Variable zero-byte type is rejected on decode.
	let over_manual = vec![ManualZeroByteVar; over];
	assert!(from_bytes::<Vec<ManualZeroByteVar>>(&over_manual.to_bytes()).is_err());
}

// ---------------------------------------------------------------------------
// Golden enum sequence fixtures & forward-compatible enum versioning
// ---------------------------------------------------------------------------

#[test]
fn enum_sequence_golden_fixtures_and_forward_compatible_versioning() {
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

	// Canonical QUIC varint tag wire fixtures: adding new variants preserves wire compatibility.
	assert_eq!(
		to_bytes(&vec![Enum1::A(2), Enum1::A(7)]),
		vec![2, 0, 0, 2, 7]
	);
	assert_eq!(
		to_bytes(&vec![Enum2::A(2), Enum2::A(7)]),
		vec![2, 0, 0, 2, 7]
	);
	assert_eq!(to_bytes(&vec![Enum3::A(7), Enum3::C(())]), vec![2, 0, 2, 7]);

	// Direct forward compatibility: Vec<Enum1> decodes as Vec<Enum2> and Vec<Enum3>.
	let enum1_wire = to_bytes(&vec![Enum1::A(2), Enum1::A(7)]);
	assert_eq!(
		from_bytes::<Vec<Enum2>>(&enum1_wire),
		Ok(vec![Enum2::A(2), Enum2::A(7)])
	);
	assert_eq!(
		from_bytes::<Vec<Enum3>>(&enum1_wire),
		Ok(vec![Enum3::A(2), Enum3::A(7)])
	);

	// Batch-level versioning also continues to work identically.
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
		to_bytes(&VersionedBatch::V1(BatchV1(vec![Enum2::A(2), Enum2::A(7)])));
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

	let encoded: Arc<[u8]> = Arc::from(to_bytes(&42u8));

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
	let encoded = to_bytes(&nested);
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
	let bytes = to_bytes(&r);
	assert_eq!(RecordRenamed::deserialize_x(&bytes), Ok(7));
	assert_eq!(RecordRenamed::deserialize_col_x_field(&bytes), Ok(999));

	let rows = vec![
		r,
		RecordRenamed {
			x: 8,
			column_x: 1000,
		},
	];
	let col_bytes = to_bytes(&rows);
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
	let s_bytes = to_bytes(&s);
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

	#[derive(Debug, Clone, PartialEq, BinSerialize)]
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

	assert_eq!(EmptyDerived::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(Cached::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(Mixed::WIRE_WIDTH, WireWidth::Variable);
	assert_eq!(
		<(Rc<()>, Arc<EmptyDerived>, Range<()>)>::WIRE_WIDTH,
		WireWidth::Zero
	);
	assert_eq!(<[String; 0]>::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(<[Vec<u8>; 0]>::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(from_bytes::<[Vec<u8>; 0]>(&[]), Ok([]));

	let count = (((MAX_ZERO_WIDTH_ELEMENTS + 1) as u32) | (2 << 30)).to_be_bytes();
	assert_eq!(
		from_bytes::<Vec<Cached>>(&count),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		from_bytes_par::<Vec<Cached>>(&count),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<Cached>::serialized_len_at(&count, 0),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert!(Mixed::deserialize_column_empty(&count).is_err());
	assert!(from_bytes::<Vec<Mixed>>(&count).is_err());
	assert_eq!(
		LinkedList::<Cached>::serialized_len_at(&count, 0),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		from_bytes::<LinkedList<Cached>>(&count),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert!(from_bytes::<Vec<ManualZeroByteVar>>(&[1]).is_err());
}

#[test]
fn fixed_columns_replace_partial_writes_on_region_errors() {
	use bin_serialize::{FixedSequenceAlgorithm, FixedWidth};

	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	struct Scalar(u16);

	impl BinSerialize for Scalar {
		type DeserTarget = Self;
		type SequenceAlgorithm = FixedSequenceAlgorithm;
		type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
		const WIRE_WIDTH: WireWidth = WireWidth::fixed(2);

		fn serialize(&self, buffer: &mut Vec<u8>) {
			self.0.serialize(buffer);
		}

		fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
			u16::deserialize(reader).map(Self)
		}
	}

	impl FixedWidth for Scalar {
		const WIDTH: usize = 2;

		fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
			destination[0] = 0xff;
			Err(BinError::InvalidValue {
				type_name: "Scalar",
				detail: "direct encoding unavailable",
			})
		}

		fn decode_region(bytes: &[u8]) -> BinResult<Self> {
			u16::decode_region(bytes).map(Self)
		}
	}

	let value = Scalar(0x1234);
	assert!(value.encode_region(&mut [0; 2]).is_err());
	assert_eq!(vec![value].to_bytes(), [1, 0x34, 0x12]);
	let options = vec![None, Some(value), Some(Scalar(7))];
	let bytes = options.to_bytes();
	assert_eq!(bytes, [3, 6, 0x34, 0x12, 7, 0]);
	assert_eq!(Vec::<Option<Scalar>>::from_bytes(&bytes), Ok(options));
}

#[test]
fn failing_decodes_propagate_errors_across_containers() {
	use bin_serialize::{FixedSequenceAlgorithm, FixedWidth};
	#[derive(Clone, Debug, PartialEq, Eq)]
	struct RejectDecode;
	impl FixedWidth for RejectDecode {
		const WIDTH: usize = 0;

		fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
			if !destination.is_empty() {
				return Err(BinError::InvalidRegionLength {
					expected: 0,
					actual: destination.len(),
				});
			}
			Ok(())
		}

		fn decode_region(bytes: &[u8]) -> BinResult<Self> {
			if !bytes.is_empty() {
				return Err(BinError::InvalidRegionLength {
					expected: 0,
					actual: bytes.len(),
				});
			}
			Err(BinError::InvalidValue {
				type_name: "RejectDecode",
				detail: "invalid",
			})
		}
	}
	impl BinSerialize for RejectDecode {
		type DeserTarget = Self;
		type SequenceAlgorithm = FixedSequenceAlgorithm;
		type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
		const WIRE_WIDTH: WireWidth = WireWidth::Zero;

		fn serialize(&self, _: &mut Vec<u8>) {}
		fn deserialize(_: &mut BinReader<'_>) -> BinResult<Self> {
			Err(BinError::InvalidValue {
				type_name: "RejectDecode",
				detail: "invalid",
			})
		}
	}
	#[derive(BinSerialize, Debug)]
	struct Record {
		id: u8,
		bad: RejectDecode,
	}
	#[derive(BinSerialize, Debug)]
	struct Fallback {
		bad: RejectDecode,
		other: Box<u8>,
	}
	#[derive(BinSerialize, Debug)]
	enum Event {
		Data(u8, RejectDecode),
	}

	fn check<T: BinSerialize<DeserTarget = T>>(value: T) {
		let bytes = to_bytes(&value);
		assert!(matches!(
			from_bytes::<T>(&bytes),
			Err(BinError::InvalidValue {
				type_name: "RejectDecode",
				..
			})
		));
	}
	check(Record {
		id: 7,
		bad: RejectDecode,
	});
	check(vec![Fallback {
		bad: RejectDecode,
		other: Box::new(1),
	}]);
	check((7u8, RejectDecode));
	check(std::collections::BTreeMap::from([(1u8, RejectDecode)]));
	check(std::collections::VecDeque::from([Record {
		id: 7,
		bad: RejectDecode,
	}]));
	check([Record {
		id: 7,
		bad: RejectDecode,
	}]);
	check(Some(RejectDecode));
	check(Err::<u8, _>(RejectDecode));
	check(vec![RejectDecode]);
	check(vec![Some(RejectDecode)]);
	check(vec![Some(RejectDecode); 8]);
	let mut sparse = vec![None; 16];
	sparse[15] = Some(RejectDecode);
	check(sparse);
	check(vec![Ok::<_, u8>(RejectDecode)]);
	check(vec![(Some(RejectDecode), Box::new(1u8))]);
	check(Event::Data(7, RejectDecode));
}

#[test]
fn zero_width_options_preserve_every_bitmap_and_partial_tail() {
	for mask in 0..=u8::MAX {
		let mut values: Vec<_> = (0..8)
			.map(|bit| (mask & (1 << bit) != 0).then_some(()))
			.collect();
		values.extend([Some(()), None, Some(())]);
		let bytes = to_bytes(&values);
		assert_eq!(bytes, [11, mask, 0b101]);
		assert_eq!(from_bytes::<Vec<Option<()>>>(&bytes), Ok(values));
	}
}

#[test]
fn scanning_projection_stops_after_the_requested_element() {
	let mut bytes = vec![Box::new(42u32), Box::new(77), Box::new(99)].to_bytes();
	assert_eq!(
		deserialize_vec_element::<Box<u32>>(&bytes, 2),
		Ok(Box::new(99))
	);
	bytes.truncate(1 + 2 * 4);
	assert_eq!(
		deserialize_vec_element::<Box<u32>>(&bytes, 0),
		Ok(Box::new(42))
	);
	assert_eq!(
		deserialize_vec_element::<Box<u32>>(&bytes, 1),
		Ok(Box::new(77))
	);
	assert!(matches!(
		deserialize_vec_element::<Box<u32>>(&bytes, 2),
		Err(BinError::UnexpectedEof { .. })
	));
	assert_eq!(
		deserialize_vec_element::<Box<u32>>(&bytes, 3),
		Err(BinError::IndexOutOfBounds { index: 3, len: 3 })
	);
	assert!(Vec::<Box<u32>>::from_bytes(&bytes).is_err());
	assert!(deserialize_vec_element::<ManualZeroByteVar>(&[1], 0).is_err());
}

#[test]
fn nested_scanning_range_consumes_the_suffix_before_the_next_column() {
	let rows = vec![(Box::new(11u32), 42u8), (Box::new(22), 77)];
	let bytes = rows.to_bytes();
	assert_eq!(
		deserialize_vec_element::<(Box<u32>, u8)>(&bytes, 0).as_ref(),
		Ok(&rows[0])
	);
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
		let bytes = data.to_bytes();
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
			vec![Ok::<_, u8>(row(1)), Ok(row(2))],
			vec![Err(9)],
			vec![Ok(row(3))],
		],
		0,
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

#[test]
fn direct_nested_vec_columns_and_varint_error_consistency() {
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct NestedDirectRow {
		raw: Vec<u8>,
		labels: Vec<String>,
		tags: Vec<FiveWayUnit>,
		grid: Vec<Vec<u16>>,
	}

	let rows = vec![
		NestedDirectRow {
			raw: vec![1, 2, 3],
			labels: vec![String::from("short"), "x".repeat(70)],
			tags: vec![FiveWayUnit::V0, FiveWayUnit::V4],
			grid: vec![vec![10, 20], vec![]],
		},
		NestedDirectRow {
			raw: vec![],
			labels: vec![],
			tags: vec![],
			grid: vec![],
		},
		NestedDirectRow {
			raw: vec![9; 80],
			labels: vec![String::from("🦀"), String::new()],
			tags: vec![FiveWayUnit::V2],
			grid: vec![vec![7]],
		},
	];
	let bytes = rows.to_bytes();
	assert_eq!(bytes.len(), rows.serialized_len());
	assert_eq!(
		Vec::<NestedDirectRow>::serialized_len_at(&bytes, 0),
		Ok(bytes.len())
	);
	assert_eq!(from_bytes::<Vec<NestedDirectRow>>(&bytes), Ok(rows.clone()));
	assert_eq!(
		from_bytes_par::<Vec<NestedDirectRow>>(&bytes),
		Ok(rows.clone())
	);
	for (i, row) in rows.iter().enumerate() {
		assert_eq!(
			deserialize_vec_element::<NestedDirectRow>(&bytes, i).as_ref(),
			Ok(row)
		);
	}

	// Truncated multibyte varint yields identical UnexpectedEof in both paths.
	let truncated = [0x80u8, 0x01];
	assert_eq!(
		from_bytes::<Vec<u8>>(&truncated).unwrap_err(),
		Vec::<u8>::serialized_len_at(&truncated, 0).unwrap_err()
	);
}

#[test]
fn custom_array_algorithm_default_region_methods_do_not_panic() {
	use bin_serialize::{BinaryArrayAlgorithm, FixedWidth};

	struct CustomArrayAlg;

	impl<const N: usize> BinaryArrayAlgorithm<u16, N> for CustomArrayAlg {
		const WIRE_WIDTH: WireWidth = WireWidth::fixed(N * 2);

		fn serialize(values: &[u16; N], buffer: &mut Vec<u8>) {
			for v in values {
				v.serialize(buffer);
			}
		}

		fn serialized_len(_values: &[u16; N]) -> usize {
			N * 2
		}

		fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
			if bytes.len().saturating_sub(offset) < N * 2 {
				return Err(BinError::UnexpectedEof {
					needed: N * 2,
					remaining: bytes.len().saturating_sub(offset),
				});
			}
			Ok(N * 2)
		}

		fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[u16; N]> {
			let mut out = [0u16; N];
			for slot in &mut out {
				*slot = u16::deserialize(reader)?;
			}
			Ok(out)
		}
	}

	let arr = [10u16, 20, 30];
	let mut buf = [0u8; 6];
	CustomArrayAlg::encode_region(&arr, &mut buf).unwrap();
	assert_eq!(CustomArrayAlg::decode_region(&buf), Ok(arr));
	assert_eq!(
		CustomArrayAlg::encode_region(&arr, &mut [0u8; 4]),
		Err(BinError::InvalidRegionLength {
			expected: 6,
			actual: 4,
		})
	);
	assert_eq!(
		<CustomArrayAlg as BinaryArrayAlgorithm<u16, 3>>::decode_region(&[0u8; 4]),
		Err(BinError::InvalidRegionLength {
			expected: 6,
			actual: 4,
		})
	);
	// Also verify FixedWidth::decode_region on a built-in array still works identically.
	assert_eq!(<[u16; 3] as FixedWidth>::decode_region(&buf), Ok(arr));
}

#[test]
fn invalid_large_skipped_fixed_and_option_fail_without_overallocating() {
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
	assert_eq!(
		from_bytes::<Vec<Option<FixedWithHugeSkip>>>(&[1, 1, 0xff]),
		Err(BinError::InvalidBool(0xff))
	);
}

#[test]
fn unit_enum_range_projection_validates_tags_consistently() {
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum LargeTagUnit {
		A = 0,
		B = 100,
	}

	// Both 1-byte and multi-byte unit enums must reject invalid varint/unselected tags identically.
	assert!(matches!(
		deserialize_vec_element::<TwoWayUnit>(&[2, 0x40, 0x40], 1),
		Err(BinError::InvalidEnumTag { tag: 64, .. })
	));
	assert!(matches!(
		deserialize_vec_element::<LargeTagUnit>(&[2, 0x40, 0x40], 1),
		Err(BinError::InvalidEnumTag { tag: 64, .. })
	));
	assert!(matches!(
		deserialize_vec_element::<TwoWayUnit>(&[2, 5, 0], 1),
		Err(BinError::InvalidEnumTag { tag: 5, .. })
	));
	assert!(matches!(
		deserialize_vec_element::<LargeTagUnit>(&[2, 5, 0], 1),
		Err(BinError::InvalidEnumTag { tag: 5, .. })
	));
}

#[test]
fn bit_packed_direct_columns_round_trip_across_tile_boundaries() {
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct BitRow {
		flag: bool,
		opt_bool: Option<bool>,
		vec_bool: Vec<bool>,
		opt_opt: Option<Option<u16>>,
		vec_opt: Vec<Option<bool>>,
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum BitEnum {
		Unit,
		Bits(bool, Option<bool>, Option<Option<u8>>),
		Vecs(Vec<bool>, Vec<Option<String>>),
	}

	for n in [0usize, 1, 7, 8, 9, 63, 64, 65] {
		let rows: Vec<BitRow> = (0..n)
			.map(|i| BitRow {
				flag: i % 2 == 0,
				opt_bool: (i % 3 != 0).then_some(i % 2 == 1),
				vec_bool: (0..(i % 11)).map(|k| (i + k) % 3 == 0).collect(),
				opt_opt: (i % 4 != 0).then(|| (i % 4 > 1).then_some(i as u16)),
				vec_opt: (0..(i % 9))
					.map(|k| ((i + k) % 3 != 0).then_some((i + k) % 2 == 0))
					.collect(),
			})
			.collect();
		let bytes = rows.to_bytes();
		assert_eq!(rows.serialized_len(), bytes.len());
		assert_eq!(Vec::<BitRow>::serialized_len_at(&bytes, 0), Ok(bytes.len()));
		assert_eq!(from_bytes::<Vec<BitRow>>(&bytes), Ok(rows.clone()));
		assert_eq!(from_bytes_par::<Vec<BitRow>>(&bytes), Ok(rows));

		let enums: Vec<BitEnum> = (0..n)
			.map(|i| match i % 3 {
				0 => BitEnum::Unit,
				1 => BitEnum::Bits(
					i % 2 == 1,
					(i % 5 != 0).then_some(i % 4 == 0),
					(i % 4 != 0).then(|| (i % 4 > 1).then_some(i as u8)),
				),
				_ => BitEnum::Vecs(
					(0..(i % 10)).map(|k| (i + k) % 2 == 0).collect(),
					(0..(i % 5))
						.map(|k| ((i + k) % 2 == 0).then(|| format!("s-{i}-{k}")))
						.collect(),
				),
			})
			.collect();
		let ebytes = enums.to_bytes();
		assert_eq!(enums.serialized_len(), ebytes.len());
		assert_eq!(
			Vec::<BitEnum>::serialized_len_at(&ebytes, 0),
			Ok(ebytes.len())
		);
		assert_eq!(from_bytes::<Vec<BitEnum>>(&ebytes), Ok(enums.clone()));
		assert_eq!(from_bytes_par::<Vec<BitEnum>>(&ebytes), Ok(enums));
	}
}

#[test]
fn wrapped_string_columns_decode_in_parallel_and_propagate_utf8_errors() {
	let opt: Vec<Option<String>> = (0..2_048)
		.map(|i| (i % 5 != 0).then(|| format!("opt-{i:04}-{}", "x".repeat(80))))
		.collect();
	let opt_bytes = opt.to_bytes();
	assert_eq!(from_bytes_par::<Vec<Option<String>>>(&opt_bytes), Ok(opt));
	let mut bad = opt_bytes;
	*bad.last_mut().unwrap() = 0xff;
	assert_eq!(
		from_bytes_par::<Vec<Option<String>>>(&bad),
		Err(BinError::InvalidUtf8)
	);

	let res: Vec<Result<String, String>> = (0..2_048)
		.map(|i| {
			if i % 3 == 0 {
				Err(format!("err-{i:04}-{}", "e".repeat(80)))
			} else {
				Ok(format!("ok-{i:04}-{}", "o".repeat(80)))
			}
		})
		.collect();
	assert_eq!(
		from_bytes_par::<Vec<Result<String, String>>>(&res.to_bytes()),
		Ok(res)
	);

	let nested: Vec<Vec<String>> = (0..1_024)
		.map(|i| {
			if i % 7 != 0 {
				vec![format!("a-{i:04}-{}", "a".repeat(120))]
			} else {
				Vec::new()
			}
		})
		.collect();
	assert_eq!(
		from_bytes_par::<Vec<Vec<String>>>(&nested.to_bytes()),
		Ok(nested)
	);
}

#[test]
fn fixed_width_default_region_methods_round_trip_and_check_len() {
	use bin_serialize::{FixedSequenceAlgorithm, FixedWidth};

	#[derive(Debug, Clone, Copy, PartialEq, Eq)]
	struct MinimalFixed(u32);
	impl BinSerialize for MinimalFixed {
		type DeserTarget = Self;
		type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
		type SequenceAlgorithm = FixedSequenceAlgorithm;
		const WIRE_WIDTH: WireWidth = WireWidth::fixed(4);
		fn serialize(&self, buffer: &mut Vec<u8>) {
			self.0.serialize(buffer);
		}
		fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
			u32::deserialize(reader).map(Self)
		}
	}
	impl FixedWidth for MinimalFixed {
		const WIDTH: usize = 4;
	}

	let val = MinimalFixed(0x1234_5678);
	let mut buf = [0u8; 4];
	val.encode_region(&mut buf).unwrap();
	assert_eq!(MinimalFixed::decode_region(&buf), Ok(val));
	assert_eq!(
		val.encode_region(&mut [0u8; 3]),
		Err(BinError::InvalidRegionLength {
			expected: 4,
			actual: 3,
		})
	);
	assert_eq!(
		MinimalFixed::decode_region(&[0u8; 5]),
		Err(BinError::InvalidRegionLength {
			expected: 4,
			actual: 5,
		})
	);
}
