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
//!   `[T; N]` where `T: FixedWidth`, and `#[bin_serialize(fixed)]` structs.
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
//!   direct `deserialize_column_<field>` projection.
//!
//! # Untrusted Input
//!
//! Deserialization validates canonical varint lengths, enforces a nesting
//! depth cap ([`DEFAULT_MAX_DEPTH`], configurable via
//! [`BinReader::with_max_depth`]), bounds initial pre-allocation capacities via
//! [`SafeCount`], and caps zero-wire-width collection element counts
//! ([`MAX_ZERO_WIDTH_ELEMENTS`], [`MAX_ZERO_WIDTH_BYTES`]).

#![forbid(unsafe_code)]

mod algorithms;
mod api;
mod direct;
mod error;
mod format;
mod impls;
mod reader;

pub use algorithms::{
	ByteSequenceAlgorithm, FixedSequenceAlgorithm, ScanningSequenceAlgorithm,
	StandardArrayAlgorithm,
};
#[cfg(feature = "parallel")]
pub use api::{BinDeserializePromise, spawn_deserialize_range};
pub use api::{
	BinFormat, BinReflect, BinSerialize, BinVersioned, BinaryArrayAlgorithm,
	BinarySequenceAlgorithm, FixedWidth, deserialize_vec_element, from_bytes,
	from_bytes_par, from_bytes_prefix, to_bytes,
};
pub use bin_serialize_derive::{BinFormat, BinReflect, BinSerialize, BinVersioned};
pub use error::{BinError, BinReflectError, BinResult};
pub use format::{
	MAX_ZERO_WIDTH_BYTES, MAX_ZERO_WIDTH_ELEMENTS, WireWidth,
	check_zero_width_collection_len, max_zero_width_collection_len,
};
pub use reader::{BinReader, DEFAULT_MAX_DEPTH, DepthGuard, SafeCount};

#[doc(hidden)]
pub mod __private {
	pub use crate::algorithms::{
		ColumnarOptionAlgorithm, ColumnarResultAlgorithm, ColumnarSequenceAlgorithm,
		ColumnarVecAlgorithm, EnumTagIter, PackedBoolArrayAlgorithm,
		PackedBoolSequenceAlgorithm, StringCollectionAlgorithm,
		UnitEnumSequenceAlgorithm, count_bitmap_ones, read_bit_at,
		read_enum_tags_and_tally, scan_enum_tags_at, write_bitmask_iter,
	};
	pub use crate::api::{
		ColumnCursor, ColumnarSequence, ParColumnCursor, SequenceColumnExt,
		UnitEnumColumn, VecDequeCursor, assert_send, decode_column_cursor_par,
	};
	pub use crate::direct::{
		DirectEncode, DirectLayout, Finish, OutputRegion, SliceWriter,
		append_reserved_vec,
	};
	pub use crate::format::{
		ensure_collection_len, ensure_len_at, read_len_at_with_prefix_len,
		read_varint_u32, read_varint_u32_at_with_prefix_len, serialized_len_prefix,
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
