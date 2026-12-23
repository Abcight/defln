use std::ops::Range;

use crate::api::{
	BinarySequenceAlgorithm, ColumnarSequence, SequenceColumnExt, VecDequeCursor,
	sealed,
};
use crate::direct::Fallback;
use crate::error::{BinError, BinResult};
use crate::format::{ensure_len_at, serialized_len_prefix};
use crate::reader::BinReader;

use super::ScanningSequenceAlgorithm;

/// Columnar sequence algorithm for derived non-fixed structs, derived enums,
/// and tuples implementing [`ColumnarSequence`].
pub struct ColumnarSequenceAlgorithm;

impl sealed::Sealed for ColumnarSequenceAlgorithm {}

#[inline(always)]
fn ensure_columnar_min_bytes<T: ColumnarSequence>(
	count: usize,
	remaining: usize,
) -> BinResult<()> {
	if count == 0 || T::HAS_ZERO_WIRE_WIDTH {
		return Ok(());
	}
	match T::min_column_bytes(count) {
		None => Err(BinError::LengthOverflow(count as u64)),
		Some(0) => Ok(()),
		Some(needed) => {
			if needed > remaining {
				return Err(BinError::UnexpectedEof { needed, remaining });
			}
			Ok(())
		}
	}
}

impl<T> SequenceColumnExt<T> for ColumnarSequenceAlgorithm
where
	T: ColumnarSequence,
{
	type Cursor<'a> = VecDequeCursor<T::DeserTarget>;
	type ParCursor<'a> = VecDequeCursor<T::DeserTarget>;
	type Direct = Fallback;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const IS_ZERO_WIRE_WIDTH: bool = T::HAS_ZERO_WIRE_WIDTH;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(VecDequeCursor(
			<Self as SequenceColumnExt<T>>::deserialize_column(reader, count)?.into(),
		))
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		Ok(VecDequeCursor(
			<Self as SequenceColumnExt<T>>::deserialize_column_par(reader, count)?
				.into(),
		))
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		ensure_columnar_min_bytes::<T>(count, reader.remaining())?;
		let rows = if range == (0..count) {
			T::deserialize_column(reader, count)?
		} else {
			T::deserialize_column_range(reader, count, range)?
		};
		Ok(VecDequeCursor(rows.into()))
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if count == 0 {
			return;
		}
		let mut refs = Vec::with_capacity(count);
		refs.extend(values);
		T::serialize_column_refs(&refs, buffer);
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let mut refs = Vec::with_capacity(count);
		refs.extend(values);
		T::column_serialized_len_refs(&refs)
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		ensure_len_at(bytes, offset, 0)?;
		ensure_columnar_min_bytes::<T>(count, bytes.len() - offset)?;
		if count == 0 {
			return Ok(0);
		}
		T::column_serialized_len_at(bytes, offset, count)
	}

	#[inline]
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		ensure_columnar_min_bytes::<T>(count, reader.remaining())?;
		if count == 0 {
			return Ok(Vec::new());
		}
		T::deserialize_column(reader, count)
	}

	#[inline]
	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		ensure_columnar_min_bytes::<T>(count, reader.remaining())?;
		if count == 0 {
			return Ok(Vec::new());
		}
		T::deserialize_column_par(reader, count)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		T::min_column_bytes(count)
	}

	#[inline]
	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		T::min_column_bytes(count).unwrap_or(usize::MAX)
	}

	#[inline]
	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		ensure_len_at(bytes, offset, 0)?;
		ensure_columnar_min_bytes::<T>(count, bytes.len() - offset)?;
		T::deserialize_column_element(bytes, offset, count, index)
	}
}

impl<T> BinarySequenceAlgorithm<T> for ColumnarSequenceAlgorithm
where
	T: ColumnarSequence,
{
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		T::serialize_slice_with_len(values, buffer);
	}

	#[inline]
	fn serialized_len(values: &[T]) -> usize {
		let col_len = if values.is_empty() {
			0
		} else {
			T::column_serialized_len_slice(values)
		};
		serialized_len_prefix(values.len()) + col_len
	}
}
