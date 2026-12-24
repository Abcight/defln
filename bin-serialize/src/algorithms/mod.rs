//! Columnar and bulk sequence/array serialization algorithms.

mod fixed;
mod length_prefixed;
mod tagged;

use std::mem;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnarSequence,
	FixedWidth, ParColumnCursor, SequenceColumnExt, VecDequeCursor,
	deserialize_column_scanning, sealed, skip_value_checked,
};
use crate::direct::Fallback;
use crate::error::{BinError, BinResult};
use crate::format::{WireWidth, serialized_len_prefix, write_len};
use crate::reader::BinReader;

pub use fixed::{
	ByteSequenceAlgorithm, FixedSequenceAlgorithm, PackedBoolArrayAlgorithm,
	PackedBoolSequenceAlgorithm,
};
pub(crate) use length_prefixed::validate_utf8;
pub use length_prefixed::{ColumnarVecAlgorithm, StringCollectionAlgorithm};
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
		let c = cursor.ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		let (l, r) = c.split_at(left_count, budget)?;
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
	fn project_element(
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

// This bounds every slot offset, including zero-width elements.
#[inline]
fn check_array_region<T: FixedWidth, const N: usize>(actual: usize) -> BinResult<()> {
	crate::api::check_region_len(actual, fixed::fixed_bytes::<T>(N)?)
}

#[inline]
fn deserialize_array_with<T: BinSerialize, const N: usize>(
	reader: &mut BinReader<'_>,
	decode: fn(&mut BinReader<'_>) -> BinResult<T::DeserTarget>,
) -> BinResult<[T::DeserTarget; N]> {
	if const { T::WIRE_WIDTH.is_zero() && N > 1 } {
		reader.charge_zero_width_mut(N)?;
	}
	if let Some(width) =
		<StandardArrayAlgorithm as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
	{
		let region = reader.read_exact(width)?;
		return reader.decode_region(region, reader.remaining_depth(), |sub| {
			try_init_array(|_| decode(sub))
		});
	}
	try_init_array(|_| decode(reader))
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
			<Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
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
			<Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			return width;
		}
		values.iter().map(BinSerialize::serialized_len).sum()
	}

	#[inline]
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		if let Some(width) =
			<Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			return reader.skip(width);
		}
		for _ in 0..N {
			skip_value_checked::<T>(reader)?;
		}
		Ok(())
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
		check_array_region::<T, N>(destination.len())?;
		for (i, value) in values.iter().enumerate() {
			value
				.encode_region(&mut destination[i * T::WIDTH..(i + 1) * T::WIDTH])?;
		}
		Ok(())
	}

	#[inline]
	fn decode_region_in(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
	) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		check_array_region::<T, N>(bytes.len())?;
		if const { T::WIRE_WIDTH.is_zero() && N > 1 } {
			budget.charge_zero_width(N)?;
		}
		try_init_array(|i| {
			let slot = &bytes[i * T::WIDTH..(i + 1) * T::WIDTH];
			T::decode_region_in(slot, budget, remaining_depth)
		})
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
	if count == 0 || const { T::WIRE_WIDTH.is_zero() } {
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
		T::column_serialized_len(values, count)
	}

	#[inline]
	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		ensure_columnar_min_bytes::<T>(count, reader.remaining())?;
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
			T::column_serialized_len(values.iter(), values.len())
		};
		serialized_len_prefix(values.len()) + col_len
	}
}

#[cfg(test)]
mod tests {
	use crate::api::{BinSerialize, FixedWidth, SequenceColumnExt};
	use crate::direct::{DirectEncode, DirectLayout};
	use crate::format::WireWidth;

	fn assert_fixed_contract<T: FixedWidth>() {
		assert_eq!(T::WIRE_WIDTH, WireWidth::fixed(T::WIDTH));
		assert_eq!(T::WIRE_WIDTH.is_zero(), T::WIDTH == 0);
	}

	fn direct_layout<T: BinSerialize>() -> DirectLayout {
		<<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct as DirectEncode<T>>::LAYOUT
	}

	fn has_bulk_slice_extend<T: BinSerialize>() -> bool {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::HAS_BULK_SLICE_EXTEND
	}

	fn min_column_bytes<T: BinSerialize>(count: usize) -> Option<usize> {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::min_column_bytes(count)
	}

	#[test]
	fn width_and_layout_properties_match_distinct_representations() {
		assert_fixed_contract::<()>();
		assert_fixed_contract::<u8>();
		assert_fixed_contract::<u32>();
		assert_fixed_contract::<bool>();
		assert_fixed_contract::<[bool; 8]>();
		assert_fixed_contract::<[bool; 9]>();
		assert_fixed_contract::<[u32; 4]>();

		// `bool` is 1-byte fixed scalar width, but bit-packed in arrays and columns.
		assert_eq!(bool::WIDTH, 1);
		assert_eq!(<[bool; 8]>::WIDTH, 1);
		assert_eq!(<[bool; 9]>::WIDTH, 2);
		assert_eq!(min_column_bytes::<bool>(9), Some(2));
		assert_eq!(direct_layout::<bool>(), DirectLayout::Fixed);

		// `u8` uniquely enables bulk slice extension for nested byte vectors.
		assert!(has_bulk_slice_extend::<u8>());
		assert!(!has_bulk_slice_extend::<u32>());
		assert_eq!(direct_layout::<u8>(), DirectLayout::Fixed);
		assert_eq!(direct_layout::<u32>(), DirectLayout::Fixed);

		// Variable scalar wire width still supports measured direct column writes.
		assert_eq!(String::WIRE_WIDTH, WireWidth::Variable);
		assert_eq!(direct_layout::<String>(), DirectLayout::Measured);
		assert_eq!(<Option<u32>>::WIRE_WIDTH, WireWidth::Variable);
		assert_eq!(direct_layout::<Option<u32>>(), DirectLayout::Measured);
		assert_eq!(<Vec<u32>>::WIRE_WIDTH, WireWidth::Variable);
		assert_eq!(direct_layout::<Vec<u32>>(), DirectLayout::Measured);

		// Zero-width types propagate across tuples and arrays, with zero min column bytes.
		assert_eq!(<((), ())>::WIRE_WIDTH, WireWidth::Zero);
		assert_eq!(min_column_bytes::<((), ())>(100), Some(0));
		assert_eq!(<[String; 0]>::WIRE_WIDTH, WireWidth::Zero);

		// Non-direct columnar types fall back cleanly.
		assert_eq!(<Result<u32, u32>>::WIRE_WIDTH, WireWidth::Variable);
		assert_eq!(direct_layout::<Result<u32, u32>>(), DirectLayout::Fallback);
		assert_eq!(<(u32, String)>::WIRE_WIDTH, WireWidth::Variable);
		assert_eq!(direct_layout::<(u32, String)>(), DirectLayout::Fallback);
	}
}
