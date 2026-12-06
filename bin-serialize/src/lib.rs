//! Compact, deterministic binary serialization with direct field accessors,
//! opt-in parallel deserialization, reflection, and schema versioning.
//!
//! # Quick Start
//!
//! ```
//! use bin_serialize::{BinSerialize, from_bytes, to_bytes};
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
//! let bytes = to_bytes(&packet);
//! assert_eq!(from_bytes::<Packet>(&bytes), Ok(packet));
//!
//! // Fixed-width fields are placed upfront so generated accessors read them
//! // directly without decoding variable-width fields like `label`.
//! assert_eq!(Packet::deserialize_flags(&bytes), Ok([true, false, true, false]));
//! ```
//!
//! # Wire Format
//!
//! The wire format is self-consistent and deterministic for any given schema.
//!
//! ## Primitives
//!
//! - `u8`, `u16`, `u32`, `u64`, `u128`, `i8`, `i16`, `i32`, `i64`, `i128`,
//!   `f32`, `f64`: little-endian fixed width (`FIXED_WIDTH = Some(size_of::<T>())`).
//! - `usize`, `isize`: fixed 8-byte little-endian `u64` / `i64`. Values that do
//!   not fit in the target platform's pointer width return
//!   [`BinError::LengthOverflow`].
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
//! - `str`, `String`, `Cow<'static, str>`: QUIC byte length followed by UTF-8
//!   bytes. Invalid UTF-8 returns [`BinError::InvalidUtf8`].
//! - `Vec<String>` and `[String]` ([`StringCollectionAlgorithm`]): **columnar
//!   layout** — `[QUIC count] [QUIC len_0 .. QUIC len_{count-1}] [concatenated UTF-8 bytes]`.
//!   The entire UTF-8 payload is validated in one pass, and per-element UTF-8
//!   character boundaries are checked when slicing individual strings.
//! - `[String; N]` ([`StringCollectionAlgorithm`]): same columnar layout
//!   without the outer count — `[QUIC len_0 .. QUIC len_{N-1}] [concatenated UTF-8 bytes]`.
//! - `Vec<Cow<'static, str>>` and `[Cow<'static, str>; N]` use standard
//!   per-element encoding rather than [`StringCollectionAlgorithm`].
//!
//! ## Arrays, Sequences, Maps & Wrappers
//!
//! - `[bool; N]` ([`PackedBoolArrayAlgorithm`]): bit-packed LSB-first into
//!   `N.div_ceil(8)` bytes (`FIXED_WIDTH = Some(N.div_ceil(8))`). Unused high
//!   bits in the final byte are zeroed on encode and ignored on decode.
//! - Other `[T; N]` ([`StandardArrayAlgorithm`]): `N` elements back-to-back
//!   with no length prefix; `FIXED_WIDTH = Some(width * N)` when `T` is
//!   fixed-width.
//! - `Vec<u8>` / `[u8]` ([`ByteSequenceAlgorithm`]): QUIC byte length followed
//!   by raw bytes.
//! - `Vec<bool>`: uses [`FixedSequenceAlgorithm`] (1 byte per `bool`, **not**
//!   bit-packed).
//! - `Vec<T>`, `[T]`, `VecDeque<T>`, `LinkedList<T>`, `HashSet<T>`,
//!   `BTreeSet<T>`: QUIC element count followed by elements.
//! - `HashMap<K, V>`, `BTreeMap<K, V>`: QUIC entry count followed by
//!   alternating `(key, value)` pairs.
//! - `Option<T>`: 1-byte `bool` tag (`0` = `None`, `1` = `Some` followed by `T`).
//! - `Box<T>`: transparent (identical wire layout to `T`, `FIXED_WIDTH = None`).
//! - Tuples `(A,)` through `(A, B, C, D, E, F, G, H)`: elements concatenated in
//!   order (`FIXED_WIDTH = None`).
//!
//! ## Structs (`#[derive(BinSerialize)]`)
//!
//! - **Default structs (variable-width)**: **all fixed-width active fields
//!   (`T::FIXED_WIDTH.is_some()`) are serialized first in declaration order,
//!   followed by all variable-width active fields in declaration order.**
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
//!   preceding variable fields.
//!
//! ## Enums (`#[derive(BinSerialize)]`)
//!
//! - Encoded as a 4-byte little-endian `u32` variant tag followed by the active
//!   variant's fields in declaration order (without fixed/variable reordering).
//! - Variant tags start at `0` and increment by `1` from the previous variant,
//!   honoring explicit `u32` literal discriminants (e.g. `V2 = 10`). Duplicate
//!   or out-of-range tags are rejected at compile time.
//!
//! # Derive Attributes & Bounds
//!
//! - `#[bin_serialize(fixed)]` (struct): enforce fixed-width layout in
//!   declaration order.
//! - `#[bin_serialize(par)]` (struct): opt-in parallel field decoding inside
//!   [`from_bytes_par`] / [`BinSerialize::deserialize_par`] using `rayon::scope`
//!   (requires `Send` on active generic field types when the struct has at
//!   least two active fields). Structs without `par` impose no `Send` bounds
//!   and propagate `deserialize_par` sequentially into nested fields.
//! - `#[bin_serialize(skip)]` (struct field): omit from wire format and restore
//!   via [`Default::default()`].
//! - `#[bin_serialize(bound = "...")]`, `#[bin_reflect(bound = "...")]`,
//!   `#[bin_versioned(bound = "...")]`: replace automatically inferred `where`
//!   bounds (pass `bound = ""` to suppress automatic bounds entirely).
//! - `#[bin_serialize(debug_print)]` or `#[debug_print]`: print per-field
//!   offset diagnostics during deserialization.
//! - `#[bin_reflect(skip)]` (struct field): omit from [`BinReflect`] metadata
//!   and field access.
//! - `#[bin_versioned(latest = TargetType)]` (enum): derive [`BinVersioned`]
//!   upgrading each variant through sequential `From` conversions into
//!   `TargetType`.
//!
//! # Cargo Features
//!
//! - `simd-utf8`: uses `simdutf8` for SIMD-accelerated UTF-8 validation during
//!   string deserialization.

mod algorithms;
mod api;
mod format;
mod impls;
mod reader;

pub use algorithms::{
	ByteSequenceAlgorithm, FixedSequenceAlgorithm, PackedBoolArrayAlgorithm,
	ScanningSequenceAlgorithm, StandardArrayAlgorithm, StringCollectionAlgorithm,
};
pub use api::*;
pub use bin_serialize_derive::{BinFormat, BinReflect, BinSerialize, BinVersioned};
pub use reader::BinReader;

#[doc(hidden)]
pub mod __private {
	pub use crate::algorithms::{
		decode_region_via_deserialize, encode_region_via_serialize,
	};
	pub use crate::format::ensure_len_at;
	pub use rayon;
}
