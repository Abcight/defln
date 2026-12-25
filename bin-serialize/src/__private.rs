pub use crate::algorithms::{
	ByteSequenceAlgorithm, ColumnarOptionAlgorithm, ColumnarResultAlgorithm,
	ColumnarSequenceAlgorithm, ColumnarVecAlgorithm, EnumTagIter,
	PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm, StringCollectionAlgorithm,
	UnitEnumSequenceAlgorithm, read_enum_tags_and_tally,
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
