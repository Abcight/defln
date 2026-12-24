//! Columnar and bulk sequence/array serialization algorithms.

mod fixed;
mod length_prefixed;
mod tagged;

use std::mem;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnarSequence,
	FixedWidth, ParColumnCursor, SequenceColumnExt, VecDequeCursor, advance_by_value,
	deserialize_column_scanning_with, sealed,
};
use crate::direct::Fallback;
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, check_zero_width_collection_len, ensure_len_at,
	read_len_at_with_prefix_len, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

pub use fixed::{
	ByteSequenceAlgorithm, FixedSequenceAlgorithm, PackedBoolArrayAlgorithm,
	PackedBoolSequenceAlgorithm,
};
pub use length_prefixed::{ColumnarVecAlgorithm, StringCollectionAlgorithm};
pub(crate) use length_prefixed::{decode_owned_utf8, validate_utf8};
pub use tagged::{
	ColumnarOptionAlgorithm, ColumnarResultAlgorithm, EnumTagIter,
	UnitEnumSequenceAlgorithm, read_enum_tags_and_tally, scan_enum_tags_at,
};

#[inline]
fn split_optional_cursor<P: ParColumnCursor>(
	cursor: Option<P>,
	left_count: usize,
	right_count: usize,
) -> BinResult<(Option<P>, Option<P>)> {
	if left_count == 0 {
		Ok((None, cursor))
	} else if right_count == 0 {
		Ok((cursor, None))
	} else {
		let c = cursor.ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		let (l, r) = c.split_at(left_count)?;
		Ok((Some(l), Some(r)))
	}
}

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

// ---------------------------------------------------------------------------
// ScanningSequenceAlgorithm & StandardArrayAlgorithm
// ---------------------------------------------------------------------------

/// The general sequence algorithm for variable-width elements.
///
/// Encodes a canonical varint length prefix followed by each element back-to-back.
pub struct ScanningSequenceAlgorithm;

impl sealed::Sealed for ScanningSequenceAlgorithm {}

impl<T: BinSerialize> SequenceColumnExt<T> for ScanningSequenceAlgorithm {
	type Cursor<'a> = VecDequeCursor<T::DeserTarget>;
	type ParCursor<'a> = VecDequeCursor<T::DeserTarget>;
	type Direct = Fallback;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const IS_ZERO_WIRE_WIDTH: bool = T::WIRE_WIDTH.is_zero();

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
		if T::WIRE_WIDTH.is_zero() {
			check_zero_width_collection_len::<T::DeserTarget>(count)?;
		}
		let skip = |reader: &mut BinReader<'_>, n| {
			let size = <Self as SequenceColumnExt<T>>::column_serialized_len_at(
				reader.rest(),
				0,
				n,
			)?;
			reader.skip(size)
		};
		skip(reader, range.start)?;
		let rows = deserialize_column_scanning_with::<T>(
			reader,
			range.len(),
			T::deserialize,
		)?;
		skip(reader, count - range.end)?;
		Ok(VecDequeCursor(rows.into()))
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_column_scanning_with::<T>(reader, count, T::deserialize_par)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_column_scanning_with::<T>(reader, count, T::deserialize)
	}
}

impl<T: BinSerialize> BinarySequenceAlgorithm<T> for ScanningSequenceAlgorithm {
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let prefix = serialized_len_prefix(values.len());
		let payload = match T::WIRE_WIDTH.as_fixed() {
			Some(width) => values.len().saturating_mul(width),
			None => values
				.len()
				.saturating_mul(mem::size_of::<T>().min(8))
				.min(crate::format::MAX_PREALLOC_BYTES),
		};
		buffer.reserve(prefix.saturating_add(payload));
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<T>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}

/// The default fixed-length array algorithm.
pub struct StandardArrayAlgorithm;

impl<T: BinSerialize, const N: usize> BinaryArrayAlgorithm<T, N>
	for StandardArrayAlgorithm
{
	const WIRE_WIDTH: WireWidth = T::WIRE_WIDTH.checked_mul(N);

	#[inline]
	fn serialize(values: &[T; N], buffer: &mut Vec<u8>) {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			buffer.reserve(width);
		}
		for value in values {
			value.serialize(buffer);
		}
	}

	#[inline]
	fn serialized_len(values: &[T; N]) -> usize {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			return width;
		}
		values.iter().map(BinSerialize::serialized_len).sum()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			ensure_len_at(bytes, offset, width)?;
			return Ok(width);
		}
		ensure_len_at(bytes, offset, 0)?;
		let mut cursor = offset;
		for _ in 0..N {
			cursor = advance_by_value::<T>(bytes, cursor)?;
		}
		Ok(cursor - offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			let bytes = reader.read_exact(width)?;
			let mut sub = BinReader::with_max_depth(bytes, reader.remaining_depth());
			return try_init_array(|_| T::deserialize(&mut sub));
		}
		try_init_array(|_| T::deserialize(reader))
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		try_init_array(|_| T::deserialize_par(reader))
	}

	#[inline]
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()>
	where
		T: FixedWidth,
	{
		let element_width = T::WIDTH;
		let expected = element_width
			.checked_mul(N)
			.ok_or(BinError::LengthOverflow(N as u64))?;
		if destination.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: destination.len(),
			});
		}
		if element_width == 0 {
			for value in values {
				value.encode_region(&mut [])?;
			}
		} else {
			for (value, region) in values
				.iter()
				.zip(destination.chunks_exact_mut(element_width))
			{
				value.encode_region(region)?;
			}
		}
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		let element_width = T::WIDTH;
		let expected = element_width
			.checked_mul(N)
			.ok_or(BinError::LengthOverflow(N as u64))?;
		if bytes.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: bytes.len(),
			});
		}
		if element_width == 0 {
			try_init_array(|_| T::decode_region(&[]))
		} else {
			let mut chunks = bytes.chunks_exact(element_width);
			try_init_array(|_| {
				let region = chunks.next().ok_or(BinError::InvalidRegionLength {
					expected,
					actual: bytes.len(),
				})?;
				T::decode_region(region)
			})
		}
	}
}

// ---------------------------------------------------------------------------
// ColumnarSequenceAlgorithm
// ---------------------------------------------------------------------------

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
		Some(needed) if needed > remaining => {
			Err(BinError::UnexpectedEof { needed, remaining })
		}
		Some(_) => Ok(()),
	}
}

impl<T: ColumnarSequence> SequenceColumnExt<T> for ColumnarSequenceAlgorithm {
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
		T::serialize_column_items(&refs, false, buffer);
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
		T::column_serialized_len_items(&refs)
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
}

impl<T: ColumnarSequence> BinarySequenceAlgorithm<T> for ColumnarSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		T::serialize_column_items(values, true, buffer);
	}

	#[inline]
	fn serialized_len(values: &[T]) -> usize {
		let col_len = if values.is_empty() {
			0
		} else {
			T::column_serialized_len_items(values)
		};
		serialized_len_prefix(values.len()) + col_len
	}

	#[inline]
	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		if T::HAS_ZERO_WIRE_WIDTH {
			check_zero_width_collection_len::<T::DeserTarget>(count)?;
		}
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		ensure_len_at(bytes, col_offset, 0)?;
		ensure_columnar_min_bytes::<T>(count, bytes.len() - col_offset)?;
		let mut reader = BinReader::new(&bytes[col_offset..]);
		T::deserialize_column_element(&mut reader, count, index)
	}
}
