//! Length-table helpers and columnar algorithms for `String` and `Vec<T>`.

use std::marker::PhantomData;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor,
	ParColumnCursor, SequenceColumnExt, collect_cursor, decode_column_cursor_par,
	sealed,
};
use crate::direct::{
	DirectEncode, DirectLayout, LengthWriter, Lengths, OutputRegion, SliceWriter,
	append_reserved_vec,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, check_zero_width_collection_len, ensure_len_at, read_len,
	read_len_at_with_prefix_len, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

use super::{ScanningSequenceAlgorithm, try_init_array};

// ---------------------------------------------------------------------------
// Shared QUIC length-table helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum LengthClass {
	All1Byte,
	All2Byte,
	Mixed,
}

#[derive(Clone, Copy)]
struct LengthTableMetrics {
	prefixes_len: usize,
	total_items: usize,
	class: LengthClass,
}

impl LengthTableMetrics {
	#[inline(always)]
	fn total_len(self) -> usize {
		self.prefixes_len + self.total_items
	}
}

struct LengthTableLayout {
	payload_offset: usize,
	total_items: usize,
	element: Option<(usize, usize)>,
}

fn measure_lengths<I>(lens: I, count: usize) -> LengthTableMetrics
where
	I: Iterator<Item = usize> + Clone,
{
	let (mut total_items, mut len_or, mut len_min) = (0usize, 0usize, usize::MAX);
	for len in lens.clone() {
		len_or |= len;
		len_min = len_min.min(len);
		total_items += len;
	}
	if len_or <= 0x3f {
		return LengthTableMetrics {
			prefixes_len: count,
			total_items,
			class: LengthClass::All1Byte,
		};
	}
	if len_min >= 0x40 && len_or <= 0x3fff {
		return LengthTableMetrics {
			prefixes_len: count * 2,
			total_items,
			class: LengthClass::All2Byte,
		};
	}
	LengthTableMetrics {
		prefixes_len: lens.map(serialized_len_prefix).sum(),
		total_items,
		class: LengthClass::Mixed,
	}
}

fn write_quic_lengths<I>(lens: I, count: usize, buffer: &mut Vec<u8>) -> usize
where
	I: Iterator<Item = usize> + Clone,
{
	let metrics = measure_lengths(lens.clone(), count);
	match metrics.class {
		LengthClass::All1Byte => {
			buffer.reserve(count);
			buffer.extend(lens.map(|len| len as u8));
		}
		LengthClass::All2Byte => {
			buffer.reserve(count * 2);
			buffer.extend(
				lens.flat_map(|len| ((len as u16) | (0b01 << 14)).to_be_bytes()),
			);
		}
		LengthClass::Mixed => {
			buffer.reserve(metrics.prefixes_len);
			for len in lens {
				write_len(buffer, len);
			}
		}
	}
	metrics.total_items
}

fn sum_quic_lengths(lens: impl Iterator<Item = usize>) -> (usize, usize) {
	let (mut prefixes_len, mut total_items) = (0usize, 0usize);
	for len in lens {
		prefixes_len += serialized_len_prefix(len);
		total_items += len;
	}
	(prefixes_len, total_items)
}

/// Iterates over `count` validated QUIC lengths in `lengths_bytes` using the
/// 1-byte fast path when `lengths_bytes.len() == count`.
#[inline(always)]
pub(crate) fn for_each_quic_len(
	lengths_bytes: &[u8],
	count: usize,
	mut visit: impl FnMut(usize) -> BinResult<()>,
) -> BinResult<()> {
	if lengths_bytes.len() == count {
		for &len_byte in lengths_bytes {
			visit(usize::from(len_byte))?;
		}
	} else {
		let mut len_reader = BinReader::new(lengths_bytes);
		for _ in 0..count {
			visit(read_len(&mut len_reader)?)?;
		}
	}
	Ok(())
}

/// Scans `count` QUIC varint lengths from `reader`, returning `(encoded_lengths, sum)`.
fn scan_lengths<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize)> {
	let start_rest = reader.rest();
	let Some(candidate) = start_rest.get(..count) else {
		return Err(BinError::UnexpectedEof {
			needed: count,
			remaining: start_rest.len(),
		});
	};
	if count <= usize::MAX / 64 && candidate.iter().all(|&byte| byte < 0x40) {
		let total: usize = candidate.iter().map(|&byte| usize::from(byte)).sum();
		reader.skip(count)?;
		return Ok((candidate, total));
	}
	let mut total = 0usize;
	for _ in 0..count {
		let len = read_len(reader)?;
		total = total
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	let lengths_len = start_rest.len() - reader.remaining();
	Ok((&start_rest[..lengths_len], total))
}

/// Scans `count` QUIC varint lengths starting at `offset`, optionally recording
/// the `(prefix_sum, elem_len)` for `target_index`.
fn scan_lengths_at(
	bytes: &[u8],
	offset: usize,
	count: usize,
	target_index: Option<usize>,
) -> BinResult<LengthTableLayout> {
	ensure_len_at(bytes, offset, count)?;
	let candidate = &bytes[offset..offset + count];
	if count <= usize::MAX / 64 && candidate.iter().all(|&byte| byte < 0x40) {
		let total_items: usize =
			candidate.iter().map(|&byte| usize::from(byte)).sum();
		let element = target_index.map(|idx| {
			let start: usize = candidate[..idx]
				.iter()
				.map(|&byte| usize::from(byte))
				.sum();
			(start, usize::from(candidate[idx]))
		});
		return Ok(LengthTableLayout {
			payload_offset: offset + count,
			total_items,
			element,
		});
	}
	let mut cursor = offset;
	let mut total_items = 0usize;
	let mut element = None;
	for current in 0..count {
		let (len, prefix_len) = read_len_at_with_prefix_len(bytes, cursor)?;
		if target_index == Some(current) {
			element = Some((total_items, len));
		}
		total_items = total_items
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		cursor = cursor
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	}
	Ok(LengthTableLayout {
		payload_offset: cursor,
		total_items,
		element,
	})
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
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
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
	const LAYOUT: DirectLayout = DirectLayout::Lengths;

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
				writer.lengths.write_quic_len(value.len());
				writer.data.write_bytes(value.as_bytes());
			}
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut Self::Writer<'_>, value: &String) {
		if writer.all_1byte {
			writer.lengths.write_u8(value.len() as u8);
			writer.data.write_short_bytes(value.as_bytes());
		} else {
			writer.lengths.write_quic_len(value.len());
			writer.data.write_bytes(value.as_bytes());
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
		let (lengths_bytes, rest) = scan_string_payload(reader, count)?;
		Ok(StringCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: BinReader::new(lengths_bytes),
			rest,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let (lengths_bytes, payload) = scan_string_payload_raw(reader, count)?;
		Ok(RawStringCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: lengths_bytes,
			payload,
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		let metrics = measure_lengths(values.clone().map(String::len), count);
		let payload_len = metrics.total_len();
		buffer.reserve(payload_len);
		serialize_string_payload_iter(values, metrics, payload_len, buffer);
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		measure_lengths(values.map(String::len), count).total_len()
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let layout = scan_lengths_at(bytes, offset, count, None)?;
		ensure_len_at(bytes, layout.payload_offset, layout.total_items)?;
		layout
			.payload_offset
			.checked_add(layout.total_items)
			.and_then(|end| end.checked_sub(offset))
			.ok_or(BinError::LengthOverflow(layout.total_items as u64))
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<String>> {
		let (lengths_bytes, mut rest) = scan_string_payload(reader, count)?;
		let mut values = Vec::with_capacity(count);
		for_each_quic_len(lengths_bytes, count, |len| {
			values.push(take_utf8_str(&mut rest, len)?);
			Ok(())
		})?;
		Ok(values)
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
			|c, mid, total| c.split_at(mid, total),
			|raw, n| {
				let mut c = raw.into_cursor()?;
				collect_cursor(&mut c, n)
			},
		)
	}

	fn deserialize_flattened_slices(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<String>>> {
		let mut str_cursor = Self::open_cursor(reader, total_elems)?;
		let mut out = Vec::with_capacity(count);
		for_each_quic_len(lengths_bytes, count, |vec_len| {
			out.push(collect_cursor(&mut str_cursor, vec_len)?);
			Ok(())
		})?;
		Ok(out)
	}

	fn deserialize_flattened_slices_par(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<String>>> {
		Self::deserialize_flattened_slices(reader, lengths_bytes, count, total_elems)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count)
	}

	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		measure_lengths(values.map(String::len), count).total_len()
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<String> {
		Ok(Self::deserialize_column_element_with_len(bytes, offset, count, index)?.0)
	}

	fn deserialize_column_element_with_len(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<(String, usize)> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let layout = scan_lengths_at(bytes, offset, count, Some(index))?;
		ensure_len_at(bytes, layout.payload_offset, layout.total_items)?;
		let col_len = layout
			.payload_offset
			.checked_add(layout.total_items)
			.and_then(|end| end.checked_sub(offset))
			.ok_or(BinError::LengthOverflow(layout.total_items as u64))?;
		let payload =
			&bytes[layout.payload_offset..layout.payload_offset + layout.total_items];
		let (start, len) = layout
			.element
			.ok_or(BinError::IndexOutOfBounds { index, len: count })?;
		Ok((decode_owned_utf8(&payload[start..start + len])?, col_len))
	}
}

impl BinarySequenceAlgorithm<String> for StringCollectionAlgorithm {
	fn serialize(values: &[String], buffer: &mut Vec<u8>) {
		let metrics = measure_lengths(values.iter().map(String::len), values.len());
		let payload_len = metrics.total_len();
		buffer.reserve(serialized_len_prefix(values.len()) + payload_len);
		write_len(buffer, values.len());
		serialize_string_payload_iter(values.iter(), metrics, payload_len, buffer);
	}
}

impl<const N: usize> BinaryArrayAlgorithm<String, N> for StringCollectionAlgorithm {
	const WIRE_WIDTH: WireWidth = if N == 0 {
		WireWidth::Zero
	} else {
		WireWidth::Variable
	};

	fn serialize(values: &[String; N], buffer: &mut Vec<u8>) {
		let metrics = measure_lengths(values.iter().map(String::len), N);
		let payload_len = metrics.total_len();
		buffer.reserve(payload_len);
		serialize_string_payload_iter(values.iter(), metrics, payload_len, buffer);
	}

	fn serialized_len(values: &[String; N]) -> usize {
		measure_lengths(values.iter().map(String::len), N).total_len()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<Self as SequenceColumnExt<String>>::column_serialized_len_at(bytes, offset, N)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[String; N]> {
		let (lengths_bytes, mut rest) = scan_string_payload(reader, N)?;
		if lengths_bytes.len() == N {
			try_init_array(|index| {
				take_utf8_str(&mut rest, usize::from(lengths_bytes[index]))
			})
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			try_init_array(|_| {
				let len = read_len(&mut len_reader)?;
				take_utf8_str(&mut rest, len)
			})
		}
	}
}

#[inline(always)]
fn take_utf8_str(rest: &mut &str, len: usize) -> BinResult<String> {
	let (slice, tail) = rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
	*rest = tail;
	Ok(slice.to_owned())
}

fn serialize_string_payload_iter<'a, I>(
	values: I,
	metrics: LengthTableMetrics,
	payload_len: usize,
	buffer: &mut Vec<u8>,
) where
	I: Iterator<Item = &'a String>,
{
	if payload_len == 0 {
		return;
	}
	append_reserved_vec(buffer, payload_len, |region| {
		let (len_dst, data_dst) = region.split(metrics.prefixes_len);
		let mut len_w = len_dst.into_writer();
		let mut data_w = data_dst.into_writer();
		match metrics.class {
			LengthClass::All1Byte => {
				for value in values {
					let bytes = value.as_bytes();
					len_w.write_u8(bytes.len() as u8);
					data_w.write_short_bytes(bytes);
				}
			}
			LengthClass::All2Byte => {
				for value in values {
					let bytes = value.as_bytes();
					len_w.write_fixed(
						((bytes.len() as u16) | (0b01 << 14)).to_be_bytes(),
					);
					data_w.write_bytes(bytes);
				}
			}
			LengthClass::Mixed => {
				for value in values {
					let bytes = value.as_bytes();
					if bytes.len() <= 0x3f {
						len_w.write_u8(bytes.len() as u8);
						data_w.write_short_bytes(bytes);
					} else {
						len_w.write_quic_len(bytes.len());
						data_w.write_bytes(bytes);
					}
				}
			}
		}
		len_w.finish();
		data_w.finish();
	});
}

fn scan_string_payload_raw<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], &'a [u8])> {
	let (lengths, payload_len) = scan_lengths(reader, count)?;
	Ok((lengths, reader.read_exact(payload_len)?))
}

fn scan_string_payload<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], &'a str)> {
	let (lengths, payload) = scan_string_payload_raw(reader, count)?;
	Ok((lengths, validate_utf8(payload)?))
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
	_marker: PhantomData<fn() -> T>,
}

impl<T: BinSerialize> Default for VecDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			lengths: Lengths::default(),
			_marker: PhantomData,
		}
	}
}

impl<T: BinSerialize> DirectEncode<Vec<T>> for VecDirect<T> {
	type Writer<'a> = LengthWriter<'a, SliceWriter<'a>>;
	const LAYOUT: DirectLayout =
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT.is_fixed() {
			DirectLayout::Lengths
		} else {
			DirectLayout::Fallback
		};

	#[inline(always)]
	fn measure(&mut self, value: &Vec<T>) {
		self.lengths.add(value.len());
	}

	#[inline]
	fn measured_len(&self, count: usize) -> usize {
		let inner_direct =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::default();
		let payload_len = if self.lengths.total > 0 {
			inner_direct.measured_len(self.lengths.total)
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
		self.lengths.split(dst, count, OutputRegion::into_writer)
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
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_slice(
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
	inner: Option<Box<C>>,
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
		collect_cursor(&mut **inner, len)
	}
}

impl<'a, P: ParColumnCursor> ParColumnCursor for VecCursor<'a, P> {
	type Cursor = VecCursor<'a, P::Cursor>;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, left_elems) =
			split_quic_lengths(self.lengths.rest(), self.all_1byte, mid)?;
		let right_elems = self.elem_total.saturating_sub(left_elems);
		let (left_inner, right_inner) = if left_elems == 0 {
			(None, self.inner)
		} else if right_elems == 0 {
			(self.inner, None)
		} else {
			let inner = self.inner.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (li, ri) = (*inner).split_at(left_elems, self.elem_total)?;
			(Some(Box::new(li)), Some(Box::new(ri)))
		};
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
		let inner = self
			.inner
			.map(|p| (*p).into_cursor().map(Box::new))
			.transpose()?;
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
	if count == 0 {
		return Ok(VecCursor {
			lengths: BinReader::new(&[]),
			all_1byte: true,
			inner: None,
			elem_total: 0,
		});
	}
	let (lengths_bytes, total_elems) = scan_lengths(reader, count)?;
	let inner = if total_elems > 0 {
		ensure_vec_inner_zero_width::<T>(total_elems)?;
		Some(Box::new(open_inner(reader, total_elems)?))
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

fn decode_vec_element_at<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
	count: usize,
	index: usize,
) -> BinResult<(Vec<T::DeserTarget>, LengthTableLayout)> {
	if index >= count {
		return Err(BinError::IndexOutOfBounds { index, len: count });
	}
	let layout = scan_lengths_at(bytes, offset, count, Some(index))?;
	let (elem_start, elem_len) =
		layout
			.element
			.ok_or(BinError::IndexOutOfBounds { index, len: count })?;
	ensure_vec_inner_zero_width::<T>(layout.total_items)?;
	let elem = if elem_len == 0 {
		Vec::new()
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_range(
			bytes,
			layout.payload_offset,
			layout.total_items,
			elem_start,
			elem_len,
		)?
	};
	Ok((elem, layout))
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
		open_vec_cursor::<T, _>(
			reader,
			count,
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor,
		)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		open_vec_cursor::<T, _>(
			reader,
			count,
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor,
		)
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (encoded, total) = scan_lengths(reader, count)?;
		ensure_vec_inner_zero_width::<T>(total)?;
		let all_1byte = encoded.len() == count;
		let (_, rest, start) = split_quic_lengths(encoded, all_1byte, range.start)?;
		let (lengths, _, elem_total) = split_quic_lengths(rest, all_1byte, range.len())?;
		let inner = (total > 0)
			.then(|| {
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader,
					total,
					start..start + elem_total,
				)
				.map(Box::new)
			})
			.transpose()?;
		Ok(VecCursor {
			lengths: BinReader::new(lengths),
			all_1byte,
			inner,
			elem_total,
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if count == 0 {
			return;
		}
		let total_elems =
			write_quic_lengths(values.clone().map(Vec::len), count, buffer);
		if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::serialize_flattened_slices(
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
		let (prefixes_len, total_elems) =
			sum_quic_lengths(values.clone().map(Vec::len));
		let payload_len = if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_flattened_slices(
				values.map(Vec::as_slice),
				total_elems,
			)
		} else {
			0
		};
		prefixes_len + payload_len
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		if count == 0 {
			ensure_len_at(bytes, offset, 0)?;
			return Ok(0);
		}
		let layout = scan_lengths_at(bytes, offset, count, None)?;
		ensure_vec_inner_zero_width::<T>(layout.total_items)?;
		let payload_len = if layout.total_items > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
				bytes,
				layout.payload_offset,
				layout.total_items,
			)?
		} else {
			0
		};
		layout
			.payload_offset
			.checked_add(payload_len)
			.and_then(|end| end.checked_sub(offset))
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		deserialize_vec_column_with::<T>(reader, count, false)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		deserialize_vec_column_with::<T>(reader, count, true)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count)
	}

	fn column_size_hint<'a, I>(values: I, _count: usize) -> usize
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		let mut prefixes_len = 0usize;
		let mut total_elems = 0usize;
		for v in values.clone() {
			prefixes_len = prefixes_len.saturating_add(serialized_len_prefix(v.len()));
			total_elems = total_elems.saturating_add(v.len());
		}
		if total_elems == 0 {
			return prefixes_len;
		}
		let payload_hint = match T::WIRE_WIDTH.as_fixed() {
			Some(width) => total_elems.saturating_mul(width),
			None => <T::SequenceAlgorithm as SequenceColumnExt<T>>::column_size_hint(
				values.flat_map(|v| v.iter()),
				total_elems,
			),
		};
		prefixes_len.saturating_add(payload_hint)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		Ok(decode_vec_element_at::<T>(bytes, offset, count, index)?.0)
	}

	fn deserialize_column_element_with_len(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<(Vec<T::DeserTarget>, usize)> {
		let (elem, layout) = decode_vec_element_at::<T>(bytes, offset, count, index)?;
		let payload_len = if layout.total_items > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
				bytes,
				layout.payload_offset,
				layout.total_items,
			)?
		} else {
			0
		};
		let col_len = layout
			.payload_offset
			.checked_add(payload_len)
			.and_then(|end| end.checked_sub(offset))
			.ok_or(BinError::LengthOverflow(payload_len as u64))?;
		Ok((elem, col_len))
	}
}

fn deserialize_vec_column_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
) -> BinResult<Vec<Vec<T::DeserTarget>>> {
	if count == 0 {
		return Ok(Vec::new());
	}
	let (lengths_bytes, total_elems) = scan_lengths(reader, count)?;
	if total_elems == 0 {
		return Ok((0..count).map(|_| Vec::new()).collect());
	}
	ensure_vec_inner_zero_width::<T>(total_elems)?;
	if use_par {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_flattened_slices_par(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_flattened_slices(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
	}
}

impl<T: BinSerialize> BinarySequenceAlgorithm<Vec<T>> for ColumnarVecAlgorithm {
	fn serialize(values: &[Vec<T>], buffer: &mut Vec<u8>) {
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
