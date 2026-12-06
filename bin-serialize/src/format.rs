use crate::api::BinSerialize;
use crate::{BinError, BinReader, BinResult};

pub(crate) const MAX_QUIC_LEN: u64 = 0x3fff_ffff_ffff_ffff;
const MAX_PREALLOC_BYTES: usize = 1024 * 1024;

#[inline]
pub(crate) fn bounded_capacity_for<T>(len: usize, remaining_bytes: usize) -> usize {
	let elem_size = std::mem::size_of::<T>();
	if elem_size == 0 {
		return 0;
	}
	len.min(remaining_bytes).min(MAX_PREALLOC_BYTES / elem_size)
}

#[cold]
#[inline(never)]
fn panic_quic_len_overflow(value: u64) -> ! {
	panic!("binary length {value} exceeds QUIC varint maximum {MAX_QUIC_LEN}");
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
fn length_overflow(value: u64) -> BinError {
	BinError::LengthOverflow(value)
}

#[inline]
pub(crate) fn write_len(buffer: &mut Vec<u8>, len: usize) {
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
		panic_quic_len_overflow(value);
	}
}

#[inline]
pub(crate) fn serialized_len_prefix(len: usize) -> usize {
	match len as u64 {
		0..=0x3f => 1,
		0x40..=0x3fff => 2,
		0x4000..=0x3fff_ffff => 4,
		_ => 8,
	}
}

#[inline]
pub(crate) fn read_len(reader: &mut BinReader<'_>) -> BinResult<usize> {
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
	let prefix_len = 1usize << (first >> 6);
	let mut value = u64::from(first & 0x3f);
	for byte in reader.read_exact(prefix_len - 1)? {
		value = (value << 8) | u64::from(*byte);
	}
	validate_len(value, prefix_len)
}

#[inline]
pub(crate) fn read_len_at_with_prefix_len(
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
	let prefix_len = 1usize << (first >> 6);
	ensure_len_at(bytes, offset, prefix_len)?;
	let mut value = u64::from(first & 0x3f);
	for byte in &bytes[offset + 1..offset + prefix_len] {
		value = (value << 8) | u64::from(*byte);
	}
	Ok((validate_len(value, prefix_len)?, prefix_len))
}

pub(crate) fn validate_len(value: u64, prefix_len: usize) -> BinResult<usize> {
	let minimum = match prefix_len {
		1 => 0,
		2 => 0x40,
		4 => 0x4000,
		8 => 0x4000_0000,
		_ => unreachable!("QUIC lengths have a 1, 2, 4, or 8 byte prefix"),
	};
	if value < minimum {
		return Err(BinError::NonCanonicalLength(value));
	}
	usize::try_from(value).map_err(|_| BinError::LengthOverflow(value))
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

#[inline]
pub(crate) fn advance_by_value<T: BinSerialize + ?Sized>(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let len = T::serialized_len_at(bytes, offset)?;
	offset
		.checked_add(len)
		.ok_or(BinError::LengthOverflow(len as u64))
}

pub(crate) fn sequence_value_offset<T: BinSerialize>(
	bytes: &[u8],
	values_offset: usize,
	index: usize,
) -> BinResult<usize> {
	if let Some(width) = T::FIXED_WIDTH {
		let distance = index
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(index as u64))?;
		let offset = values_offset
			.checked_add(distance)
			.ok_or(BinError::LengthOverflow(distance as u64))?;
		ensure_len_at(bytes, offset, width)?;
		Ok(offset)
	} else {
		let mut offset = values_offset;
		for _ in 0..index {
			offset = advance_by_value::<T>(bytes, offset)?;
		}
		Ok(offset)
	}
}

pub(crate) fn serialized_len_of_sequence<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let (len, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
	let values_offset = offset
		.checked_add(prefix_len)
		.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	if len == 0 {
		return Ok(prefix_len);
	}
	let last_offset = sequence_value_offset::<T>(bytes, values_offset, len - 1)?;
	let end = advance_by_value::<T>(bytes, last_offset)?;
	Ok(end - offset)
}

pub(crate) fn deserialize_sequence_element<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
	index: usize,
) -> BinResult<T::DeserTarget> {
	let (len, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
	if index >= len {
		return Err(BinError::IndexOutOfBounds { index, len });
	}
	let values_offset = offset
		.checked_add(prefix_len)
		.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	let value_offset = sequence_value_offset::<T>(bytes, values_offset, index)?;
	ensure_len_at(bytes, value_offset, 0)?;
	let mut reader = BinReader::new(&bytes[value_offset..]);
	T::deserialize(&mut reader)
}

pub(crate) fn serialized_len_of_pairs<K: BinSerialize, V: BinSerialize>(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let (len, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
	let mut cursor = offset
		.checked_add(prefix_len)
		.ok_or_else(|| length_overflow(prefix_len as u64))?;
	if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
		let entry_width = key_width
			.checked_add(val_width)
			.ok_or_else(|| length_overflow(val_width as u64))?;
		let payload_len = len
			.checked_mul(entry_width)
			.ok_or_else(|| length_overflow(len as u64))?;
		ensure_len_at(bytes, cursor, payload_len)?;
		return prefix_len
			.checked_add(payload_len)
			.ok_or_else(|| length_overflow(payload_len as u64));
	}
	for _ in 0..len {
		cursor = advance_by_value::<K>(bytes, cursor)?;
		cursor = advance_by_value::<V>(bytes, cursor)?;
	}
	Ok(cursor - offset)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{from_bytes, to_bytes};
	use std::borrow::Cow;
	use std::collections::BTreeMap;

	#[test]
	fn primitives_round_trip() {
		let input = (7u8, -2i16, 10u64, 3.5f32, true, 'z');
		assert_eq!(
			from_bytes::<(u8, i16, u64, f32, bool, char)>(&to_bytes(&input)),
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
		assert_eq!(from_bytes::<Input>(&to_bytes(&input)), Ok(input));
	}

	#[test]
	fn cow_str_round_trip_deserializes_owned() {
		let input: Cow<'static, str> = Cow::Borrowed("hello");
		let output = from_bytes::<Cow<'static, str>>(&to_bytes(&input))
			.expect("deserialize cow");
		assert_eq!(output, input);
		assert!(matches!(output, Cow::Owned(_)));
	}

	#[test]
	fn detects_trailing_bytes() {
		let mut bytes = to_bytes(&5u8);
		bytes.push(9);
		assert_eq!(from_bytes::<u8>(&bytes), Err(BinError::TrailingBytes(1)));
	}

	#[test]
	fn serialize_into_replaces_reused_buffer_contents() {
		let mut buffer = vec![99; 64];
		5u32.serialize_into(&mut buffer);
		assert_eq!(buffer, to_bytes(&5u32));

		9u32.serialize_into(&mut buffer);
		assert_eq!(buffer, to_bytes(&9u32));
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
			let bytes = to_bytes(&values);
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
	#[should_panic(expected = "exceeds QUIC varint maximum")]
	fn write_len_panics_above_quic_maximum() {
		let mut buf = Vec::new();
		write_len(&mut buf, (MAX_QUIC_LEN + 1) as usize);
	}

	#[test]
	fn packed_bool_arrays_round_trip_all_byte_patterns_and_lengths() {
		for byte in 0u8..=255 {
			let expected: [bool; 8] = std::array::from_fn(|bit| (byte & (1 << bit)) != 0);
			let encoded = to_bytes(&expected);
			assert_eq!(encoded, vec![byte]);
			assert_eq!(from_bytes::<[bool; 8]>(&encoded), Ok(expected));
			assert_eq!(<[bool; 8] as BinSerialize>::decode_region(&encoded), Ok(expected));
		}

		let arr17: [bool; 17] = std::array::from_fn(|i| (i * 5 + 1) % 3 == 0);
		let encoded17 = to_bytes(&arr17);
		assert_eq!(encoded17.len(), 3);
		assert_eq!(from_bytes::<[bool; 17]>(&encoded17), Ok(arr17));

		let arr0: [bool; 0] = [];
		let encoded0 = to_bytes(&arr0);
		assert!(encoded0.is_empty());
		assert_eq!(from_bytes::<[bool; 0]>(&encoded0), Ok(arr0));
	}

	#[cfg(target_pointer_width = "64")]
	#[test]
	fn write_len_accepts_quic_maximum() {
		let mut buf = Vec::new();
		write_len(&mut buf, MAX_QUIC_LEN as usize);
		assert_eq!(buf, vec![0xff; 8]);
		let mut reader = BinReader::new(&buf);
		assert_eq!(read_len(&mut reader), Ok(MAX_QUIC_LEN as usize));
	}
}
