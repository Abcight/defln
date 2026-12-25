use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};

use bin_serialize::{
	BinError, BinFormat, BinReader, BinReflect, BinReflectError, BinResult,
	BinSerialize, BinaryArrayAlgorithm, DEFAULT_MAX_DEPTH, DecodeOptions,
	FixedSequenceAlgorithm, FixedWidth, MAX_ZERO_WIDTH_ELEMENTS,
	StandardArrayAlgorithm, WireWidth, deserialize_vec_element,
	deserialize_vec_element_with, from_bytes, from_bytes_par_with, from_bytes_with,
	to_bytes,
};

fn budget(max_memory_bytes: usize) -> DecodeOptions {
	DecodeOptions::DEFAULT.with_max_memory_bytes(max_memory_bytes)
}

fn boundary<
	T: BinSerialize<DeserTarget = T> + Clone + std::fmt::Debug + PartialEq,
>(
	value: T,
	bytes: usize,
) {
	let wire = value.to_bytes();
	for decode in [T::from_bytes_with, T::from_bytes_par_with] {
		assert_eq!(
			decode(&wire, budget(bytes - 1)),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(decode(&wire, budget(bytes)), Ok(value.clone()));
	}
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(par)]
struct Record {
	first: String,
	second: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
struct Custom(u8);

impl BinSerialize for Custom {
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

impl FixedWidth for Custom {
	const WIDTH: usize = 1;
}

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
		String::from_bytes_prefix_with(&stream, budget(4)),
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

	// Truncated fixed-width map entries fail even in Trusted mode or skip.
	let bad_map = [2, 0, 0, 0];
	let eof = BinError::UnexpectedEof {
		needed: 12,
		remaining: 3,
	};
	assert_eq!(
		BTreeMap::<u16, u32>::serialized_len_at(&bad_map, 0),
		Err(eof.clone())
	);
	assert_eq!(
		BTreeMap::<u16, u32>::from_bytes_with(&bad_map, DecodeOptions::Trusted),
		Err(eof.clone())
	);
	assert_eq!(
		BTreeMap::<u16, u32>::from_bytes_par_with(&bad_map, budget(0)),
		Err(eof)
	);

	// Trusted lifts depth above DEFAULT_MAX_DEPTH; narrowing depth on Trusted keeps other limits lifted.
	#[derive(Debug, PartialEq, BinSerialize)]
	enum Chain {
		End,
		Next(Box<Chain>),
	}
	let mut deep_chain = Chain::End;
	for _ in 0..=DEFAULT_MAX_DEPTH {
		deep_chain = Chain::Next(Box::new(deep_chain));
	}
	let deep_wire = deep_chain.to_bytes();
	assert_eq!(
		Chain::from_bytes(&deep_wire),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Chain::from_bytes_with(&deep_wire, DecodeOptions::Trusted),
		Ok(deep_chain)
	);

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

	// Trusted.with_max_zero_width_elements / max_memory_bytes(usize::MAX) keep memory unlimited.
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
}

#[test]
fn budget_bounds_flat_storage_owned_payloads_and_std_containers() {
	assert_eq!(u32::from_bytes_with(&42u32.to_bytes(), budget(0)), Ok(42));
	assert_eq!(Vec::<u8>::from_bytes_with(&[0], budget(0)), Ok(vec![]));
	boundary("hello".to_string(), 5);
	boundary(vec![42u8; 20], 20);
	boundary(vec![42u32; 5], 20);
	boundary(vec![true; 17], 17);
	boundary(Box::new(1u64), 8);
	boundary(
		vec![String::from("a"), String::from("β")],
		2 * size_of::<String>() + 3,
	);
	boundary(
		vec![vec![42u16], vec![], vec![5, 6]],
		3 * size_of::<Vec<u16>>() + 6,
	);
	boundary(vec![None, Some(1u32)], 2 * size_of::<Option<u32>>());
	boundary(
		vec![Ok::<u32, u32>(1), Err(2), Ok(3)],
		3 * size_of::<Result<u32, u32>>(),
	);
	boundary(VecDeque::from([42u16, 1]), 4);

	// Numeric columns preserve bit patterns (including NaN/-0.0) under exact budget.
	let bits = [0x8000_0000u32, 0x7fc0_0001, 0x0123_4567];
	let f32_wire = bits.map(f32::from_bits).to_vec().to_bytes();
	for decode in [Vec::<f32>::from_bytes_with, Vec::<f32>::from_bytes_par_with] {
		assert_eq!(
			decode(&f32_wire, budget(11)),
			Err(BinError::MemoryLimitExceeded)
		);
		let values = decode(&f32_wire, budget(12)).unwrap();
		assert!(values.into_iter().map(f32::to_bits).eq(bits));
	}

	// Derived rows charge inline skipped storage, enum temporary columns, and dense unit enums.
	#[derive(Debug, Clone, PartialEq, BinSerialize)]
	struct Row {
		text: String,
		#[bin_serialize(skip)]
		cache: [u8; 32],
	}
	boundary(
		vec![Row {
			text: "ok".into(),
			cache: [0; 32],
		}],
		size_of::<Row>() + 2,
	);
	#[derive(Debug, PartialEq, BinSerialize)]
	enum Event {
		Text(String),
		Empty,
	}
	let events = vec![Event::Text("abc".into())];
	let events_wire = events.to_bytes();
	assert_eq!(
		Vec::<Event>::from_bytes_with(&events_wire, budget(size_of::<Event>() + 2)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(Vec::<Event>::from_bytes(&events_wire), Ok(events));
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum DenseUnit {
		A,
		B,
		C,
	}
	boundary(
		vec![DenseUnit::A, DenseUnit::B, DenseUnit::C],
		3 * size_of::<DenseUnit>(),
	);

	// Node/table containers charge element storage + container bookkeeping without draining on failure.
	fn assert_container_budgeted<
		T: BinSerialize<DeserTarget = T> + std::fmt::Debug + PartialEq,
	>(
		value: T,
		min_elem_bytes: usize,
	) {
		let wire = value.to_bytes();
		let mut reader = BinReader::with_options(&wire, budget(min_elem_bytes));
		assert_eq!(reader.read::<T>(), Err(BinError::MemoryLimitExceeded));
		reader.charge_memory(min_elem_bytes).unwrap();
		assert_eq!(T::from_bytes(&wire), Ok(value));
	}
	assert_container_budgeted(LinkedList::from([42u64]), size_of::<u64>());
	assert_container_budgeted(HashSet::from([1u32]), size_of::<u32>());
	assert_container_budgeted(HashMap::from([(1u32, 2u32)]), size_of::<(u32, u32)>());
	assert_container_budgeted(BTreeSet::from([1u32]), size_of::<u32>());
	assert_container_budgeted(
		BTreeMap::from([(1u32, 2u32)]),
		size_of::<(u32, u32)>(),
	);
}

#[test]
fn shared_budget_across_parallel_fields_chunks_and_repeated_reads() {
	let record = Record {
		first: "hello".into(),
		second: vec![0; 7],
	};
	let bytes = record.to_bytes();
	assert_eq!(
		Record::from_bytes_par_with(&bytes, budget(11)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(Record::from_bytes_par_with(&bytes, budget(12)), Ok(record));

	let stream = [bytes.as_slice(), bytes.as_slice()].concat();
	let mut reader = BinReader::with_options(&stream, budget(23));
	reader.read::<Record>().unwrap();
	assert_eq!(
		reader.read_par::<Record>(),
		Err(BinError::MemoryLimitExceeded)
	);
	let mut reader = BinReader::with_options(&stream, budget(12));
	reader.read_par::<Record>().unwrap();
	assert_eq!(reader.read::<Record>(), Err(BinError::MemoryLimitExceeded));

	#[cfg(feature = "parallel")]
	{
		let pool = rayon::ThreadPoolBuilder::new()
			.num_threads(2)
			.build()
			.unwrap();
		let str_rows = vec!["a".repeat(256); 1024];
		let str_wire = str_rows.to_bytes();
		let under_output = budget(str_rows.len() * (256 + size_of::<String>()) - 1);
		assert_eq!(
			Vec::<String>::from_bytes_with(&str_wire, under_output),
			Err(BinError::MemoryLimitExceeded)
		);
		pool.install(|| {
			assert_eq!(
				Vec::<String>::from_bytes_par_with(&str_wire, under_output),
				Err(BinError::MemoryLimitExceeded)
			);
			assert_eq!(Vec::<String>::from_bytes_par(&str_wire).unwrap(), str_rows);
		});

		let rec_rows: Vec<_> = (0..1024)
			.map(|i| Record {
				first: String::new(),
				second: vec![i as u8; 256],
			})
			.collect();
		let rec_wire = rec_rows.to_bytes();
		let half_plus = budget(rec_rows.len() * 256 - 1);
		pool.install(|| {
			assert_eq!(
				Vec::<Record>::from_bytes_par_with(&rec_wire, half_plus),
				Err(BinError::MemoryLimitExceeded)
			);
			assert_eq!(Vec::<Record>::from_bytes_par(&rec_wire).unwrap(), rec_rows);
		});
	}
}

#[test]
fn fixed_regions_and_nested_fixed_cursors_inherit_depth_and_budget() {
	let wire = vec![Custom(1), Custom(2)].to_bytes();
	let shallow = DecodeOptions::DEFAULT.with_max_recursion_depth(1);
	for decode in [
		Vec::<Custom>::from_bytes_with,
		Vec::<Custom>::from_bytes_par_with,
	] {
		assert_eq!(decode(&wire, shallow), Err(BinError::MaxDepthExceeded));
		assert_eq!(decode(&wire, budget(7)), Err(BinError::MemoryLimitExceeded));
		assert_eq!(decode(&wire, budget(8)), Ok(vec![Custom(1), Custom(2)]));
	}
	assert_eq!(
		Custom::decode_region_with(&[7], budget(2)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(Custom::decode_region_with(&[7], budget(3)), Ok(Custom(7)));
	assert_eq!(
		Custom::decode_region_with(
			&[7],
			DecodeOptions::DEFAULT.with_max_recursion_depth(0),
		),
		Err(BinError::MaxDepthExceeded)
	);

	#[derive(Debug, Clone, PartialEq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct Pair {
		left: Custom,
		right: Custom,
	}
	let pair = Pair {
		left: Custom(1),
		right: Custom(2),
	};
	let pair_wire = pair.to_bytes();
	for decode in [Pair::from_bytes_with, Pair::from_bytes_par_with] {
		assert_eq!(
			decode(&pair_wire, budget(6).with_max_recursion_depth(0)),
			Err(BinError::MaxDepthExceeded)
		);
		assert_eq!(
			decode(&pair_wire, budget(5)),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(
			decode(&pair_wire, budget(6)),
			Ok(Pair {
				left: Custom(1),
				right: Custom(2)
			})
		);
	}
	assert_eq!(
		Pair::deserialize_right_with(&pair_wire, budget(2)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		Pair::deserialize_right_with(&pair_wire, budget(3)),
		Ok(Custom(2))
	);
	assert_eq!(
		Pair::deserialize_right_with(
			&pair_wire,
			DecodeOptions::DEFAULT.with_max_recursion_depth(0),
		),
		Err(BinError::MaxDepthExceeded)
	);
	boundary(vec![pair], size_of::<Pair>() + 6);
	boundary(vec![[Custom(1), Custom(2)]], size_of::<[Custom; 2]>() + 6);

	// Nested fixed cursors remember the depth at which the inner column opened.
	let nested = vec![vec![Custom(1), Custom(2)]];
	let nested_wire = nested.to_bytes();
	let nested_bytes = size_of::<Vec<Custom>>() + 2 * (size_of::<Custom>() + 3);
	for decode in [
		Vec::<Vec<Custom>>::from_bytes_with,
		Vec::<Vec<Custom>>::from_bytes_par_with,
	] {
		assert_eq!(
			decode(
				&nested_wire,
				budget(nested_bytes).with_max_recursion_depth(2)
			),
			Err(BinError::MaxDepthExceeded)
		);
		assert_eq!(
			decode(&nested_wire, budget(nested_bytes - 1)),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(decode(&nested_wire, budget(nested_bytes)).unwrap(), nested);
	}
}

#[test]
fn last_nested_row_does_not_retain_whole_column_allocation() {
	#[derive(Debug, PartialEq, BinSerialize)]
	struct Row(u64);
	let rows: Vec<_> = (0..256).map(|id| vec![Row(id)]).collect();
	let wire = rows.to_bytes();
	for decode in [Vec::<Vec<Row>>::from_bytes, Vec::<Vec<Row>>::from_bytes_par] {
		let decoded = decode(&wire).unwrap();
		assert_eq!(decoded, rows);
		assert!(decoded.last().unwrap().capacity() < rows.len());
	}
}

#[test]
#[cfg(target_pointer_width = "64")]
fn large_zero_width_limits_remain_finite_and_shared() {
	for limit in [u32::MAX as usize, 1 << 32, 1 << 40] {
		let options = DecodeOptions::DEFAULT.with_max_zero_width_elements(limit);
		let mut bytes = Vec::new();
		bin_serialize::__private::write_len(&mut bytes, limit + 1);
		assert_eq!(
			Vec::<()>::serialized_len_at_with(&bytes, 0, options),
			Err(BinError::ZeroWidthLimitExceeded)
		);

		let mut reader = BinReader::with_options(&[], options);
		reader.charge_zero_width_mut(limit - 1).unwrap();
		reader.child(&[]).charge_zero_width(1).unwrap();
		assert_eq!(
			reader.charge_zero_width_mut(1),
			Err(BinError::ZeroWidthLimitExceeded)
		);
		assert_eq!(
			reader.charge_zero_width(1),
			Err(BinError::ZeroWidthLimitExceeded)
		);
	}
}

#[test]
fn zero_width_work_limit_is_configurable_and_bounds_nested_arrays() {
	let wire = vec![(); MAX_ZERO_WIDTH_ELEMENTS + 1].to_bytes();
	assert_eq!(
		from_bytes::<Vec<()>>(&wire),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<()>::serialized_len_at(&wire, 0),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<()>::serialized_len_at_with(&wire, 0, DecodeOptions::Trusted),
		Ok(wire.len())
	);
	assert_eq!(
		Vec::<()>::from_bytes_with(&wire, DecodeOptions::Trusted)
			.unwrap()
			.len(),
		MAX_ZERO_WIDTH_ELEMENTS + 1
	);
	assert_eq!(
		Vec::<()>::from_bytes_with(
			&[5],
			DecodeOptions::DEFAULT.with_max_zero_width_elements(4),
		),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<()>::from_bytes_with(
			&[5],
			DecodeOptions::DEFAULT.with_max_zero_width_elements(5),
		),
		Ok(vec![(); 5])
	);
	assert_eq!(Vec::<()>::from_bytes_with(&[3], budget(0)), Ok(vec![(); 3]));

	// Nested zero-width fixed arrays cannot amplify work past the work limit.
	let amp_wire = ((2048u16) | (0b01 << 14)).to_be_bytes();
	assert_eq!(
		Vec::<[(); 1024]>::from_bytes(&amp_wire),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<[(); 1024]>::from_bytes_par(&amp_wire),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		Vec::<[(); 1024]>::from_bytes_with(&amp_wire, DecodeOptions::Trusted)
			.unwrap()
			.len(),
		2048
	);

	#[derive(Debug, Clone, PartialEq, BinSerialize)]
	struct Cache(#[bin_serialize(skip)] [u8; 32]);
	boundary(vec![Cache([0; 32]), Cache([0; 32])], 64);

	// Parallel struct pre-scan must enforce zero-width limits without double-charging
	// valid inputs against the shared counter.
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParZeroFields {
		left: Vec<()>,
		right: Vec<()>,
	}
	let exact_par = ParZeroFields {
		left: vec![(); 5],
		right: vec![(); 5],
	};
	let exact_par_wire = exact_par.to_bytes();
	let limit_10 = DecodeOptions::DEFAULT.with_max_zero_width_elements(10);
	let limit_9 = DecodeOptions::DEFAULT.with_max_zero_width_elements(9);
	assert_eq!(
		ParZeroFields::from_bytes_with(&exact_par_wire, limit_10),
		Ok(ParZeroFields {
			left: vec![(); 5],
			right: vec![(); 5],
		})
	);
	assert_eq!(
		ParZeroFields::from_bytes_par_with(&exact_par_wire, limit_10),
		Ok(exact_par)
	);
	assert_eq!(
		ParZeroFields::from_bytes_with(&exact_par_wire, limit_9),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		ParZeroFields::from_bytes_par_with(&exact_par_wire, limit_9),
		Err(BinError::ZeroWidthLimitExceeded)
	);
}

#[test]
fn projections_accessors_reflect_and_async_honour_decode_options() {
	#[derive(Debug, PartialEq, BinFormat)]
	struct Packet {
		id: u32,
		label: String,
	}
	let packet = Packet {
		id: 7,
		label: "abcdef".into(),
	};
	let packet_wire = packet.to_bytes();
	assert_eq!(
		Packet::deserialize_label_with(&packet_wire, budget(5)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		Packet::deserialize_label_with(&packet_wire, budget(6)),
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
	let col_bytes = 2 * size_of::<String>() + 10;
	assert_eq!(
		Packet::deserialize_column_label_with(&rows_wire, budget(col_bytes - 1)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		Packet::deserialize_column_label_with(&rows_wire, budget(col_bytes)),
		Ok(vec!["hello".into(), "world".into()])
	);
	let depth_0 = DecodeOptions::DEFAULT.with_max_recursion_depth(0);
	assert_eq!(
		Packet::deserialize_column_id_with(&[0], depth_0),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Packet::deserialize_column_id_with(&[5], depth_0),
		Err(BinError::MaxDepthExceeded)
	);

	let str_vec_wire = vec!["hello".to_string(), "world".to_string()].to_bytes();
	assert_eq!(
		deserialize_vec_element_with::<String>(&str_vec_wire, 1, budget(4)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		deserialize_vec_element_with::<String>(&str_vec_wire, 1, budget(5)),
		Ok("world".into())
	);
	let over_zw = vec![(); MAX_ZERO_WIDTH_ELEMENTS + 1].to_bytes();
	assert_eq!(
		deserialize_vec_element::<()>(&over_zw, 0),
		Err(BinError::ZeroWidthLimitExceeded)
	);
	assert_eq!(
		deserialize_vec_element_with::<()>(
			&over_zw,
			MAX_ZERO_WIDTH_ELEMENTS,
			DecodeOptions::Trusted,
		),
		Ok(())
	);

	let mut target = Packet {
		id: 0,
		label: String::new(),
	};
	let label_bytes = to_bytes(&String::from("abcdef"));
	assert_eq!(
		target.set_field_with(1, &label_bytes, budget(5)),
		Err(BinReflectError::Deserialize(BinError::MemoryLimitExceeded))
	);
	target.set_field_with(1, &label_bytes, budget(6)).unwrap();
	assert_eq!(target.label, "abcdef");

	#[derive(Debug, PartialEq, BinFormat)]
	enum Msg {
		Empty,
		Text(String),
	}
	let mut msg = Msg::Empty;
	assert_eq!(
		msg.set_field_with(1, &label_bytes, budget(5)),
		Err(BinReflectError::Deserialize(BinError::MemoryLimitExceeded))
	);
	msg.set_field_with(1, &label_bytes, budget(6)).unwrap();
	assert_eq!(msg, Msg::Text("abcdef".into()));

	#[cfg(feature = "parallel")]
	{
		use std::sync::Arc;
		let shared: Arc<[u8]> = Arc::from(packet_wire.as_slice());
		assert_eq!(
			bin_serialize::spawn_deserialize_range_with::<Packet>(
				Arc::clone(&shared),
				0..shared.len(),
				budget(5),
			)
			.wait(),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(
			bin_serialize::spawn_deserialize_range_with::<Packet>(
				shared,
				0..packet_wire.len(),
				budget(6),
			)
			.wait(),
			Ok(packet)
		);
	}
}

#[test]
fn malformed_inputs_and_rejected_charges_preserve_reader_budget() {
	// Rejected charges never wrap or consume the remaining budget.
	let reader = BinReader::with_options(&[], budget(8));
	assert_eq!(
		reader.alloc_vec::<u64>(usize::MAX),
		Err(BinError::MemoryLimitExceeded)
	);
	reader.charge_memory(3).unwrap();
	assert_eq!(reader.charge_memory(6), Err(BinError::MemoryLimitExceeded));
	reader.charge_memory(5).unwrap();
	assert_eq!(reader.charge_memory(1), Err(BinError::MemoryLimitExceeded));

	// Truncated Vec<String> fails with UnexpectedEof before charging.
	let trunc_strings = vec![1, 0x40, 100];
	for decode in [
		Vec::<String>::from_bytes_with,
		Vec::<String>::from_bytes_par_with,
	] {
		assert_eq!(
			decode(&trunc_strings, budget(0)),
			Err(BinError::UnexpectedEof {
				needed: 100,
				remaining: 0,
			})
		);
	}
	let mut reader = BinReader::with_options(&trunc_strings, budget(100));
	assert!(matches!(
		reader.read::<Vec<String>>(),
		Err(BinError::UnexpectedEof { .. })
	));
	reader.charge_memory(100).unwrap();

	// Upfront memory charge precedes UTF-8 validation identically in seq and par modes.
	assert_eq!(
		String::from_bytes_with(&[2, 0xff, 0xfe], budget(1)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		Box::<str>::from_bytes_with(&[2, 0xff, 0xfe], budget(1)),
		Err(BinError::MemoryLimitExceeded)
	);
	#[derive(Debug, PartialEq, BinSerialize)]
	struct StringRow {
		text: String,
	}
	for decode in [
		Vec::<String>::from_bytes_with,
		Vec::<String>::from_bytes_par_with,
	] {
		assert_eq!(
			decode(&[1, 2, 0xff, 0xfe], budget(1)),
			Err(BinError::MemoryLimitExceeded)
		);
		assert_eq!(
			decode(&[1, 2, 0xff, 0xfe], budget(2)),
			Err(BinError::InvalidUtf8)
		);
	}
	for decode in [
		Vec::<StringRow>::from_bytes_with,
		Vec::<StringRow>::from_bytes_par_with,
	] {
		assert_eq!(
			decode(&[1, 2, 0xff, 0xfe], budget(1)),
			Err(BinError::MemoryLimitExceeded)
		);
	}
	for mut r in [
		BinReader::with_options(&[1, 2, 0xff, 0xfe], budget(2)),
		BinReader::with_options(&[1, 2, 0xff, 0xfe], budget(2)),
	] {
		let err = if r.remaining() == 4 {
			r.read_par::<Vec<String>>()
		} else {
			r.read::<Vec<String>>()
		};
		assert_eq!(err, Err(BinError::InvalidUtf8));
		assert_eq!(r.charge_memory(1), Err(BinError::MemoryLimitExceeded));
	}

	// Variable-width collections verify minimum bytes before charging.
	let huge_count = ((1_000_000u32) | (0b10 << 30)).to_be_bytes();
	assert!(matches!(
		Vec::<Box<u32>>::from_bytes_with(&huge_count, budget(0)),
		Err(BinError::UnexpectedEof { .. })
	));
	assert!(matches!(
		VecDeque::<String>::from_bytes_with(&huge_count, budget(0)),
		Err(BinError::UnexpectedEof { .. })
	));
	assert!(matches!(
		HashMap::<String, String>::from_bytes_with(&huge_count, budget(0)),
		Err(BinError::UnexpectedEof { .. })
	));
	assert!(matches!(
		BTreeMap::<String, u32>::from_bytes_with(&huge_count, budget(0)),
		Err(BinError::UnexpectedEof { .. })
	));

	// Length tables reject overflow and non-canonical suffixes before allocating.
	let mut overflow = vec![2, 1, 0xff];
	overflow.extend_from_slice(&u64::MAX.to_be_bytes());
	for (bytes, error) in [
		(overflow, BinError::LengthOverflow(u64::MAX)),
		(vec![2, 1, 0x40, 0], BinError::NonCanonicalLength(0)),
	] {
		assert_eq!(
			Vec::<String>::from_bytes_with(&bytes, budget(0)),
			Err(error.clone())
		);
		assert_eq!(
			Vec::<String>::from_bytes_par_with(&bytes, DecodeOptions::Trusted),
			Err(error.clone())
		);
		assert_eq!(
			Vec::<Vec<u8>>::serialized_len_at(&bytes, 0),
			Err(error.clone())
		);
		assert_eq!(deserialize_vec_element::<String>(&bytes, 0), Err(error));
	}
}

#[test]
fn array_skip_preserves_depth_and_par_validates_fixed_region_upfront() {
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

	let mut reader = BinReader::with_max_depth(&[42], 0);
	assert_eq!(
		<VarArrayAlg as BinaryArrayAlgorithm<Box<u8>, 1>>::skip(&mut reader),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		<[u32; 4]>::from_bytes_par_with(&[0u8; 4], DecodeOptions::DEFAULT),
		Err(BinError::UnexpectedEof {
			needed: 16,
			remaining: 4,
		})
	);

	// Fixed structs validate their complete region upfront across seq, par, and debug_print.
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct FixedChargingU64 {
		first: Custom,
		second: u64,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(fixed, par)]
	struct FixedParBig {
		a: [u8; 100],
		b: [u8; 100],
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(fixed, debug_print)]
	struct FixedDebug {
		flag: bool,
		val: u64,
	}
	let eof9 = BinError::UnexpectedEof {
		needed: 9,
		remaining: 1,
	};
	let mut r = BinReader::with_options(&[7], budget(3));
	assert_eq!(r.read::<FixedChargingU64>(), Err(eof9.clone()));
	assert_eq!(r.read_par::<FixedChargingU64>(), Err(eof9.clone()));
	r.charge_memory(3).unwrap();
	assert_eq!(FixedDebug::from_bytes(&[2]), Err(eof9.clone()));
	assert_eq!(FixedDebug::from_bytes_par(&[2]), Err(eof9));
	let eof200 = BinError::UnexpectedEof {
		needed: 200,
		remaining: 10,
	};
	assert_eq!(FixedParBig::from_bytes(&[0; 10]), Err(eof200.clone()));
	assert_eq!(FixedParBig::from_bytes_par(&[0; 10]), Err(eof200));
}
