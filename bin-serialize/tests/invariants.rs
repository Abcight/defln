#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Debug;

use bin_serialize::{
	BinError, BinReader, BinSerialize, DecodeOptions, WireWidth,
	deserialize_vec_element, deserialize_vec_element_with, from_bytes,
	from_bytes_par, from_bytes_par_with, from_bytes_prefix, from_bytes_with,
	to_bytes,
};

/// Minimal deterministic xorshift64* generator for reproducible test corpora.
struct Rng(u64);

impl Rng {
	const fn new(seed: u64) -> Self {
		Self(seed)
	}

	fn next_u64(&mut self) -> u64 {
		let mut x = self.0;
		x ^= x >> 12;
		x ^= x << 25;
		x ^= x >> 27;
		self.0 = x;
		x.wrapping_mul(0x2545_f491_4f6c_dd1d)
	}

	fn next_u32(&mut self) -> u32 {
		self.next_u64() as u32
	}

	fn next_u16(&mut self) -> u16 {
		self.next_u64() as u16
	}

	fn next_u8(&mut self) -> u8 {
		self.next_u64() as u8
	}

	fn next_bool(&mut self) -> bool {
		(self.next_u64() & 1) != 0
	}

	fn range(&mut self, upper: usize) -> usize {
		if upper == 0 {
			return 0;
		}
		(self.next_u64() as usize) % upper
	}

	fn string(&mut self, max_len: usize) -> String {
		// Mix empty, short ASCII, multibyte UTF-8, and >63B varint boundary strings.
		let len = match self.range(8) {
			0 => 0,
			1 => self.range(max_len.min(70) + 1),
			_ => self.range(max_len.min(18) + 1),
		};
		let mut out = String::with_capacity(len);
		for i in 0..len {
			if (i + self.range(11)).is_multiple_of(13) {
				out.push('é');
			} else {
				let ch = b'a' + (self.next_u8() % 26);
				out.push(ch as char);
			}
		}
		out
	}

	fn bytes(&mut self, max_len: usize) -> Vec<u8> {
		let len = if self.range(4) == 0 {
			0
		} else {
			self.range(max_len + 1)
		};
		(0..len).map(|_| self.next_u8()).collect()
	}
}

#[derive(Debug, Default, Clone, PartialEq, Eq, BinSerialize)]
struct ZeroWrap {
	unit: (),
	#[bin_serialize(skip)]
	ignored: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedLeaf {
	tag: u16,
	flags: [bool; 13],
	unit: (),
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedRecord {
	id: u64,
	leaf: FixedLeaf,
	#[bin_serialize(skip)]
	local_cache: u32,
	active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
enum UnitKind {
	Alpha = 0,
	Beta = 1,
	High = 70,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[repr(u8)]
enum DataEvent {
	Empty = 0,
	Pair(u32, String) = 1,
	Named {
		flag: bool,
		items: Vec<u16>,
		tag: UnitKind,
	} = 65,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct ReorderedRecord {
	label: String,
	id: u64,
	opt_num: Option<u32>,
	#[bin_serialize(skip)]
	transient: Vec<u8>,
	flags: [bool; 9],
	nested_bytes: Vec<Vec<u8>>,
	outcome: Result<u32, String>,
	zero: ZeroWrap,
	event: DataEvent,
	enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(par)]
struct ParRecord {
	name: String,
	score: u32,
	#[bin_serialize(skip)]
	cached: Option<u64>,
	payload: Option<Vec<u8>>,
	active: bool,
	vals: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
enum Tree {
	Leaf(u16),
	Branch(Box<Tree>, Box<Tree>),
}

impl FixedRecord {
	fn sample(rng: &mut Rng) -> Self {
		let mut flags = [false; 13];
		for slot in &mut flags {
			*slot = rng.next_bool();
		}
		Self {
			id: rng.next_u64(),
			leaf: FixedLeaf {
				tag: rng.next_u16(),
				flags,
				unit: (),
			},
			local_cache: 0,
			active: rng.next_bool(),
		}
	}
}

impl UnitKind {
	fn sample(rng: &mut Rng) -> Self {
		match rng.range(3) {
			0 => Self::Alpha,
			1 => Self::Beta,
			_ => Self::High,
		}
	}
}

impl DataEvent {
	fn sample(rng: &mut Rng) -> Self {
		match rng.range(3) {
			0 => Self::Empty,
			1 => Self::Pair(rng.next_u32(), rng.string(24)),
			_ => {
				let n = rng.range(6);
				Self::Named {
					flag: rng.next_bool(),
					items: (0..n).map(|_| rng.next_u16()).collect(),
					tag: UnitKind::sample(rng),
				}
			}
		}
	}
}

impl ReorderedRecord {
	fn sample(rng: &mut Rng) -> Self {
		let mut flags = [false; 9];
		for slot in &mut flags {
			*slot = rng.next_bool();
		}
		let nested_len = rng.range(4);
		let nested_bytes = (0..nested_len).map(|_| rng.bytes(12)).collect();
		let opt_num = rng.next_bool().then(|| rng.next_u32());
		let outcome = if rng.next_bool() {
			Ok(rng.next_u32())
		} else {
			Err(rng.string(16))
		};
		Self {
			label: rng.string(70),
			id: rng.next_u64(),
			opt_num,
			transient: Vec::new(),
			flags,
			nested_bytes,
			outcome,
			zero: ZeroWrap::default(),
			event: DataEvent::sample(rng),
			enabled: rng.next_bool(),
		}
	}
}

impl ParRecord {
	fn sample(rng: &mut Rng) -> Self {
		let payload = rng.next_bool().then(|| rng.bytes(20));
		let vals_len = rng.range(6);
		Self {
			name: rng.string(20),
			score: rng.next_u32(),
			cached: None,
			payload,
			active: rng.next_bool(),
			vals: (0..vals_len).map(|_| rng.next_u16()).collect(),
		}
	}
}

fn assert_value_invariants<T>(value: &T) -> Vec<u8>
where
	T: BinSerialize<DeserTarget = T> + PartialEq + Debug,
{
	let bytes = to_bytes(value);
	assert_eq!(
		value.serialized_len(),
		bytes.len(),
		"serialized_len mismatch"
	);

	let mut reused = vec![0xAA; 17];
	value.serialize_into(&mut reused);
	assert_eq!(reused, bytes, "serialize_into mismatch");

	assert_eq!(from_bytes::<T>(&bytes).as_ref(), Ok(value));
	assert_eq!(from_bytes_par::<T>(&bytes).as_ref(), Ok(value));
	assert_eq!(
		from_bytes_with::<T>(&bytes, DecodeOptions::Trusted).as_ref(),
		Ok(value)
	);
	assert_eq!(
		from_bytes_par_with::<T>(&bytes, DecodeOptions::Trusted).as_ref(),
		Ok(value)
	);

	let (prefix_val, used) =
		from_bytes_prefix::<T>(&bytes).expect("from_bytes_prefix");
	assert_eq!(&prefix_val, value);
	assert_eq!(used, bytes.len());
	assert_eq!(T::serialized_len_at(&bytes, 0), Ok(bytes.len()));

	// Non-zero offset with trailing garbage: prefix, len_at, and skip must agree.
	let mut framed = vec![0xA1, 0xB2, 0xC3];
	framed.extend_from_slice(&bytes);
	framed.extend_from_slice(&[0xD4, 0xE5]);
	assert_eq!(T::serialized_len_at(&framed, 3), Ok(bytes.len()));
	let (framed_val, framed_used) =
		from_bytes_prefix::<T>(&framed[3..]).expect("framed prefix");
	assert_eq!(&framed_val, value);
	assert_eq!(framed_used, bytes.len());
	let mut skip_reader = BinReader::new(&framed[3..]);
	T::skip(&mut skip_reader).expect("skip framed value");
	assert_eq!(skip_reader.remaining(), 2);

	// Trailing bytes must be rejected by complete decoders (including Trusted).
	let mut with_trailing = bytes.clone();
	with_trailing.push(0xFF);
	assert_eq!(
		from_bytes::<T>(&with_trailing),
		Err(BinError::TrailingBytes(1))
	);
	assert_eq!(
		from_bytes_par::<T>(&with_trailing),
		Err(BinError::TrailingBytes(1))
	);
	assert_eq!(
		from_bytes_with::<T>(&with_trailing, DecodeOptions::Trusted),
		Err(BinError::TrailingBytes(1))
	);

	// Truncated prefixes must fail cleanly across every operation.
	if !bytes.is_empty() {
		let mut cuts: Vec<usize> = if bytes.len() <= 48 {
			(0..bytes.len()).collect()
		} else {
			let mut v = vec![
				0,
				1,
				2,
				3,
				bytes.len() / 2,
				bytes.len() - 2,
				bytes.len() - 1,
			];
			let step = (bytes.len() / 16).max(1);
			for pos in (0..bytes.len()).step_by(step) {
				v.push(pos);
			}
			v.sort_unstable();
			v.dedup();
			v
		};
		for cut in cuts.drain(..) {
			let slice = &bytes[..cut];
			assert!(from_bytes::<T>(slice).is_err(), "cut={cut} from_bytes");
			assert!(
				from_bytes_par::<T>(slice).is_err(),
				"cut={cut} from_bytes_par"
			);
			assert!(
				from_bytes_prefix::<T>(slice).is_err(),
				"cut={cut} from_bytes_prefix"
			);
			assert!(
				T::serialized_len_at(slice, 0).is_err(),
				"cut={cut} serialized_len_at"
			);
			let mut r = BinReader::new(slice);
			assert!(T::skip(&mut r).is_err(), "cut={cut} skip");
		}
	}

	bytes
}

#[allow(clippy::ptr_arg)]
fn assert_vec_invariants<T>(rows: &Vec<T>) -> Vec<u8>
where
	T: BinSerialize<DeserTarget = T> + PartialEq + Debug + Send + Sync + 'static,
{
	let bytes = assert_value_invariants(rows);
	assert_eq!(to_bytes(rows.as_slice()), bytes, "slice vs Vec wire bytes");

	// Element projection across boundaries + out-of-bounds.
	let mut indices = vec![0, 1, 7, 8, 9, 63, 64, 65];
	if !rows.is_empty() {
		indices.push(rows.len() / 2);
		indices.push(rows.len() - 1);
	}
	indices.sort_unstable();
	indices.dedup();
	for idx in indices {
		if idx < rows.len() {
			assert_eq!(
				deserialize_vec_element::<T>(&bytes, idx).as_ref(),
				Ok(&rows[idx]),
				"element projection idx={idx} len={}",
				rows.len()
			);
			assert_eq!(
				deserialize_vec_element_with::<T>(
					&bytes,
					idx,
					DecodeOptions::Trusted
				)
				.as_ref(),
				Ok(&rows[idx]),
			);
		}
	}
	assert_eq!(
		deserialize_vec_element::<T>(&bytes, rows.len()),
		Err(BinError::IndexOutOfBounds {
			index: rows.len(),
			len: rows.len(),
		})
	);

	// Async byte-range decode over a framed buffer.
	#[cfg(feature = "parallel")]
	{
		let mut framed = vec![0xA1, 0xB2, 0xC3];
		framed.extend_from_slice(&bytes);
		framed.extend_from_slice(&[0xD4, 0xE5]);
		let arc: std::sync::Arc<[u8]> = framed.into();
		let got =
			bin_serialize::spawn_deserialize_range::<Vec<T>>(arc, 3..3 + bytes.len())
				.wait()
				.expect("spawn_deserialize_range");
		assert_eq!(&got, rows);
	}

	bytes
}

#[test]
fn cross_operation_invariants_across_generated_schemas() {
	let mut rng = Rng::new(0x5EED_CAFE_1234_5678);

	// Scalar fixed, reordered, parallel, enum, and zero-width structs.
	for _ in 0..8 {
		let fixed = FixedRecord::sample(&mut rng);
		let fixed_bytes = assert_value_invariants(&fixed);
		assert_eq!(FixedRecord::deserialize_id(&fixed_bytes), Ok(fixed.id));
		assert_eq!(FixedRecord::deserialize_leaf(&fixed_bytes), Ok(fixed.leaf));
		assert_eq!(
			FixedRecord::deserialize_active(&fixed_bytes),
			Ok(fixed.active)
		);

		let rec = ReorderedRecord::sample(&mut rng);
		let rec_bytes = assert_value_invariants(&rec);
		assert_eq!(
			ReorderedRecord::deserialize_label(&rec_bytes),
			Ok(rec.label)
		);
		assert_eq!(ReorderedRecord::deserialize_id(&rec_bytes), Ok(rec.id));
		assert_eq!(
			ReorderedRecord::deserialize_opt_num(&rec_bytes),
			Ok(rec.opt_num)
		);
		assert_eq!(
			ReorderedRecord::deserialize_flags(&rec_bytes),
			Ok(rec.flags)
		);
		assert_eq!(
			ReorderedRecord::deserialize_nested_bytes(&rec_bytes),
			Ok(rec.nested_bytes)
		);
		assert_eq!(
			ReorderedRecord::deserialize_outcome(&rec_bytes),
			Ok(rec.outcome)
		);
		assert_eq!(ReorderedRecord::deserialize_zero(&rec_bytes), Ok(rec.zero));
		assert_eq!(
			ReorderedRecord::deserialize_event(&rec_bytes),
			Ok(rec.event)
		);
		assert_eq!(
			ReorderedRecord::deserialize_enabled(&rec_bytes),
			Ok(rec.enabled)
		);

		let par = ParRecord::sample(&mut rng);
		let par_bytes = assert_value_invariants(&par);
		assert_eq!(ParRecord::deserialize_name(&par_bytes), Ok(par.name));
		assert_eq!(ParRecord::deserialize_score(&par_bytes), Ok(par.score));
		assert_eq!(ParRecord::deserialize_payload(&par_bytes), Ok(par.payload));
		assert_eq!(ParRecord::deserialize_active(&par_bytes), Ok(par.active));
		assert_eq!(ParRecord::deserialize_vals(&par_bytes), Ok(par.vals));
	}

	// Sequences across empty, byte, bit-pack, and 64-row tile boundaries.
	for &len in &[0usize, 1, 7, 8, 9, 17, 65, 130] {
		let fixed_rows: Vec<_> =
			(0..len).map(|_| FixedRecord::sample(&mut rng)).collect();
		assert_vec_invariants(&fixed_rows);

		let rec_rows: Vec<_> = (0..len)
			.map(|_| ReorderedRecord::sample(&mut rng))
			.collect();
		let rec_bytes = assert_vec_invariants(&rec_rows);
		assert_eq!(
			ReorderedRecord::deserialize_column_id(&rec_bytes),
			Ok(rec_rows.iter().map(|r| r.id).collect())
		);
		assert_eq!(
			ReorderedRecord::deserialize_column_label(&rec_bytes),
			Ok(rec_rows.iter().map(|r| r.label.clone()).collect())
		);
		assert_eq!(
			ReorderedRecord::deserialize_column_flags(&rec_bytes),
			Ok(rec_rows.iter().map(|r| r.flags).collect())
		);
		assert_eq!(
			ReorderedRecord::deserialize_column_nested_bytes(&rec_bytes),
			Ok(rec_rows.iter().map(|r| r.nested_bytes.clone()).collect())
		);
		assert_eq!(
			ReorderedRecord::deserialize_column_outcome(&rec_bytes),
			Ok(rec_rows.iter().map(|r| r.outcome.clone()).collect())
		);
		assert_eq!(
			ReorderedRecord::deserialize_column_event(&rec_bytes),
			Ok(rec_rows.iter().map(|r| r.event.clone()).collect())
		);
		assert_eq!(
			ReorderedRecord::deserialize_column_enabled(&rec_bytes),
			Ok(rec_rows.iter().map(|r| r.enabled).collect())
		);

		let par_rows: Vec<_> =
			(0..len).map(|_| ParRecord::sample(&mut rng)).collect();
		let par_bytes = assert_vec_invariants(&par_rows);
		assert_eq!(
			ParRecord::deserialize_column_name(&par_bytes),
			Ok(par_rows.iter().map(|r| r.name.clone()).collect())
		);
		assert_eq!(
			ParRecord::deserialize_column_payload(&par_bytes),
			Ok(par_rows.iter().map(|r| r.payload.clone()).collect())
		);

		let events: Vec<_> = (0..len).map(|_| DataEvent::sample(&mut rng)).collect();
		assert_vec_invariants(&events);

		let units: Vec<_> = (0..len).map(|_| UnitKind::sample(&mut rng)).collect();
		assert_vec_invariants(&units);

		let tuples: Vec<_> = (0..len)
			.map(|_| {
				(
					rng.next_u32(),
					rng.string(16),
					rng.next_bool().then(|| rng.next_bool()),
					rng.bytes(8),
				)
			})
			.collect();
		assert_vec_invariants(&tuples);

		let nested_opts: Vec<Option<Option<u16>>> = (0..len)
			.map(|_| match rng.range(3) {
				0 => None,
				1 => Some(None),
				_ => Some(Some(rng.next_u16())),
			})
			.collect();
		assert_vec_invariants(&nested_opts);

		let boxed_strings: Vec<Box<String>> =
			(0..len.min(20)).map(|_| Box::new(rng.string(16))).collect();
		assert_vec_invariants(&boxed_strings);

		let zeros: Vec<((), ZeroWrap)> =
			(0..len).map(|_| ((), ZeroWrap::default())).collect();
		assert_vec_invariants(&zeros);
	}

	// Standard containers + zero-byte wrappers + empty payloads.
	let mut deque = VecDeque::new();
	for _ in 0..19 {
		deque.push_back(rng.next_bool().then(|| rng.string(12)));
	}
	assert_value_invariants(&deque);
	assert_value_invariants(&VecDeque::<Option<String>>::new());

	let mut btree = BTreeMap::new();
	for _ in 0..17 {
		let k = rng.string(10);
		let v: Vec<u32> = (0..rng.range(5)).map(|_| rng.next_u32()).collect();
		btree.insert(k, v);
	}
	assert_value_invariants(&btree);
	assert_value_invariants(&BTreeMap::<String, Vec<u32>>::new());

	let mut hmap = HashMap::new();
	for i in 0..17u32 {
		hmap.insert(i * 3, rng.string(10));
	}
	// HashMap iteration order is randomized per instance, so verify decode equality directly.
	let hbytes = to_bytes(&hmap);
	assert_eq!(hmap.serialized_len(), hbytes.len());
	assert_eq!(
		from_bytes::<HashMap<u32, String>>(&hbytes),
		Ok(hmap.clone())
	);
	assert_eq!(
		from_bytes_par::<HashMap<u32, String>>(&hbytes),
		Ok(hmap.clone())
	);
	assert_eq!(
		<HashMap<u32, String>>::serialized_len_at(&hbytes, 0),
		Ok(hbytes.len())
	);

	assert_value_invariants(&());
	assert_value_invariants(&Box::new(()));
	assert_value_invariants(&[
		ZeroWrap::default(),
		ZeroWrap::default(),
		ZeroWrap::default(),
	]);
	assert_value_invariants(&([] as [String; 0]));
	assert_value_invariants(&Option::<()>::Some(()));
	assert_value_invariants(&Option::<()>::None);
}

#[test]
fn partial_projections_ignore_unrelated_malformed_suffix() {
	// 1. Scalar fixed-field accessor on a reordered struct does not validate
	//    corrupted UTF-8 in the variable tail.
	let mut rec = ReorderedRecord {
		label: String::from("ok"),
		id: 0xDEAD_BEEF_CAFE_BABE,
		opt_num: Some(7),
		transient: Vec::new(),
		flags: [true, false, true, false, true, false, true, false, true],
		nested_bytes: vec![vec![1, 2]],
		outcome: Ok(9),
		zero: ZeroWrap::default(),
		event: DataEvent::Empty,
		enabled: true,
	};
	let mut bytes = rec.to_bytes();
	// Corrupt the label string bytes in the variable tail with invalid UTF-8.
	let pos = bytes
		.windows(2)
		.position(|w| w == b"ok")
		.expect("label bytes present");
	bytes[pos] = 0xFF;
	bytes[pos + 1] = 0xFE;

	assert_eq!(
		from_bytes::<ReorderedRecord>(&bytes),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(ReorderedRecord::deserialize_id(&bytes), Ok(rec.id));
	assert_eq!(ReorderedRecord::deserialize_flags(&bytes), Ok(rec.flags));
	assert_eq!(
		ReorderedRecord::deserialize_enabled(&bytes),
		Ok(rec.enabled)
	);

	// 2. Column projection on an early fixed column does not decode corrupted
	//    UTF-8 in a later variable column.
	rec.label = String::from("xy");
	let mut col_bytes = to_bytes(&vec![rec.clone(), rec.clone()]);
	let tail_pos = col_bytes
		.windows(4)
		.position(|w| w == b"xyxy")
		.expect("column string payload present");
	col_bytes[tail_pos] = 0xFF;
	assert_eq!(
		from_bytes::<Vec<ReorderedRecord>>(&col_bytes),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		ReorderedRecord::deserialize_column_id(&col_bytes),
		Ok(vec![rec.id, rec.id])
	);
	assert_eq!(
		ReorderedRecord::deserialize_column_enabled(&col_bytes),
		Ok(vec![true, true])
	);

	// 3. Terminal scanning projection stops at the requested index without
	//    inspecting a malformed suffix.
	let mut scan_bytes = to_bytes(&vec![
		Box::new(String::from("first")),
		Box::new(String::from("bad")),
	]);
	let bad_pos = scan_bytes
		.windows(3)
		.position(|w| w == b"bad")
		.expect("second element bytes present");
	scan_bytes[bad_pos] = 0xFF;
	assert_eq!(
		from_bytes::<Vec<Box<String>>>(&scan_bytes),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		deserialize_vec_element::<Box<String>>(&scan_bytes, 0),
		Ok(Box::new(String::from("first")))
	);
}

#[test]
fn depth_boundaries_structural_skips_and_restoration_on_failure() {
	// Exact depth boundary for recursive tree: leaf=depth 0, each Branch adds 1 via Box.
	let tree = Tree::Branch(
		Box::new(Tree::Branch(
			Box::new(Tree::Leaf(1)),
			Box::new(Tree::Leaf(2)),
		)),
		Box::new(Tree::Leaf(3)),
	);
	let tree_bytes = tree.to_bytes();
	// Outer Tree (0) -> Box (1) -> Branch -> Box (2) -> Leaf.
	let ok_depth = DecodeOptions::DEFAULT.with_max_recursion_depth(2);
	let low_depth = DecodeOptions::DEFAULT.with_max_recursion_depth(1);
	assert_eq!(
		Tree::from_bytes_with(&tree_bytes, ok_depth),
		Ok(tree.clone())
	);
	assert_eq!(
		Tree::from_bytes_par_with(&tree_bytes, ok_depth),
		Ok(tree.clone())
	);
	assert_eq!(
		Tree::serialized_len_at_with(&tree_bytes, 0, ok_depth),
		Ok(tree_bytes.len())
	);
	assert_eq!(
		Tree::from_bytes_with(&tree_bytes, low_depth),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Tree::from_bytes_par_with(&tree_bytes, low_depth),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Tree::serialized_len_at_with(&tree_bytes, 0, low_depth),
		Err(BinError::MaxDepthExceeded)
	);

	// Empty inner vectors do not recurse into an inner column, while non-empty ones do.
	let empty_nested = vec![Vec::<u8>::new()].to_bytes();
	let nonempty_nested = vec![vec![42u8]].to_bytes();
	let depth_1 = DecodeOptions::DEFAULT.with_max_recursion_depth(1);
	let depth_2 = DecodeOptions::DEFAULT.with_max_recursion_depth(2);
	assert_eq!(
		Vec::<Vec<u8>>::from_bytes_with(&empty_nested, depth_1),
		Ok(vec![vec![]])
	);
	assert_eq!(
		Vec::<Vec<u8>>::from_bytes_with(&nonempty_nested, depth_1),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Vec::<Vec<u8>>::from_bytes_par_with(&nonempty_nested, depth_1),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Vec::<Vec<u8>>::serialized_len_at_with(&nonempty_nested, 0, depth_1),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		Vec::<Vec<u8>>::from_bytes_with(&nonempty_nested, depth_2),
		Ok(vec![vec![42u8]])
	);
	assert_eq!(
		Vec::<Vec<u8>>::from_bytes_par_with(&nonempty_nested, depth_2),
		Ok(vec![vec![42u8]])
	);

	// Structural O(1) skip vs recursive decode for zero-width indirections.
	assert_eq!(<[Box<()>; 1]>::WIRE_WIDTH, WireWidth::Zero);
	let arr_zero = [Box::new(())].to_bytes();
	let depth_0 = DecodeOptions::DEFAULT.with_max_recursion_depth(0);
	assert_eq!(
		<[Box<()>; 1]>::from_bytes_with(&arr_zero, depth_0),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		<[Box<()>; 1]>::from_bytes_par_with(&arr_zero, depth_0),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(
		<[Box<()>; 1]>::serialized_len_at_with(&arr_zero, 0, depth_0),
		Ok(0)
	);

	// Depth guard must restore remaining_depth when nested decode or skip fails.
	let mut bad_utf8_vec = vec![String::from("ab")].to_bytes();
	*bad_utf8_vec.last_mut().unwrap() = 0xFF;
	let mut reader = BinReader::with_options(&bad_utf8_vec, depth_2);
	assert_eq!(reader.remaining_depth(), 2);
	assert_eq!(
		Vec::<String>::deserialize(&mut reader),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(reader.remaining_depth(), 2);

	let trunc_nested = &nonempty_nested[..nonempty_nested.len() - 1];
	let mut reader = BinReader::with_options(trunc_nested, depth_2);
	assert!(Vec::<Vec<u8>>::deserialize(&mut reader).is_err());
	assert_eq!(reader.remaining_depth(), 2);

	let mut reader = BinReader::with_options(&tree_bytes, low_depth);
	assert_eq!(Tree::skip(&mut reader), Err(BinError::MaxDepthExceeded));
	assert_eq!(reader.remaining_depth(), 1);

	let mut reader = BinReader::with_options(&nonempty_nested, depth_1);
	assert_eq!(
		Vec::<Vec<u8>>::skip(&mut reader),
		Err(BinError::MaxDepthExceeded)
	);
	assert_eq!(reader.remaining_depth(), 1);
}

#[test]
fn exact_memory_budget_boundaries_across_modes() {
	// Empty payloads consume 0 memory and succeed even with a 0-byte budget.
	let zero_mem = DecodeOptions::DEFAULT.with_max_memory_bytes(0);
	assert_eq!(
		Vec::<u32>::from_bytes_with(&Vec::<u32>::new().to_bytes(), zero_mem),
		Ok(Vec::new())
	);
	assert_eq!(
		Vec::<u32>::from_bytes_par_with(&Vec::<u32>::new().to_bytes(), zero_mem),
		Ok(Vec::new())
	);
	assert_eq!(
		String::from_bytes_with(&String::new().to_bytes(), zero_mem),
		Ok(String::new())
	);

	// Exact byte boundary for Vec<u64> (4 * 8 = 32 bytes).
	let nums = vec![10u64, 20, 30, 40];
	let num_bytes = nums.to_bytes();
	let exact = DecodeOptions::DEFAULT.with_max_memory_bytes(32);
	let under = DecodeOptions::DEFAULT.with_max_memory_bytes(31);
	assert_eq!(
		Vec::<u64>::from_bytes_with(&num_bytes, exact),
		Ok(nums.clone())
	);
	assert_eq!(
		Vec::<u64>::from_bytes_par_with(&num_bytes, exact),
		Ok(nums.clone())
	);
	assert_eq!(
		Vec::<u64>::from_bytes_with(&num_bytes, under),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		Vec::<u64>::from_bytes_par_with(&num_bytes, under),
		Err(BinError::MemoryLimitExceeded)
	);

	// Exact byte boundary for column projection on a derived struct.
	let rows = vec![
		ParRecord {
			name: String::from("a"),
			score: 1,
			cached: None,
			payload: None,
			active: true,
			vals: vec![],
		},
		ParRecord {
			name: String::from("b"),
			score: 2,
			cached: None,
			payload: None,
			active: false,
			vals: vec![],
		},
	];
	let row_bytes = rows.to_bytes();
	// Vec<u32> of len 2 = 8 bytes.
	assert_eq!(
		ParRecord::deserialize_column_score_with(
			&row_bytes,
			DecodeOptions::DEFAULT.with_max_memory_bytes(8),
		),
		Ok(vec![1, 2])
	);
	assert_eq!(
		ParRecord::deserialize_column_score_with(
			&row_bytes,
			DecodeOptions::DEFAULT.with_max_memory_bytes(7),
		),
		Err(BinError::MemoryLimitExceeded)
	);
}
