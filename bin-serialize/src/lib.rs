//! Compact, deterministic binary serialization with direct field accessors,
//! opt-in parallel deserialization, reflection, and schema versioning.
//!
//! # Quick Start
//!
//! ```
//! use bin_serialize::{BinSerialize, from_bytes, from_bytes_prefix};
//!
//! #[derive(Debug, PartialEq, BinSerialize)]
//! struct Packet {
//!     id: u64,
//!     label: String,
//!     flags: [bool; 4],
//! }
//!
//! let packet = Packet {
//!     id: 42,
//!     label: String::from("alpha"),
//!     flags: [true, false, true, false],
//! };
//!
//! let bytes = packet.to_bytes().unwrap();
//! assert_eq!(from_bytes::<Packet>(&bytes), Ok(packet));
//!
//! // Fixed-width fields are placed upfront so generated accessors read them
//! // directly without decoding variable-width fields like `label`.
//! assert_eq!(Packet::deserialize_flags(&bytes), Ok([true, false, true, false]));
//!
//! // Decode a value from a prefix when multiple values are concatenated.
//! let mut stream = bytes.clone();
//! 99u32.serialize(&mut stream).unwrap();
//! let (_, used) = from_bytes_prefix::<Packet>(&stream).unwrap();
//! assert_eq!(from_bytes::<u32>(&stream[used..]), Ok(99));
//! ```
//!
//! For manual [`BinSerialize`] implementations, [`BinReader::read`] and
//! [`BinReader::read_par`] let you decode fields with type inference.
//!
//! # Wire Format
//!
//! The wire format is self-consistent and deterministic for any given schema,
//! except for unordered hash collections (`HashMap`, `HashSet`) whose entry
//! order follows their hasher's iteration order (use `BTreeMap` / `BTreeSet`
//! when byte-for-byte determinism is required).
//!
//! ## Primitives & Markers
//!
//! - `()`, `PhantomData<T>`: 0 bytes (`FIXED_WIDTH = Some(0)`). `PhantomData<T>`
//!   imposes no `BinSerialize` bound on `T`.
//! - `u8`, `u16`, `u32`, `u64`, `u128`, `i8`, `i16`, `i32`, `i64`, `i128`,
//!   `f32`, `f64`: little-endian fixed width (`FIXED_WIDTH = Some(size_of::<T>())`).
//! - `usize`, `isize`: fixed 8-byte little-endian `u64` / `i64`. Values that do
//!   not fit in the target platform's pointer width return
//!   [`BinError::LengthOverflow`] for `usize` and [`BinError::InvalidValue`] for
//!   `isize`.
//! - `NonZeroU8`..`NonZeroU128`, `NonZeroUsize`, `NonZeroI8`..`NonZeroI128`,
//!   `NonZeroIsize`: identical fixed-width layout to the underlying integer; a
//!   decoded `0` returns [`BinError::InvalidValue`].
//! - `bool`: 1 byte (`0` = `false`, `1` = `true`); any other byte returns
//!   [`BinError::InvalidBool`].
//! - `char`: 4-byte little-endian Unicode scalar value (`u32`); invalid scalar
//!   values return [`BinError::InvalidChar`].
//!
//! ## Length Prefixes (QUIC Varints)
//!
//! Container counts and byte lengths use canonical big-endian QUIC variable-length
//! integers (RFC 9000 §16) supporting values up to `2^62 - 1`
//! (`0x3fff_ffff_ffff_ffff`):
//!
//! | High 2 bits | Width   | Canonical range                             |
//! | ----------- | ------- | ------------------------------------------- |
//! | `0b00`      | 1 byte  | `0..=63`                                    |
//! | `0b01`      | 2 bytes | `64..=16_383`                               |
//! | `0b10`      | 4 bytes | `16_384..=1_073_741_823`                    |
//! | `0b11`      | 8 bytes | `1_073_741_824..=4_611_686_018_427_387_903` |
//!
//! ## Strings & String Collections
//!
//! - `str`, `String`, `Cow<'a, str>`, `Box<str>`, `Arc<str>`, `Rc<str>`: QUIC
//!   byte length followed by UTF-8 bytes. Invalid UTF-8 returns
//!   [`BinError::InvalidUtf8`]. `Cow<'a, str>` deserializes to
//!   `Cow<'static, str>`.
//! - `Vec<String>` and `[String]` ([`StringCollectionAlgorithm`]): **columnar
//!   layout** — `[QUIC count] [QUIC len_0 .. QUIC len_{count-1}] [concatenated UTF-8 bytes]`.
//!   The entire UTF-8 payload is validated in one pass, and per-element UTF-8
//!   character boundaries are checked when slicing individual strings.
//! - `[String; N]` ([`StringCollectionAlgorithm`]): same columnar layout
//!   without the outer count — `[QUIC len_0 .. QUIC len_{N-1}] [concatenated UTF-8 bytes]`.
//! - `Vec<Cow<'a, str>>` and `[Cow<'a, str>; N]` use standard per-element
//!   encoding rather than [`StringCollectionAlgorithm`].
//!
//! ## Arrays, Sequences, Maps & Wrappers
//!
//! - `[bool; N]` ([`PackedBoolArrayAlgorithm`]): bit-packed LSB-first into
//!   `N.div_ceil(8)` bytes (`FIXED_WIDTH = Some(N.div_ceil(8))`). Unused high
//!   bits in the final byte are zeroed on encode and ignored on decode.
//! - Other `[T; N]` ([`StandardArrayAlgorithm`]): `N` elements back-to-back
//!   with no length prefix; `FIXED_WIDTH = Some(width * N)` when `T` is
//!   fixed-width. Sequences of `[T; N]` resolve at the type level to
//!   [`FixedSequenceAlgorithm`] for fixed-width element types and
//!   [`ScanningSequenceAlgorithm`] for variable-width element types.
//! - `Vec<u8>` / `[u8]` ([`ByteSequenceAlgorithm`]): QUIC byte length followed
//!   by raw bytes.
//! - `Vec<bool>` ([`PackedBoolSequenceAlgorithm`]): bit-packed LSB-first into
//!   `len.div_ceil(8)` bytes after the QUIC length prefix.
//! - `Vec<Option<T>>` ([`ColumnarOptionAlgorithm`]): QUIC count, bit-packed
//!   presence bitmap (`1` = `Some`, `0` = `None`), followed by all `Some`
//!   values encoded via `T::SequenceAlgorithm`.
//! - `Vec<Result<T, E>>` ([`ColumnarResultAlgorithm`]): QUIC count, bit-packed
//!   tag bitmap (`0` = `Ok`, `1` = `Err`), followed by all `Ok` values and all
//!   `Err` values via their respective `SequenceAlgorithm`s.
//! - `Vec<Vec<T>>` ([`ColumnarVecAlgorithm`]): QUIC outer count, all inner
//!   QUIC element counts upfront, followed by all inner elements flattened into
//!   `T::SequenceAlgorithm`.
//! - `Vec<T>`, `[T]`, `Cow<'a, [T]>`, `Box<[T]>`, `Arc<[T]>`, `Rc<[T]>`:
//!   delegates to `T::SequenceAlgorithm` (identical wire layout to `[T]`,
//!   including [`ByteSequenceAlgorithm`] for `[u8]`,
//!   [`PrimitiveSequenceAlgorithm`] for fixed-width numeric primitives,
//!   [`PackedBoolSequenceAlgorithm`] for `[bool]`,
//!   [`StringCollectionAlgorithm`] for `[String]`, and
//!   [`ColumnarSequenceAlgorithm`] for derived non-fixed structs, enums, and
//!   tuples).
//! - `VecDeque<T>`, `LinkedList<T>`, `HashSet<T, S>`, `BTreeSet<T>`: QUIC
//!   element count followed by elements (any `S: BuildHasher + Default`).
//!   `HashSet` serializes in iteration order (non-deterministic with
//!   `RandomState`); use `BTreeSet` for deterministic output.
//! - `HashMap<K, V, S>`, `BTreeMap<K, V>`: QUIC entry count followed by
//!   alternating `(key, value)` pairs (any `S: BuildHasher + Default`).
//!   `HashMap` serializes in iteration order (non-deterministic with
//!   `RandomState`); use `BTreeMap` for deterministic output.
//! - `Option<T>`: 1-byte `bool` tag (`0` = `None`, `1` = `Some` followed by `T`).
//! - `Result<T, E>`: 1-byte tag (`0` = `Ok` followed by `T`, `1` = `Err`
//!   followed by `E`); any other byte returns [`BinError::InvalidEnumTag`].
//! - `Box<T>`, `Arc<T>` and `Rc<T>` have the same wire layout as `T`.
//! - Ranges: `RangeFull` (`FIXED_WIDTH = Some(0)`), `Range<T>` and
//!   `RangeInclusive<T>` (`start` followed by `end`), `RangeFrom<T>` (`start`),
//!   `RangeTo<T>` and `RangeToInclusive<T>` (`end`). `RangeInclusive<T>`
//!   deserializes via `RangeInclusive::new(start, end)`, so any exhausted
//!   iterator state is not preserved across round-trips.
//! - Tuples `(A,)` through `(A, B, C, D, E, F, G, H, I, J, K, L)` (1 to 12
//!   elements): elements concatenated in order.
//!
//! Empty arrays always have `FIXED_WIDTH = Some(0)`. Smart pointers, ranges,
//! tuples and default structs also report `Some(0)` when every serialized
//! component has that width. Otherwise they retain `FIXED_WIDTH = None`.
//! A sequence may use a different width from a single value. For example,
//! a single-variant unit enum still has a four-byte scalar tag and no tag
//! bytes in a sequence.
//!
//! ## Time & Networking
//!
//! - `std::time::Duration`: fixed 12 bytes (`FIXED_WIDTH = Some(12)`) — 8-byte
//!   little-endian `u64` seconds followed by 4-byte little-endian `u32`
//!   subsecond nanoseconds. Nanoseconds `>= 1_000_000_000` return
//!   [`BinError::InvalidValue`].
//! - `std::net::Ipv4Addr`: fixed 4 raw octets (`FIXED_WIDTH = Some(4)`).
//! - `std::net::Ipv6Addr`: fixed 16 raw octets (`FIXED_WIDTH = Some(16)`).
//! - `std::net::IpAddr`: 1-byte tag (`0` = V4, `1` = V6) followed by the
//!   address octets; any other tag returns [`BinError::InvalidEnumTag`].
//! - `std::net::SocketAddrV4`: fixed 6 bytes (`Ipv4Addr` + 2-byte LE port).
//! - `std::net::SocketAddrV6`: fixed 26 bytes (`Ipv6Addr` + 2-byte LE port +
//!   4-byte LE `flowinfo` + 4-byte LE `scope_id`).
//! - `std::net::SocketAddr`: 1-byte tag (`0` = V4, `1` = V6) followed by the
//!   socket address; any other tag returns [`BinError::InvalidEnumTag`].
//!
//! ## Structs (`#[derive(BinSerialize)]`)
//!
//! - **Default structs**: **all fixed-width active fields
//!   (`T::FIXED_WIDTH.is_some()`) are serialized first in declaration order,
//!   followed by all variable-width active fields in declaration order.**
//!   Sequences (`Vec<Self>`, `[Self]`) use [`ColumnarSequenceAlgorithm`],
//!   storing each active field as a contiguous column in the same fixed-first
//!   order, and named structs also generate
//!   `deserialize_column_<field>(bytes: &[u8]) -> BinResult<Vec<FieldType>>`
//!   column projection accessors.
//!   Fields annotated with `#[bin_serialize(skip)]` are omitted from the wire
//!   format and initialized with [`Default::default()`] on deserialization.
//! - **`#[bin_serialize(fixed)]` structs**: every active field must have
//!   `T::FIXED_WIDTH.is_some()`. Fields are serialized strictly in declaration
//!   order, `FIXED_WIDTH` is `Some(sum)`, and `Vec<Self>` uses
//!   [`FixedSequenceAlgorithm`].
//! - **Direct field accessors**: for named structs with at least one active
//!   field, the derive generates `deserialize_<field>(bytes: &[u8]) -> BinResult<FieldType>`
//!   (stripping any `r#` raw-identifier prefix). Accessor visibility is capped
//!   to the narrower of the struct and field visibility. Fixed fields are read
//!   in O(1) without scanning variable fields; variable fields scan only the
//!   preceding variable fields. Note that field and column accessors perform
//!   **partial projection**—they validate only the target field/column and any
//!   preceding fields needed to locate it, not trailing fields or trailing
//!   bytes. Use `#[bin_serialize(accessor = "...")]` or
//!   `#[bin_serialize(no_accessor)]` to resolve colliding generated accessor
//!   names.
//!
//! ## Enums (`#[derive(BinSerialize)]`)
//!
//! - Single values are encoded as a 4-byte little-endian `u32` variant tag
//!   followed by the active variant's fields in declaration order (without
//!   fixed/variable reordering).
//! - Sequences (`Vec<Self>`, `[Self]`) use [`ColumnarSequenceAlgorithm`],
//!   storing a compact dense variant-index column (`0` bytes for 1 variant,
//!   bit-packed for 2 variants, `u8` for `<= 256` variants, `u16` for
//!   `<= 65_536`, `u32` otherwise) followed by one columnar payload bucket per
//!   populated structural variant (unit variants emit no payload bucket).
//! - Variant tags start at `0` and increment by `1` from the previous variant,
//!   honoring explicit `u32` literal discriminants (e.g. `V2 = 10`). Duplicate
//!   or out-of-range tags are rejected at compile time.
//! - **Schema evolution hazard for enum sequences**: explicit discriminants
//!   stabilize *single* enum values. Adding variants
//!   across `1 -> 2`, `2 -> 3`, `256 -> 257`, or `65_536 -> 65_537` changes the
//!   tag-column encoding of `Vec<Enum>` (including `Vec<VersionedEnum>`). For
//!   persistent batches, wrap the **entire batch** in an outer versioned enum
//!   (e.g. `enum Batch { V1(Vec<RowV1>), V2(Vec<RowV2>) }`) and preserve each
//!   historical decoder.
//!
//! # Derive Attributes & Bounds
//!
//! - `#[bin_serialize(fixed)]` (struct): enforce fixed-width layout in
//!   declaration order.
//! - `#[bin_serialize(par)]` (struct): opt-in parallel field decoding inside
//!   [`from_bytes_par`] / [`BinSerialize::deserialize_par`] using `rayon::scope`
//!   when the `parallel` feature is enabled (requires `Send` on active generic
//!   field types when the struct has at least two active fields). Structs
//!   without `par` and standard containers impose no `Send` bounds and
//!   propagate `deserialize_par` sequentially into nested values.
//! - `#[bin_serialize(skip)]` (struct field): omit from wire format and restore
//!   via [`Default::default()`].
//! - `#[bin_serialize(bound = "...")]`, `#[bin_reflect(bound = "...")]`,
//!   `#[bin_versioned(bound = "...")]`: replace automatically inferred `where`
//!   bounds (pass `bound = ""` to suppress automatic bounds entirely).
//! - `#[bin_serialize(crate = path)]`, `#[bin_reflect(crate = path)]`,
//!   `#[bin_versioned(crate = path)]`: override the path to the `bin_serialize`
//!   crate when renamed or re-exported (defaults to `::bin_serialize`).
//! - `#[bin_serialize(debug_print)]`: print per-field timing diagnostics during
//!   deserialization.
//! - `#[bin_reflect(skip)]` (struct field): omit from [`BinReflect`] metadata
//!   and field access.
//! - `#[bin_versioned(latest = TargetType)]` (enum): derive [`BinVersioned`]
//!   upgrading each variant through sequential `From` conversions into
//!   `TargetType`.
//!
//! # Untrusted Input
//!
//! Deserialization validates canonical QUIC varint lengths, bounds pre-allocation
//! capacity to available bytes, and caps zero-wire-width collection element
//! counts to prevent OOM and infinite loops from malformed length prefixes.
//! Recursive data types (such as self-referential `Box<Node>` or `Vec<Tree>`)
//! are **not** recursion-depth-limited, so callers decoding deeply nested
//! untrusted payloads into recursive schemas should bound input size or depth
//! externally.
//!
//! # Cargo Features
//!
//! - `parallel` *(enabled by default)*: enables Rayon-backed parallel struct
//!   field decoding (`#[bin_serialize(par)]`) and background range
//!   deserialization (`spawn_deserialize_range`). Disabling default features
//!   removes the `rayon` dependency and runs `deserialize_par` sequentially.
//! - `simd-utf8`: uses `simdutf8` for SIMD-accelerated UTF-8 validation during
//!   string deserialization.

#![forbid(unsafe_code)]

mod algorithms;
mod api;
mod error;
mod format;
mod impls;
mod reader;

pub use algorithms::{
	ByteSequenceAlgorithm, ColumnarOptionAlgorithm, ColumnarResultAlgorithm,
	ColumnarSequenceAlgorithm, ColumnarVecAlgorithm, FixedSequenceAlgorithm,
	PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm,
	PrimitiveSequenceAlgorithm, ScanningSequenceAlgorithm, StandardArrayAlgorithm,
	StringCollectionAlgorithm, UnitEnumSequenceAlgorithm,
};
#[cfg(feature = "parallel")]
pub use api::{BinDeserializePromise, spawn_deserialize_range};
pub use api::{
	BinFormat, BinReflect, BinSerialize, BinVersioned, BinaryArrayAlgorithm,
	BinarySequenceAlgorithm, deserialize_vec_element, from_bytes, from_bytes_par,
	from_bytes_prefix, to_bytes,
};
pub use bin_serialize_derive::{BinFormat, BinReflect, BinSerialize, BinVersioned};
pub use error::{BinError, BinReflectError, BinResult};
pub use format::{
	MAX_ZERO_WIDTH_BYTES, MAX_ZERO_WIDTH_ELEMENTS, check_zero_width_collection_len,
	max_zero_width_collection_len,
};
pub use reader::BinReader;

#[doc(hidden)]
pub mod __private {
	pub use crate::algorithms::{count_bitmap_ones, read_bit_at, write_bitmask_iter};
	pub use crate::api::{
		ColumnCursor, ColumnarSequence, DirectColumnMeasure, DirectColumnWriter,
		OutputRegion, SequenceColumnExt, SliceWriter, UnitEnumColumn, VecDequeCursor,
		append_atomic, append_reserved_vec, assert_send, decode_column_cursor_par,
	};
	pub use crate::format::{
		ensure_collection_len, ensure_len_at, read_len_at_with_prefix_len,
		serialized_len_prefix, write_len,
	};

	pub mod par {
		#[cfg(feature = "parallel")]
		pub use rayon::scope;

		#[cfg(not(feature = "parallel"))]
		pub struct SequentialScope;

		#[cfg(not(feature = "parallel"))]
		impl SequentialScope {
			#[inline]
			pub fn spawn(&self, op: impl FnOnce(&Self)) {
				op(self);
			}
		}

		#[cfg(not(feature = "parallel"))]
		#[inline]
		pub fn scope<R>(op: impl FnOnce(&SequentialScope) -> R) -> R {
			op(&SequentialScope)
		}
	}
}
