use std::marker::PhantomData;

use crate::api::{
	BinarySequenceAlgorithm, ColumnCursor, FixedWidth, ParColumnCursor,
	SequenceColumnExt, sealed,
};
use crate::direct::{DirectEncode, DirectLayout, OutputRegion, SliceWriter};
use crate::error::{BinError, BinResult};
use crate::format::{
	bounded_capacity_for, ensure_len_at, read_len, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

/// The sequence algorithm for types implementing [`FixedWidth`].
///
/// Encodes a canonical varint element count followed by tightly packed
/// fixed-width regions, validating the complete payload length before decoding
/// any element.
pub struct FixedSequenceAlgorithm;

impl sealed::Sealed for FixedSequenceAlgorithm {}

#[inline]
fn write_fixed_regions<'a, T: FixedWidth + 'a>(
	writer: &mut SliceWriter<'_>,
	values: impl Iterator<Item = &'a T>,
) {
	let width = T::WIDTH;
	if width == 0 {
		for value in values {
			let _ = value.encode_region(&mut []);
		}
	} else {
		for value in values {
			let slot = writer.next_slice_mut(width);
			let res = value.encode_region(slot);
			debug_assert!(res.is_ok());
		}
	}
}

#[inline]
fn decode_fixed_region_par<T: FixedWidth>(region: &[u8]) -> BinResult<T::DeserTarget> {
	let mut elem_reader = BinReader::new(region);
	let value = T::deserialize_par(&mut elem_reader)?;
	if !elem_reader.is_empty() {
		return Err(BinError::InvalidRegionLength {
			expected: region.len() - elem_reader.remaining(),
			actual: region.len(),
		});
	}
	Ok(value)
}

#[inline]
fn decode_fixed_slice<T: FixedWidth>(
	bytes: &[u8],
	count: usize,
) -> BinResult<Vec<T::DeserTarget>> {
	let width = T::WIDTH;
	if width == 0 {
		let mut items =
			Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(count, 0));
		for _ in 0..count {
			items.push(T::decode_region(&[])?);
		}
		return Ok(items);
	}
	let mut items = Vec::with_capacity(count);
	for region in bytes.chunks_exact(width) {
		let value = T::decode_region(region)?;
		// Safe-Rust hint: proves `items.len() < items.capacity()` so LLVM elides `Vec::grow_one`.
		if items.len() == items.capacity() {
			return Err(BinError::LengthOverflow(count as u64));
		}
		items.push(value);
	}
	Ok(items)
}

#[doc(hidden)]
#[derive(Default)]
pub struct FixedDirect;

impl<T: FixedWidth> DirectEncode<T> for FixedDirect {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = DirectLayout::Fixed;

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		count * T::WIDTH
	}

	#[inline(always)]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> SliceWriter<'a> {
		dst.into_writer()
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut SliceWriter<'_>,
		values: impl Iterator<Item = &'a T> + Clone,
		_tile_len: usize,
	) where
		T: 'a,
	{
		write_fixed_regions(writer, values);
	}

	#[inline(always)]
	fn write_one(writer: &mut SliceWriter<'_>, value: &T) {
		let width = T::WIDTH;
		if width == 0 {
			let _ = value.encode_region(&mut []);
		} else {
			let slot = writer.next_slice_mut(width);
			let res = value.encode_region(slot);
			debug_assert!(res.is_ok());
		}
	}
}

#[doc(hidden)]
pub struct FixedCursor<'a, T> {
	bytes: &'a [u8],
	use_par: bool,
	_marker: PhantomData<fn() -> T>,
}

impl<T: FixedWidth> ColumnCursor for FixedCursor<'_, T> {
	type Item = T::DeserTarget;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<T::DeserTarget> {
		let width = T::WIDTH;
		let slice = if width == 0 {
			&[]
		} else {
			let Some((head, tail)) = self.bytes.split_at_checked(width) else {
				return Err(BinError::UnexpectedEof {
					needed: width,
					remaining: self.bytes.len(),
				});
			};
			self.bytes = tail;
			head
		};
		if self.use_par {
			decode_fixed_region_par::<T>(slice)
		} else {
			T::decode_region(slice)
		}
	}
}

impl<T: FixedWidth> ParColumnCursor for FixedCursor<'_, T> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let width = T::WIDTH;
		if width == 0 {
			return Ok((
				Self {
					bytes: &[],
					use_par: self.use_par,
					_marker: PhantomData,
				},
				Self {
					bytes: &[],
					use_par: self.use_par,
					_marker: PhantomData,
				},
			));
		}
		let byte_mid = mid
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(mid as u64))?;
		let Some((l, r)) = self.bytes.split_at_checked(byte_mid) else {
			return Err(BinError::UnexpectedEof {
				needed: byte_mid,
				remaining: self.bytes.len(),
			});
		};
		Ok((
			Self {
				bytes: l,
				use_par: self.use_par,
				_marker: PhantomData,
			},
			Self {
				bytes: r,
				use_par: self.use_par,
				_marker: PhantomData,
			},
		))
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

#[allow(private_interfaces)]
impl<T: FixedWidth> SequenceColumnExt<T> for FixedSequenceAlgorithm {
	type Cursor<'a> = FixedCursor<'a, T>;
	type ParCursor<'a> = FixedCursor<'a, T>;
	type Direct = FixedDirect;
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;
	const IS_ZERO_WIRE_WIDTH: bool = T::WIDTH == 0;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let payload_len = count
			.checked_mul(T::WIDTH)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let bytes = reader.read_exact(payload_len)?;
		Ok(FixedCursor {
			bytes,
			use_par: false,
			_marker: PhantomData,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let mut cursor = <Self as SequenceColumnExt<T>>::open_cursor(reader, count)?;
		cursor.use_par = true;
		Ok(cursor)
	}

	#[inline]
	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		let width = T::WIDTH;
		if width == 0 {
			for value in values {
				let _ = value.encode_region(&mut []);
			}
			return;
		}
		let payload_len = count * width;
		let start = buffer.len();
		let end = start + payload_len;
		buffer.resize(end, 0);
		for (value, region) in values.zip(buffer[start..end].chunks_exact_mut(width)) {
			let res = value.encode_region(region);
			debug_assert!(res.is_ok());
		}
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		count * T::WIDTH
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		total_elems * T::WIDTH
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		ensure_len_at(bytes, offset, 0)?;
		let payload_len = count
			.checked_mul(T::WIDTH)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		ensure_len_at(bytes, offset, payload_len)?;
		Ok(payload_len)
	}

	#[inline]
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		let payload_len = count
			.checked_mul(T::WIDTH)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let bytes = reader.read_exact(payload_len)?;
		decode_fixed_slice::<T>(bytes, count)
	}

	#[inline]
	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		let width = T::WIDTH;
		let payload_len = count
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let bytes = reader.read_exact(payload_len)?;
		if width == 0 {
			let mut items =
				Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(count, 0));
			for _ in 0..count {
				items.push(decode_fixed_region_par::<T>(&[])?);
			}
			return Ok(items);
		}
		let mut items = Vec::with_capacity(count);
		for region in bytes.chunks_exact(width) {
			let value = decode_fixed_region_par::<T>(region)?;
			if items.len() == items.capacity() {
				return Err(BinError::LengthOverflow(count as u64));
			}
			items.push(value);
		}
		Ok(items)
	}

	fn deserialize_flattened_slices(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		let width = T::WIDTH;
		if width == 0 {
			let flat = <Self as SequenceColumnExt<T>>::deserialize_column(
				reader,
				total_elems,
			)?;
			return crate::api::split_flat_vec(flat, lengths_bytes, count);
		}
		let byte_len = total_elems
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(total_elems as u64))?;
		let bytes = reader.read_exact(byte_len)?;
		let mut out = Vec::with_capacity(count);
		let mut pos = 0usize;
		if lengths_bytes.len() == count {
			for &len_byte in lengths_bytes {
				let len = usize::from(len_byte);
				let span = len * width;
				let end = pos + span;
				let slice = bytes.get(pos..end).ok_or(BinError::UnexpectedEof {
					needed: span,
					remaining: bytes.len().saturating_sub(pos),
				})?;
				out.push(decode_fixed_slice::<T>(slice, len)?);
				pos = end;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for _ in 0..count {
				let len = read_len(&mut len_reader)?;
				let span = len
					.checked_mul(width)
					.ok_or(BinError::LengthOverflow(len as u64))?;
				let end = pos
					.checked_add(span)
					.ok_or(BinError::LengthOverflow(span as u64))?;
				let slice = bytes.get(pos..end).ok_or(BinError::UnexpectedEof {
					needed: span,
					remaining: bytes.len().saturating_sub(pos),
				})?;
				out.push(decode_fixed_slice::<T>(slice, len)?);
				pos = end;
			}
		}
		Ok(out)
	}

	#[inline]
	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		let (elem, _) =
			<Self as SequenceColumnExt<T>>::deserialize_column_element_with_len(
				bytes, offset, count, index,
			)?;
		Ok(elem)
	}

	#[inline]
	fn deserialize_column_element_with_len(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<(T::DeserTarget, usize)> {
		let width = T::WIDTH;
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		ensure_len_at(bytes, offset, 0)?;
		let payload_len = count
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		ensure_len_at(bytes, offset, payload_len)?;
		let distance = index
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(index as u64))?;
		let elem_offset = offset
			.checked_add(distance)
			.ok_or(BinError::LengthOverflow(distance as u64))?;
		ensure_len_at(bytes, elem_offset, width)?;
		let elem = T::decode_region(&bytes[elem_offset..elem_offset + width])?;
		Ok((elem, payload_len))
	}

	#[inline]
	fn direct_write_slice(writer: &mut SliceWriter<'_>, values: &[T]) {
		write_fixed_regions(writer, values.iter());
	}
}

impl<T: FixedWidth> BinarySequenceAlgorithm<T> for FixedSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let total_len =
			serialized_len_prefix(values.len()) + values.len() * T::WIDTH;
		buffer.reserve(total_len);
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<T>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}
