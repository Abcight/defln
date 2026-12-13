use crate::error::{BinError, BinResult};
use crate::reader::BinReader;

pub(crate) const MAX_QUIC_LEN: u64 = 0x3fff_ffff_ffff_ffff;
const MAX_PREALLOC_BYTES: usize = 1024 * 1024;
/// Default maximum element count for zero-wire-width collections (such as `Vec<()>`).
pub const MAX_ZERO_WIDTH_ELEMENTS: usize = 1024 * 1024;
/// Default maximum decoded memory budget (in bytes) for zero-wire-width collections.
pub const MAX_ZERO_WIDTH_BYTES: usize = 16 * 1024 * 1024;

#[inline]
pub(crate) fn bounded_capacity_for<T>(len: usize, remaining_bytes: usize) -> usize {
	let elem_size = std::mem::size_of::<T>();
	if elem_size == 0 {
		return 0;
	}
	len.min(remaining_bytes).min(MAX_PREALLOC_BYTES / elem_size)
}

#[inline]
pub(crate) const fn max_zero_width_len<T>(extra_bytes_per_elem: usize) -> usize {
	let elem_bytes = std::mem::size_of::<T>().saturating_add(extra_bytes_per_elem);
	if elem_bytes == 0 {
		MAX_ZERO_WIDTH_ELEMENTS
	} else {
		let by_mem = MAX_ZERO_WIDTH_BYTES / elem_bytes;
		if by_mem == 0 {
			1
		} else if by_mem < MAX_ZERO_WIDTH_ELEMENTS {
			by_mem
		} else {
			MAX_ZERO_WIDTH_ELEMENTS
		}
	}
}

/// Returns the maximum element count accepted by default when encoding or
/// decoding a zero-wire-width `Vec<T>` (capped by [`MAX_ZERO_WIDTH_ELEMENTS`]
/// and [`MAX_ZERO_WIDTH_BYTES`]).
#[inline]
pub const fn max_zero_width_collection_len<T>() -> usize {
	max_zero_width_len::<T>(0)
}

/// Checks whether a zero-wire-width collection of `len` elements of `T` fits
/// within [`max_zero_width_collection_len`].
#[inline]
pub fn check_zero_width_collection_len<T>(len: usize) -> BinResult<()> {
	ensure_collection_len::<T>(len, 0, Some(0), 0)
}

#[cold]
#[inline(never)]
pub(crate) fn zero_width_len_exceeded() -> BinError {
	BinError::InvalidValue {
		type_name: "collection",
		detail: "zero-width collection length exceeds limit",
	}
}

/// Validates a collection element count against remaining input bytes and the
/// zero-wire-width allocation/iteration cap without adding per-element work.
///
/// For unknown-width types (`fixed_width == None`), per-element decoding and
/// scanning loops track actual zero-byte elements against `max_zero_width_len`
/// so validity never depends on unrelated trailing bytes.
#[inline]
pub fn ensure_collection_len<T>(
	len: usize,
	remaining_bytes: usize,
	fixed_width: Option<usize>,
	extra_bytes_per_elem: usize,
) -> BinResult<()> {
	match fixed_width {
		Some(0) => {
			if len > max_zero_width_len::<T>(extra_bytes_per_elem) {
				return Err(zero_width_len_exceeded());
			}
		}
		Some(width) => {
			let needed = len
				.checked_mul(width)
				.ok_or_else(|| length_overflow(len as u64))?;
			if needed > remaining_bytes {
				return Err(unexpected_eof_at(needed, remaining_bytes));
			}
		}
		None => {}
	}
	Ok(())
}

#[cold]
#[inline(never)]
fn unexpected_eof_at(needed: usize, remaining: usize) -> BinError {
	BinError::UnexpectedEof { needed, remaining }
}

#[cold]
#[inline(never)]
fn non_canonical_length(value: u64) -> BinError {
	BinError::NonCanonicalLength(value)
}

#[cold]
#[inline(never)]
pub(crate) fn length_overflow(value: u64) -> BinError {
	BinError::LengthOverflow(value)
}

#[inline]
pub fn write_len(buffer: &mut Vec<u8>, len: usize) -> BinResult<()> {
	let value = len as u64;
	if value <= 0x3f {
		buffer.push(value as u8);
	} else if value <= 0x3fff {
		buffer.extend_from_slice(&((value as u16) | (0b01 << 14)).to_be_bytes());
	} else if value <= 0x3fff_ffff {
		buffer.extend_from_slice(&((value as u32) | (0b10 << 30)).to_be_bytes());
	} else if value <= MAX_QUIC_LEN {
		buffer.extend_from_slice(&(value | (0b11 << 62)).to_be_bytes());
	} else {
		return Err(length_overflow(value));
	}
	Ok(())
}

#[inline]
pub fn serialized_len_prefix(len: usize) -> BinResult<usize> {
	match len as u64 {
		0..=0x3f => Ok(1),
		0x40..=0x3fff => Ok(2),
		0x4000..=0x3fff_ffff => Ok(4),
		0x4000_0000..=MAX_QUIC_LEN => Ok(8),
		value => Err(length_overflow(value)),
	}
}

#[inline]
pub fn read_len(reader: &mut BinReader<'_>) -> BinResult<usize> {
	let first = reader.read_u8()?;
	if first < 0x40 {
		return Ok(usize::from(first));
	}
	if first < 0x80 {
		let second = reader.read_u8()?;
		let value = (usize::from(first & 0x3f) << 8) | usize::from(second);
		if value < 0x40 {
			return Err(non_canonical_length(value as u64));
		}
		return Ok(value);
	}
	read_len_multibyte(reader, first)
}

#[cold]
fn read_len_multibyte(reader: &mut BinReader<'_>, first: u8) -> BinResult<usize> {
	let tag = first >> 6;
	let prefix_len = 1usize << tag;
	let mut value = u64::from(first & 0x3f);
	for byte in reader.read_exact(prefix_len - 1)? {
		value = (value << 8) | u64::from(*byte);
	}
	validate_len(value, tag)
}

#[inline]
pub fn read_len_at_with_prefix_len(
	bytes: &[u8],
	offset: usize,
) -> BinResult<(usize, usize)> {
	let first = read_u8_at(bytes, offset)?;
	if first < 0x40 {
		return Ok((usize::from(first), 1));
	}
	read_len_at_multibyte(bytes, offset, first)
}

#[cold]
fn read_len_at_multibyte(
	bytes: &[u8],
	offset: usize,
	first: u8,
) -> BinResult<(usize, usize)> {
	let tag = first >> 6;
	let prefix_len = 1usize << tag;
	ensure_len_at(bytes, offset, prefix_len)?;
	let mut value = u64::from(first & 0x3f);
	for byte in &bytes[offset + 1..offset + prefix_len] {
		value = (value << 8) | u64::from(*byte);
	}
	Ok((validate_len(value, tag)?, prefix_len))
}

pub(crate) fn validate_len(value: u64, tag: u8) -> BinResult<usize> {
	let minimum = match tag {
		0 => 0,
		1 => 0x40,
		2 => 0x4000,
		_ => 0x4000_0000,
	};
	if value < minimum {
		return Err(non_canonical_length(value));
	}
	usize::try_from(value).map_err(|_| length_overflow(value))
}

#[inline]
pub(crate) fn serialized_len_of_bytes(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let (len, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
	let data_offset = offset
		.checked_add(prefix_len)
		.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	ensure_len_at(bytes, data_offset, len)?;
	prefix_len
		.checked_add(len)
		.ok_or(BinError::LengthOverflow(len as u64))
}

#[inline]
pub(crate) fn read_u8_at(bytes: &[u8], offset: usize) -> BinResult<u8> {
	if let Some(&byte) = bytes.get(offset) {
		Ok(byte)
	} else {
		Err(unexpected_eof_at(1, 0))
	}
}

#[inline]
pub fn ensure_len_at(bytes: &[u8], offset: usize, len: usize) -> BinResult<()> {
	let remaining = bytes.len().saturating_sub(offset);
	if offset > bytes.len() || remaining < len {
		return Err(unexpected_eof_at(len, remaining));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{BinSerialize, from_bytes, to_bytes};
	use std::borrow::Cow;
	use std::collections::BTreeMap;

	#[test]
	fn primitives_round_trip() {
		let input = (7u8, -2i16, 10u64, 3.5f32, true, 'z');
		let bytes = to_bytes(&input).expect("serialize");
		assert_eq!(
			from_bytes::<(u8, i16, u64, f32, bool, char)>(&bytes),
			Ok(input)
		);
	}

	#[test]
	fn strings_and_containers_round_trip() {
		let mut map = BTreeMap::new();
		map.insert(String::from("a"), vec![1u16, 2, 3]);
		map.insert(String::from("b"), vec![4u16, 5, 6]);

		let input = (String::from("hello"), Some([1u8, 2, 3]), map);
		type Input = (String, Option<[u8; 3]>, BTreeMap<String, Vec<u16>>);
		let bytes = to_bytes(&input).expect("serialize");
		assert_eq!(from_bytes::<Input>(&bytes), Ok(input));
	}

	#[test]
	fn cow_str_round_trip_deserializes_owned() {
		let input: Cow<'static, str> = Cow::Borrowed("hello");
		let bytes = to_bytes(&input).expect("serialize");
		let output =
			from_bytes::<Cow<'static, str>>(&bytes).expect("deserialize cow");
		assert_eq!(output, input);
		assert!(matches!(output, Cow::Owned(_)));
	}

	#[test]
	fn detects_trailing_bytes() {
		let mut bytes = to_bytes(&5u8).expect("serialize");
		bytes.push(9);
		assert_eq!(from_bytes::<u8>(&bytes), Err(BinError::TrailingBytes(1)));
	}

	#[test]
	fn serialize_into_replaces_reused_buffer_contents() {
		let mut buffer = vec![99; 64];
		5u32.serialize_into(&mut buffer).expect("serialize_into");
		assert_eq!(buffer, to_bytes(&5u32).expect("serialize"));

		9u32.serialize_into(&mut buffer).expect("serialize_into");
		assert_eq!(buffer, to_bytes(&9u32).expect("serialize"));
	}

	#[test]
	fn quic_lengths_use_canonical_widths() {
		for (len, expected_prefix) in [
			(0usize, vec![0x00]),
			(63, vec![0x3f]),
			(64, vec![0x40, 0x40]),
			(16_383, vec![0x7f, 0xff]),
			(16_384, vec![0x80, 0x00, 0x40, 0x00]),
		] {
			let values = vec![0u8; len];
			let bytes = to_bytes(&values).expect("serialize");
			assert_eq!(&bytes[..expected_prefix.len()], expected_prefix);
			assert_eq!(from_bytes::<Vec<u8>>(&bytes), Ok(values));
		}

		assert_eq!(
			from_bytes::<Vec<u8>>(&[0x40, 0x01]),
			Err(BinError::NonCanonicalLength(1))
		);
	}

	#[cfg(target_pointer_width = "64")]
	#[test]
	fn write_len_rejects_above_quic_maximum() {
		let mut buf = Vec::new();
		assert_eq!(
			write_len(&mut buf, (MAX_QUIC_LEN + 1) as usize),
			Err(BinError::LengthOverflow(MAX_QUIC_LEN + 1))
		);
		assert_eq!(
			serialized_len_prefix((MAX_QUIC_LEN + 1) as usize),
			Err(BinError::LengthOverflow(MAX_QUIC_LEN + 1))
		);
	}

	#[test]
	fn packed_bool_arrays_round_trip_all_byte_patterns_and_lengths() {
		for byte in 0u8..=255 {
			let expected: [bool; 8] =
				std::array::from_fn(|bit| (byte & (1 << bit)) != 0);
			let encoded = to_bytes(&expected).expect("serialize");
			assert_eq!(encoded, vec![byte]);
			assert_eq!(from_bytes::<[bool; 8]>(&encoded), Ok(expected));
			assert_eq!(
				<[bool; 8] as BinSerialize>::decode_region(&encoded),
				Ok(expected)
			);
		}

		let arr17: [bool; 17] = std::array::from_fn(|i| (i * 5 + 1) % 3 == 0);
		let encoded17 = to_bytes(&arr17).expect("serialize");
		assert_eq!(encoded17.len(), 3);
		assert_eq!(from_bytes::<[bool; 17]>(&encoded17), Ok(arr17));

		let arr0: [bool; 0] = [];
		let encoded0 = to_bytes(&arr0).expect("serialize");
		assert!(encoded0.is_empty());
		assert_eq!(from_bytes::<[bool; 0]>(&encoded0), Ok(arr0));
	}

	#[cfg(target_pointer_width = "64")]
	#[test]
	fn write_len_accepts_quic_maximum() {
		let mut buf = Vec::new();
		write_len(&mut buf, MAX_QUIC_LEN as usize).expect("write max quic len");
		assert_eq!(buf, vec![0xff; 8]);
		let mut reader = BinReader::new(&buf);
		assert_eq!(read_len(&mut reader), Ok(MAX_QUIC_LEN as usize));
	}
}
