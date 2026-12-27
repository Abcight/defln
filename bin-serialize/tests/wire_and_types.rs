//! Wire-format golden bytes, standard-library type implementations, arrays,
//! columnar layouts, partial deserialization, and reader/region API tests.

#![deny(warnings)]
#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
use std::fmt::Debug;
use std::hash::{BuildHasher, Hasher};
use std::marker::PhantomData;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::num::{
	NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize,
	NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128, NonZeroUsize,
};
use std::ops::RangeFull;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bin_serialize::{
	BinError, BinReader, BinResult, BinSerialize, BinaryArrayAlgorithm,
	BinarySequenceAlgorithm, DecodeOptions, FixedSequenceAlgorithm, FixedWidth,
	ScanningSequenceAlgorithm, StandardArrayAlgorithm, WireWidth,
	deserialize_vec_element, from_bytes, from_bytes_par, from_bytes_prefix, to_bytes,
};

fn assert_roundtrip<T>(value: &T) -> Vec<u8>
where
	T: BinSerialize<DeserTarget = T> + PartialEq + Debug,
{
	let bytes = value.to_bytes();
	assert_eq!(to_bytes(value), bytes);
	assert_eq!(value.serialized_len(), bytes.len());
	assert_eq!(T::wire_len(&bytes), Ok(bytes.len()));

	let mut padded = vec![0xAA, 0xBB, 0xCC];
	padded.extend_from_slice(&bytes);
	padded.extend_from_slice(&[0xDD, 0xEE]);
	assert_eq!(T::wire_len(&padded[3..]), Ok(bytes.len()));

	assert_eq!(T::from_bytes(&bytes).as_ref(), Ok(value));
	assert_eq!(T::from_bytes_par(&bytes).as_ref(), Ok(value));

	let (prefix_val, used) = T::from_bytes_prefix(&padded[3..]).unwrap();
	assert_eq!(&prefix_val, value);
	assert_eq!(used, bytes.len());

	bytes
}

fn assert_fixed_roundtrip<T>(value: T, width: usize)
where
	T: FixedWidth<DeserTarget = T> + PartialEq + Debug,
{
	assert_eq!(T::WIRE_WIDTH, WireWidth::fixed(width));
	let bytes = assert_roundtrip(&value);
	let mut region = vec![0; width];
	value.encode_region(&mut region).unwrap();
	assert_eq!(region, bytes);
	assert_eq!(T::decode_region(&region), Ok(value));
}

fn assert_partial_deser<T>(values: Vec<T>) -> Vec<u8>
where
	T: BinSerialize<DeserTarget = T> + PartialEq + Debug,
{
	let bytes = assert_roundtrip(&values);
	for (index, expected) in values.iter().enumerate() {
		assert_eq!(
			deserialize_vec_element::<T>(&bytes, index).as_ref(),
			Ok(expected)
		);
	}
	let len = values.len();
	assert_eq!(
		deserialize_vec_element::<T>(&bytes, len),
		Err(BinError::IndexOutOfBounds { index: len, len })
	);
	bytes
}

fn assert_invalid_tag<T: BinSerialize>(bytes: &[u8], type_name: &'static str)
where
	T::DeserTarget: Debug,
{
	let expected = BinError::InvalidEnumTag {
		type_name,
		tag: bytes[0].into(),
	};
	assert_eq!(T::from_bytes(bytes).unwrap_err(), expected);
	assert_eq!(T::wire_len(&bytes[..1]), Err(expected));
}

#[derive(Debug, Default, Clone)]
struct DeterministicHasher(u64);

impl Hasher for DeterministicHasher {
	fn finish(&self) -> u64 {
		self.0
	}

	fn write(&mut self, bytes: &[u8]) {
		for &b in bytes {
			self.0 = self.0.wrapping_mul(0x100000001b3) ^ u64::from(b);
		}
	}
}

#[derive(Debug, Default, Clone)]
struct DeterministicBuildHasher;

impl BuildHasher for DeterministicBuildHasher {
	type Hasher = DeterministicHasher;

	fn build_hasher(&self) -> Self::Hasher {
		DeterministicHasher(0xcbf29ce484222325)
	}
}

struct NotSerializable;

#[test]
fn primitives_nonzero_unit_and_phantom_roundtrip_and_rejections() {
	assert_eq!(<() as BinSerialize>::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(
		<PhantomData<NotSerializable> as BinSerialize>::WIRE_WIDTH,
		WireWidth::Zero
	);
	assert_eq!(
		<PhantomData<[u8]> as BinSerialize>::WIRE_WIDTH,
		WireWidth::Zero
	);
	assert_eq!(
		<PhantomData<str> as BinSerialize>::WIRE_WIDTH,
		WireWidth::Zero
	);

	assert_fixed_roundtrip((), 0);
	assert_eq!(
		().encode_region(&mut [0u8; 1]),
		Err(BinError::InvalidRegionLength {
			expected: 0,
			actual: 1,
		})
	);
	assert_eq!(
		<()>::decode_region(&[0u8; 1]),
		Err(BinError::InvalidRegionLength {
			expected: 0,
			actual: 1,
		})
	);
	let unit_bytes = assert_partial_deser(vec![(), (), ()]);
	assert_eq!(unit_bytes, [3]);
	assert_eq!(
		from_bytes::<PhantomData<NotSerializable>>(&to_bytes(
			&PhantomData::<NotSerializable>
		)),
		Ok(PhantomData)
	);
	assert_eq!(
		from_bytes::<PhantomData<[u8]>>(&[]),
		Ok(PhantomData::<[u8]>)
	);

	// Primitives, usize/isize, char, float special bit patterns, invalid bool/char.
	assert_roundtrip(&0usize);
	assert_roundtrip(&123_456usize);
	assert_roundtrip(&-987_654isize);
	assert_roundtrip(&u128::MAX);
	assert_roundtrip(&i128::MIN);
	assert_roundtrip(&'🦀');

	for f in [
		0.0f64,
		-0.0f64,
		f64::INFINITY,
		f64::NEG_INFINITY,
		f64::MIN,
		f64::MAX,
	] {
		let decoded = from_bytes::<f64>(&f.to_bytes()).unwrap();
		assert_eq!(decoded.to_bits(), f.to_bits());
	}
	assert!(from_bytes::<f64>(&f64::NAN.to_bytes()).unwrap().is_nan());
	let bits = [0x8000_0000u32, 0x7fc0_0001, 0x0123_4567];
	let f32_wire = bits.map(f32::from_bits).to_vec().to_bytes();
	assert!(
		from_bytes::<Vec<f32>>(&f32_wire)
			.unwrap()
			.into_iter()
			.map(f32::to_bits)
			.eq(bits)
	);

	assert_eq!(from_bytes::<bool>(&[2]), Err(BinError::InvalidBool(2)));
	let surrogate = 0xD800u32.to_bytes();
	assert_eq!(
		from_bytes::<char>(&surrogate),
		Err(BinError::InvalidChar(0xD800))
	);
	assert_eq!(
		char::decode_region(&surrogate),
		Err(BinError::InvalidChar(0xD800))
	);

	// All 12 NonZero integer types + zero rejection.
	macro_rules! check_nz {
		($ty:ty, $val:expr, $width:expr) => {{
			assert_fixed_roundtrip(<$ty>::new($val).unwrap(), $width);
			let zeros = vec![0u8; $width];
			assert!(matches!(
				from_bytes::<$ty>(&zeros),
				Err(BinError::InvalidValue { type_name, .. })
					if type_name == std::any::type_name::<$ty>()
			));
			assert!(matches!(
				<$ty>::decode_region(&zeros),
				Err(BinError::InvalidValue { type_name, .. })
					if type_name == std::any::type_name::<$ty>()
			));
		}};
	}
	check_nz!(NonZeroU8, 7, 1);
	check_nz!(NonZeroU16, 1_024, 2);
	check_nz!(NonZeroU32, 0xdead_beef, 4);
	check_nz!(NonZeroU64, 0x0123_4567_89ab_cdef, 8);
	check_nz!(NonZeroU128, u128::MAX, 16);
	check_nz!(NonZeroUsize, 99, 8);
	check_nz!(NonZeroI8, -7, 1);
	check_nz!(NonZeroI16, -1_024, 2);
	check_nz!(NonZeroI32, -123_456, 4);
	check_nz!(NonZeroI64, i64::MIN, 8);
	check_nz!(NonZeroI128, i128::MIN, 16);
	check_nz!(NonZeroIsize, -42, 8);

	assert_partial_deser(vec![
		NonZeroU32::new(1).unwrap(),
		NonZeroU32::new(2).unwrap(),
		NonZeroU32::new(3).unwrap(),
	]);
}

#[test]
fn duration_networking_ranges_and_tuples() {
	// Duration exact wire bytes & invalid nanos rejection.
	let dur = Duration::new(0x0102_0304_0506_0708, 0x1122_3344);
	let dur_expected = [
		0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x44, 0x33, 0x22, 0x11,
	];
	assert_eq!(to_bytes(&dur), dur_expected);
	for d in [
		Duration::ZERO,
		Duration::new(0, 999_999_999),
		Duration::new(u64::MAX, 123_456_789),
	] {
		assert_fixed_roundtrip(d, 12);
	}
	for bad_nanos in [1_000_000_000u32, u32::MAX] {
		let mut raw = Vec::new();
		42u64.serialize(&mut raw);
		bad_nanos.serialize(&mut raw);
		assert!(matches!(
			from_bytes::<Duration>(&raw),
			Err(BinError::InvalidValue { type_name, .. })
				if type_name == std::any::type_name::<Duration>()
		));
		assert!(matches!(
			Duration::decode_region(&raw),
			Err(BinError::InvalidValue { type_name, .. })
				if type_name == std::any::type_name::<Duration>()
		));
	}
	assert_eq!(
		from_bytes::<Duration>(&dur_expected[..5]),
		Err(BinError::UnexpectedEof {
			needed: 12,
			remaining: 5,
		})
	);
	assert_eq!(
		Duration::decode_region(&dur_expected[..5]),
		Err(BinError::InvalidRegionLength {
			expected: 12,
			actual: 5,
		})
	);
	assert_eq!(
		dur.encode_region(&mut [0u8; 5]),
		Err(BinError::InvalidRegionLength {
			expected: 12,
			actual: 5,
		})
	);

	// IP & SocketAddr exact wire bytes, invalid tags, and truncated/region errors.
	let v4 = Ipv4Addr::new(10, 20, 30, 40);
	let s4 = SocketAddrV4::new(v4, 0x1f90);
	let s4_expected = [10, 20, 30, 40, 0x90, 0x1f];
	assert_eq!(to_bytes(&s4), s4_expected);
	assert_eq!(to_bytes(&IpAddr::V4(v4)), [0, 10, 20, 30, 40]);
	assert_eq!(
		to_bytes(&SocketAddr::V4(s4)),
		[0, 10, 20, 30, 40, 0x90, 0x1f]
	);

	let v6_octets = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
	let v6 = Ipv6Addr::from(v6_octets);
	let s6 = SocketAddrV6::new(v6, 0x01bb, 0x0102_0304, 0x0506_0708);
	let mut s6_expected = v6_octets.to_vec();
	s6_expected.extend_from_slice(&[
		0xbb, 0x01, 0x04, 0x03, 0x02, 0x01, 0x08, 0x07, 0x06, 0x05,
	]);
	assert_eq!(to_bytes(&s6), s6_expected);

	assert_fixed_roundtrip(v4, 4);
	assert_fixed_roundtrip(v6, 16);
	assert_fixed_roundtrip(s4, 6);
	assert_fixed_roundtrip(s6, 26);
	assert_roundtrip(&IpAddr::V4(v4));
	assert_roundtrip(&IpAddr::V6(v6));
	assert_roundtrip(&SocketAddr::V4(s4));
	assert_roundtrip(&SocketAddr::V6(s6));
	assert_invalid_tag::<IpAddr>(&[9, 0, 0, 0, 0], std::any::type_name::<IpAddr>());
	assert_invalid_tag::<SocketAddr>(
		&[3, 0, 0, 0, 0, 0, 0],
		std::any::type_name::<SocketAddr>(),
	);
	assert_eq!(
		SocketAddrV4::decode_region(&s4_expected[..4]),
		Err(BinError::InvalidRegionLength {
			expected: 6,
			actual: 4,
		})
	);
	assert_eq!(
		SocketAddrV6::decode_region(&s6_expected[..20]),
		Err(BinError::InvalidRegionLength {
			expected: 26,
			actual: 20,
		})
	);

	// Zero depth & zero memory budgets still allow fixed leaf types.
	let zero_limits = DecodeOptions::DEFAULT
		.with_max_recursion_depth(0)
		.with_max_memory_bytes(0);
	assert_eq!(
		Duration::from_bytes_with(&dur_expected, zero_limits),
		Ok(dur)
	);
	assert_eq!(
		SocketAddrV4::from_bytes_with(&s4_expected, zero_limits),
		Ok(s4)
	);
	assert_eq!(
		SocketAddrV6::from_bytes_with(&s6_expected, zero_limits),
		Ok(s6)
	);

	// Fixed struct combining all fixed std types.
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct FixedNetworkRecord {
		marker: PhantomData<NotSerializable>,
		unit: (),
		id: NonZeroU32,
		latency: Duration,
		v4: Ipv4Addr,
		v6: Ipv6Addr,
		sock_v4: SocketAddrV4,
		sock_v6: SocketAddrV6,
		range_full: RangeFull,
	}
	let record = FixedNetworkRecord {
		marker: PhantomData,
		unit: (),
		id: NonZeroU32::new(77).unwrap(),
		latency: Duration::from_millis(125),
		v4,
		v6,
		sock_v4: s4,
		sock_v6: s6,
		range_full: RangeFull,
	};
	assert_eq!(FixedNetworkRecord::WIRE_WIDTH, WireWidth::fixed(68));
	let rec_bytes = assert_roundtrip(&record);
	assert_eq!(FixedNetworkRecord::deserialize_sock_v6(&rec_bytes), Ok(s6));
	assert_eq!(
		FixedNetworkRecord::wire_len(&rec_bytes[..67]),
		Err(BinError::UnexpectedEof {
			needed: 68,
			remaining: 67,
		})
	);

	// Ranges (fixed and variable) & tuples up to arity 12.
	assert_fixed_roundtrip(RangeFull, 0);
	assert_fixed_roundtrip(10u32..42u32, 8);
	assert_fixed_roundtrip(-5i64..=100i64, 16);
	assert_fixed_roundtrip(42u16.., 2);
	assert_fixed_roundtrip(..1024u16, 2);
	assert_fixed_roundtrip(..=255u8, 1);
	assert_roundtrip(&(String::from("start")..));
	assert_roundtrip(&(String::from("a")..=String::from("z")));
	assert_eq!(<Box<u32>>::WIRE_WIDTH, WireWidth::Variable);

	// Columnar range sequences (fixed & variable bounds) + partial deserialization.
	assert_eq!(
		assert_partial_deser(vec![1u16..10, 2..20]),
		[2, 1, 0, 2, 0, 10, 0, 20, 0]
	);
	assert_partial_deser(vec![1u32..=5, 6..=10, 11..=15]);
	assert_partial_deser(vec![
		String::from("a")..String::from("z"),
		String::from("k")..String::from("m"),
	]);
	assert_partial_deser(vec![10u16.., 20.., 30..]);
	assert_partial_deser(vec![..10u16, ..20, ..30]);
	assert_partial_deser(vec![..=10u8, ..=20, ..=30]);
	assert_partial_deser(vec![String::from("p").., String::from("q")..]);

	assert_fixed_roundtrip((42u32,), 4);
	assert_fixed_roundtrip((1u8, 2u16, 3u32, 4u64, 5i8, 6i16, 7i32, 8i64, 9u8), 31);
	assert_roundtrip(&(
		1u8,
		2u16,
		3u32,
		4u64,
		5i8,
		6i16,
		7i32,
		8i64,
		String::from("nine"),
		true,
		'🦀',
		Duration::from_secs(12),
	));
}

#[test]
fn option_result_smart_pointers_and_cow_wire_equivalence() {
	let ok_val: Result<String, u32> = Ok(String::from("success"));
	let err_val: Result<String, u32> = Err(404);
	assert_eq!(assert_roundtrip(&ok_val)[0], 0);
	assert_eq!(assert_roundtrip(&err_val)[0], 1);
	assert_invalid_tag::<Result<u32, u32>>(
		&[2, 0, 0, 0, 0],
		std::any::type_name::<Result<u32, u32>>(),
	);
	assert_invalid_tag::<Option<u32>>(
		&[2, 0, 0, 0, 0],
		std::any::type_name::<Option<u32>>(),
	);
	assert_eq!(
		from_bytes::<Result<u32, u32>>(&[0u8, 1, 2]),
		Err(BinError::UnexpectedEof {
			needed: 4,
			remaining: 2,
		})
	);

	// Recursive Box/Arc & Rc wire equivalence.
	#[derive(Debug, PartialEq, BinSerialize)]
	struct BoxNode {
		value: u32,
		next: Option<Box<BoxNode>>,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	struct ArcNode {
		value: String,
		next: Option<Arc<ArcNode>>,
	}
	assert_roundtrip(&BoxNode {
		value: 1,
		next: Some(Box::new(BoxNode {
			value: 2,
			next: None,
		})),
	});
	assert_roundtrip(&ArcNode {
		value: String::from("root"),
		next: Some(Arc::new(ArcNode {
			value: String::from("child"),
			next: None,
		})),
	});
	let rc_val = Rc::new(String::from("shared"));
	assert_eq!(assert_roundtrip(&rc_val), "shared".to_bytes());

	// Box/Arc/Rc<str>, <[u8]>, <[String]> match str/[T] wire format.
	let s = String::from("hello world");
	let str_bytes = s.to_bytes();
	assert_eq!(assert_roundtrip(&s.clone().into_boxed_str()), str_bytes);
	assert_eq!(assert_roundtrip(&Arc::<str>::from(s.as_str())), str_bytes);
	assert_eq!(assert_roundtrip(&Rc::<str>::from(s.as_str())), str_bytes);

	let raw_bytes = vec![1u8, 2, 3, 4, 5];
	let u8_bytes = raw_bytes.to_bytes();
	assert_eq!(
		assert_roundtrip(&raw_bytes.clone().into_boxed_slice()),
		u8_bytes
	);
	assert_eq!(
		assert_roundtrip(&Arc::<[u8]>::from(raw_bytes.as_slice())),
		u8_bytes
	);
	assert_eq!(
		assert_roundtrip(&Rc::<[u8]>::from(raw_bytes.as_slice())),
		u8_bytes
	);

	let strings = vec![String::from("alpha"), String::from("beta")];
	let strings_bytes = strings.to_bytes();
	assert_eq!(
		assert_roundtrip(&strings.clone().into_boxed_slice()),
		strings_bytes
	);
	assert_eq!(
		assert_roundtrip(&Arc::<[String]>::from(strings.as_slice())),
		strings_bytes
	);
	assert_eq!(
		assert_roundtrip(&Rc::<[String]>::from(strings.as_slice())),
		strings_bytes
	);

	// Non-'static Cow<'_, str>, Cow<'_, [u8]>, Cow<'_, [String]> decode to Owned.
	let cow_str: Cow<'_, str> = Cow::Borrowed(s.as_str());
	assert_eq!(cow_str.to_bytes(), str_bytes);
	assert_eq!(cow_str.serialized_len(), str_bytes.len());
	let decoded_str = from_bytes::<Cow<'_, str>>(&str_bytes).unwrap();
	assert!(matches!(decoded_str, Cow::Owned(_)));
	assert_eq!(decoded_str.as_ref(), s.as_str());

	let cow_u8: Cow<'_, [u8]> = Cow::Borrowed(raw_bytes.as_slice());
	assert_eq!(cow_u8.to_bytes(), u8_bytes);
	assert_eq!(
		from_bytes::<Cow<'_, [u8]>>(&u8_bytes).unwrap().as_ref(),
		raw_bytes.as_slice()
	);

	let cow_strings: Cow<'_, [String]> = Cow::Borrowed(strings.as_slice());
	assert_eq!(cow_strings.to_bytes(), strings_bytes);
	assert_eq!(
		from_bytes::<Cow<'_, [String]>>(&strings_bytes)
			.unwrap()
			.as_ref(),
		strings.as_slice()
	);
}

#[test]
fn ordered_sequences_share_the_vec_layout() {
	fn check<T: BinSerialize<DeserTarget = T> + Clone + Debug + PartialEq>(
		v: Vec<T>,
	) {
		let bytes = assert_roundtrip(&v);
		let list = v.iter().cloned().collect::<LinkedList<_>>();
		let mut deque = VecDeque::with_capacity(v.len());
		deque.extend(v[1..].iter().cloned());
		deque.push_front(v[0].clone());
		assert!(!deque.as_slices().1.is_empty());
		assert_eq!(assert_roundtrip(&deque), bytes);
		assert_eq!(assert_roundtrip(&list), bytes);
		let nested = vec![vec![], v.clone(), v];
		let bytes = assert_roundtrip(&nested);
		assert_eq!(
			assert_partial_deser(vec![VecDeque::new(), deque.clone(), deque]),
			bytes
		);
		assert_eq!(
			assert_partial_deser(vec![LinkedList::new(), list.clone(), list]),
			bytes
		);
	}
	check(vec![true, false, true]);
	check((0..65).map(|i| i % 3 == 0).collect());
	check(vec![1u8, 2, 3]);
	check(vec![1u32, 2, 3]);
	check(vec![(1u8, 2u8), (3, 4)]);
	check(vec![String::from("a"), String::from("bc")]);
	check(vec![None, Some(1u16), Some(2)]);

	let flags = LinkedList::from([
		VecDeque::from([true, false]),
		VecDeque::new(),
		VecDeque::from([true, true]),
	]);
	assert_eq!(assert_roundtrip(&flags), [3, 2, 0, 2, 0b1101]);

	// A wide row length expands the table ahead of an existing payload.
	let rows = vec![
		LinkedList::from([Box::new(9u8)]),
		(0..64).map(Box::new).collect(),
		LinkedList::new(),
		LinkedList::from([Box::new(8)]),
	];
	let mut expected = vec![4, 1, 0x40, 0x40, 0, 1, 9];
	expected.extend(0..64);
	expected.push(8);
	assert_eq!(assert_partial_deser(rows), expected);

	let mixed = vec![
		VecDeque::from([LinkedList::from([Box::new(1u8)]), LinkedList::new()]),
		VecDeque::new(),
		VecDeque::from([LinkedList::from([Box::new(2), Box::new(3)])]),
	];
	let plain = vec![vec![vec![1u8], vec![]], vec![], vec![vec![2, 3]]];
	assert_eq!(assert_partial_deser(mixed), assert_roundtrip(&plain));
}

#[test]
fn std_collections_and_custom_hashers_wire_bytes() {
	let expected_seq = [2u8, 0x01, 0x02, 0x03, 0x04];
	let vd = VecDeque::from([0x0201u16, 0x0403]);
	let ll = LinkedList::from([0x0201u16, 0x0403]);
	let bs = BTreeSet::from([0x0201u16, 0x0403]);
	assert_eq!(assert_roundtrip(&vd), expected_seq);
	assert_eq!(assert_roundtrip(&ll), expected_seq);
	assert_eq!(assert_roundtrip(&bs), expected_seq);
	assert_roundtrip(&VecDeque::<u32>::new());
	assert_roundtrip(&LinkedList::<String>::new());
	assert_roundtrip(&HashSet::<u32>::new());
	assert_roundtrip(&BTreeSet::<String>::new());
	assert_roundtrip(&HashMap::<u32, String>::new());
	assert_roundtrip(&BTreeMap::<String, Vec<u8>>::new());

	let bm_fixed = BTreeMap::from([(0x0201u16, 0x0au8), (0x0403u16, 0x0bu8)]);
	assert_eq!(
		assert_roundtrip(&bm_fixed),
		[2u8, 0x01, 0x02, 0x0a, 0x03, 0x04, 0x0b]
	);
	let bm_var =
		BTreeMap::from([(String::from("a"), 7u16), (String::from("bc"), 9u16)]);
	assert_eq!(
		assert_roundtrip(&bm_var),
		[2u8, 1, b'a', 7, 0, 2, b'b', b'c', 9, 0]
	);

	// Custom hasher HashMap/HashSet are wire-compatible with RandomState.
	let mut map: HashMap<String, u32, DeterministicBuildHasher> =
		HashMap::with_hasher(DeterministicBuildHasher);
	map.insert(String::from("a"), 1);
	map.insert(String::from("b"), 2);
	let map_bytes = assert_roundtrip(&map);
	let std_map = from_bytes::<HashMap<String, u32>>(&map_bytes).unwrap();
	assert_eq!(std_map.get("a"), Some(&1));
	assert_eq!(std_map.get("b"), Some(&2));

	let mut set: HashSet<u32, DeterministicBuildHasher> =
		HashSet::with_hasher(DeterministicBuildHasher);
	set.insert(10);
	set.insert(20);
	let set_bytes = assert_roundtrip(&set);
	assert_eq!(from_bytes::<HashSet<u32>>(&set_bytes).unwrap().len(), 2);
}

#[test]
fn strings_utf8_boundaries_and_columnar_string_collections() {
	// Scalar String UTF-8 lengths (including simd-utf8 32-byte threshold) & invalid
	// sequences.
	for len in [0usize, 1, 3, 4, 8, 15, 16, 17, 31, 32, 33, 40] {
		let s: String = (0..len).map(|i| (b'a' + (i % 26) as u8) as char).collect();
		assert_roundtrip(&s);
	}
	for sample in [
		"\0",
		"abc\0def\0",
		"éééééééé",
		"🦀🦀🦀🦀a",
		"Zażółć gęślą jaźń",
	] {
		assert_roundtrip(&String::from(sample));
	}
	let invalid_tails: &[&[u8]] = &[
		&[0x80],
		&[0xFF],
		&[0xC3, 0x28],
		&[0xC0, 0x80],
		&[0xED, 0xA0, 0x80],
		&[0xC3],
		&[0xE2, 0x82],
		&[0xF0, 0x9F, 0x98],
	];
	for prefix_len in [0usize, 15, 31, 32] {
		for tail in invalid_tails {
			let mut raw = Vec::with_capacity(1 + prefix_len + tail.len());
			raw.push((prefix_len + tail.len()) as u8);
			raw.resize(1 + prefix_len, b'x');
			raw.extend_from_slice(tail);
			assert_eq!(from_bytes::<String>(&raw), Err(BinError::InvalidUtf8));
		}
	}

	// Columnar Vec<String> & [String; N] wire bytes, multibyte lengths, and
	// codepoint splits.
	let pair = [String::from("a"), String::from("bc")];
	assert_eq!(assert_roundtrip(&pair), [1, 2, b'a', b'b', b'c']);

	let s_short = String::from("hi");
	let s_medium = "m".repeat(120);
	let s_large = "x".repeat(17_000);
	let s_utf8 = "🦀🚀".repeat(40);
	assert_partial_deser(vec![
		s_short.clone(),
		s_medium.clone(),
		s_large.clone(),
		s_utf8,
	]);
	assert_roundtrip(&[s_short, s_medium, s_large]);

	// Cover every 1-byte length (0..=63) and mixed multi-byte length tables.
	let mut all_short: Vec<String> = (0..=63)
		.map(|len| {
			(0..len)
				.map(|i| (b'a' + ((len + i) % 26) as u8) as char)
				.collect()
		})
		.collect();
	assert_roundtrip(&all_short);
	all_short.push("Z".repeat(64));
	all_short.push("Y".repeat(129));
	all_short.push("Zażółć gęślą jaźń — こんにちは世界".repeat(4));
	assert_roundtrip(&all_short);

	// Mid-codepoint split rejected across full decode and element partial deserialization.
	let split_utf8 = [2u8, 1, 3, 0xF0, 0x9F, 0xA6, 0x80];
	assert_eq!(
		from_bytes::<Vec<String>>(&split_utf8),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		deserialize_vec_element::<String>(&split_utf8, 0),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		deserialize_vec_element::<String>(&split_utf8, 1),
		Err(BinError::InvalidUtf8)
	);
}

#[test]
fn standard_arrays_use_their_own_layout() {
	type A = StandardArrayAlgorithm;
	let mut bytes = Vec::new();
	A::serialize(&[true, false], &mut bytes);
	assert_eq!(bytes, [1, 0]);
	assert_eq!([true, false].to_bytes(), [1]);

	for decode in [
		<A as BinaryArrayAlgorithm<bool, 2>>::deserialize,
		<A as BinaryArrayAlgorithm<bool, 2>>::deserialize_par,
	] {
		let mut reader = BinReader::new(&bytes);
		assert_eq!(decode(&mut reader), Ok([true, false]));
		assert!(reader.is_empty());
	}
}

#[test]
fn collection_len_uses_the_element_sequence_layout() {
	fn check<T: BinSerialize>(values: Vec<T>) {
		let bytes = values.to_bytes();
		let mut reader = BinReader::new(&bytes);
		assert_eq!(
			reader.read_collection_len::<T>().unwrap().len(),
			values.len()
		);
		assert_eq!(reader.rest(), &bytes[1..]);
	}

	check(vec![true, false]);
	check(vec![None::<u32>; 9]);
	check(vec![(true, false); 9]);
	check(vec![(); 3]);
	check(Vec::<String>::new());
	assert!(
		BinReader::new(&[9, 0])
			.read_collection_len::<bool>()
			.is_err()
	);
	assert!(
		BinReader::new(&[2, 0, 0])
			.read_collection_len::<u16>()
			.is_err()
	);
	let opts = DecodeOptions::DEFAULT.with_max_zero_width_elements(1);
	assert_eq!(
		BinReader::with_options(&[2], opts).read_collection_len::<()>(),
		Err(BinError::ZeroWidthLimitExceeded)
	);
}

#[test]
fn arrays_primitive_vectors_and_region_contracts() {
	// Byte vector wire format: count followed by raw bytes.
	let bytes_vec = vec![3u8, 7, 11];
	assert_eq!(assert_partial_deser(bytes_vec), [3, 3, 7, 11]);

	// All numeric primitive Vecs with 1-byte misalignment prefix.
	let payload = (
		0xABu8,
		vec![1u16, 2, u16::MAX],
		vec![10u32, 20, u32::MAX],
		vec![100u64, 200, u64::MAX],
		vec![1000u128, u128::MAX],
		vec![-1i8, 0, i8::MAX],
		vec![-2i16, 0, i16::MAX],
		vec![-3i32, 0, i32::MAX],
		vec![-4i64, 0, i64::MAX],
		vec![-5i128, 0, i128::MAX],
		vec![-1.5f32, 0.0, 42.25],
		vec![-2.5f64, 0.0, 99.125],
	);
	assert_roundtrip(&payload);
	assert_roundtrip(&Vec::<u64>::new());
	assert_eq!(
		from_bytes::<Vec<u32>>(&[2, 1, 2, 3]),
		Err(BinError::UnexpectedEof {
			needed: 8,
			remaining: 3,
		})
	);

	// Zero-length arrays, fixed/variable array vectors, and wire_len/skip.
	assert_eq!(<[u32; 0]>::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(<[bool; 0]>::WIRE_WIDTH, WireWidth::Zero);
	assert_eq!(<[String; 0]>::WIRE_WIDTH, WireWidth::Zero);
	assert!(assert_roundtrip(&([] as [u32; 0])).is_empty());
	assert!(assert_roundtrip(&([] as [bool; 0])).is_empty());
	assert!(assert_roundtrip(&([] as [String; 0])).is_empty());
	assert!(assert_roundtrip(&([] as [Option<u32>; 0])).is_empty());

	assert_partial_deser(vec![[1.0f32, 2.0, 3.0], [-4.5, 0.0, 9.25]]);
	assert_partial_deser(vec![
		[String::from("short"), "a".repeat(80)],
		[String::new(), String::from("日本語テスト")],
	]);
	assert_eq!(<[u16; 3]>::wire_len(&[0u8; 6]), Ok(6));
	assert_eq!(
		<[u16; 3]>::wire_len(&[0u8; 5]),
		Err(BinError::UnexpectedEof {
			needed: 6,
			remaining: 5,
		})
	);
	assert_eq!(<[(); 4]>::wire_len(&[]), Ok(0));
	assert_eq!(<[Option<u8>; 2]>::wire_len(&[0, 1, 99]), Ok(3));
	assert_eq!(
		<[Option<u8>; 2]>::wire_len(&[0, 1]),
		Err(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})
	);

	// Default FixedWidth & BinaryArrayAlgorithm region methods and retry fallback.
	struct CustomArrayAlg;
	impl<const N: usize> BinaryArrayAlgorithm<u16, N> for CustomArrayAlg {
		const WIRE_WIDTH: WireWidth = WireWidth::fixed(N * 2);
		fn serialize(values: &[u16; N], buffer: &mut Vec<u8>) {
			for v in values {
				v.serialize(buffer);
			}
		}
		fn serialized_len(_: &[u16; N]) -> usize {
			N * 2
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
	let mut abuf = [0u8; 6];
	CustomArrayAlg::encode_region(&arr, &mut abuf).unwrap();
	assert_eq!(CustomArrayAlg::decode_region(&abuf), Ok(arr));
	let err6_4 = BinError::InvalidRegionLength {
		expected: 6,
		actual: 4,
	};
	assert_eq!(
		CustomArrayAlg::encode_region(&arr, &mut [0u8; 4]),
		Err(err6_4.clone())
	);
	assert_eq!(
		<CustomArrayAlg as BinaryArrayAlgorithm<u16, 3>>::decode_region(&[0u8; 4]),
		Err(err6_4)
	);

	// Minimal default FixedWidth + failing encode_region fallback retry.
	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
	impl FixedWidth for MinimalFixed {}
	assert_fixed_roundtrip(MinimalFixed(0x1234_5678), 4);
	assert_eq!(
		MinimalFixed::decode_region(&[0u8; 5]),
		Err(BinError::InvalidRegionLength {
			expected: 4,
			actual: 5,
		})
	);

	#[derive(Clone, Copy, Debug, PartialEq, Eq)]
	struct FallbackRegionScalar(u16);
	impl BinSerialize for FallbackRegionScalar {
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
	impl FixedWidth for FallbackRegionScalar {
		fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
			destination[0] = 0xff;
			Err(BinError::InvalidValue {
				type_name: "FallbackRegionScalar",
				detail: "direct encoding unavailable",
			})
		}
	}
	let v = FallbackRegionScalar(0x1234);
	assert_eq!(vec![v].to_bytes(), [1, 0x34, 0x12]);
	let opts = vec![None, Some(v), Some(FallbackRegionScalar(7))];
	assert_eq!(
		from_bytes::<Vec<Option<FallbackRegionScalar>>>(&opts.to_bytes()),
		Ok(opts)
	);
}

#[test]
fn bit_packed_wire_format_and_padding_rejection() {
	fn pack_expected(bits: &[bool]) -> Vec<u8> {
		let mut out = vec![0u8; bits.len().div_ceil(8)];
		for (i, &b) in bits.iter().enumerate() {
			if b {
				out[i / 8] |= 1 << (i % 8);
			}
		}
		out
	}

	// Exhaustive 8-bit patterns for [bool; 8] and Vec<Option<()>>.
	for byte in 0u8..=255 {
		let expected: [bool; 8] = std::array::from_fn(|bit| (byte & (1 << bit)) != 0);
		assert_eq!(to_bytes(&expected), [byte]);
		assert_fixed_roundtrip(expected, 1);

		let mut opt_units: Vec<Option<()>> =
			expected.into_iter().map(|b| b.then_some(())).collect();
		opt_units.extend([Some(()), None, Some(())]);
		let wire = to_bytes(&opt_units);
		assert_eq!(wire, [11, byte, 0b101]);
		assert_eq!(from_bytes::<Vec<Option<()>>>(&wire), Ok(opt_units));
	}

	// [bool; N] wire_len & roundtrip across byte boundaries.
	let arr17: [bool; 17] = std::array::from_fn(|i| (i * 5 + 1) % 3 == 0);
	assert_fixed_roundtrip(arr17, 3);
	assert_eq!(<[bool; 0]>::wire_len(&[]), Ok(0));
	assert_eq!(<[bool; 1]>::wire_len(&[1]), Ok(1));
	assert_eq!(<[bool; 8]>::wire_len(&[0xff]), Ok(1));
	assert_eq!(<[bool; 9]>::wire_len(&[0xff, 1]), Ok(2));
	assert_eq!(
		<[bool; 9]>::wire_len(&[0xff]),
		Err(BinError::UnexpectedEof {
			needed: 2,
			remaining: 1,
		})
	);

	// Exact wire bytes across tile/word boundaries for Vec<bool>, Vec<Option<u8>>,
	// Vec<Vec<bool>>.
	for count in [0usize, 1, 7, 8, 9, 63, 64, 65, 72, 73, 128, 131] {
		let bits: Vec<bool> = (0..count).map(|i| (i * 5 + 1) % 3 == 0).collect();
		let expected_bm = pack_expected(&bits);
		let prefix_len = if count <= 63 { 1 } else { 2 };

		let bool_bytes = assert_roundtrip(&bits);
		assert_eq!(&bool_bytes[prefix_len..], expected_bm.as_slice());

		let opts: Vec<Option<u8>> = bits
			.iter()
			.enumerate()
			.map(|(i, &p)| p.then_some(i as u8))
			.collect();
		let opt_bytes = assert_roundtrip(&opts);
		let bm_end = prefix_len + expected_bm.len();
		assert_eq!(&opt_bytes[prefix_len..bm_end], expected_bm.as_slice());
		let payload: Vec<u8> = opts.iter().filter_map(|&o| o).collect();
		assert_eq!(&opt_bytes[bm_end..], payload.as_slice());
	}

	let nested_bools: Vec<Vec<bool>> = vec![
		vec![true, false, true],
		(0..72).map(|i| i % 2 == 0).collect(),
		vec![],
		(0..15).map(|i| i % 3 == 1).collect(),
	];
	let flat: Vec<bool> = nested_bools.iter().flatten().copied().collect();
	let nested_bytes = assert_roundtrip(&nested_bools);
	assert_eq!(&nested_bytes[..6], &[4, 3, 0x40, 0x48, 0, 15]);
	assert_eq!(&nested_bytes[6..], pack_expected(&flat).as_slice());

	// Full decoding rejects non-zero padding across all bit-packed types.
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
	let dirty_arr = [0b1010_1010u8, 0b1111_1111u8];
	assert_dirty::<[bool; 10]>(&dirty_arr);
	assert!(matches!(
		<[bool; 10] as FixedWidth>::decode_region(&dirty_arr),
		Err(BinError::InvalidValue { .. })
	));
	assert_dirty::<Vec<bool>>(&[3, 0b0000_1101]);
	assert_dirty::<Vec<Option<u8>>>(&[3, 0b0000_1001, 42]);
	assert_dirty::<Vec<Result<u8, u8>>>(&[3, 0b0000_1001, 1, 2, 3]);
	// Skips read tag bitmaps for framing but skip boolean payloads wholesale.
	assert_eq!(<[bool; 10]>::wire_len(&dirty_arr), Ok(2));
	assert_eq!(Vec::<bool>::wire_len(&[3, 0b0000_1101]), Ok(2));
	assert!(matches!(
		Vec::<Result<u8, u8>>::wire_len(&[3, 0b0000_1001, 1, 2, 3]),
		Err(BinError::InvalidValue { .. })
	));
	assert_dirty::<Vec<Vec<Option<u8>>>>(&[
		3,
		3,
		5,
		2,
		0b1001_1101,
		0b1111_1110,
		1,
		2,
		3,
		4,
		5,
		6,
	]);
	assert!(matches!(
		Vec::<Option<u8>>::wire_len(&[3, 0b0000_1001, 42]),
		Err(BinError::InvalidValue { .. })
	));
}

#[test]
fn columnar_nested_layouts_and_partial_deserialization() {
	// Nested Vec<Vec<Option<u16>>> shares one bitmap across empty and multibyte
	// lengths.
	let mut middle = vec![None; 64];
	middle[0] = Some(3u16);
	middle[63] = Some(4);
	let nested_opts = vec![
		vec![Some(1), None, Some(2)],
		vec![],
		middle,
		vec![None, Some(5)],
	];
	let expected_wire = [
		4, 3, 0, 0x40, 0x40, 2, 0x0d, 0, 0, 0, 0, 0, 0, 0, 0x14, 1, 0, 2, 0, 3, 0, 4,
		0, 5, 0,
	];
	assert_eq!(assert_partial_deser(nested_opts), expected_wire);

	// Nested Vec<Vec<Result<Option<bool>, u8>>> partial deserialization tracks each payload
	// bitmap.
	type ResRow = Vec<Result<Option<bool>, u8>>;
	let mut idx = 0u8;
	let res_rows: Vec<ResRow> = [0, 3, 64, 1, 0, 65, 7]
		.into_iter()
		.map(|len| {
			(0..len)
				.map(|_| {
					idx += 1;
					match idx % 4 {
						0 => Err(idx),
						1 => Ok(None),
						_ => Ok(Some(idx.is_multiple_of(2))),
					}
				})
				.collect()
		})
		.collect();
	assert_partial_deser(res_rows);

	// Nested Vec<Vec<String>> partial deserialization with large inner row and mid-codepoint
	// rejection.
	let nested_strings: Vec<Vec<String>> = vec![
		(0..400)
			.map(|i| format!("{}", (b'a' + (i % 26) as u8) as char))
			.collect(),
		Vec::new(),
		(0..50).map(|i| format!("row2-{i}-🦀")).collect(),
		vec![String::from("tail")],
	];
	assert_partial_deser(nested_strings);
	let bad_nested_utf8 = [1u8, 2, 1, 3, 0xF0, 0x9F, 0xA6, 0x80];
	assert_eq!(
		deserialize_vec_element::<Vec<String>>(&bad_nested_utf8, 0),
		Err(BinError::InvalidUtf8)
	);

	// All-empty Vec<Vec<T>> writes canonical zeroes.
	for (count, prefix) in [(0, &[0][..]), (1, &[1]), (64, &[0x40, 0x40])] {
		let rows = vec![Vec::<(u32, String)>::new(); count];
		let mut expected = prefix.to_vec();
		expected.resize(expected.len() + count, 0);
		assert_eq!(to_bytes(&rows), expected);
	}

	// Scanning partial deserialization stops after the requested element; nested scanning
	// consumes suffix.
	let mut scan_bytes = vec![Box::new(42u32), Box::new(77), Box::new(99)].to_bytes();
	scan_bytes.truncate(1 + 2 * 4);
	assert_eq!(
		deserialize_vec_element::<Box<u32>>(&scan_bytes, 1),
		Ok(Box::new(77))
	);
	assert!(matches!(
		deserialize_vec_element::<Box<u32>>(&scan_bytes, 2),
		Err(BinError::UnexpectedEof { .. })
	));
	assert_eq!(
		deserialize_vec_element::<Box<u32>>(&scan_bytes, 3),
		Err(BinError::IndexOutOfBounds { index: 3, len: 3 })
	);

	let tuple_scan = vec![(Box::new(11u32), 42u8), (Box::new(22), 77)];
	assert_partial_deser(tuple_scan);

	// Explicit ScanningSequenceAlgorithm partial deserialization on Option<u32>.
	type ScanOpt = ScanningSequenceAlgorithm;
	let opt_vec = vec![None, Some(42u32), Some(99)];
	let mut explicit_scan = Vec::new();
	<ScanOpt as BinarySequenceAlgorithm<Option<u32>>>::serialize(
		&opt_vec,
		&mut explicit_scan,
	);
	assert_eq!(
		<ScanOpt as BinarySequenceAlgorithm<Option<u32>>>::deserialize_element(
			&explicit_scan,
			2,
		),
		Ok(Some(99))
	);
	assert_partial_deser(opt_vec);

	// Columnar structs, tuples, and enums across tile boundaries (0, 1, 63, 64, 65,
	// 129).
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum UnitOne {
		Only,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum UnitFour {
		A,
		B,
		C,
		D,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct ColumnarRow {
		id: u64,
		flag: bool,
		opt_bool: Option<bool>,
		vec_bool: Vec<bool>,
		opt_opt: Option<Option<u16>>,
		opt_strings: Option<Vec<String>>,
		unit1: UnitOne,
		unit4: UnitFour,
		text: String,
		nums: Vec<u16>,
		opt_bytes: Option<Vec<u8>>,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum BitEnum {
		Unit,
		Bits(bool, Option<bool>, Option<Option<u8>>),
		Vecs(Vec<bool>, Vec<Option<String>>),
	}

	let mut reused = Vec::new();
	for len in [0usize, 1, 7, 8, 9, 63, 64, 65, 129] {
		let rows: Vec<ColumnarRow> = (0..len)
			.map(|i| ColumnarRow {
				id: i as u64 * 17 + 3,
				flag: i % 3 == 0,
				opt_bool: (i % 3 != 0).then_some(i % 2 == 1),
				vec_bool: (0..(i % 11)).map(|k| (i + k) % 3 == 0).collect(),
				opt_opt: (i % 4 != 0).then(|| (i % 4 > 1).then_some(i as u16)),
				opt_strings: match i % 4 {
					0 => None,
					1 => Some(Vec::new()),
					_ => Some(vec![format!("s{i}"), String::new()]),
				},
				unit1: UnitOne::Only,
				unit4: match i % 4 {
					0 => UnitFour::A,
					1 => UnitFour::B,
					2 => UnitFour::C,
					_ => UnitFour::D,
				},
				text: if i == 65 {
					"x".repeat(100)
				} else {
					format!("t-{i}")
				},
				nums: if i == 64 {
					(0..70u16).collect()
				} else {
					(0..(i % 5) as u16).collect()
				},
				opt_bytes: (i % 5 == 0).then(|| vec![i as u8; i % 9]),
			})
			.collect();
		let bytes = assert_roundtrip(&rows);
		rows.serialize_into(&mut reused);
		assert_eq!(reused, bytes);

		// Option<ColumnarRow> exercises serialize_column_items on borrowed refs.
		let opt_rows: Vec<Option<ColumnarRow>> = rows
			.iter()
			.enumerate()
			.map(|(i, r)| (i % 2 == 0).then(|| r.clone()))
			.collect();
		assert_roundtrip(&opt_rows);

		let tuples: Vec<_> = rows
			.into_iter()
			.map(|r| (r.id, r.flag, r.text, r.opt_strings, r.nums))
			.collect();
		assert_roundtrip(&tuples);

		let enums: Vec<BitEnum> = (0..len)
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
		assert_roundtrip(&enums);
	}
}

#[test]
fn reader_helpers_and_error_propagation_across_containers() {
	// BinReader::read / read_par / skip / rest / remaining / is_empty &
	// from_bytes_prefix.
	let mut stream = Vec::new();
	12345u64.serialize(&mut stream);
	String::from("middle").serialize(&mut stream);
	Duration::from_millis(500).serialize(&mut stream);

	let (a, used_a) = from_bytes_prefix::<u64>(&stream).unwrap();
	let (b, used_b) = String::from_bytes_prefix(&stream[used_a..]).unwrap();
	let (c, used_c) =
		from_bytes_prefix::<Duration>(&stream[used_a + used_b..]).unwrap();
	assert_eq!(
		(a, b.as_str(), c),
		(12345, "middle", Duration::from_millis(500))
	);
	assert_eq!(used_a + used_b + used_c, stream.len());

	let mut reader = BinReader::new(&stream);
	assert_eq!(reader.rest(), stream.as_slice());
	assert_eq!(reader.remaining(), stream.len());
	assert!(!reader.is_empty());
	reader.skip(used_a).unwrap();
	assert_eq!(reader.read::<String>(), Ok(String::from("middle")));
	assert_eq!(
		reader.read_par::<Duration>(),
		Ok(Duration::from_millis(500))
	);
	assert!(reader.is_empty());
	assert_eq!(
		reader.skip(1),
		Err(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})
	);

	// Zero-width type whose deserialize always fails propagates through every
	// container.
	#[derive(Clone, Debug, PartialEq, Eq)]
	struct RejectDecode;
	impl FixedWidth for RejectDecode {}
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
	enum Event {
		Data(u8, RejectDecode),
	}
	fn assert_rejected<T: BinSerialize<DeserTarget = T>>(value: T) {
		assert!(matches!(
			from_bytes::<T>(&to_bytes(&value)),
			Err(BinError::InvalidValue {
				type_name: "RejectDecode",
				..
			})
		));
	}
	assert_rejected(Record {
		id: 7,
		bad: RejectDecode,
	});
	assert_rejected((7u8, RejectDecode));
	assert_rejected(BTreeMap::from([(1u8, RejectDecode)]));
	assert_rejected(VecDeque::from([Record {
		id: 7,
		bad: RejectDecode,
	}]));
	assert_rejected([Record {
		id: 7,
		bad: RejectDecode,
	}]);
	assert_rejected(Some(RejectDecode));
	assert_rejected(Err::<u8, _>(RejectDecode));
	assert_rejected(vec![RejectDecode]);
	assert_rejected(vec![None, Some(RejectDecode)]);
	assert_rejected(vec![Ok::<_, u8>(RejectDecode)]);
	assert_rejected(vec![(Some(RejectDecode), Box::new(1u8))]);
	assert_rejected(Event::Data(7, RejectDecode));
}
