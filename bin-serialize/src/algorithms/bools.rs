use crate::api::{
	BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor,
	SequenceColumnExt, sealed,
};
use crate::direct::{DirectEncode, DirectLayout, OutputRegion, SliceWriter};
use crate::error::{BinError, BinResult};
use crate::format::{WireWidth, ensure_len_at, write_len};
use crate::reader::BinReader;

use super::FixedSequenceAlgorithm;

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
fn push_packed_bools(values: &[bool], buffer: &mut Vec<u8>) {
	let (chunks, rem) = values.as_chunks::<8>();
	buffer.extend(chunks.iter().map(pack_8_bools));
	if !rem.is_empty() {
		buffer.push(
			rem.iter()
				.enumerate()
				.fold(0, |acc, (bit, &value)| acc | (u8::from(value) << bit)),
		);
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
		let bytes = reader.read_exact(const { N.div_ceil(8) })?;
		Ok(decode_packed_bools(bytes))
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
			*byte = rem
				.iter()
				.enumerate()
				.fold(0, |acc, (bit, &value)| acc | (u8::from(value) << bit));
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
	mut bits: impl Iterator<Item = bool>,
	count: usize,
	buffer: &mut Vec<u8>,
) {
	let byte_len = count.div_ceil(8);
	buffer.reserve(byte_len);
	let full_bytes = count / 8;
	for _ in 0..full_bytes {
		let mut byte = 0u8;
		for bit in 0..8 {
			byte |= u8::from(bits.next().unwrap_or(false)) << bit;
		}
		buffer.push(byte);
	}
	let rem = count % 8;
	if rem > 0 {
		let mut byte = 0u8;
		for bit in 0..rem {
			byte |= u8::from(bits.next().unwrap_or(false)) << bit;
		}
		buffer.push(byte);
	}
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
		let byte_len = count.div_ceil(8);
		let full_words = count / 64;
		let full_word_bytes = full_words * 8;
		let (words, _) = bitmap[..full_word_bytes].as_chunks::<8>();
		let tail = &bitmap[full_word_bytes..byte_len];
		Self {
			words,
			tail,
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
pub(crate) fn unpack_bool_bytes(bytes: &[u8], count: usize) -> Vec<bool> {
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
			let mask = if count == 8 {
				u8::MAX
			} else {
				(1u8 << count) - 1
			};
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
			let left = Self {
				bytes: &[],
				cur: self.cur,
				bits_left: mid as u8,
			};
			let right_cur = if mid == 8 { 0 } else { self.cur >> mid };
			let right = Self {
				bytes: self.bytes,
				cur: right_cur,
				bits_left: (b - mid) as u8,
			};
			return Ok((left, right));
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
		let bytes = reader.read_exact(count.div_ceil(8))?;
		Ok(BitmapCursor::new(bytes))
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
		let byte_len = count.div_ceil(8);
		let bytes = reader.read_exact(byte_len)?;
		Ok(unpack_bool_bytes(bytes, count))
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
		let (elem, _) =
			Self::deserialize_column_element_with_len(bytes, offset, count, index)?;
		Ok(elem)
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
		let total_len = Self::serialized_len(values);
		buffer.reserve(total_len);
		write_len(buffer, values.len());
		push_packed_bools(values, buffer);
	}
}
