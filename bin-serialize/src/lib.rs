//! Small binary serialization library.
//!
//! The format is intentionally simple:
//! - integers and floats are little-endian;
//! - container lengths use QUIC-style 1, 2, 4, or 8 byte varints (big-endian);
//! - structs serialize fields in declaration order via `#[derive(BinSerialize)]`;
//! - enums serialize a stable `u32` variant tag before variant fields.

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
	pub use rayon;
}
