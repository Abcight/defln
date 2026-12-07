use bin_serialize::{
	BinError, BinErrorReport, BinReader, BinReflect, BinReflectError, BinResult,
	BinSerialize, BinarySequenceAlgorithm, ByteSequenceAlgorithm,
	FixedSequenceAlgorithm, ScanningSequenceAlgorithm, StringCollectionAlgorithm,
	deserialize_vec_element, from_bytes, from_bytes_par, from_bytes_prefix, to_bytes,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
use std::error::Error;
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
	assert_eq!(bytes, to_bytes(value));
	assert_eq!(value.serialized_len(), bytes.len());
	assert_eq!(T::serialized_len_at(&bytes, 0), Ok(bytes.len()));

	// Check serialized_len_at at a non-zero offset with prefix and suffix padding.
	let mut padded = vec![0xAA, 0xBB, 0xCC];
	padded.extend_from_slice(&bytes);
	padded.extend_from_slice(&[0xDD, 0xEE]);
	assert_eq!(T::serialized_len_at(&padded, 3), Ok(bytes.len()));

	let decoded = T::from_bytes(&bytes).expect("roundtrip deserialize failed");
	assert_eq!(&decoded, value);

	let (prefix_decoded, used) =
		T::from_bytes_prefix(&padded[3..]).expect("from_bytes_prefix failed");
	assert_eq!(&prefix_decoded, value);
	assert_eq!(used, bytes.len());

	bytes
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
	assert_eq!(<() as BinSerialize>::FIXED_WIDTH, Some(0));
	assert_eq!(
		<PhantomData<NotSerializable> as BinSerialize>::FIXED_WIDTH,
		Some(0)
	);
	assert_eq!(<PhantomData<[u8]> as BinSerialize>::FIXED_WIDTH, Some(0));
	assert_eq!(<PhantomData<str> as BinSerialize>::FIXED_WIDTH, Some(0));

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
	assert_eq!(
		PhantomData::<NotSerializable>::serialized_len_at(&[], 0),
		Ok(0)
	);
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

	let invalid_tag = [2u8, 0, 0, 0, 0];
	assert_eq!(
		from_bytes::<Result<u32, u32>>(&invalid_tag),
		Err(BinError::InvalidEnumTag {
			type_name: "core::result::Result",
			tag: 2,
		})
	);
	assert_eq!(
		<Result<u32, u32>>::serialized_len_at(&invalid_tag, 0),
		Err(BinError::InvalidEnumTag {
			type_name: "core::result::Result",
			tag: 2,
		})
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
			assert_eq!(<$ty as BinSerialize>::FIXED_WIDTH, Some($width));
			let v = <$ty>::new($val).unwrap();
			let bytes = assert_roundtrip_with_len(&v);
			assert_eq!(bytes.len(), $width);

			let mut region = vec![0u8; $width];
			v.encode_region(&mut region).unwrap();
			assert_eq!(region, bytes);
			assert_eq!(<$ty>::decode_region(&region), Ok(v));

			let zeros = vec![0u8; $width];
			assert_eq!(
				from_bytes::<$ty>(&zeros),
				Err(BinError::InvalidValue {
					type_name: stringify!($ty),
					detail: "value must be non-zero",
				})
			);
			assert_eq!(
				<$ty>::decode_region(&zeros),
				Err(BinError::InvalidValue {
					type_name: stringify!($ty),
					detail: "value must be non-zero",
				})
			);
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
	assert_eq!(bytes, local_string.to_bytes());
	assert_eq!(cow_str.serialized_len(), bytes.len());
	assert_eq!(Cow::<str>::serialized_len_at(&bytes, 0), Ok(bytes.len()));
	let decoded: Cow<'static, str> = from_bytes::<Cow<'_, str>>(&bytes).unwrap();
	assert_eq!(decoded, Cow::Owned::<str>(local_string.clone()));

	// Non-'static borrowed &[u8]
	let local_bytes = vec![10u8, 20, 30, 40];
	let cow_u8: Cow<'_, [u8]> = Cow::Borrowed(local_bytes.as_slice());
	let encoded_u8 = cow_u8.to_bytes();
	assert_eq!(encoded_u8, local_bytes.to_bytes());
	assert_eq!(cow_u8.serialized_len(), encoded_u8.len());
	assert_eq!(
		Cow::<[u8]>::serialized_len_at(&encoded_u8, 0),
		Ok(encoded_u8.len())
	);
	let decoded_u8: Cow<'static, [u8]> =
		from_bytes::<Cow<'_, [u8]>>(&encoded_u8).unwrap();
	assert_eq!(decoded_u8.as_ref(), local_bytes.as_slice());

	// Non-'static borrowed &[String] (uses StringCollectionAlgorithm)
	let local_strings = vec![String::from("one"), String::from("two")];
	let cow_strings: Cow<'_, [String]> = Cow::Borrowed(local_strings.as_slice());
	let encoded_strings = cow_strings.to_bytes();
	assert_eq!(encoded_strings, local_strings.to_bytes());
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
	assert_eq!(<RangeFull as BinSerialize>::FIXED_WIDTH, Some(0));
	let rf_bytes = assert_roundtrip_with_len(&RangeFull);
	assert!(rf_bytes.is_empty());
	let mut region = [];
	RangeFull.encode_region(&mut region).unwrap();
	assert_eq!(RangeFull::decode_region(&region), Ok(RangeFull));

	assert_roundtrip_with_len(&(10u32..42u32));
	assert_roundtrip_with_len(&(-5i64..=100i64));
	assert_roundtrip_with_len(&(String::from("start")..));
	assert_roundtrip_with_len(&(..1024u16));
	assert_roundtrip_with_len(&(..=255u8));
	assert_roundtrip_with_len(&(String::from("a")..=String::from("z")));
}

#[test]
fn duration_and_networking_types() {
	assert_eq!(<Duration as BinSerialize>::FIXED_WIDTH, Some(12));
	for d in [
		Duration::ZERO,
		Duration::new(0, 999_999_999),
		Duration::new(u64::MAX, 123_456_789),
	] {
		let bytes = assert_roundtrip_with_len(&d);
		assert_eq!(bytes.len(), 12);
		let mut region = [0u8; 12];
		d.encode_region(&mut region).unwrap();
		assert_eq!(region, bytes.as_slice());
		assert_eq!(Duration::decode_region(&region), Ok(d));
	}

	// Reject nanos >= 1_000_000_000 in both deserialize and decode_region.
	for bad_nanos in [1_000_000_000u32, u32::MAX] {
		let mut raw = Vec::new();
		42u64.serialize(&mut raw);
		bad_nanos.serialize(&mut raw);
		assert_eq!(
			from_bytes::<Duration>(&raw),
			Err(BinError::InvalidValue {
				type_name: "Duration",
				detail: "subsec_nanos must be < 1_000_000_000",
			})
		);
		assert_eq!(
			Duration::decode_region(&raw),
			Err(BinError::InvalidValue {
				type_name: "Duration",
				detail: "subsec_nanos must be < 1_000_000_000",
			})
		);
	}

	let v4 = Ipv4Addr::new(192, 168, 1, 42);
	let v6 = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
	let sock_v4 = SocketAddrV4::new(v4, 8080);
	let sock_v6 = SocketAddrV6::new(v6, 443, 0x12345, 7);

	assert_eq!(<Ipv4Addr as BinSerialize>::FIXED_WIDTH, Some(4));
	assert_eq!(<Ipv6Addr as BinSerialize>::FIXED_WIDTH, Some(16));
	assert_eq!(<SocketAddrV4 as BinSerialize>::FIXED_WIDTH, Some(6));
	assert_eq!(<SocketAddrV6 as BinSerialize>::FIXED_WIDTH, Some(26));

	assert_roundtrip_with_len(&v4);
	assert_roundtrip_with_len(&v6);
	assert_roundtrip_with_len(&IpAddr::V4(v4));
	assert_roundtrip_with_len(&IpAddr::V6(v6));
	assert_roundtrip_with_len(&sock_v4);
	assert_roundtrip_with_len(&sock_v6);
	assert_roundtrip_with_len(&SocketAddr::V4(sock_v4));
	assert_roundtrip_with_len(&SocketAddr::V6(sock_v6));

	// encode_region / decode_region for fixed network types.
	let mut buf4 = [0u8; 4];
	v4.encode_region(&mut buf4).unwrap();
	assert_eq!(Ipv4Addr::decode_region(&buf4), Ok(v4));
	let mut buf16 = [0u8; 16];
	v6.encode_region(&mut buf16).unwrap();
	assert_eq!(Ipv6Addr::decode_region(&buf16), Ok(v6));
	let mut buf6 = [0u8; 6];
	sock_v4.encode_region(&mut buf6).unwrap();
	assert_eq!(SocketAddrV4::decode_region(&buf6), Ok(sock_v4));
	let mut buf26 = [0u8; 26];
	sock_v6.encode_region(&mut buf26).unwrap();
	assert_eq!(SocketAddrV6::decode_region(&buf26), Ok(sock_v6));

	// Invalid tags for IpAddr and SocketAddr.
	assert_eq!(
		from_bytes::<IpAddr>(&[9, 0, 0, 0, 0]),
		Err(BinError::InvalidEnumTag {
			type_name: "IpAddr",
			tag: 9,
		})
	);
	assert_eq!(
		IpAddr::serialized_len_at(&[9], 0),
		Err(BinError::InvalidEnumTag {
			type_name: "IpAddr",
			tag: 9,
		})
	);
	assert_eq!(
		from_bytes::<SocketAddr>(&[3, 0, 0, 0, 0, 0, 0]),
		Err(BinError::InvalidEnumTag {
			type_name: "SocketAddr",
			tag: 3,
		})
	);
	assert_eq!(
		SocketAddr::serialized_len_at(&[3], 0),
		Err(BinError::InvalidEnumTag {
			type_name: "SocketAddr",
			tag: 3,
		})
	);

	// Fixed struct combining all new fixed-width std types.
	assert_eq!(
		FixedNetworkRecord::FIXED_WIDTH,
		Some(4 + 12 + 4 + 16 + 6 + 26)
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
		FixedNetworkRecord::serialized_len_at(&rec_bytes[..67], 0),
		Err(BinError::UnexpectedEof {
			needed: 68,
			remaining: 67,
		})
	);
}

#[test]
fn extended_tuples_up_to_12_elements() {
	assert_roundtrip_with_len(&(42u32,));
	assert_roundtrip_with_len(&(1u8, 2u16, 3u32, 4u64, 5i8, 6i16, 7i32, 8i64, 9u8));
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
	));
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
	));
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
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.magic.serialize(buffer);
		self.tag.serialize(buffer);
		self.payload.serialize(buffer);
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
	assert_eq!(reusable, frame.to_bytes());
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
	assert_eq!(reader.bytes(), stream.as_slice());
	assert_eq!(reader.position(), 0);
	assert_eq!(reader.remaining(), stream.len());
	assert!(!reader.is_empty());
	reader.skip(used_a).unwrap();
	assert_eq!(reader.position(), used_a);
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
fn error_display_reflect_error_source_and_error_report() {
	let errors = [
		(
			BinError::UnexpectedEof {
				needed: 8,
				remaining: 3,
			},
			"needed 8 bytes, had 3",
		),
		(
			BinError::InvalidByteLength {
				type_name: "u32",
				len: 5,
				element_size: 4,
			},
			"5 is not divisible by 4",
		),
		(
			BinError::InvalidRegionLength {
				expected: 12,
				actual: 10,
			},
			"expected 12 bytes, got 10",
		),
		(BinError::InvalidBool(2), "invalid bool byte 2"),
		(BinError::InvalidChar(0xD800), "invalid char scalar value"),
		(
			BinError::InvalidEnumTag {
				type_name: "MyEnum",
				tag: 99,
			},
			"invalid enum tag 99 for MyEnum",
		),
		(
			BinError::InvalidValue {
				type_name: "Duration",
				detail: "too many nanos",
			},
			"invalid value for Duration: too many nanos",
		),
		(BinError::InvalidUtf8, "invalid utf-8"),
		(
			BinError::NonCanonicalLength(5),
			"non-canonical binary length 5",
		),
		(BinError::LengthOverflow(999), "overflows usize"),
		(BinError::TrailingBytes(4), "4 trailing bytes"),
		(
			BinError::IndexOutOfBounds { index: 5, len: 2 },
			"index 5 is out of bounds for length 2",
		),
		(BinError::PromiseCanceled, "promise was canceled"),
	];
	for (err, expected_substr) in errors {
		let text = err.to_string();
		assert!(
			text.contains(expected_substr),
			"expected '{text}' to contain '{expected_substr}'"
		);
	}

	let invalid_field = BinReflectError::InvalidField { index: 3 };
	assert!(invalid_field.source().is_none());
	assert!(invalid_field.to_string().contains("3"));

	let inactive = BinReflectError::InactiveVariant { index: 1 };
	assert!(inactive.source().is_none());
	assert!(inactive.to_string().contains("1"));

	let wrapped = BinReflectError::from(BinError::InvalidUtf8);
	assert!(wrapped.source().is_some());
	assert_eq!(wrapped.to_string(), "failed to deserialize reflected field");

	let report = BinErrorReport::from_error(&wrapped).context("loading config");
	assert_eq!(report.message, "failed to deserialize reflected field");
	assert_eq!(
		report.contexts,
		vec![
			String::from("invalid utf-8"),
			String::from("loading config")
		]
	);
	assert_eq!(
		report.to_string(),
		"failed to deserialize reflected field: invalid utf-8: loading config"
	);
	assert_roundtrip_with_len(&report);

	let from_err: BinErrorReport = BinError::PromiseCanceled.into();
	assert_eq!(
		from_err,
		BinErrorReport::new("deserialize promise was canceled")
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

#[test]
fn string_collection_multibyte_lengths_and_element_access() {
	let s_short = String::from("hi");
	let s_medium = "m".repeat(120); // 2-byte QUIC length (>= 64)
	let s_large = "x".repeat(17_000); // 4-byte QUIC length (>= 16_384)
	let s_utf8 = "🦀🚀".repeat(40); // multi-byte UTF-8, 2-byte QUIC length

	let vec_strings = vec![
		s_short.clone(),
		s_medium.clone(),
		s_large.clone(),
		s_utf8.clone(),
	];
	let vec_bytes = assert_roundtrip_with_len(&vec_strings);

	for (i, expected) in vec_strings.iter().enumerate() {
		assert_eq!(
			deserialize_vec_element::<String>(&vec_bytes, i).as_deref(),
			Ok(expected.as_str())
		);
	}
	assert_eq!(
		deserialize_vec_element::<String>(&vec_bytes, 4),
		Err(BinError::IndexOutOfBounds { index: 4, len: 4 })
	);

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

	// Exhaustively exercise all short string lengths 0..=63 (all_short fast path)
	// and mixed short + >=64 lengths (general path with <=32 inline copy).
	let all_short: Vec<String> = (0..64)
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
	assert_roundtrip_with_len(&mixed);
}

#[test]
fn deserialize_vec_element_across_all_sequence_algorithms() {
	// ByteSequenceAlgorithm
	let b_vec = vec![10u8, 20, 30, 40];
	let b_bytes = b_vec.to_bytes();
	assert_eq!(
		<ByteSequenceAlgorithm as BinarySequenceAlgorithm<u8>>::deserialize_element(
			&b_bytes, 0, 2
		),
		Ok(30)
	);
	assert_eq!(
		deserialize_vec_element::<u8>(&b_bytes, 4),
		Err(BinError::IndexOutOfBounds { index: 4, len: 4 })
	);

	// FixedSequenceAlgorithm
	let f_vec = vec![100u32, 200, 300];
	let f_bytes = f_vec.to_bytes();
	assert_eq!(
		<FixedSequenceAlgorithm as BinarySequenceAlgorithm<u32>>::deserialize_element(
			&f_bytes, 0, 1
		),
		Ok(200)
	);
	assert_eq!(
		deserialize_vec_element::<u32>(&f_bytes, 3),
		Err(BinError::IndexOutOfBounds { index: 3, len: 3 })
	);

	// ScanningSequenceAlgorithm
	let s_vec = vec![None, Some(42u32), Some(99)];
	let s_bytes = s_vec.to_bytes();
	assert_eq!(
		<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<Option<u32>>>::deserialize_element(
			&s_bytes, 0, 2
		),
		Ok(Some(99))
	);
	assert_eq!(
		deserialize_vec_element::<Option<u32>>(&s_bytes, 3),
		Err(BinError::IndexOutOfBounds { index: 3, len: 3 })
	);

	// StringCollectionAlgorithm
	let str_vec = vec![String::from("zero"), String::from("one")];
	let str_bytes = str_vec.to_bytes();
	assert_eq!(
		<StringCollectionAlgorithm as BinarySequenceAlgorithm<String>>::deserialize_element(
			&str_bytes, 0, 1
		),
		Ok(String::from("one"))
	);
}

#[test]
fn zero_length_arrays_and_region_errors() {
	let empty_u32: [u32; 0] = [];
	assert_eq!(<[u32; 0] as BinSerialize>::FIXED_WIDTH, Some(0));
	assert!(assert_roundtrip_with_len(&empty_u32).is_empty());

	let empty_bool: [bool; 0] = [];
	assert_eq!(<[bool; 0] as BinSerialize>::FIXED_WIDTH, Some(0));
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
	assert!(format!("{promise:?}").contains("BinDeserializePromise"));
	assert_eq!(promise.wait(), Ok(payload.clone()));

	// Test try_take() followed by empty try_take() and canceled wait()
	let mut promise =
		spawn_deserialize_range::<Vec<String>>(arc_bytes, 5..5 + encoded.len());
	let result = loop {
		if let Some(res) = promise.try_take() {
			break res;
		}
		std::thread::yield_now();
	};
	assert_eq!(result, Ok(payload));
	assert_eq!(promise.try_take(), None);
	assert_eq!(promise.wait(), Err(BinError::PromiseCanceled));
}

#[derive(Debug, PartialEq, BinSerialize, BinReflect)]
struct TupleReflected(u32, String);

#[derive(Debug, PartialEq, BinSerialize, BinReflect)]
struct UnitReflected;

#[derive(Debug, PartialEq, BinSerialize, BinReflect)]
enum EnumReflected {
	Empty,
	Value(u32),
}

#[test]
fn reflect_tuple_unit_and_error_paths() {
	assert_eq!(TupleReflected::field_count(), 2);
	assert_eq!(TupleReflected::field_name(0), Some("0"));
	assert_eq!(TupleReflected::field_name(1), Some("1"));
	assert_eq!(TupleReflected::field_name(2), None);
	assert_eq!(TupleReflected::field_type_name(0), Some("u32"));
	assert_eq!(TupleReflected::field_type_name(2), None);

	let mut tuple = TupleReflected(7, String::from("seven"));
	assert_eq!(tuple.active_variant(), None);
	let mut buf = Vec::new();
	tuple.get_field(1, &mut buf).unwrap();
	assert_eq!(from_bytes::<String>(&buf), Ok(String::from("seven")));
	tuple.set_field(0, &99u32.to_bytes()).unwrap();
	assert_eq!(tuple.0, 99);
	assert_eq!(
		tuple.get_field(2, &mut buf),
		Err(BinReflectError::InvalidField { index: 2 })
	);
	assert_eq!(
		tuple.set_field(2, &[]),
		Err(BinReflectError::InvalidField { index: 2 })
	);
	assert!(matches!(
		tuple.set_field(0, &[1, 2]),
		Err(BinReflectError::Deserialize(BinError::UnexpectedEof { .. }))
	));

	assert_eq!(UnitReflected::field_count(), 0);
	assert_eq!(UnitReflected::field_name(0), None);
	let mut unit = UnitReflected;
	assert_eq!(
		unit.get_field(0, &mut buf),
		Err(BinReflectError::InvalidField { index: 0 })
	);
	assert_eq!(
		unit.set_field(0, &[]),
		Err(BinReflectError::InvalidField { index: 0 })
	);

	let mut e = EnumReflected::Empty;
	assert_eq!(e.active_variant(), Some(0));
	assert_eq!(
		e.get_field(1, &mut buf),
		Err(BinReflectError::InactiveVariant { index: 1 })
	);
	e.set_field(1, &42u32.to_bytes()).unwrap();
	assert_eq!(e, EnumReflected::Value(42));
	assert_eq!(e.active_variant(), Some(1));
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
	assert_eq!(
		from_bytes_par::<OuterPar>(&bad),
		Err(BinError::InvalidValue {
			type_name: "NonZeroU64",
			detail: "value must be non-zero",
		})
	);

	// Trailing bytes rejected by from_bytes_par.
	let mut trailing = bytes;
	trailing.push(0xFF);
	assert_eq!(
		from_bytes_par::<OuterPar>(&trailing),
		Err(BinError::TrailingBytes(1))
	);
}

#[test]
fn deserialize_par_propagates_through_all_std_containers() {
	use std::ops::{Range, RangeFrom, RangeInclusive, RangeTo, RangeToInclusive};
	use std::sync::atomic::{AtomicUsize, Ordering};

	static SEQ_CALLS: AtomicUsize = AtomicUsize::new(0);
	static PAR_CALLS: AtomicUsize = AtomicUsize::new(0);

	#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
	struct TrackedPar(u32);

	impl BinSerialize for TrackedPar {
		type DeserTarget = Self;
		type ArrayAlgorithm<const N: usize> = bin_serialize::StandardArrayAlgorithm;
		type SequenceAlgorithm = ScanningSequenceAlgorithm;
		const FIXED_WIDTH: Option<usize> = None;

		fn serialize(&self, buffer: &mut Vec<u8>) {
			self.0.serialize(buffer);
		}

		fn serialized_len(&self) -> usize {
			4
		}

		fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
			u32::serialized_len_at(bytes, offset)
		}

		fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
			SEQ_CALLS.fetch_add(1, Ordering::Relaxed);
			Ok(Self(u32::deserialize(reader)?))
		}

		fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self> {
			PAR_CALLS.fetch_add(1, Ordering::Relaxed);
			Ok(Self(u32::deserialize(reader)?))
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq)]
	struct TrackedFixedPar(u32);

	impl BinSerialize for TrackedFixedPar {
		type DeserTarget = Self;
		type ArrayAlgorithm<const N: usize> = bin_serialize::StandardArrayAlgorithm;
		type SequenceAlgorithm = FixedSequenceAlgorithm;
		const FIXED_WIDTH: Option<usize> = Some(4);

		fn serialize(&self, buffer: &mut Vec<u8>) {
			self.0.serialize(buffer);
		}

		fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
			SEQ_CALLS.fetch_add(1, Ordering::Relaxed);
			Ok(Self(u32::deserialize(reader)?))
		}

		fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
			self.0.encode_region(destination)
		}

		fn decode_region(bytes: &[u8]) -> BinResult<Self> {
			SEQ_CALLS.fetch_add(1, Ordering::Relaxed);
			Ok(Self(u32::decode_region(bytes)?))
		}

		fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self> {
			PAR_CALLS.fetch_add(1, Ordering::Relaxed);
			Ok(Self(u32::deserialize(reader)?))
		}
	}

	let check = |expected_par: usize, f: &dyn Fn()| {
		SEQ_CALLS.store(0, Ordering::Relaxed);
		PAR_CALLS.store(0, Ordering::Relaxed);
		f();
		assert_eq!(SEQ_CALLS.load(Ordering::Relaxed), 0);
		assert_eq!(PAR_CALLS.load(Ordering::Relaxed), expected_par);
	};

	check(1, &|| {
		let v = Some(TrackedPar(1));
		assert_eq!(from_bytes_par::<Option<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(1, &|| {
		let v: Result<TrackedPar, TrackedPar> = Ok(TrackedPar(2));
		assert_eq!(
			from_bytes_par::<Result<TrackedPar, TrackedPar>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(1, &|| {
		let v: Result<TrackedPar, TrackedPar> = Err(TrackedPar(3));
		assert_eq!(
			from_bytes_par::<Result<TrackedPar, TrackedPar>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(1, &|| {
		let v = Box::new(TrackedPar(4));
		assert_eq!(from_bytes_par::<Box<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(1, &|| {
		let v = Arc::new(TrackedPar(5));
		assert_eq!(from_bytes_par::<Arc<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(1, &|| {
		let v = Rc::new(TrackedPar(6));
		assert_eq!(from_bytes_par::<Rc<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = vec![TrackedPar(7), TrackedPar(8)];
		assert_eq!(from_bytes_par::<Vec<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = vec![TrackedFixedPar(9), TrackedFixedPar(10)];
		assert_eq!(from_bytes_par::<Vec<TrackedFixedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = [TrackedPar(11), TrackedPar(12)];
		assert_eq!(from_bytes_par::<[TrackedPar; 2]>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = vec![[TrackedFixedPar(13), TrackedFixedPar(14)]];
		assert_eq!(
			from_bytes_par::<Vec<[TrackedFixedPar; 2]>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(2, &|| {
		let v: Cow<'static, [TrackedPar]> =
			Cow::Owned(vec![TrackedPar(15), TrackedPar(16)]);
		assert_eq!(
			from_bytes_par::<Cow<'static, [TrackedPar]>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(2, &|| {
		let v: Box<[TrackedPar]> =
			vec![TrackedPar(17), TrackedPar(18)].into_boxed_slice();
		assert_eq!(from_bytes_par::<Box<[TrackedPar]>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v: Arc<[TrackedPar]> = Arc::from(vec![TrackedPar(19), TrackedPar(20)]);
		assert_eq!(from_bytes_par::<Arc<[TrackedPar]>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v: Rc<[TrackedPar]> = Rc::from(vec![TrackedPar(21), TrackedPar(22)]);
		assert_eq!(from_bytes_par::<Rc<[TrackedPar]>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = VecDeque::from([TrackedPar(23), TrackedPar(24)]);
		assert_eq!(from_bytes_par::<VecDeque<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = LinkedList::from([TrackedPar(25), TrackedPar(26)]);
		assert_eq!(
			from_bytes_par::<LinkedList<TrackedPar>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(2, &|| {
		let mut v = HashMap::new();
		v.insert(TrackedPar(27), TrackedPar(28));
		assert_eq!(
			from_bytes_par::<HashMap<TrackedPar, TrackedPar>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(2, &|| {
		let mut v = BTreeMap::new();
		v.insert(TrackedPar(29), TrackedPar(30));
		assert_eq!(
			from_bytes_par::<BTreeMap<TrackedPar, TrackedPar>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(2, &|| {
		let v = HashSet::from([TrackedPar(31), TrackedPar(32)]);
		assert_eq!(from_bytes_par::<HashSet<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = BTreeSet::from([TrackedPar(33), TrackedPar(34)]);
		assert_eq!(from_bytes_par::<BTreeSet<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = TrackedPar(35)..TrackedPar(36);
		assert_eq!(from_bytes_par::<Range<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(2, &|| {
		let v = TrackedPar(37)..=TrackedPar(38);
		assert_eq!(
			from_bytes_par::<RangeInclusive<TrackedPar>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(1, &|| {
		let v = TrackedPar(39)..;
		assert_eq!(
			from_bytes_par::<RangeFrom<TrackedPar>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(1, &|| {
		let v = ..TrackedPar(40);
		assert_eq!(from_bytes_par::<RangeTo<TrackedPar>>(&to_bytes(&v)), Ok(v));
	});
	check(1, &|| {
		let v = ..=TrackedPar(41);
		assert_eq!(
			from_bytes_par::<RangeToInclusive<TrackedPar>>(&to_bytes(&v)),
			Ok(v)
		);
	});
	check(3, &|| {
		let v = (TrackedPar(42), TrackedPar(43), TrackedPar(44));
		assert_eq!(
			from_bytes_par::<(TrackedPar, TrackedPar, TrackedPar)>(&to_bytes(&v)),
			Ok(v)
		);
	});
}

#[test]
fn default_serialized_len_uses_fixed_width_fast_path() {
	#[derive(Debug, PartialEq)]
	struct MinimalFixed(u32);

	impl BinSerialize for MinimalFixed {
		type DeserTarget = Self;
		type ArrayAlgorithm<const N: usize> = bin_serialize::StandardArrayAlgorithm;
		type SequenceAlgorithm = FixedSequenceAlgorithm;
		const FIXED_WIDTH: Option<usize> = Some(4);

		fn serialize(&self, _buffer: &mut Vec<u8>) {
			panic!(
				"serialized_len should not call serialize when FIXED_WIDTH is Some"
			);
		}

		fn deserialize(_reader: &mut BinReader<'_>) -> BinResult<Self> {
			panic!(
				"serialized_len_at should not call deserialize when FIXED_WIDTH is Some"
			);
		}
	}

	assert_eq!(MinimalFixed(7).serialized_len(), 4);
	assert_eq!(MinimalFixed::serialized_len_at(&[0, 1, 2, 3], 0), Ok(4));
	assert_eq!(
		MinimalFixed::serialized_len_at(&[0, 1, 2], 0),
		Err(BinError::UnexpectedEof {
			needed: 4,
			remaining: 3,
		})
	);
}

#[test]
fn primitive_sequence_and_adaptive_array_sequences_round_trip() {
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

	// AdaptiveSequenceAlgorithm on fixed-width and variable-width arrays.
	let fixed_vecs: Vec<[f32; 3]> = vec![[1.0, 2.0, 3.0], [-4.5, 0.0, 9.25]];
	let fixed_bytes = assert_roundtrip_with_len(&fixed_vecs);
	assert_eq!(
		deserialize_vec_element::<[f32; 3]>(&fixed_bytes, 1),
		Ok([-4.5, 0.0, 9.25])
	);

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
	let var_bytes = assert_roundtrip_with_len(&var_vecs);
	assert_eq!(
		deserialize_vec_element::<[String; 2]>(&var_bytes, 1),
		Ok([String::from(""), String::from("日本語テスト")])
	);

	// StandardArrayAlgorithm encode_region/decode_region for fixed & variable arrays.
	let arr_fixed = [10u32, 20u32, 30u32];
	let mut fixed_reg = vec![0u8; 12];
	arr_fixed.encode_region(&mut fixed_reg).unwrap();
	assert_eq!(<[u32; 3]>::decode_region(&fixed_reg), Ok(arr_fixed));
	assert_eq!(
		arr_fixed.encode_region(&mut [0u8; 8]),
		Err(BinError::InvalidRegionLength {
			expected: 12,
			actual: 8,
		})
	);

	let arr_var = [Some(String::from("hi")), None];
	let var_reg_len = arr_var.serialized_len();
	let mut var_reg = vec![0u8; var_reg_len];
	arr_var.encode_region(&mut var_reg).unwrap();
	assert_eq!(
		<[Option<String>; 2]>::decode_region(&var_reg),
		Ok(arr_var.clone())
	);
	var_reg.push(0);
	assert_eq!(
		<[Option<String>; 2]>::decode_region(&var_reg),
		Err(BinError::InvalidRegionLength {
			expected: var_reg_len,
			actual: var_reg_len + 1,
		})
	);

	// StringCollectionAlgorithm: empty, all-short, mixed short+long, multi-byte UTF-8.
	assert_roundtrip_with_len(&Vec::<String>::new());
	let short_only: Vec<String> = (0..100).map(|i| format!("s-{i}")).collect();
	assert_roundtrip_with_len(&short_only);
	let mixed_strings = vec![
		String::new(),
		String::from("short"),
		"x".repeat(63),
		"y".repeat(64),
		"Zażółć gęślą jaźń — こんにちは世界".repeat(4),
	];
	assert_roundtrip_with_len(&mixed_strings);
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

impl BinSerialize for ManualFixedNonZero {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = bin_serialize::StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(4);

	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.0.serialize(buffer);
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		let value = u32::deserialize(reader)?;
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
fn validated_fixed_sequence_modes_and_error_positions() {
	// 1. ValidateFirst struct with Drop skipped field, bool, NonZero, [char; 2], Duration.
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
	let elem_width = FixedWithDropSkip::FIXED_WIDTH.unwrap();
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
		Err(BinError::InvalidValue {
			type_name: "NonZeroU32",
			..
		})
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
		Err(BinError::InvalidValue {
			type_name: "Duration",
			..
		})
	));

	// 2. width == 1 (Vec<bool>) happy path and first-invalid error reporting.
	let bools = vec![true, false, true, true, false, false, true, false, true];
	let bool_bytes = assert_roundtrip_with_len(&bools);
	let mut bad_bools = bool_bytes.clone();
	bad_bools[1 + 3] = 7;
	bad_bools[1 + 7] = 9;
	assert_eq!(
		from_bytes::<Vec<bool>>(&bad_bools),
		Err(BinError::InvalidBool(7))
	);

	// 3. Manual BinSerialize without VALIDATED_REGION_MODE override (Unsupported fallback),
	// both standalone and embedded inside a derived fixed struct.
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
	// Valid ASCII across every length 0..=40 (covers 0, 1..=3, 4..=8, 9..=16, 17..=31, 32+).
	for len in 0..=40usize {
		let s: String = (0..len).map(|i| (b'a' + (i % 26) as u8) as char).collect();
		assert_roundtrip_with_len(&s);
	}

	// Valid embedded/trailing NUL bytes and multi-byte UTF-8 across the 16-byte boundary.
	let sixteen_nuls = "\0".repeat(16);
	let valid_samples = [
		"",
		"\0",
		"a\0",
		"\0\0\0\0",
		"abc\0def\0",
		sixteen_nuls.as_str(),
		"é",
		"€",
		"🦀",
		"a🦀b",
		"éééééééé",     // 16 bytes (8 x 2-byte)
		"🦀🦀🦀🦀",     // 16 bytes (4 x 4-byte)
		"🦀🦀🦀🦀a",    // 17 bytes
		"€€€€€a",       // 16 bytes (5 x 3-byte + 1)
		"Zażółć gęślą", // 16 bytes
		"Zażółć gęślą jaźń",
	];
	for sample in valid_samples {
		let owned = String::from(sample);
		assert_roundtrip_with_len(&owned);
	}

	// Invalid UTF-8 sequences (lone continuation, overlong, surrogate, truncated 2/3/4-byte)
	// placed at every prefix length so the bad tail lands across 1..=16 and 17..=35.
	let invalid_tails: &[&[u8]] = &[
		&[0x80],             // lone continuation
		&[0xFF],             // invalid byte
		&[0xC0, 0x80],       // overlong NUL
		&[0xED, 0xA0, 0x80], // UTF-16 surrogate half
		&[0xC3],             // truncated 2-byte
		&[0xE2, 0x82],       // truncated 3-byte
		&[0xF0, 0x9F, 0x98], // truncated 4-byte
	];
	for prefix_len in 0..=32usize {
		for tail in invalid_tails {
			let mut raw = Vec::with_capacity(1 + prefix_len + tail.len());
			raw.push((prefix_len + tail.len()) as u8);
			raw.resize(1 + prefix_len, b'x');
			raw.extend_from_slice(tail);
			assert_eq!(
				from_bytes::<String>(&raw),
				Err(BinError::InvalidUtf8),
				"expected InvalidUtf8 for prefix_len={prefix_len}, tail={tail:02x?}",
			);
		}
	}
}
