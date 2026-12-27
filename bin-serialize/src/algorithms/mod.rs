//! Columnar and bulk sequence/array serialization algorithms.

mod fixed;
mod length_prefixed;
mod tagged;

use std::mem;
use std::ops::Range;

use crate::__private::{
	ColumnCursor, ColumnarSequence, FixedRegionDecode, ParColumnCursor,
	SequenceColumnExt, VecDequeCursor, check_region_len, sealed,
};
use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, FixedWidth,
	decode_fixed_or_var, deserialize_column_scanning, fixed_width,
};
use crate::direct::Fallback;
use crate::error::{BinError, BinResult};
use crate::format::{WireWidth, ensure_len_at, serialized_len_prefix, write_len};
use crate::reader::BinReader;

pub use fixed::{
	ByteSequenceAlgorithm, FixedRegionSequenceAlgorithm, FixedSequenceAlgorithm,
	PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm,
};
pub use length_prefixed::{ColumnarVecAlgorithm, StringCollectionAlgorithm};
pub(crate) use length_prefixed::{Sequence, validate_utf8};
pub use tagged::{
	ColumnarOptionAlgorithm, ColumnarResultAlgorithm, EnumTagIter,
	UnitEnumSequenceAlgorithm, read_enum_tags_and_tally,
};

#[inline]
fn open_inner_range<'a, T: BinSerialize>(
	reader: &mut BinReader<'a>,
	total: usize,
	range: Range<usize>,
) -> BinResult<Option<<T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>> {
	if total == 0 {
		return Ok(None);
	}
	if range.is_empty() {
		T::SequenceAlgorithm::skip_column(reader, total)?;
		return Ok(None);
	}
	Ok(Some(T::SequenceAlgorithm::open_cursor_range(
		reader, total, range,
	)?))
}

#[inline]
fn split_optional_cursor<P: ParColumnCursor>(
	cursor: Option<P>,
	left_count: usize,
	right_count: usize,
	budget: &BinReader<'_>,
) -> BinResult<(Option<P>, Option<P>)> {
	if left_count == 0 {
		Ok((None, cursor))
	} else if right_count == 0 {
		Ok((cursor, None))
	} else {
		let cursor = cursor.ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		let (left, right) = cursor.split_at(left_count, budget)?;
		Ok((Some(left), Some(right)))
	}
}

#[inline]
pub(super) fn par_deque<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
) -> BinResult<VecDequeCursor<T::DeserTarget>> {
	T::SequenceAlgorithm::deserialize_column_par(reader, count)
		.map(|values| VecDequeCursor(values.into()))
}

#[inline]
pub(super) fn deserialize_nested_par<'a, T, A, C>(
	reader: &mut BinReader<'a>,
	count: usize,
	open_par: impl FnOnce(&mut BinReader<'a>, usize) -> BinResult<C>,
) -> BinResult<Vec<T::DeserTarget>>
where
	T: BinSerialize,
	A: SequenceColumnExt<T>,
	C: ColumnCursor<Item = T::DeserTarget>,
{
	if const { A::HAS_PARALLEL_COLUMN_DECODE }
		&& crate::__private::parallel_column_eligible(reader.remaining())
	{
		return open_par(reader, count)?.take_items(count, reader);
	}
	A::open_par_cursor(reader, count)?
		.into_cursor()?
		.take_items(count, reader)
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
	const SCALAR_ROWS: bool = true;
	type Cursor<'a> = VecDequeCursor<T::DeserTarget>;
	type ParCursor<'a> = VecDequeCursor<T::DeserTarget>;
	type Direct = Fallback;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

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
		<Self as SequenceColumnExt<T>>::skip_column(reader, range.start)?;
		let rows = deserialize_column_scanning::<T>(reader, range.len(), false)?;
		<Self as SequenceColumnExt<T>>::skip_column(reader, count - range.end)?;
		Ok(VecDequeCursor(rows.into()))
	}

	#[inline]
	fn deserialize_element_at(
		reader: &mut BinReader<'_>,
		_count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		<Self as SequenceColumnExt<T>>::skip_column(reader, index)?;
		reader.read_element::<T>(false)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_column_scanning::<T>(reader, count, true)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_column_scanning::<T>(reader, count, false)
	}
}

impl<T: BinSerialize> BinarySequenceAlgorithm<T> for ScanningSequenceAlgorithm {
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let prefix = serialized_len_prefix(values.len());
		let payload = match const { T::WIRE_WIDTH.as_fixed() } {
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

// This bounds every slot offset, including zero-width elements.
#[inline]
fn check_array_region<T: FixedWidth, const N: usize>(actual: usize) -> BinResult<()> {
	check_region_len(actual, fixed::fixed_bytes::<T>(N)?)
}

#[inline]
fn deserialize_array_with<T: BinSerialize, const N: usize>(
	reader: &mut BinReader<'_>,
	decode: fn(&mut BinReader<'_>) -> BinResult<T::DeserTarget>,
) -> BinResult<[T::DeserTarget; N]> {
	if const { T::WIRE_WIDTH.is_zero() && N > 1 } {
		reader.charge_zero_width_mut(N)?;
	}
	let width = <StandardArrayAlgorithm as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH;
	decode_fixed_or_var(width, reader, |sub| try_init_array(|_| decode(sub)))
}

/// The default fixed-length array algorithm.
pub struct StandardArrayAlgorithm;

impl<T: BinSerialize, const N: usize> BinaryArrayAlgorithm<T, N>
	for StandardArrayAlgorithm
{
	const WIRE_WIDTH: WireWidth = T::WIRE_WIDTH.checked_mul(N);

	#[inline]
	fn serialize(values: &[T; N], buffer: &mut Vec<u8>) {
		if let Some(width) =
			const { <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed() }
		{
			buffer.reserve(width);
		}
		for value in values {
			value.serialize(buffer);
		}
	}

	#[inline]
	fn serialized_len(values: &[T; N]) -> usize {
		if let Some(width) =
			const { <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed() }
		{
			return width;
		}
		values.iter().map(BinSerialize::serialized_len).sum()
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		deserialize_array_with::<T, N>(reader, T::deserialize)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		deserialize_array_with::<T, N>(reader, T::deserialize_par)
	}

	#[inline]
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()>
	where
		T: FixedWidth,
	{
		let width = const { fixed_width::<T>() };
		check_array_region::<T, N>(destination.len())?;
		for (index, value) in values.iter().enumerate() {
			value.encode_region(
				&mut destination[index * width..(index + 1) * width],
			)?;
		}
		Ok(())
	}
}

#[inline]
pub(crate) fn decode_standard_array_region_fast<
	T: FixedRegionDecode,
	const N: usize,
>(
	bytes: &[u8],
	budget: &BinReader<'_>,
	remaining_depth: u32,
	par: bool,
) -> BinResult<[T::DeserTarget; N]> {
	let width = const { fixed_width::<T>() };
	check_array_region::<T, N>(bytes.len())?;
	if const { T::WIRE_WIDTH.is_zero() && N > 1 } {
		budget.charge_zero_width(N)?;
	}
	try_init_array(|index| {
		let slot = &bytes[index * width..(index + 1) * width];
		T::decode_region_fast(slot, budget, remaining_depth, par)
	})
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
	rest: &[u8],
) -> BinResult<()> {
	if count == 0 || const { T::WIRE_WIDTH.is_zero() } {
		return Ok(());
	}
	let needed =
		T::min_column_bytes(count).ok_or(BinError::LengthOverflow(count as u64))?;
	ensure_len_at(rest, 0, needed)
}

impl<T: ColumnarSequence> SequenceColumnExt<T> for ColumnarSequenceAlgorithm {
	type Cursor<'a> = VecDequeCursor<T::DeserTarget>;
	type ParCursor<'a> = VecDequeCursor<T::DeserTarget>;
	type Direct = Fallback;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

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
		ensure_columnar_min_bytes::<T>(count, reader.rest())?;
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

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		if count == 0 {
			return;
		}
		let mut refs: Vec<&T> = Vec::with_capacity(count);
		for slice in slices {
			refs.extend(slice);
		}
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
		T::column_serialized_len(values, count)
	}

	#[inline]
	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		ensure_columnar_min_bytes::<T>(count, reader.rest())?;
		if count == 0 {
			return Ok(());
		}
		T::skip_column(reader, count)
	}

	#[inline]
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		ensure_columnar_min_bytes::<T>(count, reader.rest())?;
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
		ensure_columnar_min_bytes::<T>(count, reader.rest())?;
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
}
