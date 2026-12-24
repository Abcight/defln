//! Length-table helpers and columnar algorithms for `String` and `Vec<T>`.

use std::ops::Range;

use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor,
	ParColumnCursor, SequenceColumnExt, VecDequeCursor, collect_cursor,
	decode_column_cursor_par, len_at_via_skip, sealed,
};
use crate::direct::{
	DirectEncode, DirectLayout, LengthWriter, Lengths, OutputRegion, SliceWriter,
	serialize_direct,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, check_zero_width_collection_len, ensure_len_at, read_len,
	read_len_at_with_prefix_len, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

use super::{
	ScanningSequenceAlgorithm, open_inner_range, split_optional_cursor,
	try_init_array,
};

// ---------------------------------------------------------------------------
// Shared QUIC length-table helpers
// ---------------------------------------------------------------------------

/// Scans `count` QUIC varint lengths from `reader`, returning `(encoded_lengths, sum)`.
#[inline]
fn scan_lengths<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize)> {
	let (consumed, total_items) = scan_lengths_at(reader.rest(), 0, count)?;
	let slice = reader.read_exact(consumed)?;
	Ok((slice, total_items))
}

/// Scans `count` QUIC varint lengths starting at `offset`, returning `(payload_offset, sum)`.
#[inline(always)]
fn scan_lengths_at(
	bytes: &[u8],
	offset: usize,
	count: usize,
) -> BinResult<(usize, usize)> {
	ensure_len_at(bytes, offset, count)?;
	let candidate = &bytes[offset..offset + count];
	// A maximum below 64 proves every length occupies one byte. Unlike a
	// short-circuiting check, the reduction can be vectorized.
	let max = candidate.iter().copied().max().unwrap_or(0);
	if max < 0x40 && count <= usize::MAX / 64 {
		let total_items: usize =
			candidate.iter().map(|&byte| usize::from(byte)).sum();
		return Ok((offset + count, total_items));
	}
	let mut cursor = offset;
	let mut total_items = 0usize;
	for _ in 0..count {
		let (len, prefix_len) = read_len_at_with_prefix_len(bytes, cursor)?;
		total_items = total_items
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		cursor = cursor
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	}
	Ok((cursor, total_items))
}

/// Scans `count` QUIC varint lengths from `reader` in a single pass, returning
/// `(selected_lengths, all_1byte, total_items, item_range)` for `range`.
#[inline]
fn scan_lengths_range<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
	range: Range<usize>,
) -> BinResult<(&'a [u8], bool, usize, Range<usize>)> {
	let bytes = reader.rest();
	ensure_len_at(bytes, 0, count)?;
	let candidate = &bytes[..count];
	if candidate.iter().copied().max().unwrap_or(0) < 0x40 && count <= usize::MAX / 64
	{
		let sum = |s: &[u8]| -> usize { s.iter().map(|&b| usize::from(b)).sum() };
		let start = sum(&candidate[..range.start]);
		let span = sum(&candidate[range.clone()]);
		let total = start + span + sum(&candidate[range.end..]);
		let encoded = reader.read_exact(count)?;
		return Ok((&encoded[range], true, total, start..start + span));
	}
	let (mut cursor, mut total) = (0usize, 0usize);
	let (mut sel_start, mut sel_end) = (0usize, 0usize);
	let (mut item_start, mut item_end) = (0usize, 0usize);
	for i in 0..count {
		if i == range.start {
			sel_start = cursor;
			item_start = total;
		}
		let (len, prefix_len) = read_len_at_with_prefix_len(bytes, cursor)?;
		total = total
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		cursor = cursor
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		if i + 1 == range.end {
			sel_end = cursor;
			item_end = total;
		}
	}
	if range.is_empty() {
		sel_end = sel_start;
		item_end = item_start;
	}
	let encoded = reader.read_exact(cursor)?;
	Ok((
		&encoded[sel_start..sel_end],
		false,
		total,
		item_start..item_end,
	))
}

fn write_quic_lengths<I>(lens: I, count: usize, buffer: &mut Vec<u8>) -> usize
where
	I: Iterator<Item = usize> + Clone,
{
	let lengths = Lengths::measure_iter(lens.clone());
	if lengths.all_1byte() {
		buffer.reserve(count);
		buffer.extend(lens.map(|len| len as u8));
	} else {
		buffer.reserve(lengths.prefix_bytes(count));
		for len in lens {
			write_len(buffer, len);
		}
	}
	lengths.total
}

/// Splits an encoded QUIC length table at entry `mid`, returning `(left, right, left_sum)`.
#[inline]
fn split_quic_lengths(
	lengths: &[u8],
	all_1byte: bool,
	mid: usize,
) -> BinResult<(&[u8], &[u8], usize)> {
	if all_1byte {
		let Some((left, right)) = lengths.split_at_checked(mid) else {
			return Err(BinError::UnexpectedEof {
				needed: mid,
				remaining: lengths.len(),
			});
		};
		let sum: usize = left.iter().map(|&b| usize::from(b)).sum();
		return Ok((left, right, sum));
	}
	let mut reader = BinReader::new(lengths);
	let mut sum = 0usize;
	for _ in 0..mid {
		let len = read_len(&mut reader)?;
		sum = sum
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	let split_pos = lengths.len() - reader.remaining();
	Ok((&lengths[..split_pos], &lengths[split_pos..], sum))
}

// ---------------------------------------------------------------------------
// StringCollectionAlgorithm
// ---------------------------------------------------------------------------

/// A columnar sequence and array algorithm for `String` collections.
///
/// - `Vec<String>` / `[String]`: `[count] [len_0 .. len_{count-1}] [utf8_bytes]`
/// - `[String; N]`: `[len_0 .. len_{N-1}] [utf8_bytes]`
pub struct StringCollectionAlgorithm;

impl sealed::Sealed for StringCollectionAlgorithm {}

/// Validated string column cursor — UTF-8 is validated on construction so
/// reading from unvalidated bytes is unrepresentable.
#[doc(hidden)]
pub struct StringCursor<'a> {
	lengths: BinReader<'a>,
	all_1byte: bool,
	rest: &'a str,
}

impl ColumnCursor for StringCursor<'_> {
	type Item = String;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<String> {
		let len = if self.all_1byte {
			usize::from(self.lengths.read_u8()?)
		} else {
			read_len(&mut self.lengths)?
		};
		take_utf8_str(&mut self.rest, len)
	}
}

/// Unvalidated parallel string column handle — supports splitting across worker
/// threads and must be converted into [`StringCursor`] via [`ParColumnCursor::into_cursor`]
/// (which validates UTF-8) before any strings can be read.
#[doc(hidden)]
pub struct RawStringCursor<'a> {
	lengths: &'a [u8],
	all_1byte: bool,
	payload: &'a [u8],
}

impl<'a> ParColumnCursor for RawStringCursor<'a> {
	type Cursor = StringCursor<'a>;

	#[inline]
	fn split_at(self, mid: usize) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, byte_off) =
			split_quic_lengths(self.lengths, self.all_1byte, mid)?;
		let Some((left_p, right_p)) = self.payload.split_at_checked(byte_off) else {
			return Err(BinError::UnexpectedEof {
				needed: byte_off,
				remaining: self.payload.len(),
			});
		};
		Ok((
			Self {
				lengths: left_lens,
				all_1byte: self.all_1byte,
				payload: left_p,
			},
			Self {
				lengths: right_lens,
				all_1byte: self.all_1byte,
				payload: right_p,
			},
		))
	}

	#[inline]
	fn into_cursor(self) -> BinResult<StringCursor<'a>> {
		Ok(StringCursor {
			lengths: BinReader::new(self.lengths),
			all_1byte: self.all_1byte,
			rest: validate_utf8(self.payload)?,
		})
	}
}

impl DirectEncode<String> for Lengths {
	type Writer<'a> = LengthWriter<'a, SliceWriter<'a>>;
	const LAYOUT: DirectLayout = DirectLayout::Measured;

	#[inline(always)]
	fn measure(&mut self, value: &String) {
		self.add(value.len());
	}

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		self.prefix_bytes(count) + self.total
	}

	#[inline]
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
	) -> Self::Writer<'a> {
		self.split(dst, count, OutputRegion::into_writer)
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut Self::Writer<'_>,
		values: impl Iterator<Item = &'a String> + Clone,
		_tile_len: usize,
	) where
		String: 'a,
	{
		if writer.all_1byte {
			for value in values {
				writer.lengths.write_u8(value.len() as u8);
				writer.data.write_short_bytes(value.as_bytes());
			}
		} else {
			for value in values {
				let bytes = value.as_bytes();
				if bytes.len() <= 0x3f {
					writer.lengths.write_u8(bytes.len() as u8);
					writer.data.write_short_bytes(bytes);
				} else {
					writer.lengths.write_quic_len(bytes.len());
					writer.data.write_bytes(bytes);
				}
			}
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut Self::Writer<'_>, value: &String) {
		let bytes = value.as_bytes();
		if writer.all_1byte || bytes.len() <= 0x3f {
			writer.lengths.write_u8(bytes.len() as u8);
			writer.data.write_short_bytes(bytes);
		} else {
			writer.lengths.write_quic_len(bytes.len());
			writer.data.write_bytes(bytes);
		}
	}
}

#[allow(private_interfaces)]
impl SequenceColumnExt<String> for StringCollectionAlgorithm {
	type Cursor<'a> = StringCursor<'a>;
	type ParCursor<'a> = RawStringCursor<'a>;
	type Direct = Lengths;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Self::open_par_cursor(reader, count)?.into_cursor()
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let (lengths_bytes, payload_len) = scan_lengths(reader, count)?;
		Ok(RawStringCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: lengths_bytes,
			payload: reader.read_exact(payload_len)?,
		})
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (selected_lens, all_1byte, payload_len, byte_range) =
			scan_lengths_range(reader, count, range)?;
		let payload = reader.read_exact(payload_len)?;
		let rest = if byte_range.is_empty() {
			""
		} else {
			validate_utf8(&payload[byte_range])?
		};
		Ok(StringCursor {
			lengths: BinReader::new(selected_lens),
			all_1byte,
			rest,
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		serialize_direct::<String, Lengths, _>(values, count, false, buffer);
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		Lengths::measure_iter(values.map(String::len)).measured_len(count)
	}

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		let (_, total_items) = scan_lengths(reader, count)?;
		reader.skip(total_items)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<String>> {
		let before = reader.remaining();
		let cursor = Self::open_par_cursor(reader, count)?;
		let wire_bytes = before - reader.remaining();
		decode_column_cursor_par(
			cursor,
			count,
			wire_bytes,
			ParColumnCursor::split_at,
			|raw, n| raw.into_cursor()?.take_items(n),
		)
	}

	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		Self::column_serialized_len(values, count)
	}
}

impl BinarySequenceAlgorithm<String> for StringCollectionAlgorithm {
	fn serialize(values: &[String], buffer: &mut Vec<u8>) {
		serialize_direct::<String, Lengths, _>(
			values.iter(),
			values.len(),
			true,
			buffer,
		);
	}
}

impl<const N: usize> BinaryArrayAlgorithm<String, N> for StringCollectionAlgorithm {
	const WIRE_WIDTH: WireWidth = if N == 0 {
		WireWidth::Zero
	} else {
		WireWidth::Variable
	};

	fn serialize(values: &[String; N], buffer: &mut Vec<u8>) {
		Self::serialize_column(values.iter(), N, buffer);
	}

	fn serialized_len(values: &[String; N]) -> usize {
		Self::column_serialized_len(values.iter(), N)
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		len_at_via_skip(
			bytes,
			offset,
			<Self as BinaryArrayAlgorithm<String, N>>::skip,
		)
	}

	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		<Self as SequenceColumnExt<String>>::skip_column(reader, N)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[String; N]> {
		let mut cursor = Self::open_cursor(reader, N)?;
		try_init_array(|_| cursor.next_item())
	}
}

#[inline(always)]
fn take_utf8_str(rest: &mut &str, len: usize) -> BinResult<String> {
	let (slice, tail) = rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
	*rest = tail;
	Ok(slice.to_owned())
}

#[inline]
pub(crate) fn validate_utf8(bytes: &[u8]) -> BinResult<&str> {
	#[cfg(feature = "simd-utf8")]
	if bytes.len() >= 32 {
		return simdutf8::basic::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8);
	}
	std::str::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)
}

/// Validates and copies `bytes` into an owned `String`.
///
/// For short strings (`1..=16` bytes), pads into a 16-byte stack array so UTF-8
/// validation and heap allocation use a fixed 16-byte width without variable-length
/// `memcpy` calls; trailing `0x00` bytes are valid 1-byte UTF-8 and do not mask
/// truncated multi-byte sequences at `len`.
#[inline]
pub(crate) fn decode_owned_utf8(bytes: &[u8]) -> BinResult<String> {
	let len = bytes.len();
	if len <= 16 {
		if len == 0 {
			return Ok(String::new());
		}
		let mut buf = [0u8; 16];
		if len > 8 {
			buf[..8].copy_from_slice(&bytes[..8]);
			buf[len - 8..len].copy_from_slice(&bytes[len - 8..]);
		} else if len >= 4 {
			buf[..4].copy_from_slice(&bytes[..4]);
			buf[len - 4..len].copy_from_slice(&bytes[len - 4..]);
		} else {
			buf[0] = bytes[0];
			buf[len >> 1] = bytes[len >> 1];
			buf[len - 1] = bytes[len - 1];
		}
		let mut text =
			String::from_utf8(Vec::from(buf)).map_err(|_| BinError::InvalidUtf8)?;
		text.truncate(len);
		return Ok(text);
	}
	Ok(validate_utf8(bytes)?.to_owned())
}

// ---------------------------------------------------------------------------
// ColumnarVecAlgorithm
// ---------------------------------------------------------------------------

/// Columnar sequence algorithm for `Vec<Vec<T>>` and `Vec<T>` columns.
pub struct ColumnarVecAlgorithm;

impl sealed::Sealed for ColumnarVecAlgorithm {}

#[doc(hidden)]
pub struct VecDirect<T: BinSerialize> {
	lengths: Lengths,
	inner: <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct,
}

impl<T: BinSerialize> Default for VecDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			lengths: Lengths::default(),
			inner: Default::default(),
		}
	}
}

impl<T: BinSerialize> DirectEncode<Vec<T>> for VecDirect<T> {
	type Writer<'a> = LengthWriter<
		'a,
		<<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct as DirectEncode<T>>::Writer<'a>,
	>;
	const LAYOUT: DirectLayout =
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT.supported()
		{
			DirectLayout::Measured
		} else {
			DirectLayout::Fallback
		};

	#[inline(always)]
	fn measure(&mut self, value: &Vec<T>) {
		self.lengths.add(value.len());
		if const {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT
				.needs_measure()
		} {
			for item in value {
				self.inner.measure(item);
			}
		}
	}

	#[inline]
	fn measured_len(&self, count: usize) -> usize {
		let payload_len = if self.lengths.total > 0 {
			self.inner.measured_len(self.lengths.total)
		} else {
			0
		};
		self.lengths.prefix_bytes(count) + payload_len
	}

	#[inline]
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
	) -> Self::Writer<'a> {
		self.lengths.split(dst, count, |data| {
			if self.lengths.total == 0 {
				Default::default()
			} else {
				self.inner.init_writer(data, self.lengths.total)
			}
		})
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut Self::Writer<'_>,
		values: impl Iterator<Item = &'a Vec<T>> + Clone,
		_tile_len: usize,
	) where
		Vec<T>: 'a,
	{
		for value in values {
			Self::write_one(writer, value);
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut Self::Writer<'_>, value: &Vec<T>) {
		if writer.all_1byte {
			writer.lengths.write_u8(value.len() as u8);
		} else {
			writer.lengths.write_quic_len(value.len());
		}
		if !value.is_empty() {
			<<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct as DirectEncode<T>>::write_slice(
				&mut writer.data,
				value.as_slice(),
			);
		}
	}
}

/// Unified cursor for `Vec<T>` columns (both validated and splittable).
#[doc(hidden)]
pub struct VecCursor<'a, C> {
	lengths: BinReader<'a>,
	all_1byte: bool,
	inner: Option<C>,
	elem_total: usize,
}

impl<C: ColumnCursor> ColumnCursor for VecCursor<'_, C> {
	type Item = Vec<C::Item>;

	#[inline]
	fn next_item(&mut self) -> BinResult<Vec<C::Item>> {
		let len = if self.all_1byte {
			usize::from(self.lengths.read_u8()?)
		} else {
			read_len(&mut self.lengths)?
		};
		if len == 0 {
			return Ok(Vec::new());
		}
		let inner = self.inner.as_mut().ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		inner.take_items(len)
	}

	#[inline]
	fn take_items(&mut self, count: usize) -> BinResult<Vec<Self::Item>> {
		if self.elem_total == 0 {
			// A validated table summing to zero contains exactly one zero byte per row.
			self.lengths.skip(count)?;
			return Ok((0..count).map(|_| Vec::new()).collect());
		}
		collect_cursor(self, count)
	}
}

impl<'a, P: ParColumnCursor> ParColumnCursor for VecCursor<'a, P> {
	type Cursor = VecCursor<'a, P::Cursor>;

	#[inline]
	fn split_at(self, mid: usize) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, left_elems) =
			split_quic_lengths(self.lengths.rest(), self.all_1byte, mid)?;
		let right_elems = self.elem_total.saturating_sub(left_elems);
		let (left_inner, right_inner) =
			split_optional_cursor(self.inner, left_elems, right_elems)?;
		Ok((
			Self {
				lengths: BinReader::new(left_lens),
				all_1byte: self.all_1byte,
				inner: left_inner,
				elem_total: left_elems,
			},
			Self {
				lengths: BinReader::new(right_lens),
				all_1byte: self.all_1byte,
				inner: right_inner,
				elem_total: right_elems,
			},
		))
	}

	#[inline]
	fn into_cursor(self) -> BinResult<Self::Cursor> {
		let inner = self.inner.map(ParColumnCursor::into_cursor).transpose()?;
		Ok(VecCursor {
			lengths: self.lengths,
			all_1byte: self.all_1byte,
			inner,
			elem_total: self.elem_total,
		})
	}
}

#[inline]
fn ensure_vec_inner_zero_width<T: BinSerialize>(total_elems: usize) -> BinResult<()> {
	if <T::SequenceAlgorithm as SequenceColumnExt<T>>::IS_ZERO_WIRE_WIDTH {
		check_zero_width_collection_len::<T::DeserTarget>(total_elems)?;
	}
	Ok(())
}

#[inline]
fn open_vec_cursor<'a, T: BinSerialize, C>(
	reader: &mut BinReader<'a>,
	count: usize,
	open_inner: impl FnOnce(&mut BinReader<'a>, usize) -> BinResult<C>,
) -> BinResult<VecCursor<'a, C>> {
	let (lengths_bytes, total_elems) = scan_lengths(reader, count)?;
	let inner = if total_elems > 0 {
		ensure_vec_inner_zero_width::<T>(total_elems)?;
		let mut inner_reader = reader.enter_nested()?;
		Some(open_inner(&mut inner_reader, total_elems)?)
	} else {
		None
	};
	Ok(VecCursor {
		all_1byte: lengths_bytes.len() == count,
		lengths: BinReader::new(lengths_bytes),
		inner,
		elem_total: total_elems,
	})
}

#[allow(private_interfaces)]
impl<T: BinSerialize> SequenceColumnExt<Vec<T>> for ColumnarVecAlgorithm {
	type Cursor<'a> =
		VecCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>;
	type ParCursor<'a> =
		VecCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>>;
	type Direct = VecDirect<T>;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		open_vec_cursor::<T, _>(reader, count, T::SequenceAlgorithm::open_cursor)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		open_vec_cursor::<T, _>(reader, count, T::SequenceAlgorithm::open_par_cursor)
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (lengths, all_1byte, total, item_range) =
			scan_lengths_range(reader, count, range)?;
		ensure_vec_inner_zero_width::<T>(total)?;
		let elem_total = item_range.len();
		let inner = if total > 0 {
			let mut inner_reader = reader.enter_nested()?;
			open_inner_range::<T>(&mut inner_reader, total, item_range)?
		} else {
			None
		};
		Ok(VecCursor {
			lengths: BinReader::new(lengths),
			all_1byte,
			inner,
			elem_total,
		})
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		open_vec_cursor::<T, _>(reader, count, |r, n| {
			T::SequenceAlgorithm::deserialize_column_par(r, n)
				.map(|v| VecDequeCursor(v.into()))
		})?
		.take_items(count)
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if const {
			VecDirect::<T>::LAYOUT.supported()
				&& !<T::SequenceAlgorithm as SequenceColumnExt<T>>::HAS_BULK_SLICE_EXTEND
		} {
			serialize_direct::<Vec<T>, VecDirect<T>, _>(values, count, false, buffer);
			return;
		}
		if count == 0 {
			return;
		}
		let total_elems =
			write_quic_lengths(values.clone().map(Vec::len), count, buffer);
		if total_elems > 0 {
			T::SequenceAlgorithm::serialize_flattened_slices(
				values.map(Vec::as_slice),
				total_elems,
				buffer,
			);
		}
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let lengths = Lengths::measure_iter(values.clone().map(Vec::len));
		let payload_len = T::SequenceAlgorithm::column_serialized_len(
			values.flatten(),
			lengths.total,
		);
		lengths.prefix_bytes(count) + payload_len
	}

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		let (_, total_items) = scan_lengths(reader, count)?;
		if total_items > 0 {
			ensure_vec_inner_zero_width::<T>(total_items)?;
			let mut inner_reader = reader.enter_nested()?;
			T::SequenceAlgorithm::skip_column(&mut inner_reader, total_items)?;
		}
		Ok(())
	}

	fn column_size_hint<'a, I>(values: I, _count: usize) -> usize
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		let mut prefixes_len = 0usize;
		let mut total_elems = 0usize;
		for v in values.clone() {
			prefixes_len =
				prefixes_len.saturating_add(serialized_len_prefix(v.len()));
			total_elems = total_elems.saturating_add(v.len());
		}
		if total_elems == 0 {
			return prefixes_len;
		}
		let payload_hint =
			T::SequenceAlgorithm::column_size_hint(values.flatten(), total_elems);
		prefixes_len.saturating_add(payload_hint)
	}
}

impl<T: BinSerialize> BinarySequenceAlgorithm<Vec<T>> for ColumnarVecAlgorithm {
	fn serialize(values: &[Vec<T>], buffer: &mut Vec<u8>) {
		if const {
			VecDirect::<T>::LAYOUT.supported()
				&& !<T::SequenceAlgorithm as SequenceColumnExt<T>>::HAS_BULK_SLICE_EXTEND
		} {
			serialize_direct::<Vec<T>, VecDirect<T>, _>(
				values.iter(),
				values.len(),
				true,
				buffer,
			);
			return;
		}
		let prefix = serialized_len_prefix(values.len());
		let min_needed = prefix.saturating_add(values.len());
		if buffer.capacity() - buffer.len() < min_needed {
			let hint = <Self as SequenceColumnExt<Vec<T>>>::column_size_hint(
				values.iter(),
				values.len(),
			);
			buffer.reserve(prefix.saturating_add(hint));
		}
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<Vec<T>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}
