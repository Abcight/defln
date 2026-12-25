#![forbid(unsafe_code)]

use bin_serialize::{
	BinError, BinReader, BinReflect, BinReflectError, BinResult, BinSerialize,
	BinarySequenceAlgorithm, FixedSequenceAlgorithm, FixedWidth,
	ScanningSequenceAlgorithm, WireWidth, deserialize_vec_element, from_bytes,
	from_bytes_par, from_bytes_prefix, to_bytes,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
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

fn assert_roundtrip_with_len<T>(value: &T) -> Vec<u8>
where
	T: BinSerialize<DeserTarget = T> + PartialEq + std::fmt::Debug,
{
	let bytes = value.to_bytes();
	assert_eq!(to_bytes(value), bytes);
	assert_eq!(value.serialized_len(), bytes.len());
	assert_eq!(T::wire_len(&bytes), Ok(bytes.len()));

	// Check wire_len and from_bytes_prefix with prefix and suffix padding.
	let mut padded = vec![0xAA, 0xBB, 0xCC];
	padded.extend_from_slice(&bytes);
	padded.extend_from_slice(&[0xDD, 0xEE]);
	assert_eq!(T::wire_len(&padded[3..]), Ok(bytes.len()));

	let decoded = T::from_bytes(&bytes).expect("roundtrip deserialize failed");
	assert_eq!(&decoded, value);

	let (prefix_decoded, used) =
		T::from_bytes_prefix(&padded[3..]).expect("from_bytes_prefix failed");
	assert_eq!(&prefix_decoded, value);
	assert_eq!(used, bytes.len());

	bytes
}

fn assert_fixed_roundtrip<T>(value: T, width: usize)
where
	T: FixedWidth<DeserTarget = T> + PartialEq + std::fmt::Debug,
{
	assert_eq!(T::WIRE_WIDTH, WireWidth::fixed(width));
	let bytes = assert_roundtrip_with_len(&value);
	let mut region = vec![0; width];
	value.encode_region(&mut region).unwrap();
	assert_eq!(region, bytes);
	assert_eq!(T::decode_region(&region), Ok(value));
}

fn assert_invalid_tag<T: BinSerialize>(bytes: &[u8], type_name: &'static str)
where
	T::DeserTarget: std::fmt::Debug,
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

#[test]
fn unit_and_phantom_data_coverage() {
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

	let bytes = assert_roundtrip_with_len(&());
	assert!(bytes.is_empty());

	let mut region = [];
	().encode_region(&mut region).unwrap();
	assert_eq!(<()>::decode_region(&region), Ok(()));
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

	let units = vec![(), (), ()];
	let unit_bytes = assert_roundtrip_with_len(&units);
	assert_eq!(unit_bytes, vec![3]);
	assert_eq!(deserialize_vec_element::<()>(&unit_bytes, 2), Ok(()));
	assert_eq!(
		deserialize_vec_element::<()>(&unit_bytes, 3),
		Err(BinError::IndexOutOfBounds { index: 3, len: 3 })
	);

	let marker = PhantomData::<NotSerializable>;
	let marker_bytes = marker.to_bytes();
	assert!(marker_bytes.is_empty());
	assert_eq!(marker.serialized_len(), 0);
	assert_eq!(PhantomData::<NotSerializable>::wire_len(&[]), Ok(0));
	assert_eq!(
		from_bytes::<PhantomData<NotSerializable>>(&marker_bytes),
		Ok(PhantomData)
	);
	assert_eq!(
		from_bytes::<PhantomData<[u8]>>(&[]),
		Ok(PhantomData::<[u8]>)
	);
}

#[test]
fn result_roundtrip_and_errors() {
	let ok_val: Result<String, u32> = Ok(String::from("success"));
	let err_val: Result<String, u32> = Err(404);

	let ok_bytes = assert_roundtrip_with_len(&ok_val);
	assert_eq!(ok_bytes[0], 0);
	let err_bytes = assert_roundtrip_with_len(&err_val);
	assert_eq!(err_bytes[0], 1);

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
}

#[test]
fn nonzero_integers_roundtrip_and_zero_rejection() {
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

	let seq = vec![
		NonZeroU32::new(1).unwrap(),
		NonZeroU32::new(2).unwrap(),
		NonZeroU32::new(3).unwrap(),
	];
	let seq_bytes = assert_roundtrip_with_len(&seq);
	assert_eq!(
		deserialize_vec_element::<NonZeroU32>(&seq_bytes, 1),
		Ok(NonZeroU32::new(2).unwrap())
	);
}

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

#[test]
fn smart_pointers_slices_str_and_wire_equivalence() {
	// Single-value smart pointers (including recursive types).
	let b_node = BoxNode {
		value: 1,
		next: Some(Box::new(BoxNode {
			value: 2,
			next: None,
		})),
	};
	assert_roundtrip_with_len(&b_node);

	let a_node = ArcNode {
		value: String::from("root"),
		next: Some(Arc::new(ArcNode {
			value: String::from("child"),
			next: None,
		})),
	};
	assert_roundtrip_with_len(&a_node);

	let rc_val = Rc::new(String::from("shared"));
	assert_roundtrip_with_len(&rc_val);
	assert_eq!(rc_val.to_bytes(), "shared".to_bytes());

	// Smart pointer str variants match `String`/`str` wire format exactly.
	let s = String::from("hello world");
	let box_str: Box<str> = s.clone().into_boxed_str();
	let arc_str: Arc<str> = Arc::from(s.as_str());
	let rc_str: Rc<str> = Rc::from(s.as_str());
	let expected_str_bytes = s.to_bytes();

	assert_eq!(assert_roundtrip_with_len(&box_str), expected_str_bytes);
	assert_eq!(assert_roundtrip_with_len(&arc_str), expected_str_bytes);
	assert_eq!(assert_roundtrip_with_len(&rc_str), expected_str_bytes);

	// Smart pointer slice variants match `Vec<T>`/`[T]` wire format (including
	// ByteSequenceAlgorithm for [u8] and StringCollectionAlgorithm for [String]).
	let raw_bytes: Vec<u8> = vec![1, 2, 3, 4, 5];
	let box_u8: Box<[u8]> = raw_bytes.clone().into_boxed_slice();
	let arc_u8: Arc<[u8]> = Arc::from(raw_bytes.as_slice());
	let rc_u8: Rc<[u8]> = Rc::from(raw_bytes.as_slice());
	let expected_u8_bytes = raw_bytes.to_bytes();
	assert_eq!(assert_roundtrip_with_len(&box_u8), expected_u8_bytes);
	assert_eq!(assert_roundtrip_with_len(&arc_u8), expected_u8_bytes);
	assert_eq!(assert_roundtrip_with_len(&rc_u8), expected_u8_bytes);

	let strings = vec![String::from("alpha"), String::from("beta")];
	let box_strings: Box<[String]> = strings.clone().into_boxed_slice();
	let arc_strings: Arc<[String]> = Arc::from(strings.as_slice());
	let rc_strings: Rc<[String]> = Rc::from(strings.as_slice());
	let expected_strings_bytes = strings.to_bytes();
	assert_eq!(
		assert_roundtrip_with_len(&box_strings),
		expected_strings_bytes
	);
	assert_eq!(
		assert_roundtrip_with_len(&arc_strings),
		expected_strings_bytes
	);
	assert_eq!(
		assert_roundtrip_with_len(&rc_strings),
		expected_strings_bytes
	);
}

#[test]
fn cow_borrowed_local_lifetimes_and_wire_equivalence() {
	// Non-'static borrowed str
	let local_string = String::from("ephemeral-str");
	let cow_str: Cow<'_, str> = Cow::Borrowed(local_string.as_str());
	let bytes = cow_str.to_bytes();
	assert_eq!(local_string.to_bytes(), bytes);
	assert_eq!(cow_str.serialized_len(), bytes.len());
	assert_eq!(Cow::<str>::wire_len(&bytes), Ok(bytes.len()));
	let decoded: Cow<'static, str> = from_bytes::<Cow<'_, str>>(&bytes).unwrap();
	assert_eq!(decoded, Cow::Owned::<str>(local_string.clone()));

	// Non-'static borrowed &[u8]
	let local_bytes = vec![10u8, 20, 30, 40];
	let cow_u8: Cow<'_, [u8]> = Cow::Borrowed(local_bytes.as_slice());
	let encoded_u8 = cow_u8.to_bytes();
	assert_eq!(local_bytes.to_bytes(), encoded_u8);
	assert_eq!(cow_u8.serialized_len(), encoded_u8.len());
	assert_eq!(Cow::<[u8]>::wire_len(&encoded_u8), Ok(encoded_u8.len()));
	let decoded_u8: Cow<'static, [u8]> =
		from_bytes::<Cow<'_, [u8]>>(&encoded_u8).unwrap();
	assert_eq!(decoded_u8.as_ref(), local_bytes.as_slice());

	// Non-'static borrowed &[String] (uses StringCollectionAlgorithm)
	let local_strings = vec![String::from("one"), String::from("two")];
	let cow_strings: Cow<'_, [String]> = Cow::Borrowed(local_strings.as_slice());
	let encoded_strings = cow_strings.to_bytes();
	assert_eq!(local_strings.to_bytes(), encoded_strings);
	let decoded_strings: Cow<'static, [String]> =
		from_bytes::<Cow<'_, [String]>>(&encoded_strings).unwrap();
	assert_eq!(decoded_strings.as_ref(), local_strings.as_slice());
}

#[test]
fn custom_hasher_hashmap_and_hashset() {
	let mut map: HashMap<String, u32, DeterministicBuildHasher> =
		HashMap::with_hasher(DeterministicBuildHasher);
	map.insert(String::from("a"), 1);
	map.insert(String::from("b"), 2);
	let bytes = assert_roundtrip_with_len(&map);

	// Wire-compatible with default RandomState HashMap.
	let std_map = from_bytes::<HashMap<String, u32>>(&bytes).unwrap();
	assert_eq!(std_map.get("a"), Some(&1));
	assert_eq!(std_map.get("b"), Some(&2));

	let mut set: HashSet<u32, DeterministicBuildHasher> =
		HashSet::with_hasher(DeterministicBuildHasher);
	set.insert(10);
	set.insert(20);
	set.insert(30);
	let set_bytes = assert_roundtrip_with_len(&set);
	let std_set = from_bytes::<HashSet<u32>>(&set_bytes).unwrap();
	assert_eq!(std_set.len(), 3);
	assert!(std_set.contains(&20));
}

#[test]
fn range_types_roundtrip() {
	assert_fixed_roundtrip(RangeFull, 0);
	assert_fixed_roundtrip(10u32..42u32, 8);
	assert_fixed_roundtrip(-5i64..=100i64, 16);
	assert_fixed_roundtrip(42u16.., 2);
	assert_fixed_roundtrip(..1024u16, 2);
	assert_fixed_roundtrip(..=255u8, 1);
	assert_roundtrip_with_len(&(String::from("start")..));
	assert_roundtrip_with_len(&(String::from("a")..=String::from("z")));
	assert_eq!(<Box<u32>>::WIRE_WIDTH, WireWidth::Variable);
	assert_eq!(
		<std::ops::Range<bool>>::from_bytes(&[2]),
		Err(BinError::UnexpectedEof {
			needed: 2,
			remaining: 1
		})
	);
}

#[test]
fn duration_and_networking_types() {
	for d in [
		Duration::ZERO,
		Duration::new(0, 999_999_999),
		Duration::new(u64::MAX, 123_456_789),
	] {
		assert_fixed_roundtrip(d, 12);
	}

	// Reject nanos >= 1_000_000_000 in both deserialize and decode_region.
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

	let v4 = Ipv4Addr::new(192, 168, 1, 42);
	let v6 = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
	let sock_v4 = SocketAddrV4::new(v4, 8080);
	let sock_v6 = SocketAddrV6::new(v6, 443, 0x12345, 7);

	assert_fixed_roundtrip(v4, 4);
	assert_fixed_roundtrip(v6, 16);
	assert_fixed_roundtrip(sock_v4, 6);
	assert_fixed_roundtrip(sock_v6, 26);
	assert_roundtrip_with_len(&IpAddr::V4(v4));
	assert_roundtrip_with_len(&IpAddr::V6(v6));
	assert_roundtrip_with_len(&SocketAddr::V4(sock_v4));
	assert_roundtrip_with_len(&SocketAddr::V6(sock_v6));

	assert_invalid_tag::<IpAddr>(&[9, 0, 0, 0, 0], std::any::type_name::<IpAddr>());
	assert_invalid_tag::<SocketAddr>(
		&[3, 0, 0, 0, 0, 0, 0],
		std::any::type_name::<SocketAddr>(),
	);

	// Fixed struct combining all new fixed-width std types.
	assert_eq!(
		FixedNetworkRecord::WIRE_WIDTH,
		WireWidth::fixed(4 + 12 + 4 + 16 + 6 + 26)
	);
	let record = FixedNetworkRecord {
		marker: PhantomData,
		unit: (),
		id: NonZeroU32::new(77).unwrap(),
		latency: Duration::from_millis(125),
		v4,
		v6,
		sock_v4,
		sock_v6,
		range_full: RangeFull,
	};
	let rec_bytes = assert_roundtrip_with_len(&record);
	assert_eq!(rec_bytes.len(), 68);
	assert_eq!(
		FixedNetworkRecord::deserialize_sock_v6(&rec_bytes),
		Ok(sock_v6)
	);
	assert_eq!(
		FixedNetworkRecord::wire_len(&rec_bytes[..67]),
		Err(BinError::UnexpectedEof {
			needed: 68,
			remaining: 67,
		})
	);
}

#[test]
fn extended_tuples_up_to_12_elements() {
	assert_fixed_roundtrip((42u32,), 4);
	assert_fixed_roundtrip((1u8, 2u16, 3u32, 4u64, 5i8, 6i16, 7i32, 8i64, 9u8), 31);
	assert_eq!(
		<(bool, u64)>::from_bytes_par(&[2]),
		Err(BinError::UnexpectedEof {
			needed: 9,
			remaining: 1,
		})
	);
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct FixedTupleRange {
		pair: (u32, bool),
		span: std::ops::Range<u16>,
	}
	assert_fixed_roundtrip(
		FixedTupleRange {
			pair: (7, true),
			span: 1..9,
		},
		9,
	);
	assert_roundtrip_with_len(&(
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

#[derive(Debug, PartialEq)]
struct ManualFrame {
	magic: u16,
	tag: String,
	payload: Vec<u8>,
}

impl BinSerialize for ManualFrame {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = bin_serialize::StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.magic.serialize(buffer);
		self.tag.serialize(buffer);
		self.payload.serialize(buffer);
	}

	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		u16::skip(reader)?;
		String::skip(reader)?;
		Vec::<u8>::skip(reader)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self {
			magic: reader.read()?,
			tag: reader.read()?,
			payload: reader.read()?,
		})
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self {
			magic: reader.read_par()?,
			tag: reader.read_par()?,
			payload: reader.read_par()?,
		})
	}
}

#[test]
fn ux_helpers_to_bytes_prefix_and_reader_read() {
	let frame = ManualFrame {
		magic: 0xBEEF,
		tag: String::from("hello"),
		payload: vec![1, 2, 3, 4],
	};

	let mut reusable = vec![0xFF; 32];
	frame.serialize_into(&mut reusable);
	assert_eq!(frame.to_bytes(), reusable);
	assert_eq!(from_bytes::<ManualFrame>(&reusable), Ok(frame));

	// Stream multiple concatenated values and decode via from_bytes_prefix.
	let mut stream = Vec::new();
	let a = 12345u64;
	let b = String::from("middle");
	let c = Duration::from_millis(500);
	a.serialize(&mut stream);
	b.serialize(&mut stream);
	c.serialize(&mut stream);

	let (da, used_a) = from_bytes_prefix::<u64>(&stream).unwrap();
	assert_eq!(da, a);
	let (db, used_b) = String::from_bytes_prefix(&stream[used_a..]).unwrap();
	assert_eq!(db, b);
	let (dc, used_c) =
		from_bytes_prefix::<Duration>(&stream[used_a + used_b..]).unwrap();
	assert_eq!(dc, c);
	assert_eq!(used_a + used_b + used_c, stream.len());

	// BinReader helper methods.
	let mut reader = BinReader::new(&stream);
	assert_eq!(reader.rest(), stream.as_slice());
	assert_eq!(reader.remaining(), stream.len());
	assert!(!reader.is_empty());
	reader.skip(used_a).unwrap();
	assert_eq!(reader.rest(), &stream[used_a..]);
	let read_b: String = reader.read().unwrap();
	assert_eq!(read_b, b);
	let read_c: Duration = reader.read_par().unwrap();
	assert_eq!(read_c, c);
	assert!(reader.is_empty());
	assert_eq!(reader.remaining(), 0);
	assert_eq!(
		reader.skip(1),
		Err(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})
	);
}

#[test]
fn std_containers_primitives_and_edge_cases() {
	// Primitives not heavily exercised elsewhere.
	assert_roundtrip_with_len(&0usize);
	assert_roundtrip_with_len(&123_456usize);
	assert_roundtrip_with_len(&-987_654isize);
	assert_roundtrip_with_len(&u128::MAX);
	assert_roundtrip_with_len(&i128::MIN);
	assert_roundtrip_with_len(&'🦀');

	// Float special values (NaN checked via to_bits).
	for f in [
		0.0f64,
		-0.0f64,
		f64::INFINITY,
		f64::NEG_INFINITY,
		f64::MIN,
		f64::MAX,
	] {
		let bytes = f.to_bytes();
		let decoded = from_bytes::<f64>(&bytes).unwrap();
		assert_eq!(decoded.to_bits(), f.to_bits());
	}
	let nan_bytes = f64::NAN.to_bytes();
	assert!(from_bytes::<f64>(&nan_bytes).unwrap().is_nan());

	// Invalid Unicode scalar surrogate.
	let surrogate = 0xD800u32.to_bytes();
	assert_eq!(
		from_bytes::<char>(&surrogate),
		Err(BinError::InvalidChar(0xD800))
	);
	assert_eq!(
		char::decode_region(&surrogate),
		Err(BinError::InvalidChar(0xD800))
	);

	// VecDeque, LinkedList, HashSet, BTreeSet, HashMap, BTreeMap (empty + populated).
	assert_roundtrip_with_len(&VecDeque::<u32>::new());
	assert_roundtrip_with_len(&VecDeque::from([1u32, 2, 3, 4]));

	assert_roundtrip_with_len(&LinkedList::<String>::new());
	assert_roundtrip_with_len(&LinkedList::from([
		String::from("a"),
		String::from("bb"),
	]));

	assert_roundtrip_with_len(&HashSet::<u32>::new());
	assert_roundtrip_with_len(&HashSet::from([1u32, 5, 9]));

	assert_roundtrip_with_len(&BTreeSet::<String>::new());
	assert_roundtrip_with_len(&BTreeSet::from([
		String::from("x"),
		String::from("y"),
	]));

	assert_roundtrip_with_len(&HashMap::<u32, String>::new());
	assert_roundtrip_with_len(&HashMap::from([
		(1u32, String::from("one")),
		(2u32, String::from("two")),
	]));

	assert_roundtrip_with_len(&BTreeMap::<String, Vec<u8>>::new());
	assert_roundtrip_with_len(&BTreeMap::from([
		(String::from("k1"), vec![1u8, 2]),
		(String::from("k2"), vec![3u8, 4, 5]),
	]));

	// Truncated container errors.
	let map_bytes = BTreeMap::from([(1u32, 2u32)]).to_bytes();
	assert!(
		from_bytes::<BTreeMap<u32, u32>>(&map_bytes[..map_bytes.len() - 1]).is_err()
	);
}

fn assert_projections<T>(values: Vec<T>) -> Vec<u8>
where
	T: BinSerialize<DeserTarget = T> + PartialEq + std::fmt::Debug,
{
	let bytes = assert_roundtrip_with_len(&values);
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

#[test]
fn string_collection_multibyte_lengths_and_element_access() {
	let s_short = String::from("hi");
	let s_medium = "m".repeat(120); // 2-byte QUIC length (>= 64)
	let s_large = "x".repeat(17_000); // 4-byte QUIC length (>= 16_384)
	let s_utf8 = "🦀🚀".repeat(40); // multi-byte UTF-8, 2-byte QUIC length

	assert_projections(vec![
		s_short.clone(),
		s_medium.clone(),
		s_large.clone(),
		s_utf8,
	]);

	// Fixed-size [String; 3] with 1-byte, 2-byte, and 4-byte QUIC lengths.
	let arr_strings = [s_short, s_medium, s_large];
	assert_roundtrip_with_len(&arr_strings);

	// Mid-codepoint split in Vec<String> rejected by deserialize_vec_element.
	// 2 strings, lengths 1 and 3, payload = "🦀" (4 bytes).
	let split_utf8 = [2u8, 1, 3, 0xF0, 0x9F, 0xA6, 0x80];
	assert_eq!(
		deserialize_vec_element::<String>(&split_utf8, 0),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		deserialize_vec_element::<String>(&split_utf8, 1),
		Err(BinError::InvalidUtf8)
	);

	assert_roundtrip_with_len(&Vec::<String>::new());
	// Cover every one-byte length, then force the same data through the mixed path.
	let all_short: Vec<String> = (0..=63)
		.map(|len| {
			(0..len)
				.map(|i| (b'a' + ((len + i) % 26) as u8) as char)
				.collect()
		})
		.collect();
	assert_roundtrip_with_len(&all_short);

	let mut mixed = all_short;
	mixed.push("Z".repeat(64));
	mixed.push("Y".repeat(129));
	mixed.push("Zażółć gęślą jaźń — こんにちは世界".repeat(4));
	assert_roundtrip_with_len(&mixed);
}

#[test]
fn element_projection_across_sequence_layouts() {
	assert_projections(vec![10u8, 20, 30, 40]);
	assert_projections(vec![100u32, 200, 300]);
	assert_projections(vec![vec![1u8, 2], Vec::new(), vec![3, 4, 5]]);
	assert_projections(vec![String::from("zero"), String::from("one")]);
	assert_projections(vec![
		Ok(10u32),
		Err(String::from("bad")),
		Ok(20),
		Err(String::from("worse")),
	]);

	// The last byte contains just one flag; non-zero trailing padding bits are rejected.
	let flags = vec![true, false, true, true, false, false, true, false, true];
	let mut packed = assert_projections(flags);
	assert_eq!(packed.len(), 3);
	assert_eq!(packed[2] >> 1, 0);
	packed[2] |= 0b1111_1110;
	assert!(matches!(
		Vec::<bool>::from_bytes(&packed),
		Err(BinError::InvalidValue { .. })
	));

	// The same options can be explicitly encoded as a scan or use the default bitmap.
	let s_vec = vec![None, Some(42u32), Some(99)];
	let mut scan_bytes = Vec::new();
	<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<Option<u32>>>::serialize(
		&s_vec,
		&mut scan_bytes,
	);
	assert_eq!(
		<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<Option<u32>>>::deserialize_element(
			&scan_bytes, 2
		),
		Ok(Some(99))
	);

	assert_projections(s_vec);
}

#[test]
fn zero_length_arrays_and_region_errors() {
	let empty_u32: [u32; 0] = [];
	assert_eq!(<[u32; 0] as BinSerialize>::WIRE_WIDTH, WireWidth::Zero);
	assert!(assert_roundtrip_with_len(&empty_u32).is_empty());

	let empty_bool: [bool; 0] = [];
	assert_eq!(<[bool; 0] as BinSerialize>::WIRE_WIDTH, WireWidth::Zero);
	assert!(assert_roundtrip_with_len(&empty_bool).is_empty());

	let empty_str: [String; 0] = [];
	assert!(assert_roundtrip_with_len(&empty_str).is_empty());

	let empty_opt: [Option<u32>; 0] = [];
	assert!(assert_roundtrip_with_len(&empty_opt).is_empty());

	// InvalidRegionLength on fixed arrays.
	let pair = [1u32, 2u32];
	let mut short = [0u8; 7];
	assert_eq!(
		pair.encode_region(&mut short),
		Err(BinError::InvalidRegionLength {
			expected: 8,
			actual: 7,
		})
	);
	assert_eq!(
		<[u32; 2]>::decode_region(&short),
		Err(BinError::InvalidRegionLength {
			expected: 8,
			actual: 7,
		})
	);
}

#[cfg(feature = "parallel")]
#[test]
fn spawn_deserialize_range_happy_path_and_try_take() {
	use bin_serialize::spawn_deserialize_range;
	let payload = vec![
		String::from("alpha"),
		String::from("beta"),
		String::from("gamma"),
	];
	let encoded = payload.to_bytes();
	let mut framed = vec![0xAA; 5];
	framed.extend_from_slice(&encoded);
	framed.extend_from_slice(&[0xBB; 3]);
	let arc_bytes: Arc<[u8]> = Arc::from(framed.into_boxed_slice());

	// Test wait()
	let promise = spawn_deserialize_range::<Vec<String>>(
		Arc::clone(&arc_bytes),
		5..5 + encoded.len(),
	);
	assert_eq!(promise.wait(), Ok(payload.clone()));

	// Test move-based try_take() consuming the promise when ready.
	let mut promise =
		spawn_deserialize_range::<Vec<String>>(arc_bytes, 5..5 + encoded.len());
	let result = loop {
		match promise.try_take() {
			Ok(res) => break res,
			Err(pending) => {
				promise = pending;
				std::thread::yield_now();
			}
		}
	};
	assert_eq!(result, Ok(payload));
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(par)]
struct InnerPar {
	a: Vec<String>,
	b: Result<u64, String>,
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(par)]
struct OuterPar {
	id: NonZeroU64,
	inner: InnerPar,
	tags: Vec<String>,
	addr: SocketAddr,
}

#[test]
fn par_nested_and_error_propagation() {
	let value = OuterPar {
		id: NonZeroU64::new(7).unwrap(),
		inner: InnerPar {
			a: vec![String::from("one"), String::from("two")],
			b: Ok(1234),
		},
		tags: vec![String::from("x"), String::from("y"), String::from("z")],
		addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9000)),
	};
	let bytes = assert_roundtrip_with_len(&value);
	assert_eq!(from_bytes_par::<OuterPar>(&bytes), Ok(value));

	// Corrupt the NonZeroU64 (first 8 bytes, fixed field) to 0 and ensure error propagates.
	let mut bad = bytes.clone();
	bad[..8].fill(0);
	assert!(matches!(
		from_bytes_par::<OuterPar>(&bad),
		Err(BinError::InvalidValue { type_name, .. })
			if type_name == std::any::type_name::<NonZeroU64>()
	));

	// Trailing bytes rejected by from_bytes_par.
	let mut trailing = bytes;
	trailing.push(0xFF);
	assert_eq!(
		from_bytes_par::<OuterPar>(&trailing),
		Err(BinError::TrailingBytes(1))
	);

	// Generic #[bin_serialize(par)] rows round-trip through parallel decoding.
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct GenericParRow<T> {
		head: u32,
		payload: T,
	}
	let generic_rows = vec![
		GenericParRow {
			head: 1,
			payload: String::from("gen-a"),
		},
		GenericParRow {
			head: 2,
			payload: String::from("gen-b"),
		},
	];
	let gbytes = assert_roundtrip_with_len(&generic_rows);
	assert_eq!(
		from_bytes_par::<Vec<GenericParRow<String>>>(&gbytes),
		Ok(generic_rows)
	);
}

#[test]
fn primitive_vectors_and_arrays_round_trip() {
	// Test all primitive numeric Vec types including unaligned prefixes inside a tuple.
	let payload = (
		0xABu8, // forces 1-byte misalignment for following slices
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
	let bytes = assert_roundtrip_with_len(&payload);
	fn assert_par_eq<
		T: BinSerialize<DeserTarget = T> + PartialEq + std::fmt::Debug,
	>(
		bytes: &[u8],
		expected: T,
	) {
		assert_eq!(from_bytes_par::<T>(bytes), Ok(expected));
	}
	assert_par_eq(&bytes, payload);

	// Empty primitive Vecs and truncated buffers.
	assert_roundtrip_with_len(&Vec::<u64>::new());
	assert_eq!(
		from_bytes::<Vec<u32>>(&[2, 1, 2, 3]),
		Err(BinError::UnexpectedEof {
			needed: 8,
			remaining: 3,
		})
	);

	// Vectors of fixed-width and variable-width arrays.
	let fixed_vecs: Vec<[f32; 3]> = vec![[1.0, 2.0, 3.0], [-4.5, 0.0, 9.25]];
	assert_projections(fixed_vecs);

	let bool_vecs: Vec<[bool; 16]> = vec![
		[
			true, false, true, false, false, true, false, true, true, true, false,
			false, true, false, true, false,
		],
		[false; 16],
	];
	let bool_bytes = assert_roundtrip_with_len(&bool_vecs);
	assert_eq!(bool_bytes.len(), 1 + 2 * 2);

	let var_vecs: Vec<[String; 2]> = vec![
		[String::from("short"), "a".repeat(80)],
		[String::from(""), String::from("日本語テスト")],
	];
	assert_projections(var_vecs);

	assert_fixed_roundtrip([10u32, 20, 30], 12);
	assert_roundtrip_with_len(&[Some(String::from("hi")), None]);

	// Variable-width arrays inside derived struct and enum columns.
	#[derive(Debug, PartialEq, BinSerialize)]
	struct RowWithVarArray {
		id: u32,
		tags: [String; 2],
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	enum EventWithVarArray {
		Empty,
		Pair([String; 2]),
	}
	assert_roundtrip_with_len(&vec![
		RowWithVarArray {
			id: 1,
			tags: ["a".into(), "bb".into()],
		},
		RowWithVarArray {
			id: 2,
			tags: ["ccc".into(), String::new()],
		},
	]);
	assert_roundtrip_with_len(&vec![
		EventWithVarArray::Empty,
		EventWithVarArray::Pair(["x".into(), "yy".into()]),
	]);
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed, par)]
struct AllTinyFixedPar {
	a: u32,
	b: u64,
	c: bool,
}

#[test]
fn par_structs_all_tiny_fixed_and_mixed_error_paths() {
	let tiny = AllTinyFixedPar {
		a: 10,
		b: 20,
		c: true,
	};
	let bytes = assert_roundtrip_with_len(&tiny);
	assert_eq!(from_bytes_par::<AllTinyFixedPar>(&bytes), Ok(tiny));

	// Corrupt bool byte on the last inline field.
	let mut bad = bytes;
	*bad.last_mut().unwrap() = 2;
	assert_eq!(
		from_bytes_par::<AllTinyFixedPar>(&bad),
		Err(BinError::InvalidBool(2))
	);
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedWithDropSkip {
	id: u32,
	flag: bool,
	nz: NonZeroU32,
	pair: [char; 2],
	dur: Duration,
	#[bin_serialize(skip)]
	cache: String,
}

#[derive(Debug, PartialEq)]
struct ManualFixedNonZero(u32);

impl FixedWidth for ManualFixedNonZero {
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		self.0.encode_region(destination)
	}

	fn decode_region(bytes: &[u8]) -> BinResult<Self> {
		Self::checked(u32::decode_region(bytes)?)
	}
}

impl BinSerialize for ManualFixedNonZero {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = bin_serialize::StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(4);

	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.0.serialize(buffer);
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		Self::checked(u32::deserialize(reader)?)
	}
}

impl ManualFixedNonZero {
	fn checked(value: u32) -> BinResult<Self> {
		if value == 0 {
			return Err(BinError::InvalidValue {
				type_name: "ManualFixedNonZero",
				detail: "must be non-zero",
			});
		}
		Ok(Self(value))
	}
}

#[derive(Debug, PartialEq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedWrappingManual {
	head: u16,
	manual: ManualFixedNonZero,
}

#[test]
fn validated_fixed_sequence_error_positions() {
	// 1. Fixed struct with skipped Drop field, bool, NonZero, [char; 2], Duration.
	let items: Vec<FixedWithDropSkip> = (0..7)
		.map(|i| FixedWithDropSkip {
			id: i,
			flag: i % 2 == 0,
			nz: NonZeroU32::new(i + 1).unwrap(),
			pair: ['a', char::from_u32('A' as u32 + i).unwrap()],
			dur: Duration::new(u64::from(i), i * 1000),
			cache: String::new(),
		})
		.collect();
	let encoded = assert_roundtrip_with_len(&items);
	let elem_width = FixedWithDropSkip::WIRE_WIDTH.as_fixed().unwrap();
	assert_eq!(encoded.len(), 1 + items.len() * elem_width);

	// Corrupt the bool byte in every position (0..7: covers 4-element group and remainder)
	// and verify the exact first invalid error is reported.
	for bad_idx in 0..items.len() {
		let mut bad = encoded.clone();
		let bool_offset = 1 + bad_idx * elem_width + 4;
		bad[bool_offset] = (bad_idx as u8) + 2;
		if bad_idx + 1 < items.len() {
			// Also corrupt a later element to prove we report the first invalid index.
			bad[1 + (bad_idx + 1) * elem_width + 4] = 99;
		}
		assert_eq!(
			from_bytes::<Vec<FixedWithDropSkip>>(&bad),
			Err(BinError::InvalidBool((bad_idx as u8) + 2))
		);
	}

	// Corrupt NonZero, char, and Duration in remainder and group positions.
	let mut bad_nz = encoded.clone();
	bad_nz[1 + 5 * elem_width + 5..1 + 5 * elem_width + 9]
		.copy_from_slice(&0u32.to_le_bytes());
	assert!(matches!(
		from_bytes::<Vec<FixedWithDropSkip>>(&bad_nz),
		Err(BinError::InvalidValue { type_name, .. })
			if type_name == std::any::type_name::<NonZeroU32>()
	));

	let mut bad_char = encoded.clone();
	bad_char[1 + 2 * elem_width + 13..1 + 2 * elem_width + 17]
		.copy_from_slice(&0xD800u32.to_le_bytes());
	assert_eq!(
		from_bytes::<Vec<FixedWithDropSkip>>(&bad_char),
		Err(BinError::InvalidChar(0xD800))
	);

	let mut bad_dur = encoded.clone();
	bad_dur[1 + 6 * elem_width + 25..1 + 6 * elem_width + 29]
		.copy_from_slice(&1_000_000_000u32.to_le_bytes());
	assert!(matches!(
		from_bytes::<Vec<FixedWithDropSkip>>(&bad_dur),
		Err(BinError::InvalidValue { type_name, .. })
			if type_name == std::any::type_name::<Duration>()
	));

	// 2. width == 1 (Vec<NonZeroU8>) happy path and first-invalid error reporting.
	let nz_bytes_vec: Vec<NonZeroU8> =
		(1u8..=9).map(|v| NonZeroU8::new(v).unwrap()).collect();
	let nz_bytes = assert_roundtrip_with_len(&nz_bytes_vec);
	let mut bad_nz_u8 = nz_bytes.clone();
	bad_nz_u8[1 + 3] = 0;
	bad_nz_u8[1 + 7] = 0;
	assert!(matches!(
		from_bytes::<Vec<NonZeroU8>>(&bad_nz_u8),
		Err(BinError::InvalidValue { type_name, .. })
			if type_name == std::any::type_name::<NonZeroU8>()
	));

	// 3. Manual FixedWidth implementation both standalone and embedded inside a derived fixed struct.
	let manual = vec![ManualFixedNonZero(1), ManualFixedNonZero(42)];
	let manual_bytes = assert_roundtrip_with_len(&manual);
	let mut bad_manual = manual_bytes.clone();
	bad_manual[5..9].copy_from_slice(&0u32.to_le_bytes());
	assert!(matches!(
		from_bytes::<Vec<ManualFixedNonZero>>(&bad_manual),
		Err(BinError::InvalidValue {
			type_name: "ManualFixedNonZero",
			..
		})
	));

	let wrapped = vec![
		FixedWrappingManual {
			head: 1,
			manual: ManualFixedNonZero(10),
		},
		FixedWrappingManual {
			head: 2,
			manual: ManualFixedNonZero(20),
		},
	];
	let wrapped_bytes = assert_roundtrip_with_len(&wrapped);
	let mut bad_wrapped = wrapped_bytes.clone();
	bad_wrapped[1 + 6 + 2..1 + 6 + 6].copy_from_slice(&0u32.to_le_bytes());
	assert!(matches!(
		from_bytes::<Vec<FixedWrappingManual>>(&bad_wrapped),
		Err(BinError::InvalidValue {
			type_name: "ManualFixedNonZero",
			..
		})
	));
}

#[test]
fn short_string_utf8_boundaries_and_invalid_sequences() {
	for len in [0usize, 1, 3, 4, 8, 15, 16, 17, 31, 32, 33, 40] {
		let s: String = (0..len).map(|i| (b'a' + (i % 26) as u8) as char).collect();
		assert_roundtrip_with_len(&s);
	}
	for sample in [
		"\0",
		"abc\0def\0",
		"éééééééé",
		"🦀🦀🦀🦀a",
		"Zażółć gęślą jaźń",
	] {
		assert_roundtrip_with_len(&String::from(sample));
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
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
enum SingleVariantEnum {
	Only { code: u16, msg: String },
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
enum MultiVariantEnum {
	UnitA,
	UnitB,
	UnitC,
	StructD { name: String, value: u32 },
	TupleE(u16, Option<String>),
}

#[test]
fn columnar_bucketed_enums_preserve_order_and_reject_bad_tags() {
	assert_projections(vec![
		SingleVariantEnum::Only {
			code: 1,
			msg: "a".into(),
		},
		SingleVariantEnum::Only {
			code: 2,
			msg: "bb".into(),
		},
	]);

	// Only unit variants populated -> structural buckets emit 0 bytes; invalid tag rejected.
	let units_only = vec![
		MultiVariantEnum::UnitA,
		MultiVariantEnum::UnitC,
		MultiVariantEnum::UnitB,
	];
	let mut bad = assert_roundtrip_with_len(&units_only);
	assert_eq!(bad.len(), 1 + 3);
	bad[2] = 9;
	assert!(matches!(
		from_bytes::<Vec<MultiVariantEnum>>(&bad),
		Err(BinError::InvalidEnumTag { tag: 9, .. })
	));

	// Large mixed & homogeneous vectors (>= 64 elements, direct scatter path).
	let large_mixed: Vec<MultiVariantEnum> = (0..96u32)
		.map(|i| match i % 5 {
			0 => MultiVariantEnum::UnitA,
			1 => MultiVariantEnum::StructD {
				name: format!("item-{i}"),
				value: i,
			},
			2 => MultiVariantEnum::UnitB,
			3 => MultiVariantEnum::TupleE(
				i as u16,
				(i % 2 == 0).then(|| format!("opt-{i}")),
			),
			_ => MultiVariantEnum::UnitC,
		})
		.collect();
	let large_bytes = assert_roundtrip_with_len(&large_mixed);
	assert_eq!(
		from_bytes_par::<Vec<MultiVariantEnum>>(&large_bytes),
		Ok(large_mixed)
	);
	let large_homo: Vec<MultiVariantEnum> = (0..80u32)
		.map(|i| MultiVariantEnum::StructD {
			name: format!("same-{i}"),
			value: i,
		})
		.collect();
	assert_roundtrip_with_len(&large_homo);
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
enum UnitOne {
	Only,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
enum UnitTwo {
	Zero,
	One,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
enum UnitFour {
	A,
	B,
	C,
	D,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct StructWithUnitEnum {
	id: u32,
	kind: UnitFour,
	flag: UnitTwo,
	tag: UnitOne,
	label: String,
}

#[test]
fn unit_enum_sequence_algorithm_all_widths_and_struct_column() {
	let one_bytes = assert_roundtrip_with_len(&vec![UnitOne::Only; 12]);
	assert_eq!(one_bytes.len(), 1 + 12);
	// Stable tags make UnitOne forward-compatible with UnitTwo and UnitFour.
	assert_eq!(
		from_bytes::<Vec<UnitTwo>>(&one_bytes),
		Ok(vec![UnitTwo::Zero; 12])
	);
	assert_eq!(
		from_bytes::<Vec<UnitFour>>(&one_bytes),
		Ok(vec![UnitFour::A; 12])
	);

	let mut bad =
		assert_projections(vec![UnitFour::A, UnitFour::D, UnitFour::B, UnitFour::C]);
	bad[3] = 4;
	assert!(matches!(
		from_bytes::<Vec<UnitFour>>(&bad),
		Err(BinError::InvalidEnumTag { tag: 4, .. })
	));
	assert!(matches!(
		Vec::<UnitFour>::wire_len(&bad),
		Err(BinError::InvalidEnumTag { tag: 4, .. })
	));

	let rows: Vec<StructWithUnitEnum> = (0..16u32)
		.map(|i| StructWithUnitEnum {
			id: i,
			kind: match i % 4 {
				0 => UnitFour::A,
				1 => UnitFour::B,
				2 => UnitFour::C,
				_ => UnitFour::D,
			},
			flag: if i % 2 == 0 {
				UnitTwo::Zero
			} else {
				UnitTwo::One
			},
			tag: UnitOne::Only,
			label: format!("row-{i}"),
		})
		.collect();
	let row_bytes = assert_roundtrip_with_len(&rows);
	assert_eq!(
		StructWithUnitEnum::deserialize_column_kind(&row_bytes),
		Ok(rows.iter().map(|r| r.kind.clone()).collect::<Vec<_>>())
	);
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct DirectTileRow {
	id: u64,
	flag: bool,
	opt_bool: Option<bool>,
	vec_bool: Vec<bool>,
	opt_opt: Option<Option<u16>>,
	vec_opt: Vec<Option<bool>>,
	byte: u8,
	unit1: UnitOne,
	unit2: UnitTwo,
	unit4: UnitFour,
	text: String,
	opt_num: Option<u32>,
	opt_text: Option<String>,
	nums: Vec<u16>,
	opt_bytes: Option<Vec<u8>>,
}

#[test]
fn tiled_direct_scatter_encode_tile_boundaries_and_nested_refs() {
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	enum BitEnum {
		Unit,
		Bits(bool, Option<bool>, Option<Option<u8>>),
		Vecs(Vec<bool>, Vec<Option<String>>),
	}

	let lengths = [0usize, 1, 7, 8, 9, 63, 64, 65, 127, 128, 129, 255];
	let mut reused = Vec::new();
	for &len in &lengths {
		let rows: Vec<DirectTileRow> = (0..len)
			.map(|i| DirectTileRow {
				id: i as u64 * 17 + 3,
				flag: (i % 3) == 0,
				opt_bool: (i % 3 != 0).then_some(i % 2 == 1),
				vec_bool: (0..(i % 11)).map(|k| (i + k) % 3 == 0).collect(),
				opt_opt: (i % 4 != 0).then(|| (i % 4 > 1).then_some(i as u16)),
				vec_opt: (0..(i % 9))
					.map(|k| ((i + k) % 3 != 0).then_some((i + k) % 2 == 0))
					.collect(),
				byte: (i & 0xff) as u8,
				unit1: UnitOne::Only,
				unit2: if i % 5 < 2 {
					UnitTwo::Zero
				} else {
					UnitTwo::One
				},
				unit4: match i % 4 {
					0 => UnitFour::A,
					1 => UnitFour::B,
					2 => UnitFour::C,
					_ => UnitFour::D,
				},
				text: if i == 65 {
					"x".repeat(100) // triggers multi-byte QUIC string length
				} else if i % 7 == 0 {
					String::new()
				} else {
					format!("s-{i}")
				},
				opt_num: if i % 4 == 1 { Some(i as u32 * 9) } else { None },
				opt_text: if i % 6 == 2 {
					Some(if i == 128 {
						"y".repeat(80)
					} else {
						format!("opt-{i}")
					})
				} else {
					None
				},
				nums: if i == 64 {
					(0..70u16).collect() // triggers multi-byte QUIC vec length
				} else {
					(0..(i % 5) as u16).collect()
				},
				opt_bytes: if i % 5 == 0 {
					Some(vec![i as u8; i % 9])
				} else {
					None
				},
			})
			.collect();

		let bytes = assert_roundtrip_with_len(&rows);
		rows.serialize_into(&mut reused);
		assert_eq!(reused, bytes, "reused buffer mismatch at len={len}");

		// Exercise `serialize_column_refs` via `Vec<Option<DirectTileRow>>`.
		let opt_rows: Vec<Option<DirectTileRow>> = rows
			.iter()
			.enumerate()
			.map(|(i, r)| if i % 2 == 0 { Some(r.clone()) } else { None })
			.collect();
		assert_roundtrip_with_len(&opt_rows);

		// Exercise tiled direct tuple and bit-packed enum encode across tile boundaries.
		type TiledTuple = (u64, bool, String, Option<String>, Vec<u16>);
		let tuples: Vec<TiledTuple> = rows
			.into_iter()
			.map(|r| (r.id, r.flag, r.text, r.opt_text, r.nums))
			.collect();
		assert_roundtrip_with_len(&tuples);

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
		assert_roundtrip_with_len(&enums);
	}
}

#[test]
fn custom_errors_propagate_through_derives_and_reflection() {
	#[derive(Debug, PartialEq)]
	struct AlwaysFailDeserialize;
	impl BinSerialize for AlwaysFailDeserialize {
		type DeserTarget = Self;
		type ArrayAlgorithm<const N: usize> = bin_serialize::StandardArrayAlgorithm;
		type SequenceAlgorithm = bin_serialize::ScanningSequenceAlgorithm;
		const WIRE_WIDTH: WireWidth = WireWidth::Variable;

		fn serialize(&self, buffer: &mut Vec<u8>) {
			buffer.push(0);
		}

		fn serialized_len(&self) -> usize {
			1
		}

		fn skip(_reader: &mut BinReader<'_>) -> BinResult<()> {
			Err(BinError::LengthOverflow(u64::MAX))
		}

		fn deserialize(_reader: &mut BinReader<'_>) -> BinResult<Self> {
			Err(BinError::LengthOverflow(u64::MAX))
		}
	}

	#[derive(Debug, PartialEq, BinSerialize, BinReflect)]
	struct FailingHost {
		id: u32,
		bad: AlwaysFailDeserialize,
	}

	let mut host = FailingHost {
		id: 1,
		bad: AlwaysFailDeserialize,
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
		from_bytes::<Vec<FailingHost>>(&to_bytes(&vec![FailingHost {
			id: 1,
			bad: AlwaysFailDeserialize,
		}])),
		Err(BinError::LengthOverflow(u64::MAX))
	);
	assert!(matches!(
		host.set_field(1, &[0]),
		Err(BinReflectError::Deserialize(BinError::LengthOverflow(
			u64::MAX
		)))
	));
}

#[test]
fn par_column_cursor_split_at_and_deferred_utf8_across_all_cursors() {
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum TwoWayUnit {
		Off,
		On,
	}

	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum FiveWayUnit {
		A,
		B,
		C,
		D,
		E,
	}

	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct InnerFixed {
		a: u16,
		b: u8,
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParFullCursorRow {
		id: u64,
		flag: bool,
		opt_bool: Option<bool>,
		opt_opt: Option<Option<u32>>,
		opt_text: Option<String>,
		text: String,
		bits: Vec<bool>,
		tags: Vec<String>,
		res: Result<String, u32>,
		two_way: TwoWayUnit,
		five_way: FiveWayUnit,
		nested: InnerFixed,
	}

	// Leave a partial final chunk and unaligned splits in the nested bitmaps.
	let count = 1_537usize;
	let rows: Vec<ParFullCursorRow> = (0..count)
		.map(|i| {
			let text = match i % 4 {
				0 => String::new(),
				1 => format!("short-{i}"),
				2 => format!("payload-{i:04}-{}", "x".repeat(64 + (i % 37))),
				_ => format!("utf8-{i:04}-{}", "🦀🚀".repeat(12 + (i % 5))),
			};
			ParFullCursorRow {
				id: i as u64 * 13 + 7,
				flag: (i % 3) == 0,
				opt_bool: match i % 5 {
					0 => None,
					1 | 2 => Some(true),
					_ => Some(false),
				},
				opt_opt: match i % 7 {
					0 => None,
					1 | 2 => Some(None),
					_ => Some(Some(i as u32 * 11)),
				},
				opt_text: (i % 3 != 0)
					.then(|| format!("opt-text-{i:04}-{}", "a".repeat(20))),
				text,
				bits: (0..(i % 13)).map(|b| ((i + b) & 1) == 1).collect(),
				tags: (0..(i % 4))
					.map(|t| format!("tag-{i}-{t}-{}", "z".repeat(8 + t * 5)))
					.collect(),
				res: if i % 4 == 0 {
					Err(i as u32)
				} else {
					Ok(format!("ok-{i:04}-{}", "k".repeat(18)))
				},
				two_way: if (i & 1) == 0 {
					TwoWayUnit::Off
				} else {
					TwoWayUnit::On
				},
				five_way: match i % 5 {
					0 => FiveWayUnit::A,
					1 => FiveWayUnit::B,
					2 => FiveWayUnit::C,
					3 => FiveWayUnit::D,
					_ => FiveWayUnit::E,
				},
				nested: InnerFixed {
					a: (i * 3) as u16,
					b: (i % 251) as u8,
				},
			}
		})
		.collect();

	let encoded = assert_roundtrip_with_len(&rows);
	assert!(
		encoded.len() > 128 * 1024,
		"expected >128 KiB wire payload to trigger parallel chunk split, got {} B",
		encoded.len()
	);
	assert_eq!(from_bytes_par::<Vec<ParFullCursorRow>>(&encoded), Ok(rows));

	// Corrupt a UTF-8 payload byte in the second half (around row 1,200) and verify
	// parallel decoding catches and propagates `InvalidUtf8`.
	let needle = b"payload-1202-";
	let pos = encoded
		.windows(needle.len())
		.position(|w| w == needle)
		.expect("needle present in encoded payload");
	let mut corrupt = encoded;
	corrupt[pos + needle.len()] = 0xFF;
	assert_eq!(
		from_bytes::<Vec<ParFullCursorRow>>(&corrupt),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		from_bytes_par::<Vec<ParFullCursorRow>>(&corrupt),
		Err(BinError::InvalidUtf8)
	);

	// Also exercise the parallel `has_skipped` path (returning tuple rows from workers
	// so `!Send` skipped fields are reconstructed safely on the caller thread).
	#[derive(Debug, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParSkippedLargeRow {
		id: u64,
		body: String,
		#[bin_serialize(skip)]
		local: Rc<u32>,
	}

	let skipped_rows: Vec<ParSkippedLargeRow> = (0..1_200usize)
		.map(|i| ParSkippedLargeRow {
			id: i as u64,
			body: format!("body-{i:04}-{}", "m".repeat(120)),
			local: Rc::new(0),
		})
		.collect();
	let skipped_bytes = assert_roundtrip_with_len(&skipped_rows);
	assert!(skipped_bytes.len() > 128 * 1024);
	assert_eq!(
		from_bytes_par::<Vec<ParSkippedLargeRow>>(&skipped_bytes),
		Ok(skipped_rows)
	);
}

#[test]
fn duration_and_networking_wire_bytes_and_rejections() {
	let dur = Duration::new(0x0102_0304_0506_0708, 0x1122_3344);
	let dur_expected = [
		0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x44, 0x33, 0x22, 0x11,
	];
	assert_eq!(to_bytes(&dur), dur_expected);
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

	let v4 = Ipv4Addr::new(10, 20, 30, 40);
	let s4 = SocketAddrV4::new(v4, 0x1f90);
	let s4_expected = [10, 20, 30, 40, 0x90, 0x1f];
	assert_eq!(to_bytes(&s4), s4_expected);
	assert_eq!(to_bytes(&IpAddr::V4(v4)), [0, 10, 20, 30, 40]);
	assert_eq!(
		to_bytes(&SocketAddr::V4(s4)),
		[0, 10, 20, 30, 40, 0x90, 0x1f]
	);
	assert_eq!(
		from_bytes::<SocketAddrV4>(&s4_expected[..4]),
		Err(BinError::UnexpectedEof {
			needed: 6,
			remaining: 4,
		})
	);
	assert_eq!(
		SocketAddrV4::decode_region(&s4_expected[..4]),
		Err(BinError::InvalidRegionLength {
			expected: 6,
			actual: 4,
		})
	);

	let v6_octets = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
	let v6 = Ipv6Addr::from(v6_octets);
	let s6 = SocketAddrV6::new(v6, 0x01bb, 0x0102_0304, 0x0506_0708);
	let mut s6_expected = Vec::new();
	s6_expected.extend_from_slice(&v6_octets);
	s6_expected.extend_from_slice(&[
		0xbb, 0x01, 0x04, 0x03, 0x02, 0x01, 0x08, 0x07, 0x06, 0x05,
	]);
	assert_eq!(to_bytes(&s6), s6_expected);
	assert_eq!(
		from_bytes::<SocketAddrV6>(&s6_expected[..20]),
		Err(BinError::UnexpectedEof {
			needed: 26,
			remaining: 20,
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
	let zero_limits = bin_serialize::DecodeOptions::DEFAULT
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
}

#[test]
fn std_collection_and_array_wire_bytes_and_skip() {
	let expected_seq = [2u8, 0x01, 0x02, 0x03, 0x04];
	let vd = VecDeque::from([0x0201u16, 0x0403]);
	let ll = LinkedList::from([0x0201u16, 0x0403]);
	let bs = BTreeSet::from([0x0201u16, 0x0403]);
	assert_eq!(to_bytes(&vd), expected_seq);
	assert_eq!(to_bytes(&ll), expected_seq);
	assert_eq!(to_bytes(&bs), expected_seq);
	assert_eq!(vd.serialized_len(), expected_seq.len());
	assert_eq!(ll.serialized_len(), expected_seq.len());
	assert_eq!(bs.serialized_len(), expected_seq.len());

	let bm_fixed = BTreeMap::from([(0x0201u16, 0x0au8), (0x0403u16, 0x0bu8)]);
	let expected_map = [2u8, 0x01, 0x02, 0x0a, 0x03, 0x04, 0x0b];
	assert_eq!(to_bytes(&bm_fixed), expected_map);
	assert_eq!(bm_fixed.serialized_len(), expected_map.len());
	assert_eq!(
		BTreeMap::<u16, u8>::wire_len(&expected_map),
		Ok(expected_map.len())
	);

	let bm_var =
		BTreeMap::from([(String::from("a"), 7u16), (String::from("bc"), 9u16)]);
	let expected_var_map = [2u8, 1, b'a', 7, 0, 2, b'b', b'c', 9, 0];
	assert_eq!(to_bytes(&bm_var), expected_var_map);
	assert_eq!(bm_var.serialized_len(), expected_var_map.len());
	assert_eq!(
		BTreeMap::<String, u16>::wire_len(&expected_var_map),
		Ok(expected_var_map.len())
	);

	// Array skip/wire_len across fixed, zero-width, variable, and packed-bool arrays.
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
}

#[test]
fn bit_packed_direct_writer_exact_wire_bytes() {
	fn pack_expected(bits: &[bool]) -> Vec<u8> {
		let mut out = vec![0u8; bits.len().div_ceil(8)];
		for (i, &b) in bits.iter().enumerate() {
			if b {
				out[i / 8] |= 1 << (i % 8);
			}
		}
		out
	}

	for count in [0usize, 1, 7, 8, 9, 63, 64, 65, 72, 73, 128, 131] {
		let bits: Vec<bool> = (0..count).map(|i| (i * 5 + 1) % 3 == 0).collect();
		let expected_bitmap = pack_expected(&bits);

		let bool_bytes = to_bytes(&bits);
		let prefix_len = if count <= 63 { 1 } else { 2 };
		assert_eq!(&bool_bytes[prefix_len..], expected_bitmap.as_slice());

		// Vec<Option<u8>> exercises OptionDirect -> BitWriter::write_bits_with.
		let opts: Vec<Option<u8>> = bits
			.iter()
			.enumerate()
			.map(|(i, &present)| present.then_some(i as u8))
			.collect();
		let opt_bytes = to_bytes(&opts);
		let bm_end = prefix_len + expected_bitmap.len();
		assert_eq!(&opt_bytes[prefix_len..bm_end], expected_bitmap.as_slice());
		let expected_payload: Vec<u8> = opts.iter().filter_map(|&o| o).collect();
		assert_eq!(&opt_bytes[bm_end..], expected_payload.as_slice());
		assert_eq!(from_bytes::<Vec<Option<u8>>>(&opt_bytes), Ok(opts));
	}

	// Unaligned inner runs in Vec<Vec<bool>> exercise BitWriter when self.bits != 0.
	let nested: Vec<Vec<bool>> = vec![
		vec![true, false, true],               // 3 bits (offset -> 3)
		(0..72).map(|i| i % 2 == 0).collect(), // 72 bits starting unaligned
		vec![],                                // 0 bits
		(0..15).map(|i| i % 3 == 1).collect(), // 15 bits
	];
	let flat: Vec<bool> = nested.iter().flatten().copied().collect();
	let expected_bitmap = pack_expected(&flat);
	let nested_bytes = to_bytes(&nested);
	// Header: outer count (4) + 4 lengths: 3 (1B), 72 (2B: 0x40, 0x48), 0 (1B), 15 (1B) = 6 bytes.
	assert_eq!(&nested_bytes[..6], &[4, 3, 0x40, 0x48, 0, 15]);
	assert_eq!(&nested_bytes[6..], expected_bitmap.as_slice());
	assert_eq!(from_bytes::<Vec<Vec<bool>>>(&nested_bytes), Ok(nested));
}

#[test]
fn unit_enum_range_projection_all_boundaries() {
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum SparseLargeUnit {
		Zero = 0,
		Mid = 70,
		Big = 20_000,
	}

	let rows = vec![
		vec![SparseLargeUnit::Zero, SparseLargeUnit::Mid],
		vec![],
		vec![
			SparseLargeUnit::Big,
			SparseLargeUnit::Zero,
			SparseLargeUnit::Mid,
		],
		vec![SparseLargeUnit::Big],
	];
	let bytes = assert_roundtrip_with_len(&rows);
	// Pin exact wire bytes: outer=4, lens=[2,0,3,1], tags=[0, 70(2B), 20000(4B), 0, 70(2B), 20000(4B)].
	assert_eq!(
		bytes,
		[
			4, 2, 0, 3, 1, // outer + inner lengths
			0, // Zero
			0x40, 70, // Mid (2-byte QUIC varint)
			0x80, 0x00, 0x4e, 0x20, // Big = 20_000 (4-byte QUIC varint)
			0,    // Zero
			0x40, 70, // Mid
			0x80, 0x00, 0x4e, 0x20, // Big
		]
	);
	for (i, expected) in rows.iter().enumerate() {
		assert_eq!(
			deserialize_vec_element::<Vec<SparseLargeUnit>>(&bytes, i).as_ref(),
			Ok(expected)
		);
	}
}
