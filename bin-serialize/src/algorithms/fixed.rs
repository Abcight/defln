//! Fixed-width, raw-byte, and bit-packed boolean sequence/array algorithms.

use std::marker::PhantomData;
use std::ops::Range;

use crate::api::{
	BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor, FixedWidth,
	ParColumnCursor, SequenceColumnExt, collect_cursor, sealed,
};
use crate::direct::{
	BitWriter, DirectEncode, DirectLayout, OutputRegion, SliceWriter,
	append_reserved_vec, serialize_direct,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, bounded_capacity_for, ensure_len_at, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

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

#[inline(always)]
fn write_fixed_region<T: FixedWidth>(value: &T, slot: &mut [u8]) {
	if value.encode_region(slot).is_err() {
		// Discard any partial write. Serialization is infallible and must
		// produce exactly T::WIDTH bytes for a FixedWidth implementation.
		let bytes = crate::to_bytes(value);
		slot.copy_from_slice(&bytes);
	}
}

#[inline]
fn write_fixed_regions<'a, T: FixedWidth + 'a>(
	writer: &mut SliceWriter<'_>,
	values: impl Iterator<Item = &'a T>,
	count: usize,
) {
	let width = T::WIDTH;
	if width == 0 {
		for value in values {
			write_fixed_region(value, &mut []);
		}
	} else {
		let dst = writer.next_slice_mut(count * width);
		for (value, slot) in values.zip(dst.chunks_exact_mut(width)) {
			write_fixed_region(value, slot);
		}
	}
}

#[inline]
fn decode_fixed_region_par<T: FixedWidth>(
	region: &[u8],
	depth: u16,
) -> BinResult<T::DeserTarget> {
	let mut elem_reader = BinReader::with_max_depth(region, depth);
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
	if const { std::mem::size_of::<T::DeserTarget>() > T::WIDTH.saturating_mul(4) } {
		let mut items = Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(
			count,
			bytes.len(),
		));
		for region in bytes.chunks_exact(width) {
			items.push(decode(region)?);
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
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		_count: usize,
	) -> SliceWriter<'a> {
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
		write_fixed_region(value, writer.next_slice_mut(T::WIDTH));
	}
}

#[doc(hidden)]
pub struct FixedCursor<'a, T> {
	reader: BinReader<'a>,
	use_par: bool,
	_marker: PhantomData<fn() -> T>,
}

#[inline]
fn fixed_bytes<T: FixedWidth>(count: usize) -> BinResult<usize> {
	count
		.checked_mul(T::WIDTH)
		.ok_or(BinError::LengthOverflow(count as u64))
}

impl<T: FixedWidth> ColumnCursor for FixedCursor<'_, T> {
	type Item = T::DeserTarget;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<T::DeserTarget> {
		let slice = self.reader.read_exact(T::WIDTH)?;
		if self.use_par {
			decode_fixed_region_par::<T>(slice, self.reader.remaining_depth())
		} else {
			T::decode_region(slice)
		}
	}

	#[inline]
	fn take_items(&mut self, count: usize) -> BinResult<Vec<Self::Item>> {
		let bytes = self.reader.read_exact(fixed_bytes::<T>(count)?)?;
		if self.use_par {
			let depth = self.reader.remaining_depth();
			decode_fixed_slice_with::<T>(bytes, count, |region| {
				decode_fixed_region_par::<T>(region, depth)
			})
		} else {
			decode_fixed_slice_with::<T>(bytes, count, T::decode_region)
		}
	}
}

impl<T: FixedWidth> ParColumnCursor for FixedCursor<'_, T> {
	type Cursor = Self;

	#[inline]
	fn split_at(mut self, mid: usize) -> BinResult<(Self, Self)> {
		let depth = self.reader.remaining_depth();
		let left = self.reader.read_exact(fixed_bytes::<T>(mid)?)?;
		Ok((
			Self {
				reader: BinReader::with_max_depth(left, depth),
				..self
			},
			self,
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
		let depth = reader.remaining_depth();
		let payload_len = fixed_bytes::<T>(count)?;
		Ok(FixedCursor {
			reader: BinReader::with_max_depth(reader.read_exact(payload_len)?, depth),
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
	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let depth = reader.remaining_depth();
		let bytes = reader.read_exact(fixed_bytes::<T>(count)?)?;
		Ok(FixedCursor {
			reader: BinReader::with_max_depth(
				&bytes[range.start * T::WIDTH..range.end * T::WIDTH],
				depth,
			),
			use_par: false,
			_marker: PhantomData,
		})
	}

	#[inline]
	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		serialize_direct::<T, FixedDirect, _>(values, count, false, buffer);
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
	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		reader.skip(fixed_bytes::<T>(count)?)
	}
}

impl<T: FixedWidth> BinarySequenceAlgorithm<T> for FixedSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		serialize_direct::<T, FixedDirect, _>(
			values.iter(),
			values.len(),
			true,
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
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		_count: usize,
	) -> SliceWriter<'a> {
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
		let dst = writer.next_slice_mut(tile_len);
		for (slot, &value) in dst.iter_mut().zip(values) {
			*slot = value;
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut SliceWriter<'_>, value: &u8) {
		writer.write_u8(*value);
	}

	#[inline]
	fn write_slice(writer: &mut SliceWriter<'_>, values: &[u8]) {
		writer.write_bytes(values);
	}
}

#[doc(hidden)]
pub struct ByteCursor<'a>(BinReader<'a>);

impl ColumnCursor for ByteCursor<'_> {
	type Item = u8;

	#[inline]
	fn next_item(&mut self) -> BinResult<u8> {
		self.0.read_u8()
	}

	#[inline]
	fn take_items(&mut self, count: usize) -> BinResult<Vec<u8>> {
		Ok(self.0.read_exact(count)?.to_vec())
	}
}

impl ParColumnCursor for ByteCursor<'_> {
	type Cursor = Self;

	fn split_at(mut self, mid: usize) -> BinResult<(Self, Self)> {
		Ok((Self(BinReader::new(self.0.read_exact(mid)?)), self))
	}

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
	const HAS_BULK_SLICE_EXTEND: bool = true;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(ByteCursor(BinReader::new(reader.read_exact(count)?)))
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		Self::open_cursor(reader, count)
	}

	#[inline]
	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let bytes = reader.read_exact(count)?;
		Ok(ByteCursor(BinReader::new(&bytes[range])))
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
	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		reader.skip(count)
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
fn unpack_bools_into(bytes: &[u8], out: &mut [bool]) {
	let (chunks, rem) = out.as_chunks_mut::<8>();
	for (chunk, &byte) in chunks.iter_mut().zip(bytes) {
		*chunk = UNPACK_BOOL_TABLE[usize::from(byte)];
	}
	if !rem.is_empty() {
		rem.copy_from_slice(
			&UNPACK_BOOL_TABLE[usize::from(bytes[chunks.len()])][..rem.len()],
		);
	}
}

#[inline]
fn decode_packed_bools<const N: usize>(bytes: &[u8]) -> [bool; N] {
	let mut out = [false; N];
	unpack_bools_into(bytes, &mut out);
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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		reader.skip(const { N.div_ceil(8) })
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
pub(super) fn write_bitmask_iter(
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
pub(super) fn count_bitmap_ones(bitmap: &[u8], count: usize) -> usize {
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

#[inline]
pub(super) fn read_bit_at(bitmap: &[u8], index: usize) -> bool {
	(bitmap[index / 8] >> (index % 8)) & 1 != 0
}

#[inline]
fn unpack_bool_bytes(bytes: &[u8], count: usize) -> Vec<bool> {
	let mut out = vec![false; count];
	unpack_bools_into(bytes, &mut out);
	out
}

/// Bit-packed sequence algorithm for `Vec<bool>` and `bool` columns.
pub struct PackedBoolSequenceAlgorithm;

impl sealed::Sealed for PackedBoolSequenceAlgorithm {}

#[doc(hidden)]
#[derive(Default)]
pub struct BoolDirect;

impl DirectEncode<bool> for BoolDirect {
	type Writer<'a> = BitWriter<'a>;
	const LAYOUT: DirectLayout = DirectLayout::Fixed;

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		count.div_ceil(8)
	}

	#[inline(always)]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> BitWriter<'a> {
		BitWriter::new(dst)
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut BitWriter<'_>,
		values: impl Iterator<Item = &'a bool> + Clone,
		tile_len: usize,
	) where
		bool: 'a,
	{
		writer.write_bits_tile(values.copied(), tile_len);
	}

	#[inline(always)]
	fn write_one(writer: &mut BitWriter<'_>, value: &bool) {
		writer.write_bit(*value);
	}
}

#[doc(hidden)]
pub struct BitmapCursor<'a> {
	bytes: &'a [u8],
	bits: Range<usize>,
}

impl<'a> BitmapCursor<'a> {
	#[inline]
	pub(super) fn new(bytes: &'a [u8], bits: Range<usize>) -> Self {
		debug_assert!(bits.end.div_ceil(8) <= bytes.len());
		Self { bytes, bits }
	}

	#[inline(always)]
	pub(super) fn next_bit(&mut self) -> BinResult<bool> {
		let index = self.bits.next().ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		Ok(read_bit_at(self.bytes, index))
	}

	#[inline]
	pub(super) fn count_ones(&self) -> usize {
		// Only the first byte can contain bits preceding this cursor.
		let bytes = &self.bytes[self.bits.start / 8..];
		let skip = self.bits.start % 8;
		count_bitmap_ones(bytes, skip + self.bits.len())
			- count_bitmap_ones(bytes, skip)
	}

	/// Borrow the next bits as packed bytes when the start is byte-aligned.
	/// Padding in the final byte belongs to the next range.
	#[inline]
	pub(super) fn take_aligned(&mut self, count: usize) -> Option<&'a [u8]> {
		if !self.bits.start.is_multiple_of(8) || count > self.bits.len() {
			return None;
		}
		let start = self.bits.start / 8;
		self.bits.start += count;
		Some(&self.bytes[start..start + count.div_ceil(8)])
	}
}

impl ColumnCursor for BitmapCursor<'_> {
	type Item = bool;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<bool> {
		self.next_bit()
	}

	#[inline]
	fn take_items(&mut self, count: usize) -> BinResult<Vec<bool>> {
		match self.take_aligned(count) {
			Some(bytes) => Ok(unpack_bool_bytes(bytes, count)),
			None => collect_cursor(self, count),
		}
	}
}

impl ParColumnCursor for BitmapCursor<'_> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize) -> BinResult<(Self, Self)> {
		if mid > self.bits.len() {
			return Err(BinError::IndexOutOfBounds {
				index: mid - 1,
				len: self.bits.len(),
			});
		}
		let split = self.bits.start + mid;
		Ok((
			Self::new(self.bytes, self.bits.start..split),
			Self::new(self.bytes, split..self.bits.end),
		))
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
		Self::open_cursor_range(reader, count, 0..count)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		Self::open_cursor(reader, count)
	}

	#[inline]
	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(BitmapCursor::new(
			reader.read_exact(count.div_ceil(8))?,
			range,
		))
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
	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		reader.skip(count.div_ceil(8))
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count.div_ceil(8))
	}
}

impl BinarySequenceAlgorithm<bool> for PackedBoolSequenceAlgorithm {
	fn serialize(values: &[bool], buffer: &mut Vec<u8>) {
		buffer.reserve(Self::serialized_len(values));
		write_len(buffer, values.len());
		push_packed_bools(values, buffer);
	}
}
