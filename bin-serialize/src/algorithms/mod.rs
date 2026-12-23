//! Columnar and bulk sequence/array serialization algorithms.

mod bools;
mod bytes;
mod columnar;
mod fixed;
mod lengths;
mod option;
mod result;
mod scanning;
mod strings;
mod unit_enum;
mod vec;

pub use bools::{
	PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm, count_bitmap_ones,
	read_bit_at, write_bitmask_iter,
};
pub use bytes::ByteSequenceAlgorithm;
pub use columnar::ColumnarSequenceAlgorithm;
pub use fixed::FixedSequenceAlgorithm;
pub use option::ColumnarOptionAlgorithm;
pub use result::ColumnarResultAlgorithm;
pub use scanning::{ScanningSequenceAlgorithm, StandardArrayAlgorithm};
pub use strings::StringCollectionAlgorithm;
pub(crate) use strings::{decode_owned_utf8, validate_utf8};
pub use unit_enum::UnitEnumSequenceAlgorithm;
pub use vec::ColumnarVecAlgorithm;

#[inline]
pub(crate) fn try_init_array<T, E, const N: usize>(
	mut init: impl FnMut(usize) -> Result<T, E>,
) -> Result<[T; N], E> {
	let mut arr = [const { None }; N];
	for (index, slot) in arr.iter_mut().enumerate() {
		*slot = Some(init(index)?);
	}
	Ok(arr.map(Option::unwrap))
}
