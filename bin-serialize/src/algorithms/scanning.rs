use std::mem;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, FixedWidth,
	SequenceColumnExt, VecDequeCursor, advance_by_value,
	deserialize_column_range_scanning, deserialize_column_scanning,
	deserialize_column_scanning_par, sealed,
};
use crate::direct::Fallback;
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, check_zero_width_collection_len, ensure_len_at, serialized_len_prefix,
	write_len,
};
use crate::reader::BinReader;

use super::try_init_array;

/// The general sequence algorithm for variable-width elements.
///
/// Encodes a canonical varint length prefix followed by each element back-to-back.
pub struct ScanningSequenceAlgorithm;

impl sealed::Sealed for ScanningSequenceAlgorithm {}

impl<T> SequenceColumnExt<T> for ScanningSequenceAlgorithm
where
	T: BinSerialize,
{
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
		let rows = deserialize_column_scanning::<T>(reader, range.len())?;
		skip(reader, count - range.end)?;
		Ok(VecDequeCursor(rows.into()))
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_column_scanning_par::<T>(reader, count)
	}

	fn deserialize_column_range(
		bytes: &[u8],
		offset: usize,
		count: usize,
		start: usize,
		len: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_column_range_scanning::<T>(bytes, offset, count, start, len)
	}
}

impl<T> BinarySequenceAlgorithm<T> for ScanningSequenceAlgorithm
where
	T: BinSerialize,
{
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

impl<T, const N: usize> BinaryArrayAlgorithm<T, N> for StandardArrayAlgorithm
where
	T: BinSerialize,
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
		let mut total = 0usize;
		for value in values {
			total += value.serialized_len();
		}
		total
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
