#![allow(dead_code)]

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use bin_serialize::{BinSerialize, from_bytes, to_bytes};
use serde::{Deserialize, Serialize};

pub const BINCODE_VARINT: bincode::config::Configuration =
	bincode::config::standard();
pub const BINCODE_FIXED: bincode::config::Configuration<
	bincode::config::LittleEndian,
	bincode::config::Fixint,
> = bincode::config::standard().with_fixed_int_encoding();

/// Deterministic SplitMix64 PRNG so high-entropy datasets are reproducible
/// across runs without external RNG dependencies.
#[derive(Clone)]
pub struct SplitMix64 {
	state: u64,
}

impl SplitMix64 {
	pub const fn new(seed: u64) -> Self {
		Self { state: seed }
	}

	pub fn next_u64(&mut self) -> u64 {
		self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
		let mut z = self.state;
		z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
		z ^ (z >> 31)
	}

	pub fn next_u32(&mut self) -> u32 {
		(self.next_u64() >> 32) as u32
	}

	pub fn next_f32(&mut self) -> f32 {
		let bits = self.next_u32();
		// Avoid NaN so `PartialEq` round-trip assertions hold.
		let normalized = (bits >> 8) as f32 / ((1u32 << 24) as f32);
		(normalized - 0.5) * 2048.0
	}

	pub fn next_ascii_string(&mut self, len: usize) -> String {
		const ALPHABET: &[u8] =
			b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
		let mut out = Vec::with_capacity(len);
		for _ in 0..len {
			let idx = (self.next_u64() as usize) & 63;
			out.push(ALPHABET[idx]);
		}
		String::from_utf8(out).expect("ASCII alphabet is valid UTF-8")
	}
}

// ---------------------------------------------------------------------------
// rkyv helpers
// ---------------------------------------------------------------------------

pub fn rkyv_to_bytes<T>(value: &T) -> rkyv::util::AlignedVec
where
	T: for<'a> rkyv::Serialize<
			rkyv::api::high::HighSerializer<
				rkyv::util::AlignedVec,
				rkyv::ser::allocator::ArenaHandle<'a>,
				rkyv::rancor::Error,
			>,
		>,
{
	rkyv::to_bytes::<rkyv::rancor::Error>(value).expect("rkyv encode")
}

pub fn rkyv_to_bytes_in<T>(
	value: &T,
	buffer: &mut rkyv::util::AlignedVec,
	arena: &mut rkyv::ser::allocator::Arena,
) where
	T: for<'a> rkyv::Serialize<
			rkyv::api::high::HighSerializer<
				&'a mut rkyv::util::AlignedVec,
				rkyv::ser::allocator::ArenaHandle<'a>,
				rkyv::rancor::Error,
			>,
		>,
{
	buffer.clear();
	let _ = rkyv::api::high::to_bytes_in_with_alloc::<_, _, rkyv::rancor::Error>(
		value,
		buffer,
		arena.acquire(),
	)
	.expect("rkyv reused-buffer encode");
}

pub fn rkyv_access<T>(bytes: &[u8]) -> &rkyv::Archived<T>
where
	T: rkyv::Archive,
	T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
			rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
		>,
{
	rkyv::access::<rkyv::Archived<T>, rkyv::rancor::Error>(bytes)
		.expect("rkyv access")
}

pub fn rkyv_try_access<T>(
	bytes: &[u8],
) -> Result<&rkyv::Archived<T>, rkyv::rancor::Error>
where
	T: rkyv::Archive,
	T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
			rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
		>,
{
	rkyv::access::<rkyv::Archived<T>, rkyv::rancor::Error>(bytes)
}

pub fn rkyv_access_unchecked<T>(bytes: &[u8]) -> &rkyv::Archived<T>
where
	T: rkyv::Archive,
{
	// SAFETY: callers only invoke this on trusted, aligned buffers produced by
	// `rkyv_to_bytes::<T>`.
	unsafe { rkyv::access_unchecked::<rkyv::Archived<T>>(bytes) }
}

pub fn rkyv_from_bytes<T>(bytes: &[u8]) -> T
where
	T: rkyv::Archive,
	T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
			rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
		> + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
	rkyv::from_bytes::<T, rkyv::rancor::Error>(bytes).expect("rkyv decode")
}

// ---------------------------------------------------------------------------
// Wire-size reporting & round-trip verification
// ---------------------------------------------------------------------------

pub fn should_print_summary() -> bool {
	!std::env::args().any(|arg| {
		matches!(
			arg.as_str(),
			"--list" | "-h" | "--help" | "--version" | "-V"
		)
	})
}

pub fn print_wire_sizes(title: &str, sizes: &[(&str, usize)]) {
	if !should_print_summary() || sizes.is_empty() {
		return;
	}
	let min_bytes = sizes
		.iter()
		.map(|(_, bytes)| *bytes)
		.min()
		.unwrap_or(1)
		.max(1);
	eprintln!("\n[wire sizes] {title}");
	for (label, bytes) in sizes {
		let ratio = *bytes as f64 / min_bytes as f64;
		eprintln!("  {label:<24} {bytes:>10} B  ({ratio:>5.2}x min)");
	}
}

pub fn verify_all_round_trip<T>(value: &T)
where
	T: PartialEq
		+ std::fmt::Debug
		+ BinSerialize<DeserTarget = T>
		+ bincode::Encode
		+ bincode::Decode<()>
		+ bitcode::Encode
		+ for<'a> bitcode::Decode<'a>
		+ Serialize
		+ for<'de> Deserialize<'de>
		+ rkyv::Archive
		+ for<'a> rkyv::Serialize<
			rkyv::api::high::HighSerializer<
				rkyv::util::AlignedVec,
				rkyv::ser::allocator::ArenaHandle<'a>,
				rkyv::rancor::Error,
			>,
		>,
	T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
			rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
		> + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
	let bs = to_bytes(value).expect("bin-serialize encode");
	assert_eq!(&from_bytes::<T>(&bs).expect("bin-serialize decode"), value);

	let bc = bitcode::encode(value);
	assert_eq!(&bitcode::decode::<T>(&bc).expect("bitcode decode"), value);

	let binc_v = bincode::encode_to_vec(value, BINCODE_VARINT).expect("bincode var");
	assert_eq!(
		&bincode::decode_from_slice::<T, _>(&binc_v, BINCODE_VARINT)
			.expect("bincode var decode")
			.0,
		value
	);

	let binc_f = bincode::encode_to_vec(value, BINCODE_FIXED).expect("bincode fix");
	assert_eq!(
		&bincode::decode_from_slice::<T, _>(&binc_f, BINCODE_FIXED)
			.expect("bincode fix decode")
			.0,
		value
	);

	let pc = postcard::to_stdvec(value).expect("postcard encode");
	assert_eq!(
		&postcard::from_bytes::<T>(&pc).expect("postcard decode"),
		value
	);

	let rk = rkyv_to_bytes(value);
	assert_eq!(&rkyv_from_bytes::<T>(&rk), value);
}

/// Round-trip verification for recursive types (which `bitcode`'s
/// compile-time encoder tree cannot derive).
pub fn verify_recursive_round_trip<T>(value: &T)
where
	T: PartialEq
		+ std::fmt::Debug
		+ BinSerialize<DeserTarget = T>
		+ bincode::Encode
		+ bincode::Decode<()>
		+ Serialize
		+ for<'de> Deserialize<'de>
		+ rkyv::Archive
		+ for<'a> rkyv::Serialize<
			rkyv::api::high::HighSerializer<
				rkyv::util::AlignedVec,
				rkyv::ser::allocator::ArenaHandle<'a>,
				rkyv::rancor::Error,
			>,
		>,
	T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
			rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
		> + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
	let bs = to_bytes(value).expect("bin-serialize encode");
	assert_eq!(&from_bytes::<T>(&bs).expect("bin-serialize decode"), value);

	let binc_f = bincode::encode_to_vec(value, BINCODE_FIXED).expect("bincode fix");
	assert_eq!(
		&bincode::decode_from_slice::<T, _>(&binc_f, BINCODE_FIXED)
			.expect("bincode fix decode")
			.0,
		value
	);

	let pc = postcard::to_stdvec(value).expect("postcard encode");
	assert_eq!(
		&postcard::from_bytes::<T>(&pc).expect("postcard decode"),
		value
	);

	let rk = rkyv_to_bytes(value);
	assert_eq!(&rkyv_from_bytes::<T>(&rk), value);
}

// ---------------------------------------------------------------------------
// Core shared types
// ---------------------------------------------------------------------------

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
#[bin_serialize(fixed)]
pub struct FixedMessage {
	pub id: u32,
	pub timestamp: u64,
	pub value: f32,
	pub enabled: bool,
}

/// Exact same fields as `FixedMessage`, intentionally WITHOUT
/// `#[bin_serialize(fixed)]` to expose the silent fallback to
/// `ScanningSequenceAlgorithm`.
#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct UnmarkedFixedMessage {
	pub id: u32,
	pub timestamp: u64,
	pub value: f32,
	pub enabled: bool,
}

/// Pure POD, naturally aligned 16-byte struct with NO `bool`/`char`/`NonZero`
/// (`ValidatedRegionMode::Infallible`), compatible with `zerocopy` for
/// hardware-ceiling comparison.
#[repr(C)]
#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
	zerocopy::IntoBytes,
	zerocopy::FromBytes,
	zerocopy::Immutable,
	zerocopy::KnownLayout,
)]
#[bin_serialize(fixed)]
pub struct PodMessage {
	pub timestamp: u64,
	pub id: u32,
	pub value: f32,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct ComplexMessage {
	pub id: u64,
	pub name: String,
	pub samples: Vec<u16>,
	pub interesting_value: u32,
	pub enabled: bool,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
#[bin_serialize(fixed)]
pub struct BoolFlags {
	pub flags: [bool; 16],
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
#[bin_serialize(fixed)]
pub struct SmallCounters {
	pub user_id: u32,
	pub sequence: u64,
	pub retries: u16,
	pub status: u8,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct SparseRecord {
	pub id: u32,
	pub owner: Option<u32>,
	pub note: Option<String>,
	pub checksum: Option<u64>,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct RepeatedStrings {
	pub region: String,
	pub kind: String,
	pub value: u32,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct SmallPacket {
	pub session_id: u64,
	pub seq: u32,
	pub channel: u16,
	pub flags: u8,
	pub ack: bool,
	pub topic: String,
	pub payload: Vec<u8>,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct LateTailMessage {
	pub id: u64,
	pub records: Vec<SparseRecord>,
	pub metrics: HashMap<String, Vec<u32>>,
	pub tail_tag: String,
	pub tail_checksum: u64,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct WideStruct {
	pub f0: u64,
	pub f1: u64,
	pub f2: u32,
	pub f3: u32,
	pub f4: f64,
	pub f5: f32,
	pub f6: u16,
	pub f7: u8,
	pub f8: bool,
	pub f9: [bool; 8],
	pub s0: String,
	pub s1: String,
	pub s2: String,
	pub v0: Vec<u32>,
	pub v1: Vec<u16>,
	pub v2: Vec<u8>,
	pub opt0: Option<u64>,
	pub opt1: Option<String>,
	pub tail_a: String,
	pub tail_b: String,
}

/// Owned log frame for `bin-serialize` (where `Cow<'a, str>` always decodes
/// to `Cow::Owned`) vs `BorrowedLogFrame<'de>` for zero-alloc `postcard` decode.
#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct OwnedLogFrame {
	pub timestamp_ns: u64,
	pub status: u16,
	pub method: String,
	pub path: String,
	pub user_agent: String,
	pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, BinSerialize)]
pub struct CowLogFrame<'a> {
	pub timestamp_ns: u64,
	pub status: u16,
	pub method: Cow<'a, str>,
	pub path: Cow<'a, str>,
	pub user_agent: Cow<'a, str>,
	pub body: Cow<'a, [u8]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BorrowedLogFrame<'a> {
	pub timestamp_ns: u64,
	pub status: u16,
	pub method: &'a str,
	pub path: &'a str,
	pub user_agent: &'a str,
	#[serde(with = "serde_bytes_slice")]
	pub body: &'a [u8],
}

mod serde_bytes_slice {
	use serde::{Deserializer, Serializer};

	pub fn serialize<S: Serializer>(
		bytes: &[u8],
		serializer: S,
	) -> Result<S::Ok, S::Error> {
		serializer.serialize_bytes(bytes)
	}

	pub fn deserialize<'de, D: Deserializer<'de>>(
		deserializer: D,
	) -> Result<&'de [u8], D::Error> {
		struct Visitor;
		impl<'de> serde::de::Visitor<'de> for Visitor {
			type Value = &'de [u8];

			fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				f.write_str("a borrowed byte slice")
			}

			fn visit_borrowed_bytes<E>(self, v: &'de [u8]) -> Result<Self::Value, E> {
				Ok(v)
			}
		}
		deserializer.deserialize_bytes(Visitor)
	}
}

#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	Eq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub enum SmallEnum {
	Idle,
	Move,
	Jump,
	Attack,
	Defend,
	Cast,
	Interact,
	Die,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub enum EventItem {
	Heartbeat(u32),
	Move { entity: u32, x: f32, y: f32 },
	Damage { src: u32, dst: u32, amount: u16 },
	Chat { sender: u32, text: String },
	Disconnect,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct BlobRecord {
	pub id: u32,
	pub data: Vec<u8>,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct SingleStringRow {
	pub id: u32,
	pub text: String,
}

/// 20-field fixed-width POD struct (112 bytes, zero padding) to stress
/// AoS<->SoA transpose, cache/TLB stream limits, and multi-pass DRAM reads.
#[repr(C)]
#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
	zerocopy::IntoBytes,
	zerocopy::FromBytes,
	zerocopy::Immutable,
	zerocopy::KnownLayout,
)]
#[bin_serialize(fixed)]
pub struct WideFixed20 {
	pub u0: u64,
	pub u1: u64,
	pub u2: u64,
	pub u3: u64,
	pub u4: u64,
	pub u5: u64,
	pub u6: u64,
	pub u7: u64,
	pub i0: u32,
	pub i1: u32,
	pub i2: u32,
	pub i3: u32,
	pub i4: u32,
	pub i5: u32,
	pub f0: f32,
	pub f1: f32,
	pub f2: f32,
	pub f3: f32,
	pub f4: f32,
	pub f5: f32,
}

/// Small mixed struct for testing framing overhead of tiny nested `Vec<Vec<T>>`.
#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct TinyRow {
	pub id: u32,
	pub tag: u16,
	pub active: bool,
	pub label: String,
}

// ---------------------------------------------------------------------------
// Macro-dataset schemas
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
	zerocopy::IntoBytes,
	zerocopy::FromBytes,
	zerocopy::Immutable,
	zerocopy::KnownLayout,
)]
#[bin_serialize(fixed)]
pub struct MeshVertex {
	pub pos: [f32; 3],
	pub norm: [f32; 3],
	pub uv: [f32; 2],
}

#[repr(C)]
#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
	zerocopy::IntoBytes,
	zerocopy::FromBytes,
	zerocopy::Immutable,
	zerocopy::KnownLayout,
)]
#[bin_serialize(fixed)]
pub struct MeshTriangle {
	pub v0: MeshVertex,
	pub v1: MeshVertex,
	pub v2: MeshVertex,
}

#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	Eq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub enum HttpMethod {
	Get,
	Post,
	Put,
	Delete,
	Head,
	Options,
	Patch,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct AccessLogEntry {
	pub client_ip: [u8; 4],
	pub timestamp_ms: u64,
	pub method: HttpMethod,
	pub status: u16,
	pub latency_us: u32,
	pub bytes_sent: u64,
	pub path: String,
	pub user_agent: String,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct InventoryItem {
	pub item_id: u32,
	pub count: u16,
	pub durability: u16,
	pub custom_name: Option<String>,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct GameEntity {
	pub id: u64,
	pub pos: [f32; 3],
	pub vel: [f32; 3],
	pub flags: [bool; 16],
	pub health: f32,
	pub name: String,
	pub inventory: Vec<Option<InventoryItem>>,
	pub attrs: HashMap<String, i64>,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
pub struct GameWorldSnapshot {
	pub tick: u64,
	pub seed: u64,
	pub world_name: String,
	pub entities: Vec<GameEntity>,
	pub globals: BTreeMap<String, i64>,
}

/// Recursive AST (`bitcode` cannot derive recursive types due to its
/// associated-type encoder tree).
#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
#[rkyv(
	serialize_bounds(
		__S: rkyv::ser::Writer + rkyv::ser::Allocator,
		__S::Error: rkyv::rancor::Source,
	),
	deserialize_bounds(__D::Error: rkyv::rancor::Source),
	bytecheck(bounds(
		__C: rkyv::validation::ArchiveContext,
		__C::Error: rkyv::rancor::Source,
	)),
)]
pub enum JsonValue {
	Null,
	Bool(bool),
	Int(i64),
	Float(f64),
	Str(String),
	Array(#[rkyv(omit_bounds)] Vec<JsonValue>),
	Object(#[rkyv(omit_bounds)] BTreeMap<String, JsonValue>),
}

// ---------------------------------------------------------------------------
// Dataset generators
// ---------------------------------------------------------------------------

pub fn fixed_messages(count: usize) -> Vec<FixedMessage> {
	(0..count as u32)
		.map(|index| FixedMessage {
			id: index,
			timestamp: 1_700_000_000 + u64::from(index),
			value: index as f32 * 0.5,
			enabled: index % 2 == 0,
		})
		.collect()
}

pub fn unmarked_fixed_messages(count: usize) -> Vec<UnmarkedFixedMessage> {
	(0..count as u32)
		.map(|index| UnmarkedFixedMessage {
			id: index,
			timestamp: 1_700_000_000 + u64::from(index),
			value: index as f32 * 0.5,
			enabled: index % 2 == 0,
		})
		.collect()
}

pub fn pod_messages(count: usize) -> Vec<PodMessage> {
	(0..count as u32)
		.map(|index| PodMessage {
			timestamp: 1_700_000_000 + u64::from(index),
			id: index,
			value: index as f32 * 0.5,
		})
		.collect()
}

pub fn complex_message() -> ComplexMessage {
	ComplexMessage {
		id: 7,
		name: String::from("terrain-chunk-17"),
		samples: (0..1_024).map(|value| value % 251).collect(),
		interesting_value: 42,
		enabled: true,
	}
}

pub fn bool_flags(count: usize) -> Vec<BoolFlags> {
	(0..count)
		.map(|index| BoolFlags {
			flags: std::array::from_fn(|bit| (index >> (bit % 8)) & 1 == 1),
		})
		.collect()
}

pub fn small_counters(count: usize) -> Vec<SmallCounters> {
	(0..count as u32)
		.map(|index| SmallCounters {
			user_id: index % 127,
			sequence: 1_000 + u64::from(index % 64),
			retries: (index % 4) as u16,
			status: (index % 3) as u8,
		})
		.collect()
}

pub fn sparse_records(count: usize) -> Vec<SparseRecord> {
	(0..count as u32)
		.map(|index| SparseRecord {
			id: index,
			owner: (index % 16 == 0).then_some(index % 127),
			note: (index % 64 == 0).then(|| format!("event-{index}")),
			checksum: (index % 32 == 0).then_some(u64::from(index) * 17),
		})
		.collect()
}

pub fn repeated_strings(count: usize) -> Vec<RepeatedStrings> {
	(0..count as u32)
		.map(|index| RepeatedStrings {
			region: String::from(
				["eu-west", "us-east", "ap-south"][index as usize % 3],
			),
			kind: String::from(
				["combat", "trade", "crafting", "travel"][index as usize % 4],
			),
			value: index % 31,
		})
		.collect()
}

pub fn short_strings(count: usize) -> Vec<String> {
	(0..count)
		.map(|index| String::from(["eu-west", "us-east", "ap-south"][index % 3]))
		.collect()
}

pub fn long_ascii_strings(count: usize) -> Vec<String> {
	let payload = "abcdefghijklmnopqrstuvwxyz0123456789".repeat(16);
	(0..count)
		.map(|index| format!("{index:04}-{payload}"))
		.collect()
}

pub fn long_utf8_strings(count: usize) -> Vec<String> {
	let payload = "Zażółć gęślą jaźń — Καλημέρα κόσμε — こんにちは世界".repeat(8);
	(0..count)
		.map(|index| format!("{index:04}-{payload}"))
		.collect()
}

pub fn small_packet() -> SmallPacket {
	SmallPacket {
		session_id: 0x0123_4567_89ab_cdef,
		seq: 42_195,
		channel: 3,
		flags: 0b0101_0011,
		ack: true,
		topic: String::from("world.entity.pos"),
		payload: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
	}
}

pub fn late_tail_message() -> LateTailMessage {
	let mut metrics = HashMap::with_capacity(256);
	for i in 0..256u32 {
		metrics.insert(
			format!("metric.node.{i:03}.cpu"),
			vec![i, i + 1, i + 2, i + 3],
		);
	}
	LateTailMessage {
		id: 999_001,
		records: sparse_records(2_048),
		metrics,
		tail_tag: String::from("final-commit-sha-a1b2c3d4"),
		tail_checksum: 0xdead_beef_cafe_babe,
	}
}

pub fn wide_struct() -> WideStruct {
	wide_struct_at(0)
}

pub fn wide_struct_at(index: u64) -> WideStruct {
	WideStruct {
		f0: 101 + index,
		f1: 202 + index,
		f2: 303 + index as u32,
		f3: 404 + index as u32,
		f4: 3.141_592_65 + index as f64,
		f5: 2.718_28 + index as f32,
		f6: (606 + index) as u16,
		f7: (7 + index) as u8,
		f8: index % 2 == 0,
		f9: [true, false, true, true, false, false, true, false],
		s0: format!("service-gateway-eu-central-{}", index % 8),
		s1: format!("request-id-{index:08}-4d3e-11ef-8a9b"),
		s2: String::from("tenant-enterprise-tier"),
		v0: (0..32).map(|v| v + index as u32).collect(),
		v1: (0..64)
			.map(|v| ((v * 3) as u16).wrapping_add(index as u16))
			.collect(),
		v2: (0..128)
			.map(|v| ((v + index as usize) & 0xff) as u8)
			.collect(),
		opt0: (index % 2 == 0).then_some(9_001 + index),
		opt1: (index % 4 == 0).then(|| format!("optional-annotation-{index}")),
		tail_a: format!("tail-alpha-marker-{index}"),
		tail_b: format!("tail-beta-marker-{index}"),
	}
}

pub fn wide_structs(count: usize) -> Vec<WideStruct> {
	(0..count as u64).map(wide_struct_at).collect()
}

pub fn wide_fixed_20(count: usize) -> Vec<WideFixed20> {
	let mut rng = SplitMix64::new(0x20f1_ced0);
	(0..count)
		.map(|_| WideFixed20 {
			u0: rng.next_u64(),
			u1: rng.next_u64(),
			u2: rng.next_u64(),
			u3: rng.next_u64(),
			u4: rng.next_u64(),
			u5: rng.next_u64(),
			u6: rng.next_u64(),
			u7: rng.next_u64(),
			i0: rng.next_u32(),
			i1: rng.next_u32(),
			i2: rng.next_u32(),
			i3: rng.next_u32(),
			i4: rng.next_u32(),
			i5: rng.next_u32(),
			f0: rng.next_f32(),
			f1: rng.next_f32(),
			f2: rng.next_f32(),
			f3: rng.next_f32(),
			f4: rng.next_f32(),
			f5: rng.next_f32(),
		})
		.collect()
}

pub fn nested_tiny_vecs(outer: usize, inner: usize) -> Vec<Vec<TinyRow>> {
	(0..outer as u32)
		.map(|o| {
			(0..inner as u32)
				.map(|i| TinyRow {
					id: o * 16 + i,
					tag: ((o + i) % 32) as u16,
					active: (o + i) % 2 == 0,
					label: format!("k{i}"),
				})
				.collect()
		})
		.collect()
}

pub fn deep_nested_strings(d0: usize, d1: usize, d2: usize) -> Vec<Vec<Vec<String>>> {
	let mut rng = SplitMix64::new(0xdee9_5712);
	(0..d0)
		.map(|_| {
			(0..d1)
				.map(|_| (0..d2).map(|_| rng.next_ascii_string(14)).collect())
				.collect()
		})
		.collect()
}

pub fn random_event_stream(count: usize) -> Vec<EventItem> {
	let mut rng = SplitMix64::new(0xe7e0_7571);
	(0..count as u32)
		.map(|i| match rng.next_u64() % 5 {
			0 => EventItem::Heartbeat(i),
			1 => EventItem::Move {
				entity: i,
				x: rng.next_f32(),
				y: rng.next_f32(),
			},
			2 => EventItem::Damage {
				src: i,
				dst: i + 1,
				amount: (rng.next_u32() % 500) as u16,
			},
			3 => EventItem::Chat {
				sender: i,
				text: rng.next_ascii_string(12),
			},
			_ => EventItem::Disconnect,
		})
		.collect()
}

pub fn owned_log_frame() -> OwnedLogFrame {
	OwnedLogFrame {
		timestamp_ns: 1_730_000_000_123_456_789,
		status: 200,
		method: String::from("POST"),
		path: String::from("/api/v2/ingest/telemetry/batch?region=eu-west-1"),
		user_agent: String::from(
			"Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0",
		),
		body: vec![b'x'; 256],
	}
}

pub fn string_map(count: usize) -> HashMap<String, SparseRecord> {
	let mut map = HashMap::with_capacity(count);
	for i in 0..count as u32 {
		map.insert(
			format!("key-{i:06}"),
			SparseRecord {
				id: i,
				owner: (i % 8 == 0).then_some(i),
				note: (i % 16 == 0).then(|| format!("entry-{i}")),
				checksum: Some(u64::from(i) * 31),
			},
		);
	}
	map
}

pub fn btree_map(count: usize) -> BTreeMap<u64, SparseRecord> {
	let mut map = BTreeMap::new();
	for i in 0..count as u64 {
		map.insert(
			i * 7 + 3,
			SparseRecord {
				id: i as u32,
				owner: (i % 8 == 0).then_some(i as u32),
				note: (i % 16 == 0).then(|| format!("entry-{i}")),
				checksum: Some(i * 31),
			},
		);
	}
	map
}

pub fn mesh_triangles(count: usize) -> Vec<MeshTriangle> {
	let mut rng = SplitMix64::new(0x5eed_cafe);
	(0..count)
		.map(|_| {
			let mut mk = || MeshVertex {
				pos: [rng.next_f32(), rng.next_f32(), rng.next_f32()],
				norm: [rng.next_f32(), rng.next_f32(), rng.next_f32()],
				uv: [rng.next_f32(), rng.next_f32()],
			};
			MeshTriangle {
				v0: mk(),
				v1: mk(),
				v2: mk(),
			}
		})
		.collect()
}

pub fn access_logs(count: usize) -> Vec<AccessLogEntry> {
	const METHODS: [HttpMethod; 7] = [
		HttpMethod::Get,
		HttpMethod::Post,
		HttpMethod::Put,
		HttpMethod::Delete,
		HttpMethod::Head,
		HttpMethod::Options,
		HttpMethod::Patch,
	];
	const PATHS: [&str; 6] = [
		"/index.html",
		"/api/v1/users/profile",
		"/api/v1/search?q=serialization&page=2",
		"/assets/bundle.8f2a9c.js",
		"/healthz",
		"/api/v2/events/stream",
	];
	const AGENTS: [&str; 4] = [
		"curl/8.7.1",
		"Mozilla/5.0 (Windows NT 10.0; Win64; x64) Firefox/133.0",
		"Mozilla/5.0 (Macintosh; Intel Mac OS X 14_7) Safari/605.1.15",
		"Go-http-client/2.0",
	];
	const STATUSES: [u16; 5] = [200, 200, 204, 304, 404];
	let mut rng = SplitMix64::new(0x1095_1095);
	(0..count)
		.map(|i| {
			let r = rng.next_u64();
			AccessLogEntry {
				client_ip: [
					10,
					((r >> 8) & 0xff) as u8,
					((r >> 16) & 0xff) as u8,
					((r >> 24) & 0xff) as u8,
				],
				timestamp_ms: 1_730_000_000_000 + (i as u64) * 13,
				method: METHODS[(r as usize) % METHODS.len()],
				status: STATUSES[((r >> 3) as usize) % STATUSES.len()],
				latency_us: ((r >> 32) % 45_000) as u32,
				bytes_sent: (r >> 40) % 65_536,
				path: String::from(PATHS[((r >> 6) as usize) % PATHS.len()]),
				user_agent: String::from(AGENTS[((r >> 10) as usize) % AGENTS.len()]),
			}
		})
		.collect()
}

pub fn game_world_snapshot(entity_count: usize) -> GameWorldSnapshot {
	let mut rng = SplitMix64::new(0x6a3e_5a7e);
	let entities = (0..entity_count)
		.map(|i| {
			let inventory = (0..16)
				.map(|slot| {
					if (i + slot) % 3 == 0 {
						Some(InventoryItem {
							item_id: (rng.next_u32() % 500) + 1,
							count: ((rng.next_u32() % 64) + 1) as u16,
							durability: (rng.next_u32() % 1000) as u16,
							custom_name: ((i + slot) % 9 == 0)
								.then(|| format!("Relic #{i}-{slot}")),
						})
					} else {
						None
					}
				})
				.collect();
			let mut attrs = HashMap::with_capacity(4);
			attrs.insert(String::from("strength"), (rng.next_u32() % 100) as i64);
			attrs.insert(String::from("agility"), (rng.next_u32() % 100) as i64);
			attrs.insert(String::from("intellect"), (rng.next_u32() % 100) as i64);
			attrs.insert(String::from("karma"), (rng.next_u32() as i32 % 50) as i64);
			GameEntity {
				id: i as u64 + 10_000,
				pos: [rng.next_f32(), rng.next_f32(), rng.next_f32()],
				vel: [rng.next_f32() * 0.01, rng.next_f32() * 0.01, 0.0],
				flags: std::array::from_fn(|b| ((i >> (b % 8)) & 1) == 1),
				health: 100.0 - (i % 100) as f32,
				name: format!("entity_{i:04}"),
				inventory,
				attrs,
			}
		})
		.collect();
	let mut globals = BTreeMap::new();
	for i in 0..32 {
		globals.insert(format!("world.rule.{i:02}"), i * 10 - 50);
	}
	GameWorldSnapshot {
		tick: 8_420_119,
		seed: 0x0102_0304_0506_0708,
		world_name: String::from("overworld-alpha-01"),
		entities,
		globals,
	}
}

pub fn json_ast(depth: usize, breadth: usize) -> JsonValue {
	fn build(depth: usize, breadth: usize, rng: &mut SplitMix64) -> JsonValue {
		if depth == 0 {
			return match rng.next_u64() % 5 {
				0 => JsonValue::Null,
				1 => JsonValue::Bool((rng.next_u64() & 1) == 1),
				2 => JsonValue::Int((rng.next_u64() as i64) % 1_000),
				3 => JsonValue::Float(f64::from(rng.next_f32())),
				_ => JsonValue::Str(rng.next_ascii_string(12)),
			};
		}
		if depth % 2 == 0 {
			let mut map = BTreeMap::new();
			for i in 0..breadth {
				map.insert(format!("k{depth}_{i}"), build(depth - 1, breadth, rng));
			}
			JsonValue::Object(map)
		} else {
			let items = (0..breadth)
				.map(|_| build(depth - 1, breadth, rng))
				.collect();
			JsonValue::Array(items)
		}
	}
	let mut rng = SplitMix64::new(0x150a_a570);
	build(depth, breadth, &mut rng)
}
