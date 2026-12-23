use crate::api::{
	BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor, SequenceColumnExt, sealed,
};
use crate::direct::{DirectEncode, DirectLayout, OutputRegion, SliceWriter};
use crate::error::{BinError, BinResult};
use crate::format::{ensure_len_at, read_len, serialized_len_prefix, write_len};
use crate::reader::BinReader;

use super::FixedSequenceAlgorithm;

/// A bulk-copy sequence algorithm for `u8` slices and vectors.
///
/// Copies raw byte payloads directly via `extend_from_slice` / `to_vec` without
/// zero-filling or per-byte iteration.
pub struct ByteSequenceAlgorithm;

impl sealed::Sealed for ByteSequenceAlgorithm {}

#[doc(hidden)]
#[derive(Default)]
pub struct ByteDirect;

impl DirectEncode<u8> for ByteDirect {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = DirectLayout::Fixed;

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		count
	}

	#[inline(always)]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> SliceWriter<'a> {
		dst.into_writer()
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut SliceWriter<'_>,
		values: impl Iterator<Item = &'a u8> + Clone,
		tile_len: usize,
	) where
		u8: 'a,
	{
		let slot = writer.next_slice_mut(tile_len);
		for (dst, &src) in slot.iter_mut().zip(values) {
			*dst = src;
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut SliceWriter<'_>, value: &u8) {
		writer.write_u8(*value);
	}
}

#[doc(hidden)]
pub struct ByteCursor<'a> {
	bytes: &'a [u8],
}

impl ColumnCursor for ByteCursor<'_> {
	type Item = u8;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<u8> {
		let Some((&first, tail)) = self.bytes.split_first() else {
			return Err(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			});
		};
		self.bytes = tail;
		Ok(first)
	}
}

impl ParColumnCursor for ByteCursor<'_> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let Some((left, right)) = self.bytes.split_at_checked(mid) else {
			return Err(BinError::UnexpectedEof {
				needed: mid,
				remaining: self.bytes.len(),
			});
		};
		Ok((Self { bytes: left }, Self { bytes: right }))
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

#[allow(private_interfaces)]
impl SequenceColumnExt<u8> for ByteSequenceAlgorithm {
	type Cursor<'a> = ByteCursor<'a>;
	type ParCursor<'a> = ByteCursor<'a>;
	type Direct = ByteDirect;
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(ByteCursor {
			bytes: reader.read_exact(count)?,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		Self::open_cursor(reader, count)
	}

	#[inline]
	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		u8: 'a,
		I: Iterator<Item = &'a u8> + Clone,
	{
		buffer.reserve(count);
		buffer.extend(values.copied());
	}

	#[inline]
	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		u8: 'a,
		I: Iterator<Item = &'a [u8]> + Clone,
	{
		buffer.reserve(total_elems);
		for slice in slices {
			buffer.extend_from_slice(slice);
		}
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> usize
	where
		u8: 'a,
		I: Iterator<Item = &'a u8> + Clone,
	{
		count
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> usize
	where
		u8: 'a,
		I: Iterator<Item = &'a [u8]> + Clone,
	{
		total_elems
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		ensure_len_at(bytes, offset, count)?;
		Ok(count)
	}

	#[inline]
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<u8>> {
		Ok(reader.read_exact(count)?.to_vec())
	}

	fn deserialize_flattened_slices(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<u8>>> {
		let bytes = reader.read_exact(total_elems)?;
		let mut out = Vec::with_capacity(count);
		let mut pos = 0usize;
		if lengths_bytes.len() == count {
			for &len_byte in lengths_bytes {
				let span = usize::from(len_byte);
				let end = pos + span;
				let slice = bytes.get(pos..end).ok_or(BinError::UnexpectedEof {
					needed: span,
					remaining: bytes.len().saturating_sub(pos),
				})?;
				out.push(slice.to_vec());
				pos = end;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for _ in 0..count {
				let span = read_len(&mut len_reader)?;
				let end = pos
					.checked_add(span)
					.ok_or(BinError::LengthOverflow(span as u64))?;
				let slice = bytes.get(pos..end).ok_or(BinError::UnexpectedEof {
					needed: span,
					remaining: bytes.len().saturating_sub(pos),
				})?;
				out.push(slice.to_vec());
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
	) -> BinResult<u8> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		ensure_len_at(bytes, offset, count)?;
		Ok(bytes[offset + index])
	}

	#[inline]
	fn deserialize_column_element_with_len(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<(u8, usize)> {
		Ok((Self::deserialize_column_element(bytes, offset, count, index)?, count))
	}

	#[inline]
	fn direct_write_slice(writer: &mut SliceWriter<'_>, values: &[u8]) {
		writer.write_bytes(values);
	}
}

impl BinarySequenceAlgorithm<u8> for ByteSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[u8], buffer: &mut Vec<u8>) {
		buffer.reserve(serialized_len_prefix(values.len()) + values.len());
		write_len(buffer, values.len());
		buffer.extend_from_slice(values);
	}
}
