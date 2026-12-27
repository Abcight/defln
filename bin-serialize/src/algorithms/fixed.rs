//! Fixed-width, raw-byte, and bit-packed boolean sequence/array algorithms.

use std::marker::PhantomData;
use std::ops::Range;

use crate::__private::{
	ColumnCursor, FixedRegionDecode, ParColumnCursor, SequenceColumnExt,
	check_region_len, collect_cursor, sealed,
};
use crate::api::{
	BinaryArrayAlgorithm, BinarySequenceAlgorithm, FixedWidth, fixed_width,
};
use crate::direct::{
	BitWriter, DirectEncode, DirectLayout, Finish, OutputRegion, SliceWriter,
	append_reserved_vec,
};
use crate::error::{BinError, BinResult};
use crate::format::{WireWidth, serialized_len_prefix, write_len};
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
		// produce exactly `fixed_width::<T>()` bytes for a FixedWidth impl.
		let bytes = crate::to_bytes(value);
		slot.copy_from_slice(&bytes);
	}
}

#[derive(Default)]
pub struct FixedDirect;

impl<T: FixedWidth> DirectEncode<T> for FixedDirect {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = DirectLayout::Fixed;

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		count * const { fixed_width::<T>() }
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
		let width = const { fixed_width::<T>() };
		if width == 0 {
			return;
		}
		let dst = writer.next_slice_mut(tile_len * width);
		for (value, slot) in values.zip(dst.chunks_exact_mut(width)) {
			write_fixed_region(value, slot);
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut SliceWriter<'_>, value: &T) {
		write_fixed_region(
			value,
			writer.next_slice_mut(const { fixed_width::<T>() }),
		);
	}
}

pub struct FixedCursor<'a, T, D = BudgetSlotDecoder> {
	bytes: &'a [u8],
	// The nesting guard used to open this column may have since been dropped.
	remaining_depth: u32,
	use_par: bool,
	_marker: PhantomData<fn() -> (T, D)>,
}

pub trait SlotDecoder<T: FixedWidth> {
	fn decode_slot(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<T::DeserTarget>;
}

pub struct BudgetSlotDecoder;

impl<T: FixedWidth> SlotDecoder<T> for BudgetSlotDecoder {
	#[inline(always)]
	fn decode_slot(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<T::DeserTarget> {
		if par {
			budget.decode_region(bytes, remaining_depth, T::deserialize_par)
		} else {
			budget.decode_region(bytes, remaining_depth, T::deserialize)
		}
	}
}

pub struct FastSlotDecoder;

impl<T: FixedRegionDecode> SlotDecoder<T> for FastSlotDecoder {
	#[inline(always)]
	fn decode_slot(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<T::DeserTarget> {
		T::decode_region_fast(bytes, budget, remaining_depth, par)
	}
}

#[inline]
pub(super) fn fixed_bytes<T: FixedWidth>(count: usize) -> BinResult<usize> {
	count
		.checked_mul(const { fixed_width::<T>() })
		.ok_or(BinError::LengthOverflow(count as u64))
}

impl<'a, T: FixedWidth, D: SlotDecoder<T>> FixedCursor<'a, T, D> {
	#[inline(always)]
	fn take_bytes(&mut self, len: usize) -> BinResult<&'a [u8]> {
		self.bytes.split_off(..len).ok_or(BinError::UnexpectedEof {
			needed: len,
			remaining: self.bytes.len(),
		})
	}

	#[inline(always)]
	fn decode_slot(
		&self,
		bytes: &[u8],
		budget: &BinReader<'_>,
	) -> BinResult<T::DeserTarget> {
		D::decode_slot(bytes, budget, self.remaining_depth, self.use_par)
	}
}

impl<T: FixedWidth, D: SlotDecoder<T>> ColumnCursor for FixedCursor<'_, T, D> {
	type Item = T::DeserTarget;

	#[inline(always)]
	fn next_item(&mut self, budget: &mut BinReader<'_>) -> BinResult<T::DeserTarget> {
		let bytes = self.take_bytes(const { fixed_width::<T>() })?;
		self.decode_slot(bytes, budget)
	}

	// Like bitmap columns, a fresh fixed column can use the enclosing row
	// index instead of advancing an independent slice on every iteration.
	#[inline(always)]
	fn next_row(
		&mut self,
		row: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Self::Item> {
		let width = const { fixed_width::<T>() };
		if width == 0 {
			return self.next_item(budget);
		}
		let slot = self.bytes.chunks_exact(width).nth(row).ok_or(
			BinError::UnexpectedEof {
				needed: width,
				remaining: 0,
			},
		)?;
		self.decode_slot(slot, budget)
	}

	#[inline]
	fn take_items(
		&mut self,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Vec<Self::Item>> {
		if const { fixed_width::<T>() == 0 } {
			return collect_cursor(self, count, budget);
		}
		let payload = self.take_bytes(fixed_bytes::<T>(count)?)?;
		let depth = self.remaining_depth;
		let out = budget.alloc_vec_mut(count)?;
		if self.use_par {
			decode_slots::<T>(payload, count, out, |slot| {
				D::decode_slot(slot, budget, depth, true)
			})
		} else {
			decode_slots::<T>(payload, count, out, |slot| {
				D::decode_slot(slot, budget, depth, false)
			})
		}
	}
}

// Select the decoder once per column so the inner loop only handles slots.
#[inline(always)]
fn decode_slots<T: FixedWidth>(
	payload: &[u8],
	count: usize,
	mut out: Vec<T::DeserTarget>,
	decode: impl Fn(&[u8]) -> BinResult<T::DeserTarget>,
) -> BinResult<Vec<T::DeserTarget>> {
	let width = const { fixed_width::<T>() };
	// Plain pushes let LLVM copy expanded rows (e.g. packed booleans)
	// in whole words. Keep the capacity proof for compact slots.
	let is_compact =
		const { size_of::<T::DeserTarget>() <= fixed_width::<T>().saturating_mul(4) };
	for slot in payload.chunks_exact(width) {
		let value = decode(slot)?;
		if is_compact && out.len() == out.capacity() {
			return Err(BinError::LengthOverflow(count as u64));
		}
		out.push(value);
	}
	Ok(out)
}

impl<T: FixedWidth, D: SlotDecoder<T>> ParColumnCursor for FixedCursor<'_, T, D> {
	type Cursor = Self;

	#[inline]
	fn split_at(
		mut self,
		mid: usize,
		_budget: &BinReader<'_>,
	) -> BinResult<(Self, Self)> {
		let left = self.take_bytes(fixed_bytes::<T>(mid)?)?;
		Ok((
			Self {
				bytes: left,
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

#[inline]
fn open_fixed_cursor_range<'a, T: FixedWidth, D: SlotDecoder<T>>(
	reader: &mut BinReader<'a>,
	count: usize,
	range: Range<usize>,
) -> BinResult<FixedCursor<'a, T, D>> {
	let width = const { fixed_width::<T>() };
	let bytes = reader.read_exact(fixed_bytes::<T>(count)?)?;
	Ok(FixedCursor {
		bytes: &bytes[range.start * width..range.end * width],
		remaining_depth: reader.remaining_depth(),
		use_par: false,
		_marker: PhantomData,
	})
}

#[allow(private_interfaces)]
impl<T: FixedWidth> SequenceColumnExt<T> for FixedSequenceAlgorithm {
	type Cursor<'a> = FixedCursor<'a, T, BudgetSlotDecoder>;
	type ParCursor<'a> = FixedCursor<'a, T, BudgetSlotDecoder>;
	type Direct = FixedDirect;
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		open_fixed_cursor_range(reader, count, 0..count)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let mut cursor = open_fixed_cursor_range(reader, count, 0..count)?;
		cursor.use_par = true;
		Ok(cursor)
	}

	#[inline]
	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		open_fixed_cursor_range(reader, count, range)
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		count * const { fixed_width::<T>() }
	}

	#[inline]
	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		reader.skip(fixed_bytes::<T>(count)?)
	}
}

impl<T: FixedWidth> BinarySequenceAlgorithm<T> for FixedSequenceAlgorithm {}

// ---------------------------------------------------------------------------
// FixedRegionSequenceAlgorithm (internal fast path for FixedRegionDecode types)
// ---------------------------------------------------------------------------

/// Internal row-major sequence algorithm for built-in fixed types and derived
/// `#[bin_serialize(fixed)]` structs. Shares the exact wire format and encoder
/// of [`FixedSequenceAlgorithm`] while decoding via [`FixedRegionDecode`].
pub struct FixedRegionSequenceAlgorithm;

impl sealed::Sealed for FixedRegionSequenceAlgorithm {}

#[allow(private_interfaces)]
impl<T: FixedRegionDecode> SequenceColumnExt<T> for FixedRegionSequenceAlgorithm {
	type Cursor<'a> = FixedCursor<'a, T, FastSlotDecoder>;
	type ParCursor<'a> = FixedCursor<'a, T, FastSlotDecoder>;
	type Direct = FixedDirect;
	type ArraySequenceAlgorithm<const N: usize> = FixedRegionSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		open_fixed_cursor_range(reader, count, 0..count)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let mut cursor = open_fixed_cursor_range(reader, count, 0..count)?;
		cursor.use_par = true;
		Ok(cursor)
	}

	#[inline]
	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		open_fixed_cursor_range(reader, count, range)
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		count * const { fixed_width::<T>() }
	}

	#[inline]
	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		reader.skip(fixed_bytes::<T>(count)?)
	}
}

impl<T: FixedRegionDecode> BinarySequenceAlgorithm<T>
	for FixedRegionSequenceAlgorithm
{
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

pub struct ByteCursor<'a>(&'a [u8]);

impl ColumnCursor for ByteCursor<'_> {
	type Item = u8;

	#[inline]
	fn next_item(&mut self, _budget: &mut BinReader<'_>) -> BinResult<u8> {
		self.0
			.split_off_first()
			.copied()
			.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})
	}

	#[inline]
	fn take_items(
		&mut self,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Vec<u8>> {
		let bytes = self.0.split_off(..count).ok_or(BinError::UnexpectedEof {
			needed: count,
			remaining: self.0.len(),
		})?;
		let mut out = budget.alloc_vec_mut(count)?;
		out.extend_from_slice(bytes);
		Ok(out)
	}
}

impl ParColumnCursor for ByteCursor<'_> {
	type Cursor = Self;

	fn split_at(
		mut self,
		mid: usize,
		_budget: &BinReader<'_>,
	) -> BinResult<(Self, Self)> {
		let left = self.0.split_off(..mid).ok_or(BinError::UnexpectedEof {
			needed: mid,
			remaining: self.0.len(),
		})?;
		Ok((Self(left), self))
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
	type ArraySequenceAlgorithm<const N: usize> = FixedRegionSequenceAlgorithm;
	const HAS_BULK_SLICE_EXTEND: bool = true;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(ByteCursor(reader.read_exact(count)?))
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
		Ok(ByteCursor(&bytes[range]))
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

// Pack booleans and presence bits in wire order, padding only the last byte.
#[inline]
pub(super) fn packed_bits<T>(
	values: &[T],
	bit: impl Fn(&T) -> bool,
) -> impl Iterator<Item = u8> {
	let (chunks, rem) = values.as_chunks::<8>();
	let tail = (!rem.is_empty()).then(|| {
		rem.iter().enumerate().fold(0, |acc, (bit_index, value)| {
			acc | (u8::from(bit(value)) << bit_index)
		})
	});
	chunks
		.iter()
		.map(move |chunk| {
			// Multiplication moves byte k's low bit to position 56 + k.
			let word = u64::from_le_bytes(
				chunk.each_ref().map(|value| u8::from(bit(value))),
			);
			(word.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
		})
		.chain(tail)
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

#[cold]
#[inline(never)]
fn non_zero_bitmap_padding(type_name: &'static str) -> BinError {
	BinError::InvalidValue {
		type_name,
		detail: "non-zero padding bits in bit-packed bitmap",
	}
}

/// Validates that any unused high bits in the final byte of a bit-packed bitmap
/// are zero.
#[inline(always)]
pub(super) fn validate_bitmap_padding(
	bitmap: &[u8],
	bit_count: usize,
	type_name: &'static str,
) -> BinResult<()> {
	let rem = bit_count % 8;
	if rem != 0 && (bitmap[bit_count / 8] >> rem) != 0 {
		return Err(non_zero_bitmap_padding(type_name));
	}
	Ok(())
}

#[inline]
fn decode_packed_bools<const N: usize>(bytes: &[u8]) -> BinResult<[bool; N]> {
	validate_bitmap_padding(bytes, N, std::any::type_name::<[bool; N]>())?;
	let mut out = [false; N];
	unpack_bools_into(bytes, &mut out);
	Ok(out)
}

/// Bit-packed array algorithm for `[bool; N]`.
pub struct PackedBoolArrayAlgorithm;

impl<const N: usize> BinaryArrayAlgorithm<bool, N> for PackedBoolArrayAlgorithm {
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(N.div_ceil(8));

	#[inline]
	fn serialize(values: &[bool; N], buffer: &mut Vec<u8>) {
		buffer.reserve(const { N.div_ceil(8) });
		buffer.extend(packed_bits(values, |&value| value));
	}

	#[inline]
	fn serialized_len(_: &[bool; N]) -> usize {
		const { N.div_ceil(8) }
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[bool; N]> {
		decode_packed_bools(reader.read_exact(const { N.div_ceil(8) })?)
	}

	#[inline]
	fn encode_region(values: &[bool; N], destination: &mut [u8]) -> BinResult<()> {
		check_region_len(destination.len(), N.div_ceil(8))?;
		for (dst, byte) in destination
			.iter_mut()
			.zip(packed_bits(values, |&value| value))
		{
			*dst = byte;
		}
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[bool; N]> {
		check_region_len(bytes.len(), N.div_ceil(8))?;
		decode_packed_bools(bytes)
	}
}

#[inline]
pub(super) fn write_bitmask_iter(
	bits: impl Iterator<Item = bool>,
	count: usize,
	buffer: &mut Vec<u8>,
) {
	append_reserved_vec(buffer, count.div_ceil(8), |region| {
		let mut writer = BitWriter::new(region);
		writer.write_bits_tile(bits, count);
		writer.finish();
	});
}

#[inline]
pub(super) fn count_bitmap_ones(bitmap: &[u8], count: usize) -> usize {
	let full = count / 8;
	let rem = count % 8;
	let (words, tail) = bitmap[..full].as_chunks::<8>();
	let mut total: usize = words
		.iter()
		.map(|&word| u64::from_le_bytes(word).count_ones() as usize)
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

/// Bit-packed sequence algorithm for `Vec<bool>` and `bool` columns.
pub struct PackedBoolSequenceAlgorithm;

impl sealed::Sealed for PackedBoolSequenceAlgorithm {}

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

	#[inline(always)]
	pub(super) fn bit_at(&self, row: usize) -> BinResult<bool> {
		if row >= self.bits.len() {
			return Err(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			});
		}
		Ok(read_bit_at(self.bytes, self.bits.start + row))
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
	fn next_item(&mut self, _budget: &mut BinReader<'_>) -> BinResult<bool> {
		self.next_bit()
	}

	#[inline(always)]
	fn next_row(
		&mut self,
		row: usize,
		_budget: &mut BinReader<'_>,
	) -> BinResult<bool> {
		self.bit_at(row)
	}

	#[inline]
	fn take_items(
		&mut self,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Vec<bool>> {
		match self.take_aligned(count) {
			Some(bytes) => {
				let mut out = budget.alloc_vec_mut(count)?;
				out.resize(count, false);
				unpack_bools_into(bytes, &mut out);
				Ok(out)
			}
			None => collect_cursor(self, count, budget),
		}
	}
}

impl ParColumnCursor for BitmapCursor<'_> {
	type Cursor = Self;

	#[inline]
	fn split_at(
		self,
		mid: usize,
		_budget: &BinReader<'_>,
	) -> BinResult<(Self, Self)> {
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
	type ArraySequenceAlgorithm<const N: usize> = FixedRegionSequenceAlgorithm;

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
		let bitmap = reader.read_exact(count.div_ceil(8))?;
		validate_bitmap_padding(bitmap, count, std::any::type_name::<[bool]>())?;
		Ok(BitmapCursor::new(bitmap, range))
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
		buffer.extend(packed_bits(values, |&value| value));
	}
}
