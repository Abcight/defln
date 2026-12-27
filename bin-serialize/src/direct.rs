//! Compile-time selection and typed state for infallible direct column writes.
//!
//! Each column algorithm defines its own typed measurement state (`DirectEncode`)
//! and matching typed writer (`DirectEncode::Writer<'a>`), eliminating untyped
//! slot-machine structs and runtime unsupported errors.

use crate::format::{
	MAX_1BYTE_VARINT, encode_varint_u64, serialized_len_prefix, write_len,
};

/// Safe, disjoint slice of output bytes reserved by [`append_reserved_vec`].
pub struct OutputRegion<'a> {
	dst: &'a mut [u8],
}

impl<'a> OutputRegion<'a> {
	#[inline(always)]
	pub fn split(self, len: usize) -> (Self, Self) {
		let (left, right) = self.dst.split_at_mut(len);
		(Self { dst: left }, Self { dst: right })
	}

	#[inline(always)]
	pub fn take_prefix(&mut self, len: usize) -> Self {
		let full = std::mem::take(&mut self.dst);
		let (left, right) = full.split_at_mut(len);
		self.dst = right;
		Self { dst: left }
	}

	#[inline(always)]
	pub fn into_writer(self) -> SliceWriter<'a> {
		SliceWriter {
			dst: self.dst,
			pos: 0,
		}
	}
}

/// Extends `buffer` by `len` bytes and invokes `write` with a splittable
/// [`OutputRegion`] covering the newly reserved suffix.
#[inline]
pub fn append_reserved_vec(
	buffer: &mut Vec<u8>,
	len: usize,
	write: impl FnOnce(OutputRegion<'_>),
) {
	if len == 0 {
		write(OutputRegion { dst: &mut [] });
		return;
	}
	let start = buffer.len();
	let end = start + len;
	buffer.resize(end, 0);
	write(OutputRegion {
		dst: &mut buffer[start..end],
	});
}

/// Reserves `payload_len` bytes (plus an optional canonical length prefix for
/// `count`), writes the prefix when `with_len` is `true`, and invokes `write`
/// with the newly reserved `OutputRegion`.
#[inline(always)]
pub fn write_reserved_with_len(
	buffer: &mut Vec<u8>,
	count: usize,
	with_len: bool,
	payload_len: usize,
	write: impl FnOnce(OutputRegion<'_>),
) {
	if with_len {
		buffer.reserve(serialized_len_prefix(count) + payload_len);
		write_len(buffer, count);
	}
	append_reserved_vec(buffer, payload_len, write);
}

/// Exact-sized sequential writer over a reserved [`OutputRegion`].
#[derive(Default)]
pub struct SliceWriter<'a> {
	dst: &'a mut [u8],
	pos: usize,
}

impl<'a> SliceWriter<'a> {
	#[inline(always)]
	pub fn write_u8(&mut self, byte: u8) {
		let pos = self.pos;
		self.dst[pos] = byte;
		self.pos = pos + 1;
	}

	#[inline(always)]
	pub fn write_bytes(&mut self, src: &[u8]) {
		if !src.is_empty() {
			self.next_slice_mut(src.len()).copy_from_slice(src);
		}
	}

	#[inline(always)]
	pub fn next_slice_mut(&mut self, len: usize) -> &mut [u8] {
		let pos = self.pos;
		let end = pos + len;
		self.pos = end;
		&mut self.dst[pos..end]
	}

	#[inline(always)]
	fn copy_head_tail<const N: usize>(src: &[u8], dst: &mut [u8]) {
		if let (Some(src_head), Some(dst_head)) =
			(src.first_chunk::<N>(), dst.first_chunk_mut::<N>())
		{
			*dst_head = *src_head;
		}
		if let (Some(src_tail), Some(dst_tail)) =
			(src.last_chunk::<N>(), dst.last_chunk_mut::<N>())
		{
			*dst_tail = *src_tail;
		}
	}

	/// Copies short slices (`<= 63` bytes) using fixed-width overlapping chunk
	/// loads/stores to avoid variable-length `memcpy` call overhead on hot
	/// short-string columns.
	#[inline(always)]
	pub fn write_short_bytes(&mut self, src: &[u8]) {
		let len = src.len();
		let dst = self.next_slice_mut(len);
		if len >= 16 {
			let (src_chunks, _) = src.as_chunks::<16>();
			let (dst_chunks, _) = dst.as_chunks_mut::<16>();
			for (src_chunk, dst_chunk) in src_chunks.iter().zip(dst_chunks.iter_mut())
			{
				*dst_chunk = *src_chunk;
			}
			if let (Some(src_tail), Some(dst_tail)) =
				(src.last_chunk::<16>(), dst.last_chunk_mut::<16>())
			{
				*dst_tail = *src_tail;
			}
		} else if len >= 8 {
			Self::copy_head_tail::<8>(src, dst);
		} else if len >= 4 {
			Self::copy_head_tail::<4>(src, dst);
		} else if len >= 2 {
			Self::copy_head_tail::<2>(src, dst);
		} else if let (Some(&byte), Some(slot)) = (src.first(), dst.first_mut()) {
			*slot = byte;
		}
	}

	#[inline(always)]
	pub fn write_quic_len(&mut self, len: usize) {
		encode_varint_u64(len as u64, |slice| self.write_bytes(slice));
	}

	#[inline]
	pub(crate) fn write_bitmask_bytes(
		&mut self,
		tile_len: usize,
		mut next_byte: impl FnMut(usize) -> u8,
	) {
		for _ in 0..(tile_len / 64) {
			let mut out = [0u8; 8];
			for slot in &mut out {
				*slot = next_byte(8);
			}
			self.write_bytes(&out);
		}
		let tail = tile_len % 64;
		for _ in 0..(tail / 8) {
			self.write_u8(next_byte(8));
		}
		let rem = tail % 8;
		if rem > 0 {
			self.write_u8(next_byte(rem));
		}
	}

	#[inline(always)]
	pub fn finish(self) {}
}

// Check every reservation, including writers dropped without calling finish.
// A pending bitmap tail leaves its final destination byte unwritten.
#[cfg(debug_assertions)]
impl Drop for SliceWriter<'_> {
	fn drop(&mut self) {
		if self.pos != self.dst.len() && !std::thread::panicking() {
			panic!("incomplete direct column write");
		}
	}
}

/// LSB-first bit-packed writer over a reserved [`OutputRegion`].
///
/// Uses the fast byte/word path whenever byte-aligned (e.g. standalone `bool`
/// and `Option` columns tiled in multiples of 64) and buffers partial bytes
/// seamlessly when nested inside `Vec<bool>`, `Option<bool>`, or `Option<Option<T>>`.
#[derive(Default)]
pub struct BitWriter<'a> {
	dst: SliceWriter<'a>,
	cur: u8,
	bits: u8,
}

impl<'a> BitWriter<'a> {
	#[inline(always)]
	pub fn new(region: OutputRegion<'a>) -> Self {
		Self {
			dst: region.into_writer(),
			cur: 0,
			bits: 0,
		}
	}

	#[inline(always)]
	pub fn write_bit(&mut self, bit: bool) {
		self.cur |= u8::from(bit) << self.bits;
		self.bits += 1;
		if self.bits == 8 {
			self.dst.write_u8(self.cur);
			self.cur = 0;
			self.bits = 0;
		}
	}

	#[inline]
	pub fn write_bits_tile(
		&mut self,
		mut bits: impl Iterator<Item = bool>,
		tile_len: usize,
	) {
		self.write_bits_with(tile_len, || bits.next().unwrap_or(false));
	}

	#[inline]
	pub(crate) fn write_bits_with(
		&mut self,
		tile_len: usize,
		mut next_bit: impl FnMut() -> bool,
	) {
		let mut rem = tile_len;
		if self.bits == 0 && rem >= 8 {
			let aligned = rem & !7;
			self.dst.write_bitmask_bytes(aligned, |bit_count| {
				let mut byte = 0u8;
				for bit in 0..bit_count {
					byte |= u8::from(next_bit()) << bit;
				}
				byte
			});
			rem -= aligned;
		}
		for _ in 0..rem {
			self.write_bit(next_bit());
		}
	}
}

impl Finish for BitWriter<'_> {
	#[inline(always)]
	fn finish(mut self) {
		if self.bits > 0 {
			self.dst.write_u8(self.cur);
		}
		self.dst.finish();
	}
}

/// Compile-time classification of how a column participates in direct scatter
/// encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectLayout {
	/// Not eligible for direct tiled scatter; falls back to `serialize_column`.
	Fallback,
	/// Fixed width or bit-packed layout; no pre-measurement pass needed.
	Fixed,
	/// Variable-length or optional layout; requires a measurement pass.
	Measured,
}

impl DirectLayout {
	#[inline(always)]
	pub const fn supported(self) -> bool {
		!matches!(self, Self::Fallback)
	}

	#[inline(always)]
	pub const fn needs_measure(self) -> bool {
		matches!(self, Self::Measured)
	}
}

/// Marker trait for typed direct-column writers that verify exact fill in debug
/// builds.
pub trait Finish: Default {
	fn finish(self);
}

impl Finish for SliceWriter<'_> {
	#[inline(always)]
	fn finish(self) {
		SliceWriter::finish(self);
	}
}

/// Typed per-column direct encoder owning its measurement state and matching writer.
pub trait DirectEncode<T>: Default {
	type Writer<'a>: Finish;
	const LAYOUT: DirectLayout;

	#[inline(always)]
	fn measure(&mut self, _value: &T) {}

	fn measured_len(&self, count: usize) -> usize;

	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
	) -> Self::Writer<'a>;

	fn write_tile<'a>(
		writer: &mut Self::Writer<'_>,
		values: impl Iterator<Item = &'a T> + Clone,
		tile_len: usize,
	) where
		T: 'a;

	#[inline(always)]
	fn write_one(writer: &mut Self::Writer<'_>, value: &T) {
		Self::write_tile(writer, std::iter::once(value), 1);
	}

	#[inline]
	fn write_slice(writer: &mut Self::Writer<'_>, values: &[T]) {
		Self::write_tile(writer, values.iter(), values.len());
	}
}

#[inline]
pub(crate) fn serialize_direct<'a, T, D, I>(
	values: I,
	count: usize,
	with_len: bool,
	buffer: &mut Vec<u8>,
) where
	T: 'a,
	D: DirectEncode<T>,
	I: Iterator<Item = &'a T> + Clone,
{
	debug_assert!(
		D::LAYOUT.supported(),
		"serialize_direct requires a supported DirectEncode"
	);
	// Filtered and flattened columns supply a count separately. A short
	// iterator can otherwise leave zero-filled slots in a full reservation.
	debug_assert_eq!(values.clone().count(), count, "direct column item count");
	if count == 0 {
		if with_len {
			write_len(buffer, 0);
		}
		return;
	}
	let mut measure = D::default();
	if const { D::LAYOUT.needs_measure() } {
		for value in values.clone() {
			measure.measure(value);
		}
	}
	let payload_len = measure.measured_len(count);
	write_reserved_with_len(buffer, count, with_len, payload_len, |region| {
		let mut writer = measure.init_writer(region, count);
		D::write_tile(&mut writer, values, count);
		writer.finish();
	});
}

/// Zero-sized fallback encoder for columns that do not support direct scatter.
#[derive(Default)]
pub struct Fallback;

impl Finish for Fallback {
	#[inline(always)]
	fn finish(self) {}
}

impl<T> DirectEncode<T> for Fallback {
	type Writer<'a> = Self;
	const LAYOUT: DirectLayout = DirectLayout::Fallback;

	#[inline]
	fn measured_len(&self, _count: usize) -> usize {
		unreachable!("direct_measured_len called on fallback column")
	}

	#[inline]
	fn init_writer<'a>(&self, _dst: OutputRegion<'a>, _count: usize) -> Self {
		unreachable!("direct_init_writer called on fallback column")
	}

	#[inline]
	fn write_tile<'a>(
		_writer: &mut Self,
		_values: impl Iterator<Item = &'a T> + Clone,
		_tile_len: usize,
	) where
		T: 'a,
	{
		unreachable!("direct_write_tile called on fallback column")
	}
}

/// Measurement state for varint-length-prefixed columns (`String`, `Vec<T>`,
/// large-tag enums).
#[derive(Default)]
pub struct Lengths {
	pub(crate) total: usize,
	pub(crate) extra: usize,
}

impl Lengths {
	#[inline]
	pub(crate) fn measure_iter(lens: impl Iterator<Item = usize>) -> Self {
		let mut lengths = Self::default();
		for len in lens {
			lengths.add(len);
		}
		lengths
	}

	#[inline(always)]
	pub(crate) fn add(&mut self, len: usize) {
		self.total = self.total.saturating_add(len);
		if len > usize::from(MAX_1BYTE_VARINT) {
			self.extra = self.extra.saturating_add(serialized_len_prefix(len) - 1);
		}
	}

	#[inline(always)]
	pub(crate) fn prefix_bytes(&self, count: usize) -> usize {
		count.saturating_add(self.extra)
	}

	#[inline(always)]
	pub(crate) fn all_1byte(&self) -> bool {
		self.extra == 0
	}

	#[inline]
	pub(crate) fn split<'a, W>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
		init_data: impl FnOnce(OutputRegion<'a>) -> W,
	) -> LengthWriter<'a, W> {
		let (prefix, data) = dst.split(self.prefix_bytes(count));
		LengthWriter {
			lengths: prefix.into_writer(),
			data: init_data(data),
			all_1byte: self.all_1byte(),
		}
	}
}

/// Typed two-stream writer for length-prefixed columns (`lengths` + `data`).
#[derive(Default)]
pub struct LengthWriter<'a, W> {
	pub(crate) lengths: SliceWriter<'a>,
	pub(crate) data: W,
	pub(crate) all_1byte: bool,
}

impl<W: Finish> Finish for LengthWriter<'_, W> {
	#[inline(always)]
	fn finish(self) {
		self.lengths.finish();
		self.data.finish();
	}
}

/// Typed writer for `Option<T>` columns: presence bitmap + inner direct writer.
#[derive(Default)]
pub struct OptionWriter<'a, W> {
	pub(crate) bitmap: BitWriter<'a>,
	pub(crate) inner: W,
}

impl<W: Finish> Finish for OptionWriter<'_, W> {
	#[inline(always)]
	fn finish(self) {
		self.bitmap.finish();
		self.inner.finish();
	}
}

#[cfg(all(test, debug_assertions))]
mod tests {
	use super::*;

	#[test]
	#[should_panic(expected = "incomplete direct column write")]
	fn unfinished_bitmap_tail_is_detected() {
		append_reserved_vec(&mut Vec::new(), 1, |region| {
			let mut writer = BitWriter::new(region);
			writer.write_bit(true);
		});
	}

	#[test]
	#[should_panic(expected = "direct column item count")]
	fn direct_columns_reject_short_iterators() {
		use crate::__private::SequenceColumnExt;
		<crate::FixedSequenceAlgorithm as SequenceColumnExt<u16>>::serialize_column(
			[7u16].iter(),
			2,
			&mut Vec::new(),
		);
	}
}
