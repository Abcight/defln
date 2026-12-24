//! Compile-time selection and typed state for infallible direct column writes.
//!
//! Each column algorithm defines its own typed measurement state (`DirectEncode`)
//! and matching typed writer (`DirectEncode::Writer<'a>`), eliminating untyped
//! slot-machine structs and runtime stub errors.

use crate::format::{MAX_8BYTE_VARINT, serialized_len_prefix, write_len};

/// Safe, disjoint slice of output bytes reserved by [`append_reserved_vec`].
#[doc(hidden)]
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
#[doc(hidden)]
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

/// Exact-sized sequential writer over a reserved [`OutputRegion`].
#[doc(hidden)]
pub struct SliceWriter<'a> {
	dst: &'a mut [u8],
	pos: usize,
}

impl Default for SliceWriter<'_> {
	#[inline(always)]
	fn default() -> Self {
		Self::empty()
	}
}

impl<'a> SliceWriter<'a> {
	#[inline(always)]
	pub fn empty() -> Self {
		Self {
			dst: &mut [],
			pos: 0,
		}
	}

	#[inline(always)]
	pub fn write_u8(&mut self, byte: u8) {
		let pos = self.pos;
		self.dst[pos] = byte;
		self.pos = pos + 1;
	}

	#[inline(always)]
	pub fn write_fixed<const N: usize>(&mut self, bytes: [u8; N]) {
		let pos = self.pos;
		let end = pos + N;
		self.dst[pos..end].copy_from_slice(&bytes);
		self.pos = end;
	}

	#[inline(always)]
	pub fn write_bytes(&mut self, src: &[u8]) {
		let len = src.len();
		if len == 0 {
			return;
		}
		let pos = self.pos;
		let end = pos + len;
		self.dst[pos..end].copy_from_slice(src);
		self.pos = end;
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
		if let (Some(sh), Some(dh)) =
			(src.first_chunk::<N>(), dst.first_chunk_mut::<N>())
		{
			*dh = *sh;
		}
		if let (Some(st), Some(dt)) =
			(src.last_chunk::<N>(), dst.last_chunk_mut::<N>())
		{
			*dt = *st;
		}
	}

	/// Copies short slices (`<= 63` bytes) using fixed-width overlapping chunk
	/// loads/stores to avoid variable-length `memcpy` call overhead on hot
	/// short-string columns.
	#[inline(always)]
	pub fn write_short_bytes(&mut self, src: &[u8]) {
		let len = src.len();
		let pos = self.pos;
		let end = pos + len;
		let dst = &mut self.dst[pos..end];
		if len >= 16 {
			let (sc, _) = src.as_chunks::<16>();
			let (dc, _) = dst.as_chunks_mut::<16>();
			for (sa, da) in sc.iter().zip(dc.iter_mut()) {
				*da = *sa;
			}
			if let (Some(st), Some(dt)) =
				(src.last_chunk::<16>(), dst.last_chunk_mut::<16>())
			{
				*dt = *st;
			}
		} else if len >= 8 {
			Self::copy_head_tail::<8>(src, dst);
		} else if len >= 4 {
			Self::copy_head_tail::<4>(src, dst);
		} else if len >= 2 {
			Self::copy_head_tail::<2>(src, dst);
		} else if let (Some(&b), Some(slot)) = (src.first(), dst.first_mut()) {
			*slot = b;
		}
		self.pos = end;
	}

	#[inline(always)]
	pub fn write_quic_len(&mut self, len: usize) {
		let value = len as u64;
		if value <= 0x3f {
			self.write_u8(value as u8);
		} else if value <= 0x3fff {
			self.write_fixed(((value as u16) | (0b01 << 14)).to_be_bytes());
		} else if value <= 0x3fff_ffff {
			self.write_fixed(((value as u32) | (0b10 << 30)).to_be_bytes());
		} else if value <= MAX_8BYTE_VARINT {
			self.write_fixed((value | (0b11 << 62)).to_be_bytes());
		} else {
			self.write_u8(0xff);
			self.write_fixed(value.to_be_bytes());
		}
	}

	/// Packs `tile_len` booleans LSB-first into `tile_len.div_ceil(8)` bytes.
	#[inline]
	pub fn write_bitmask_tile(
		&mut self,
		mut bits: impl Iterator<Item = bool>,
		tile_len: usize,
	) {
		self.write_bitmask_bytes(tile_len, |n| {
			let mut byte = 0u8;
			for bit in 0..n {
				byte |= u8::from(bits.next().unwrap_or(false)) << bit;
			}
			byte
		});
	}

	#[inline]
	pub(crate) fn write_bitmask_bytes(
		&mut self,
		tile_len: usize,
		mut next_byte: impl FnMut(usize) -> u8,
	) {
		if tile_len == 64 {
			let mut out = [0u8; 8];
			for slot in &mut out {
				*slot = next_byte(8);
			}
			self.write_fixed(out);
			return;
		}
		if tile_len > 64 {
			for _ in 0..(tile_len / 64) {
				let mut out = [0u8; 8];
				for slot in &mut out {
					*slot = next_byte(8);
				}
				self.write_fixed(out);
			}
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

	#[inline]
	pub fn write_arrays_iter<T, const N: usize>(
		&mut self,
		count: usize,
		values: impl Iterator<Item = T>,
		mut to_bytes: impl FnMut(T) -> [u8; N],
	) {
		if N == 0 {
			return;
		}
		let byte_len = count * N;
		let pos = self.pos;
		let end = pos + byte_len;
		let (slots, _) = self.dst[pos..end].as_chunks_mut::<N>();
		for (slot, value) in slots.iter_mut().zip(values) {
			slot.copy_from_slice(&to_bytes(value));
		}
		self.pos = end;
	}

	#[inline(always)]
	pub fn finish(self) {
		debug_assert_eq!(self.pos, self.dst.len());
	}
}

/// Compile-time classification of how a column participates in direct scatter encoding.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirectLayout {
	/// Not eligible for direct tiled scatter; falls back to `serialize_column`.
	Fallback,
	/// Fixed byte-aligned width per item; no pre-measurement pass needed.
	Fixed,
	/// Bit-packed layout (e.g. `bool`); no pre-measurement pass needed, not byte-aligned.
	Bitmap,
	/// Length-prefixed byte-aligned layout (e.g. `String`, `Vec<Fixed>`, large-tag enum);
	/// requires a measurement pass.
	Lengths,
	/// Bit-packed presence bitmap + byte-aligned inner direct column (`Option<T>`);
	/// requires a measurement pass.
	Optional,
}

impl DirectLayout {
	#[inline(always)]
	pub const fn supported(self) -> bool {
		!matches!(self, Self::Fallback)
	}

	#[inline(always)]
	pub const fn needs_measure(self) -> bool {
		matches!(self, Self::Lengths | Self::Optional)
	}

	#[inline(always)]
	pub const fn byte_aligned(self) -> bool {
		matches!(self, Self::Fixed | Self::Lengths)
	}
}

/// Marker trait for typed direct-column writers that verify exact fill in debug builds.
#[doc(hidden)]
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
#[doc(hidden)]
pub trait DirectEncode<T>: Default {
	type Writer<'a>: Finish;
	const LAYOUT: DirectLayout;

	#[inline(always)]
	fn measure(&mut self, _value: &T) {}

	fn measured_len(&self, count: usize) -> usize;

	fn init_writer<'a>(&self, dst: OutputRegion<'a>, count: usize) -> Self::Writer<'a>;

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
	if with_len {
		buffer.reserve(serialized_len_prefix(count) + payload_len);
		write_len(buffer, count);
	}
	append_reserved_vec(buffer, payload_len, |region| {
		let mut writer = measure.init_writer(region, count);
		D::write_tile(&mut writer, values, count);
		writer.finish();
	});
}

/// Zero-sized fallback encoder for columns that do not support direct scatter.
#[doc(hidden)]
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

/// Measurement state for varint-length-prefixed columns (`String`, `Vec<T>`, large-tag enums).
#[doc(hidden)]
#[derive(Default)]
pub struct Lengths {
	pub(crate) total: usize,
	pub(crate) extra: usize,
}

impl Lengths {
	#[inline]
	pub(crate) fn measure_iter(lens: impl Iterator<Item = usize>) -> Self {
		let mut m = Self::default();
		for len in lens {
			m.add(len);
		}
		m
	}

	#[inline(always)]
	pub(crate) fn add(&mut self, len: usize) {
		self.total += len;
		if len > 0x3f {
			self.extra += serialized_len_prefix(len) - 1;
		}
	}

	#[inline(always)]
	pub(crate) fn prefix_bytes(&self, count: usize) -> usize {
		count + self.extra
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
#[doc(hidden)]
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
#[doc(hidden)]
#[derive(Default)]
pub struct OptionWriter<'a, W> {
	pub(crate) bitmap: SliceWriter<'a>,
	pub(crate) inner: W,
}

impl<W: Finish> Finish for OptionWriter<'_, W> {
	#[inline(always)]
	fn finish(self) {
		self.bitmap.finish();
		self.inner.finish();
	}
}
