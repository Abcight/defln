//! Fixed-width, raw-byte, and bit-packed boolean sequence/array algorithms.

use std::marker::PhantomData;

use crate::api::{
	BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor, FixedWidth,
	ParColumnCursor, SequenceColumnExt, sealed,
};
use crate::direct::{
	DirectEncode, DirectLayout, OutputRegion, SliceWriter, append_reserved_vec,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, bounded_capacity_for, ensure_len_at, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

use super::for_each_quic_len;

// ---------------------------------------------------------------------------
// FixedSequenceAlgorithm
// ---------------------------------------------------------------------------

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
	count: usize,
) {
	let width = T::WIDTH;
	if width == 0 {
		for value in values {
			let _ = value.encode_region(&mut []);
		}
	} else {
		let dst = writer.next_slice_mut(count * width);
		for (value, slot) in values.zip(dst.chunks_exact_mut(width)) {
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

#[inline(always)]
fn decode_fixed_slice_with<T: FixedWidth>(
	bytes: &[u8],
	count: usize,
	mut decode: impl FnMut(&[u8]) -> BinResult<T::DeserTarget>,
) -> BinResult<Vec<T::DeserTarget>> {
	let width = T::WIDTH;
	if width == 0 {
		let mut items =
			Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(count, 0));
		for _ in 0..count {
			items.push(decode(&[])?);
		}
		return Ok(items);
	}
	let mut items = Vec::with_capacity(count);
	for region in bytes.chunks_exact(width) {
		let value = decode(region)?;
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
		tile_len: usize,
	) where
		T: 'a,
	{
		write_fixed_regions(writer, values, tile_len);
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
		let (left, right) = if T::WIDTH == 0 {
			(&[][..], &[][..])
		} else {
			let byte_mid = mid
				.checked_mul(T::WIDTH)
				.ok_or(BinError::LengthOverflow(mid as u64))?;
			self.bytes
				.split_at_checked(byte_mid)
				.ok_or(BinError::UnexpectedEof {
					needed: byte_mid,
					remaining: self.bytes.len(),
				})?
		};
		Ok((
			Self {
				bytes: left,
				use_par: self.use_par,
				_marker: PhantomData,
			},
			Self {
				bytes: right,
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
		Ok(FixedCursor {
			bytes: reader.read_exact(payload_len)?,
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
		append_reserved_vec(buffer, count * width, |region| {
			let mut w = region.into_writer();
			write_fixed_regions(&mut w, values, count);
			w.finish();
		});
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
		decode_fixed_slice_with::<T>(reader.read_exact(payload_len)?, count, T::decode_region)
	}

	#[inline]
	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		let payload_len = count
			.checked_mul(T::WIDTH)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		decode_fixed_slice_with::<T>(
			reader.read_exact(payload_len)?,
			count,
			decode_fixed_region_par::<T>,
		)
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
		for_each_quic_len(lengths_bytes, count, |len| {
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
			out.push(decode_fixed_slice_with::<T>(slice, len, T::decode_region)?);
			pos = end;
			Ok(())
		})?;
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
		write_fixed_regions(writer, values.iter(), values.len());
	}
}

impl<T: FixedWidth> BinarySequenceAlgorithm<T> for FixedSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		buffer.reserve(serialized_len_prefix(values.len()) + values.len() * T::WIDTH);
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<T>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}

// ---------------------------------------------------------------------------
// ByteSequenceAlgorithm
// ---------------------------------------------------------------------------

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
		for_each_quic_len(lengths_bytes, count, |span| {
			let end = pos
				.checked_add(span)
				.ok_or(BinError::LengthOverflow(span as u64))?;
			let slice = bytes.get(pos..end).ok_or(BinError::UnexpectedEof {
				needed: span,
				remaining: bytes.len().saturating_sub(pos),
			})?;
			out.push(slice.to_vec());
			pos = end;
			Ok(())
		})?;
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

// ---------------------------------------------------------------------------
// PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm & bitmap helpers
// ---------------------------------------------------------------------------

const UNPACK_BOOL_TABLE: [[bool; 8]; 256] = {
	let mut table = [[false; 8]; 256];
	let mut byte = 0usize;
	while byte < 256 {
		let mut bit = 0usize;
		while bit < 8 {
			table[byte][bit] = (byte & (1 << bit)) != 0;
			bit += 1;
		}
		byte += 1;
	}
	table
};

// Pack 8 boolean bytes (`0` or `1`) into a single LSB-first bitmask byte using
// a SWAR multiply: byte `k` (at bit `8*k`) multiplied by `1 << (56 - 7*k)` lands
// at bit `56 + k`, so the top byte of the product holds all 8 bits.
#[inline]
fn pack_8_bools(chunk: &[bool; 8]) -> u8 {
	let word = u64::from_le_bytes([
		u8::from(chunk[0]),
		u8::from(chunk[1]),
		u8::from(chunk[2]),
		u8::from(chunk[3]),
		u8::from(chunk[4]),
		u8::from(chunk[5]),
		u8::from(chunk[6]),
		u8::from(chunk[7]),
	]);
	(word.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
}

#[inline]
fn pack_rem_bools(rem: &[bool]) -> u8 {
	rem.iter()
		.enumerate()
		.fold(0, |acc, (bit, &value)| acc | (u8::from(value) << bit))
}

#[inline]
fn push_packed_bools(values: &[bool], buffer: &mut Vec<u8>) {
	let (chunks, rem) = values.as_chunks::<8>();
	buffer.extend(chunks.iter().map(pack_8_bools));
	if !rem.is_empty() {
		buffer.push(pack_rem_bools(rem));
	}
}

#[inline]
fn decode_packed_bools<const N: usize>(bytes: &[u8]) -> [bool; N] {
	let mut out = [false; N];
	let (chunks, rem) = out.as_chunks_mut::<8>();
	for (chunk, &byte) in chunks.iter_mut().zip(bytes) {
		*chunk = UNPACK_BOOL_TABLE[usize::from(byte)];
	}
	if const { !N.is_multiple_of(8) } {
		rem.copy_from_slice(
			&UNPACK_BOOL_TABLE[usize::from(bytes[const { N / 8 }])][..rem.len()],
		);
	}
	out
}

/// Bit-packed array algorithm for `[bool; N]`.
pub struct PackedBoolArrayAlgorithm;

impl<const N: usize> BinaryArrayAlgorithm<bool, N> for PackedBoolArrayAlgorithm {
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(N.div_ceil(8));

	#[inline]
	fn serialize(values: &[bool; N], buffer: &mut Vec<u8>) {
		buffer.reserve(const { N.div_ceil(8) });
		push_packed_bools(values, buffer);
	}

	#[inline]
	fn serialized_len(_: &[bool; N]) -> usize {
		const { N.div_ceil(8) }
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let width = const { N.div_ceil(8) };
		ensure_len_at(bytes, offset, width)?;
		Ok(width)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[bool; N]> {
		Ok(decode_packed_bools(
			reader.read_exact(const { N.div_ceil(8) })?,
		))
	}

	#[inline]
	fn encode_region(values: &[bool; N], destination: &mut [u8]) -> BinResult<()> {
		let expected = const { N.div_ceil(8) };
		if destination.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: destination.len(),
			});
		}
		let (chunks, rem) = values.as_chunks::<8>();
		let mut dst = destination.iter_mut();
		for (chunk, byte) in chunks.iter().zip(dst.by_ref()) {
			*byte = pack_8_bools(chunk);
		}
		if !rem.is_empty()
			&& let Some(byte) = dst.next()
		{
			*byte = pack_rem_bools(rem);
		}
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[bool; N]> {
		let expected = const { N.div_ceil(8) };
		if bytes.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: bytes.len(),
			});
		}
		Ok(decode_packed_bools(bytes))
	}
}

#[inline]
pub fn write_bitmask_iter(
	bits: impl Iterator<Item = bool>,
	count: usize,
	buffer: &mut Vec<u8>,
) {
	append_reserved_vec(buffer, count.div_ceil(8), |region| {
		let mut w = region.into_writer();
		w.write_bitmask_tile(bits, count);
		w.finish();
	});
}

#[inline]
pub fn count_bitmap_ones(bitmap: &[u8], count: usize) -> usize {
	let full = count / 8;
	let rem = count % 8;
	let (words, tail) = bitmap[..full].as_chunks::<8>();
	let mut total: usize = words
		.iter()
		.map(|&w| u64::from_le_bytes(w).count_ones() as usize)
		.sum();
	total += tail
		.iter()
		.map(|&byte| byte.count_ones() as usize)
		.sum::<usize>();
	if rem > 0 {
		let mask = (1u8 << rem) - 1;
		total += (bitmap[full] & mask).count_ones() as usize;
	}
	total
}

pub(crate) struct BitmapSetBitScanner<'a> {
	words: &'a [[u8; 8]],
	tail: &'a [u8],
	count: usize,
	word_idx: usize,
	current_word: u64,
	word_base: usize,
	tail_loaded: bool,
}

impl<'a> BitmapSetBitScanner<'a> {
	#[inline]
	pub(crate) fn new(bitmap: &'a [u8], count: usize) -> Self {
		let full_word_bytes = (count / 64) * 8;
		let (words, _) = bitmap[..full_word_bytes].as_chunks::<8>();
		Self {
			words,
			tail: &bitmap[full_word_bytes..count.div_ceil(8)],
			count,
			word_idx: 0,
			current_word: 0,
			word_base: 0,
			tail_loaded: false,
		}
	}

	#[inline(always)]
	pub(crate) fn next_set_bit(&mut self) -> Option<usize> {
		while self.current_word == 0 {
			if let Some(&chunk) = self.words.get(self.word_idx) {
				self.word_base = self.word_idx * 64;
				self.word_idx += 1;
				self.current_word = u64::from_le_bytes(chunk);
			} else if !self.tail_loaded {
				self.tail_loaded = true;
				let base = self.words.len() * 64;
				let valid_bits = self.count.saturating_sub(base);
				if valid_bits == 0 {
					return None;
				}
				let mut w = 0u64;
				for (i, &b) in self.tail.iter().enumerate() {
					w |= u64::from(b) << (i * 8);
				}
				if valid_bits < 64 {
					w &= (1u64 << valid_bits) - 1;
				}
				self.word_base = base;
				self.current_word = w;
				if w == 0 {
					return None;
				}
			} else {
				return None;
			}
		}
		let tz = self.current_word.trailing_zeros() as usize;
		self.current_word &= self.current_word - 1;
		Some(self.word_base + tz)
	}
}

#[inline]
pub fn read_bit_at(bitmap: &[u8], index: usize) -> bool {
	(bitmap[index / 8] >> (index % 8)) & 1 != 0
}

#[inline]
fn unpack_bool_bytes(bytes: &[u8], count: usize) -> Vec<bool> {
	let mut out = vec![false; count];
	let (chunks, rem) = out.as_chunks_mut::<8>();
	for (chunk, &byte) in chunks.iter_mut().zip(bytes) {
		*chunk = UNPACK_BOOL_TABLE[usize::from(byte)];
	}
	if !rem.is_empty() {
		rem.copy_from_slice(
			&UNPACK_BOOL_TABLE[usize::from(bytes[count / 8])][..rem.len()],
		);
	}
	out
}

/// Bit-packed sequence algorithm for `Vec<bool>` and `bool` columns.
pub struct PackedBoolSequenceAlgorithm;

impl sealed::Sealed for PackedBoolSequenceAlgorithm {}

#[doc(hidden)]
#[derive(Default)]
pub struct BoolDirect;

impl DirectEncode<bool> for BoolDirect {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = DirectLayout::Bitmap;

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		count.div_ceil(8)
	}

	#[inline(always)]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> SliceWriter<'a> {
		dst.into_writer()
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut SliceWriter<'_>,
		values: impl Iterator<Item = &'a bool> + Clone,
		tile_len: usize,
	) where
		bool: 'a,
	{
		writer.write_bitmask_tile(values.copied(), tile_len);
	}
}

#[doc(hidden)]
pub struct BitmapCursor<'a> {
	bytes: &'a [u8],
	cur: u8,
	bits_left: u8,
}

impl<'a> BitmapCursor<'a> {
	#[inline]
	pub(crate) fn new(bytes: &'a [u8]) -> Self {
		Self {
			bytes,
			cur: 0,
			bits_left: 0,
		}
	}

	#[inline(always)]
	pub(crate) fn next_bit(&mut self) -> BinResult<bool> {
		if self.bits_left == 0 {
			let Some((&b, tail)) = self.bytes.split_first() else {
				return Err(BinError::UnexpectedEof {
					needed: 1,
					remaining: 0,
				});
			};
			self.bytes = tail;
			self.cur = b;
			self.bits_left = 8;
		}
		let bit = (self.cur & 1) != 0;
		self.cur >>= 1;
		self.bits_left -= 1;
		Ok(bit)
	}

	#[inline]
	pub(crate) fn count_ones_prefix(&self, count: usize) -> BinResult<usize> {
		let b = usize::from(self.bits_left);
		if count <= b {
			let mask = if count == 8 { u8::MAX } else { (1u8 << count) - 1 };
			return Ok((self.cur & mask).count_ones() as usize);
		}
		let mut ones = if b == 8 {
			self.cur.count_ones() as usize
		} else {
			(self.cur & ((1u8 << b) - 1)).count_ones() as usize
		};
		let rem = count - b;
		let need_bytes = rem.div_ceil(8);
		if need_bytes > self.bytes.len() {
			return Err(BinError::UnexpectedEof {
				needed: need_bytes,
				remaining: self.bytes.len(),
			});
		}
		ones += count_bitmap_ones(self.bytes, rem);
		Ok(ones)
	}

	#[inline]
	pub(crate) fn split_bits(self, mid: usize) -> BinResult<(Self, Self)> {
		if self.bits_left == 0 && mid.is_multiple_of(8) {
			let byte_mid = mid / 8;
			let Some((l, r)) = self.bytes.split_at_checked(byte_mid) else {
				return Err(BinError::UnexpectedEof {
					needed: byte_mid,
					remaining: self.bytes.len(),
				});
			};
			return Ok((Self::new(l), Self::new(r)));
		}
		let b = usize::from(self.bits_left);
		if mid <= b {
			return Ok((
				Self {
					bytes: &[],
					cur: self.cur,
					bits_left: mid as u8,
				},
				Self {
					bytes: self.bytes,
					cur: if mid == 8 { 0 } else { self.cur >> mid },
					bits_left: (b - mid) as u8,
				},
			));
		}
		let rem = mid - b;
		let full_bytes = rem / 8;
		let rem_bits = rem % 8;
		let left_bytes_len = full_bytes + usize::from(rem_bits > 0);
		if left_bytes_len > self.bytes.len() {
			return Err(BinError::UnexpectedEof {
				needed: left_bytes_len,
				remaining: self.bytes.len(),
			});
		}
		let left = Self {
			bytes: &self.bytes[..left_bytes_len],
			cur: self.cur,
			bits_left: self.bits_left,
		};
		let right = if rem_bits == 0 {
			Self::new(&self.bytes[full_bytes..])
		} else {
			Self {
				bytes: &self.bytes[full_bytes + 1..],
				cur: self.bytes[full_bytes] >> rem_bits,
				bits_left: (8 - rem_bits) as u8,
			}
		};
		Ok((left, right))
	}
}

impl ColumnCursor for BitmapCursor<'_> {
	type Item = bool;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<bool> {
		self.next_bit()
	}
}

impl ParColumnCursor for BitmapCursor<'_> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		self.split_bits(mid)
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

#[allow(private_interfaces)]
impl SequenceColumnExt<bool> for PackedBoolSequenceAlgorithm {
	type Cursor<'a> = BitmapCursor<'a>;
	type ParCursor<'a> = BitmapCursor<'a>;
	type Direct = BoolDirect;
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(BitmapCursor::new(reader.read_exact(count.div_ceil(8))?))
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		Self::open_cursor(reader, count)
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		write_bitmask_iter(values.copied(), count, buffer);
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> usize
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		count.div_ceil(8)
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> usize
	where
		bool: 'a,
		I: Iterator<Item = &'a [bool]> + Clone,
	{
		total_elems.div_ceil(8)
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let byte_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, byte_len)?;
		Ok(byte_len)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<bool>> {
		Ok(unpack_bool_bytes(reader.read_exact(count.div_ceil(8))?, count))
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count.div_ceil(8))
	}

	#[inline]
	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		count.div_ceil(8)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<bool> {
		Ok(Self::deserialize_column_element_with_len(bytes, offset, count, index)?.0)
	}

	fn deserialize_column_element_with_len(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<(bool, usize)> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let byte_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, byte_len)?;
		Ok((read_bit_at(&bytes[offset..offset + byte_len], index), byte_len))
	}
}

impl BinarySequenceAlgorithm<bool> for PackedBoolSequenceAlgorithm {
	fn serialize(values: &[bool], buffer: &mut Vec<u8>) {
		buffer.reserve(Self::serialized_len(values));
		write_len(buffer, values.len());
		push_packed_bools(values, buffer);
	}
}
