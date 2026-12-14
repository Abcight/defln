use std::num::NonZeroUsize;

use crate::error::{BinError, BinResult};
use crate::reader::BinReader;

/// Compile-time classification of a type's serialized wire byte width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireWidth {
	/// Every serialized value occupies 0 bytes (e.g. `()`, `PhantomData<T>`).
	Zero,
	/// Every serialized value occupies a statically known non-zero byte count.
	Fixed(NonZeroUsize),
	/// Serialized length varies per value (each value consumes at least 1 byte).
	Variable,
}

impl WireWidth {
	/// Constructs [`WireWidth::Zero`] when `width == 0` and
	/// [`WireWidth::Fixed`] otherwise.
	#[inline(always)]
	pub const fn fixed(width: usize) -> Self {
		match NonZeroUsize::new(width) {
			Some(n) => Self::Fixed(n),
			None => Self::Zero,
		}
	}

	/// Returns `Some(width)` for fixed-width (including zero-width) types and
	/// `None` for variable-width types.
	#[inline(always)]
	pub const fn as_fixed(self) -> Option<usize> {
		match self {
			Self::Zero => Some(0),
			Self::Fixed(n) => Some(n.get()),
			Self::Variable => None,
		}
	}

	/// Returns `true` when the wire width is statically known (`Zero` or `Fixed`).
	#[inline(always)]
	pub const fn is_fixed(self) -> bool {
		!matches!(self, Self::Variable)
	}

	/// Returns `true` when every serialized value occupies 0 bytes.
	#[inline(always)]
	pub const fn is_zero(self) -> bool {
		matches!(self, Self::Zero)
	}

	/// Multiplies a wire width by a constant array length `count`.
	///
	/// Empty arrays (`count == 0`) always have [`WireWidth::Zero`]. Overflowing
	/// multiplication degrades to [`WireWidth::Variable`].
	#[inline(always)]
	pub const fn checked_mul(self, count: usize) -> Self {
		if count == 0 {
			return Self::Zero;
		}
		match self {
			Self::Zero => Self::Zero,
			Self::Fixed(n) => match n.get().checked_mul(count) {
				Some(total) => Self::fixed(total),
				None => Self::Variable,
			},
			Self::Variable => Self::Variable,
		}
	}

	/// Adds two wire widths. Either operand being `Variable` (or overflow)
	/// produces [`WireWidth::Variable`].
	#[inline(always)]
	pub const fn checked_add(self, other: Self) -> Self {
		match (self.as_fixed(), other.as_fixed()) {
			(Some(a), Some(b)) => match a.checked_add(b) {
				Some(sum) => Self::fixed(sum),
				None => Self::Variable,
			},
			_ => Self::Variable,
		}
	}
}

/// Largest value encoded in 8 bytes before the 9-byte full-`u64` escape (`0xff`).
pub(crate) const MAX_8BYTE_VARINT: u64 = 0x3eff_ffff_ffff_ffff;
pub(crate) const MIN_9BYTE_VARINT: u64 = 0x3f00_0000_0000_0000;
pub(crate) const MAX_PREALLOC_BYTES: usize = 1024 * 1024;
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

/// Returns the maximum element count accepted by default when decoding a
/// zero-wire-width `Vec<T>` (capped by [`MAX_ZERO_WIDTH_ELEMENTS`] and
/// [`MAX_ZERO_WIDTH_BYTES`]).
#[inline]
pub const fn max_zero_width_collection_len<T>() -> usize {
	max_zero_width_len::<T>(0)
}

/// Checks whether a zero-wire-width collection of `len` elements of `T` fits
/// within [`max_zero_width_collection_len`].
#[inline]
pub fn check_zero_width_collection_len<T>(len: usize) -> BinResult<()> {
	ensure_collection_len::<T>(len, 0, WireWidth::Zero, 0)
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
/// For variable-width items the caller checks that each item consumes input.
/// Zero-byte items must explicitly declare [`WireWidth::Zero`].
#[inline]
pub fn ensure_collection_len<T>(
	len: usize,
	remaining_bytes: usize,
	wire_width: WireWidth,
	extra_bytes_per_elem: usize,
) -> BinResult<()> {
	match wire_width {
		WireWidth::Zero => {
			if len > max_zero_width_len::<T>(extra_bytes_per_elem) {
				return Err(zero_width_len_exceeded());
			}
		}
		WireWidth::Fixed(width) => {
			let needed = len
				.checked_mul(width.get())
				.ok_or_else(|| length_overflow(len as u64))?;
			if needed > remaining_bytes {
				return Err(unexpected_eof_at(needed, remaining_bytes));
			}
		}
		WireWidth::Variable => {}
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

/// Encodes `len` as a canonical extended QUIC varint covering the full `u64` range.
///
/// - `0..=63`: 1 byte (`0b00`)
/// - `64..=16_383`: 2 bytes (`0b01`)
/// - `16_384..=1_073_741_823`: 4 bytes (`0b10`)
/// - `1_073_741_824..=0x3eff_ffff_ffff_ffff`: 8 bytes (`0b11`)
/// - `0x3f00_0000_0000_0000..=u64::MAX`: 9 bytes (`0xff` followed by big-endian `u64`)
#[inline]
pub fn write_len(buffer: &mut Vec<u8>, len: usize) {
	write_varint_u64(buffer, len as u64);
}

#[inline]
pub fn write_varint_u64(buffer: &mut Vec<u8>, value: u64) {
	if value <= 0x3f {
		buffer.push(value as u8);
	} else if value <= 0x3fff {
		buffer.extend_from_slice(&((value as u16) | (0b01 << 14)).to_be_bytes());
	} else if value <= 0x3fff_ffff {
		buffer.extend_from_slice(&((value as u32) | (0b10 << 30)).to_be_bytes());
	} else if value <= MAX_8BYTE_VARINT {
		buffer.extend_from_slice(&(value | (0b11 << 62)).to_be_bytes());
	} else {
		buffer.push(0xff);
		buffer.extend_from_slice(&value.to_be_bytes());
	}
}

#[inline]
pub const fn serialized_len_prefix(len: usize) -> usize {
	serialized_varint_u64_len(len as u64)
}

#[inline]
pub const fn serialized_varint_u64_len(value: u64) -> usize {
	if value <= 0x3f {
		1
	} else if value <= 0x3fff {
		2
	} else if value <= 0x3fff_ffff {
		4
	} else if value <= MAX_8BYTE_VARINT {
		8
	} else {
		9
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

#[inline]
pub fn read_varint_u32(reader: &mut BinReader<'_>) -> BinResult<u32> {
	let first = reader.read_u8()?;
	if first < 0x40 {
		return Ok(u32::from(first));
	}
	if first < 0x80 {
		let second = reader.read_u8()?;
		let value = (u32::from(first & 0x3f) << 8) | u32::from(second);
		if value < 0x40 {
			return Err(non_canonical_length(u64::from(value)));
		}
		return Ok(value);
	}
	read_varint_u32_multibyte(reader, first)
}

#[cold]
fn read_varint_u32_multibyte(
	reader: &mut BinReader<'_>,
	first: u8,
) -> BinResult<u32> {
	let value = read_varint_u64_multibyte(reader, first)?;
	u32::try_from(value).map_err(|_| length_overflow(value))
}

#[cold]
fn read_varint_u64_multibyte(
	reader: &mut BinReader<'_>,
	first: u8,
) -> BinResult<u64> {
	if first == 0xff {
		let bytes = reader.read_array::<8>()?;
		let value = u64::from_be_bytes(bytes);
		if value < MIN_9BYTE_VARINT {
			return Err(non_canonical_length(value));
		}
		return Ok(value);
	}
	let tag = first >> 6;
	let prefix_len = 1usize << tag;
	let mut value = u64::from(first & 0x3f);
	for byte in reader.read_exact(prefix_len - 1)? {
		value = (value << 8) | u64::from(*byte);
	}
	validate_varint_u64(value, tag)
}

#[cold]
fn read_len_multibyte(reader: &mut BinReader<'_>, first: u8) -> BinResult<usize> {
	let value = read_varint_u64_multibyte(reader, first)?;
	usize::try_from(value).map_err(|_| length_overflow(value))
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
	if first < 0x80 {
		let second = read_u8_at(bytes, offset + 1)?;
		let value = (usize::from(first & 0x3f) << 8) | usize::from(second);
		if value < 0x40 {
			return Err(non_canonical_length(value as u64));
		}
		return Ok((value, 2));
	}
	read_len_at_multibyte(bytes, offset, first)
}

#[inline]
pub fn read_varint_u32_at_with_prefix_len(
	bytes: &[u8],
	offset: usize,
) -> BinResult<(u32, usize)> {
	let first = read_u8_at(bytes, offset)?;
	if first < 0x40 {
		return Ok((u32::from(first), 1));
	}
	if first < 0x80 {
		let second = read_u8_at(bytes, offset + 1)?;
		let value = (u32::from(first & 0x3f) << 8) | u32::from(second);
		if value < 0x40 {
			return Err(non_canonical_length(u64::from(value)));
		}
		return Ok((value, 2));
	}
	let (val, prefix_len) = read_varint_u64_at_multibyte(bytes, offset, first)?;
	let val = u32::try_from(val).map_err(|_| length_overflow(val))?;
	Ok((val, prefix_len))
}

#[cold]
fn read_varint_u64_at_multibyte(
	bytes: &[u8],
	offset: usize,
	first: u8,
) -> BinResult<(u64, usize)> {
	if first == 0xff {
		ensure_len_at(bytes, offset, 9)?;
		let mut arr = [0u8; 8];
		arr.copy_from_slice(&bytes[offset + 1..offset + 9]);
		let value = u64::from_be_bytes(arr);
		if value < MIN_9BYTE_VARINT {
			return Err(non_canonical_length(value));
		}
		return Ok((value, 9));
	}
	let tag = first >> 6;
	let prefix_len = 1usize << tag;
	ensure_len_at(bytes, offset, prefix_len)?;
	let mut value = u64::from(first & 0x3f);
	for byte in &bytes[offset + 1..offset + prefix_len] {
		value = (value << 8) | u64::from(*byte);
	}
	Ok((validate_varint_u64(value, tag)?, prefix_len))
}

#[cold]
fn read_len_at_multibyte(
	bytes: &[u8],
	offset: usize,
	first: u8,
) -> BinResult<(usize, usize)> {
	let (value, prefix_len) = read_varint_u64_at_multibyte(bytes, offset, first)?;
	let len = usize::try_from(value).map_err(|_| length_overflow(value))?;
	Ok((len, prefix_len))
}

#[inline]
fn validate_varint_u64(value: u64, tag: u8) -> BinResult<u64> {
	let minimum = match tag {
		0 => 0,
		1 => 0x40,
		2 => 0x4000,
		_ => 0x4000_0000,
	};
	if value < minimum {
		return Err(non_canonical_length(value));
	}
	Ok(value)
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
	use crate::{BinSerialize, FixedWidth, from_bytes, to_bytes};
	use std::borrow::Cow;
	use std::collections::BTreeMap;

	#[test]
	fn primitives_round_trip() {
		let input = (7u8, -2i16, 10u64, 3.5f32, true, 'z');
		let bytes = to_bytes(&input);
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
		let bytes = to_bytes(&input);
		assert_eq!(from_bytes::<Input>(&bytes), Ok(input));
	}

	#[test]
	fn cow_str_round_trip_deserializes_owned() {
		let input: Cow<'static, str> = Cow::Borrowed("hello");
		let bytes = to_bytes(&input);
		let output =
			from_bytes::<Cow<'static, str>>(&bytes).expect("deserialize cow");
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
	fn write_len_handles_full_usize_range_canonically() {
		for val in [
			MAX_8BYTE_VARINT as usize,
			MIN_9BYTE_VARINT as usize,
			usize::MAX,
		] {
			let mut buf = Vec::new();
			write_len(&mut buf, val);
			assert_eq!(buf.len(), serialized_len_prefix(val));
			let mut reader = BinReader::new(&buf);
			assert_eq!(read_len(&mut reader), Ok(val));
			assert!(reader.is_empty());
			assert_eq!(read_len_at_with_prefix_len(&buf, 0), Ok((val, buf.len())));
		}

		// Non-canonical 9-byte encoding of a value < MIN_9BYTE_VARINT must fail.
		let mut non_canon = vec![0xff];
		non_canon.extend_from_slice(&MAX_8BYTE_VARINT.to_be_bytes());
		let mut reader = BinReader::new(&non_canon);
		assert_eq!(
			read_len(&mut reader),
			Err(BinError::NonCanonicalLength(MAX_8BYTE_VARINT))
		);
		assert_eq!(
			read_len_at_with_prefix_len(&non_canon, 0),
			Err(BinError::NonCanonicalLength(MAX_8BYTE_VARINT))
		);
	}

	#[test]
	fn packed_bool_arrays_round_trip_all_byte_patterns_and_lengths() {
		for byte in 0u8..=255 {
			let expected: [bool; 8] =
				std::array::from_fn(|bit| (byte & (1 << bit)) != 0);
			let encoded = to_bytes(&expected);
			assert_eq!(encoded, vec![byte]);
			assert_eq!(from_bytes::<[bool; 8]>(&encoded), Ok(expected));
			assert_eq!(
				<[bool; 8] as FixedWidth>::decode_region(&encoded),
				Ok(expected)
			);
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
}
