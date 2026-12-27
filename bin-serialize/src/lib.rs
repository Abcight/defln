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
//! # Choosing a decoder
//!
//! The caller supplies the schema and framing. Bytes carry no schema or
//! algorithm identifier. Use the same sequence algorithm on both ends.
//! For example, `Row::deserialize_id` reads one row and
//! `Row::deserialize_column_id` reads the ID column of a serialized
//! `Vec<Row>`. A mismatched decoder can succeed with unrelated values.
//!
//! # Wire Format
//!
//! - **Fixed-width types ([`FixedWidth`])**: little-endian primitives, `usize` /
//!   `isize` (8-byte LE), `NonZero*`, `bool` (1 byte), `char` (4-byte LE),
//!   `Duration` (12 bytes), `Ipv4Addr`/`Ipv6Addr`, `SocketAddrV4`/`SocketAddrV6`,
//!   `[bool; N]` (bit-packed), `[T; N]`, tuples `(A, B, ...)`, and `Range*<T>`
//!   where inner types are `FixedWidth`, plus `#[bin_serialize(fixed)]` structs.
//! - **Extended canonical QUIC varints**: `0..=63` (1 B), `64..=16_383` (2 B),
//!   `16_384..=1_073_741_823` (4 B), `1_073_741_824..=0x3eff_ffff_ffff_ffff`
//!   (8 B), and `0x3f00_0000_0000_0000..=u64::MAX` (`0xff` + 8-byte BE `u64`).
//!   Covers the full `u64`/`usize` range infallibly on encode while validating
//!   canonical encodings on decode.
//! - **Enums**: single values and `Vec<Enum>` sequences both encode each
//!   variant's discriminant tag as a canonical QUIC varint (`1` byte for tags
//!   `0..=63`). A sequence groups payload columns by variant in declaration
//!   order. To read historical bytes, preserve existing tags, field layouts
//!   and the relative order of payload variants, even with explicit tags.
//!   Appending new variants preserves those properties.
//! - **Columnar sequences**: `Vec<String>`, `Vec<Option<T>>`, `Vec<Result<T, E>>`,
//!   `Vec<Vec<T>>`, and derived non-fixed struct/enum/tuple sequences store
//!   fields in contiguous columns for cache-friendly encoding/decoding and
//!   direct `deserialize_column_<field>` partial deserialization. Bit-packed bitmaps
//!   (`[bool; N]`, `Vec<bool>`, `Vec<Option<T>>`, `Vec<Result<T, E>>`) write
//!   zeroes in any unused trailing high bits of the final byte and reject
//!   non-zero padding bits on decode.
//! - **Collections & ranges**: `Vec<T>`, `VecDeque<T>`, and `LinkedList<T>` share
//!   one sequence layout, including in nested columns.
//!   `HashMap`/`HashSet` serialize in iteration
//!   order (so byte output is not deterministic under randomized hashers), and
//!   map/set decoders insert entries sequentially with last-wins semantics for
//!   duplicate keys. `RangeInclusive<T>` serializes its `(start, end)` bounds
//!   and reconstructs via [`std::ops::RangeInclusive::new`] (stable Rust does
//!   not expose a generic constructor for exhausted inclusive ranges).
//!
//! # Untrusted Input & Round-Trip Limits
//!
//! Serialization is infallible and unbounded. Default decoding allows up to
//! 128 nested decoding scopes, 256 MiB of cumulative storage charges, and
//! [`MAX_ZERO_WIDTH_ELEMENTS`] cumulative zero-wire-width elements.
//! Policy limits return
//! [`BinError::MaxDepthExceeded`], [`BinError::MemoryLimitExceeded`], or
//! [`BinError::ZeroWidthLimitExceeded`], distinct from corrupt wire data.
//! Parallel workers and nested readers share the same counters, and reusing a
//! [`BinReader`] reuses its budgets. In a manual decoder, read nested values
//! through the supplied reader. Calling `from_bytes_prefix` on its remaining
//! bytes creates a separate budget.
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
//! allocation. This budget measures decoder charges. Standard collection
//! charges model node and table costs and can differ from heap usage due to
//! alignment, occupancy and implementation-specific layouts.
//! Charges accumulate and are never refunded. Parallel decoding can
//! require more storage than sequential decoding. The budget excludes input,
//! stack, allocator fragmentation, and arbitrary user code such as
//! skipped-field `Default` implementations. Custom implementations should use
//! [`BinReader::charge_memory`] or [`BinReader::alloc_vec`].
//!
//! Depth counts active [`BinReader::enter_nested`] scopes. Collections, heap
//! indirections such as `Box`, and nonempty `Option` and `Result` payload columns
//! use these scopes. Scalar `Option` and `Result` tags, derived enum dispatch,
//! and struct fields do not consume depth themselves. Fixed-width skips do
//! not descend into elements.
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
#[path = "private.rs"]
pub mod __private;

#[cfg(doctest)]
#[path = "../book/doctests.rs"]
mod book_doctests;
