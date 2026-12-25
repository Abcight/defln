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
/// Default cumulative element work limit for zero-wire-width collections and
/// arrays (such as `Vec<()>`).
pub const MAX_ZERO_WIDTH_ELEMENTS: usize = 1024 * 1024;

#[inline]
pub(crate) fn bounded_capacity_for<T>(
	len: usize,
	width: WireWidth,
	remaining_bytes: usize,
) -> usize {
	let elem_size = size_of::<T>();
	if elem_size == 0 {
		return 0;
	}
	let cap_bound = (MAX_PREALLOC_BYTES / elem_size).max(1);
	if width.is_zero() {
		len.min(cap_bound)
	} else {
		len.min(remaining_bytes).min(cap_bound)
	}
}

/// Validates minimum wire byte availability for nonzero fixed and variable-width
/// collections without charging zero-width work.
#[inline]
pub(crate) fn ensure_min_wire_bytes(
	rest: &[u8],
	len: usize,
	wire_width: WireWidth,
) -> BinResult<()> {
	match wire_width {
		WireWidth::Zero => Ok(()),
		WireWidth::Fixed(width) => {
			let needed = len
				.checked_mul(width.get())
				.ok_or_else(|| length_overflow(len as u64))?;
			ensure_len_at(rest, 0, needed)
		}
		WireWidth::Variable => ensure_len_at(rest, 0, len),
	}
}

/// Validates a collection element count against remaining input bytes and the
/// zero-wire-width work limit without adding per-element work.
///
/// For variable-width items each value must consume at least 1 byte (enforced
/// by progress checks). Zero-byte items must explicitly declare
/// [`WireWidth::Zero`].
#[inline]
pub(crate) fn ensure_collection_len(
	reader: &mut BinReader<'_>,
	len: usize,
	wire_width: WireWidth,
) -> BinResult<()> {
	match wire_width {
		WireWidth::Zero => reader.charge_zero_width_mut(len),
		_ => ensure_min_wire_bytes(reader.rest(), len, wire_width),
	}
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

#[inline(always)]
pub(crate) fn encode_varint_u64(value: u64, mut write: impl FnMut(&[u8])) {
	if value <= 0x3f {
		write(&[value as u8]);
	} else if value <= 0x3fff {
		write(&((value as u16) | (0b01 << 14)).to_be_bytes());
	} else if value <= 0x3fff_ffff {
		write(&((value as u32) | (0b10 << 30)).to_be_bytes());
	} else if value <= MAX_8BYTE_VARINT {
		write(&(value | (0b11 << 62)).to_be_bytes());
	} else {
		let be = value.to_be_bytes();
		write(&[0xff, be[0], be[1], be[2], be[3], be[4], be[5], be[6], be[7]]);
	}
}

#[inline]
pub fn write_varint_u64(buffer: &mut Vec<u8>, value: u64) {
	encode_varint_u64(value, |slice| buffer.extend_from_slice(slice));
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

#[inline(always)]
pub(crate) fn read_varint_u64_slice(bytes: &mut &[u8]) -> BinResult<u64> {
	let Some((&first, tail)) = bytes.split_first() else {
		return Err(unexpected_eof_at(1, 0));
	};
	if first < 0x40 {
		*bytes = tail;
		return Ok(u64::from(first));
	}
	if first < 0x80 {
		let Some((&second, rest)) = tail.split_first() else {
			return Err(unexpected_eof_at(1, 0));
		};
		let value = (u64::from(first & 0x3f) << 8) | u64::from(second);
		if value < 0x40 {
			return Err(non_canonical_length(value));
		}
		*bytes = rest;
		return Ok(value);
	}
	read_varint_u64_multibyte_slice(bytes, first, tail)
}

#[inline(always)]
pub fn read_varint_u64(reader: &mut BinReader<'_>) -> BinResult<u64> {
	read_varint_u64_slice(reader.rest_mut())
}

#[inline(always)]
pub fn read_len(reader: &mut BinReader<'_>) -> BinResult<usize> {
	let value = read_varint_u64(reader)?;
	usize::try_from(value).map_err(|_| length_overflow(value))
}

#[inline]
pub fn read_varint_u32(reader: &mut BinReader<'_>) -> BinResult<u32> {
	read_varint_u32_slice(reader.rest_mut())
}

#[inline(always)]
pub(crate) fn read_varint_u32_slice(bytes: &mut &[u8]) -> BinResult<u32> {
	let mut cur = *bytes;
	let value = read_varint_u64_slice(&mut cur)?;
	let tag = u32::try_from(value).map_err(|_| length_overflow(value))?;
	*bytes = cur;
	Ok(tag)
}

#[cold]
fn read_varint_u64_multibyte_slice<'a>(
	bytes: &mut &'a [u8],
	first: u8,
	tail: &'a [u8],
) -> BinResult<u64> {
	if first == 0xff {
		let Some((chunk, rest)) = tail.split_first_chunk::<8>() else {
			return Err(unexpected_eof_at(8, tail.len()));
		};
		let value = u64::from_be_bytes(*chunk);
		if value < MIN_9BYTE_VARINT {
			return Err(non_canonical_length(value));
		}
		*bytes = rest;
		return Ok(value);
	}
	let tag = first >> 6;
	let prefix_len = 1usize << tag;
	let needed = prefix_len - 1;
	let Some((head, rest)) = tail.split_at_checked(needed) else {
		return Err(unexpected_eof_at(needed, tail.len()));
	};
	let mut value = u64::from(first & 0x3f);
	for &byte in head {
		value = (value << 8) | u64::from(byte);
	}
	let value = validate_varint_u64(value, tag)?;
	*bytes = rest;
	Ok(value)
}

// Read a single length from a borrowed table. Commit the suffix only on success.
#[inline(always)]
pub(crate) fn read_table_len(bytes: &mut &[u8]) -> BinResult<usize> {
	let mut cur = *bytes;
	let value = read_varint_u64_slice(&mut cur)?;
	let len = usize::try_from(value).map_err(|_| length_overflow(value))?;
	*bytes = cur;
	Ok(len)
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
pub(crate) fn skip_bytes(reader: &mut BinReader<'_>) -> BinResult<()> {
	let len = read_len(reader)?;
	reader.skip(len)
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
			let mut table = buf.as_slice();
			assert_eq!(read_table_len(&mut table), Ok(val));
			assert!(table.is_empty());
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
			read_table_len(&mut non_canon.as_slice()),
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

	#[test]
	fn quic_varint_boundaries_and_rejections() {
		// Exact canonical wire bytes for 4-byte max, 8-byte min, and 9-byte boundary.
		let cases: &[(u64, &[u8])] = &[
			(0x3fff_ffff, &[0xbf, 0xff, 0xff, 0xff]),
			(
				0x4000_0000,
				&[0xc0, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00],
			),
			(
				MAX_8BYTE_VARINT,
				&[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
			),
			(
				MIN_9BYTE_VARINT,
				&[0xff, 0x3f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
			),
			(u64::MAX, &[0xff; 9]),
		];
		for &(val, expected) in cases {
			let mut buf = Vec::new();
			write_varint_u64(&mut buf, val);
			assert_eq!(buf, expected);
			assert_eq!(serialized_varint_u64_len(val), expected.len());
			let mut reader = BinReader::new(&buf);
			assert_eq!(read_varint_u64(&mut reader), Ok(val));
			assert!(reader.is_empty());
		}

		// Non-canonical encodings across 2-, 4-, 8-, and 9-byte forms.
		let non_canonical: &[(&[u8], u64)] = &[
			(&[0x40, 0x3f], 0x3f),
			(&[0x80, 0x00, 0x3f, 0xff], 0x3fff),
			(&[0xc0, 0, 0, 0, 0x3f, 0xff, 0xff, 0xff], 0x3fff_ffff),
			(
				&[0xff, 0x3e, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
				MAX_8BYTE_VARINT,
			),
		];
		for &(raw, val) in non_canonical {
			let mut reader = BinReader::new(raw);
			assert_eq!(
				read_len(&mut reader),
				Err(BinError::NonCanonicalLength(val))
			);
			let mut table = raw;
			assert_eq!(
				read_table_len(&mut table),
				Err(BinError::NonCanonicalLength(val))
			);
			assert_eq!(table.len(), raw.len());
		}

		// Truncated varints report exact remaining/needed counts.
		let truncated: &[(&[u8], usize, usize)] = &[
			(&[], 1, 0),
			(&[0x40], 1, 0),
			(&[0x80, 0x00, 0x40], 3, 2),
			(&[0xc0, 0, 0, 0, 0, 0, 0], 7, 6),
			(&[0xff, 0, 0, 0, 0, 0, 0, 0], 8, 7),
		];
		for &(raw, needed, remaining) in truncated {
			let mut reader = BinReader::new(raw);
			assert_eq!(
				read_len(&mut reader),
				Err(BinError::UnexpectedEof { needed, remaining })
			);
			let mut table = raw;
			assert_eq!(
				read_table_len(&mut table),
				Err(BinError::UnexpectedEof { needed, remaining })
			);
		}

		// read_varint_u32 accepts u32::MAX and rejects u32::MAX + 1 without advancing.
		let mut max_u32_buf = Vec::new();
		write_varint_u64(&mut max_u32_buf, u64::from(u32::MAX));
		let mut r = BinReader::new(&max_u32_buf);
		assert_eq!(read_varint_u32(&mut r), Ok(u32::MAX));
		assert!(r.is_empty());

		let mut over_u32_buf = Vec::new();
		write_varint_u64(&mut over_u32_buf, u64::from(u32::MAX) + 1);
		let mut r = BinReader::new(&over_u32_buf);
		assert_eq!(
			read_varint_u32(&mut r),
			Err(BinError::LengthOverflow(u64::from(u32::MAX) + 1))
		);
		assert_eq!(r.remaining(), over_u32_buf.len());
	}
}
