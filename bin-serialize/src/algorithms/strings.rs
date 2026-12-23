use crate::api::{
	BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor,
	SequenceColumnExt, decode_column_cursor_par, sealed,
};
use crate::direct::{
	DirectEncode, DirectLayout, LengthWriter, Lengths, OutputRegion, SliceWriter,
	append_reserved_vec,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, ensure_len_at, read_len, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

use super::lengths::{
	LengthClass, LengthTableMetrics, measure_lengths, scan_lengths, scan_lengths_at,
	split_quic_lengths,
};
use super::{ScanningSequenceAlgorithm, try_init_array};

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
		let rest = validate_utf8(self.payload)?;
		Ok(StringCursor {
			lengths: BinReader::new(self.lengths),
			all_1byte: self.all_1byte,
			rest,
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
	) -> LengthWriter<'a, SliceWriter<'a>> {
		self.split(dst, count, OutputRegion::into_writer)
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut LengthWriter<'_, SliceWriter<'_>>,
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
	fn write_one(writer: &mut LengthWriter<'_, SliceWriter<'_>>, value: &String) {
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
		if lengths_bytes.len() == count {
			for &byte in lengths_bytes {
				values.push(take_utf8_str(&mut rest, usize::from(byte))?);
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for _ in 0..count {
				let len = read_len(&mut len_reader)?;
				values.push(take_utf8_str(&mut rest, len)?);
			}
		}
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
				let mut out = Vec::with_capacity(n);
				for _ in 0..n {
					out.push(c.next_item()?);
				}
				Ok(out)
			},
		)
	}

	fn deserialize_flattened_slices(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<String>>> {
		let (str_lengths, mut rest) = scan_string_payload(reader, total_elems)?;
		let fast_outer = lengths_bytes.len() == count;
		let fast_str = str_lengths.len() == total_elems;
		let mut outer_reader = BinReader::new(lengths_bytes);
		let mut str_reader = BinReader::new(str_lengths);
		let mut str_idx = 0usize;
		let mut out = Vec::with_capacity(count);
		let mut outer_iter = lengths_bytes.iter();
		for _ in 0..count {
			let vec_len = if fast_outer {
				usize::from(*outer_iter.next().ok_or(BinError::UnexpectedEof {
					needed: 1,
					remaining: 0,
				})?)
			} else {
				read_len(&mut outer_reader)?
			};
			let mut inner = Vec::with_capacity(vec_len);
			if fast_str {
				let end = str_idx + vec_len;
				let slice_lens =
					str_lengths
						.get(str_idx..end)
						.ok_or(BinError::UnexpectedEof {
							needed: end,
							remaining: str_lengths.len(),
						})?;
				str_idx = end;
				for &len_byte in slice_lens {
					inner.push(take_utf8_str(&mut rest, usize::from(len_byte))?);
				}
			} else {
				for _ in 0..vec_len {
					let len = read_len(&mut str_reader)?;
					inner.push(take_utf8_str(&mut rest, len)?);
				}
			}
			out.push(inner);
		}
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
		let (elem, _) =
			Self::deserialize_column_element_with_len(bytes, offset, count, index)?;
		Ok(elem)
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
		let elem = decode_owned_utf8(&payload[start..start + len])?;
		Ok((elem, col_len))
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
	let payload = reader.read_exact(payload_len)?;
	Ok((lengths, payload))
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
