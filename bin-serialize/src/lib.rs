//! Compact, schema-driven binary serialization with direct field accessors,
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
//! let bytes = packet.to_bytes();
//! assert_eq!(from_bytes::<Packet>(&bytes), Ok(packet));
//!
//! // Fixed-width fields are placed upfront so generated accessors read them
//! // directly without decoding variable-width fields like `label`.
//! assert_eq!(Packet::deserialize_flags(&bytes), Ok([true, false, true, false]));
//!
//! // Decode a value from a prefix when multiple values are concatenated.
//! let mut stream = bytes.clone();
//! 99u32.serialize(&mut stream);
//! let (_, used) = from_bytes_prefix::<Packet>(&stream).unwrap();
//! assert_eq!(from_bytes::<u32>(&stream[used..]), Ok(99));
//! ```
//!
//! # Wire Format
//!
//! - **Fixed-width types ([`FixedWidth`])**: little-endian primitives, `usize` /
//!   `isize` (8-byte LE), `NonZero*`, `bool` (1 byte), `char` (4-byte LE),
//!   `Duration` (12 bytes), IP/Socket addresses, `[bool; N]` (bit-packed),
//!   `[T; N]`, tuples `(A, B, ...)`, and `Range*<T>` where inner types are
//!   `FixedWidth`, plus `#[bin_serialize(fixed)]` structs.
//! - **Extended canonical QUIC varints**: `0..=63` (1 B), `64..=16_383` (2 B),
//!   `16_384..=1_073_741_823` (4 B), `1_073_741_824..=0x3eff_ffff_ffff_ffff`
//!   (8 B), and `0x3f00_0000_0000_0000..=u64::MAX` (`0xff` + 8-byte BE `u64`).
//!   Covers the full `u64`/`usize` range infallibly on encode while validating
//!   canonical encodings on decode.
//! - **Enums**: single values and `Vec<Enum>` sequences both encode each
//!   variant's discriminant tag as a canonical QUIC varint (`1` byte for tags
//!   `0..=63`). Adding new variants never changes the tag encoding of
//!   previously written variants, making `Vec<VersionedEnum>` naturally
//!   forward-compatible.
//! - **Columnar sequences**: `Vec<String>`, `Vec<Option<T>>`, `Vec<Result<T, E>>`,
//!   `Vec<Vec<T>>`, and derived non-fixed struct/enum/tuple sequences store
//!   fields in contiguous columns for cache-friendly encoding/decoding and
//!   direct `deserialize_column_<field>` projection. Bit-packed bitmaps
//!   (`[bool; N]`, `Vec<bool>`, `Vec<Option<T>>`, `Vec<Result<T, E>>`) write
//!   zeroes in any unused trailing high bits of the final byte and reject
//!   non-zero padding bits on decode.
//! - **Collections & ranges**: `HashMap`/`HashSet` serialize in iteration
//!   order (so byte output is not deterministic under randomized hashers), and
//!   map/set decoders insert entries sequentially with last-wins semantics for
//!   duplicate keys. `RangeInclusive<T>` serializes its `(start, end)` bounds
//!   and reconstructs via [`std::ops::RangeInclusive::new`] (stable Rust does
//!   not expose a generic constructor for exhausted inclusive ranges).
//!
//! # Untrusted Input & Round-Trip Limits
//!
//! Serialization is infallible and unbounded, whereas default decoding entry
//! points enforce: 128 levels of decoder recursion,
//! 256 MiB of cumulative decoded storage, and [`MAX_ZERO_WIDTH_ELEMENTS`]
//! cumulative zero-wire-width elements. Policy limits return
//! [`BinError::MaxDepthExceeded`], [`BinError::MemoryLimitExceeded`], or
//! [`BinError::ZeroWidthLimitExceeded`], distinct from corrupt wire data.
//! Parallel workers and nested readers share the same counters, and reusing a
//! [`BinReader`] reuses its budgets.
//!
//! ```
//! use bin_serialize::{BinSerialize, BinError, DecodeOptions};
//! let bytes = vec![1u32, 2].to_bytes();
//! let options = DecodeOptions::DEFAULT.with_max_memory_bytes(7);
//! assert_eq!(
//!     Vec::<u32>::from_bytes_with(&bytes, options),
//!     Err(BinError::MemoryLimitExceeded),
//! );
//! assert_eq!(
//!     Vec::<u32>::from_bytes_with(&bytes, DecodeOptions::Trusted),
//!     Ok(vec![1, 2]),
//! );
//! ```
//!
//! The decoder charges element storage, container bookkeeping for standard
//! collections, owned payloads, and temporary column buffers before
//! allocation. Charges accumulate and are not refunded. Parallel decoding can
//! require more storage than sequential decoding. The budget excludes input,
//! stack, allocator fragmentation, and arbitrary user code such as
//! skipped-field `Default` implementations. Custom implementations should use
//! [`BinReader::charge_memory`] or [`BinReader::alloc_vec`].
//!
//! Recursion depth tracks actual decoder recursion; structural `O(1)` skips of
//! fixed-width regions do not recurse into elements.
//!
//! Values larger than [`DecodeOptions::DEFAULT`] round-trip through any
//! `*_with` entry point with an explicit budget or [`DecodeOptions::Trusted`].
//! [`DecodeOptions::Trusted`] lifts depth, memory, and zero-width limits while
//! retaining full wire validation and checked arithmetic. Only use it when
//! inputs are known to fit available heap and stack space (even a well-formed,
//! deeply recursive value can overflow the call stack).

#![forbid(unsafe_code)]

mod algorithms;
mod api;
mod direct;
mod error;
mod format;
mod impls;
mod reader;

pub use algorithms::{
	FixedSequenceAlgorithm, ScanningSequenceAlgorithm, StandardArrayAlgorithm,
};
#[cfg(feature = "parallel")]
pub use api::{
	BinDeserializePromise, spawn_deserialize_range, spawn_deserialize_range_with,
};
pub use api::{
	BinFormat, BinReflect, BinSerialize, BinVersioned, BinaryArrayAlgorithm,
	BinarySequenceAlgorithm, FixedWidth, deserialize_vec_element,
	deserialize_vec_element_with, from_bytes, from_bytes_par, from_bytes_par_with,
	from_bytes_prefix, from_bytes_prefix_with, from_bytes_with, to_bytes, wire_len,
	wire_len_with,
};
pub use bin_serialize_derive::{BinFormat, BinReflect, BinSerialize, BinVersioned};
pub use error::{BinError, BinReflectError, BinResult};
pub use format::{MAX_ZERO_WIDTH_ELEMENTS, WireWidth};
pub use reader::{
	BinReader, DEFAULT_MAX_DEPTH, DEFAULT_MAX_MEMORY_BYTES, DecodeOptions,
	DepthGuard, SafeCount,
};

#[doc(hidden)]
pub mod __private {
	pub use crate::algorithms::{
		ByteSequenceAlgorithm, ColumnarOptionAlgorithm, ColumnarResultAlgorithm,
		ColumnarSequenceAlgorithm, ColumnarVecAlgorithm, EnumTagIter,
		PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm,
		StringCollectionAlgorithm, UnitEnumSequenceAlgorithm,
		read_enum_tags_and_tally,
	};
	pub use crate::api::{
		ColumnCursor, ColumnarSequence, ParColumnCursor, SequenceColumnExt,
		UnitEnumColumn, VecDequeCursor, assert_send, check_region_len,
		decode_column_cursor_par,
	};
	pub use crate::direct::{
		DirectEncode, DirectLayout, Finish, OutputRegion, SliceWriter,
		append_reserved_vec,
	};
	pub use crate::format::{
		ensure_len_at, read_len, read_varint_u32, serialized_len_prefix,
		serialized_varint_u64_len, write_len, write_varint_u64,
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
