use std::num::NonZeroUsize;

use crate::error::{BinError, BinResult};
use crate::reader::{BinReader, unexpected_eof};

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
		return Err(unexpected_eof(1, 0));
	};
	if first < 0x40 {
		*bytes = tail;
		return Ok(u64::from(first));
	}
	if first < 0x80 {
		let Some((&second, rest)) = tail.split_first() else {
			return Err(unexpected_eof(1, 0));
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
pub fn read_len(reader: &mut BinReader<'_>) -> BinResult<usize> {
	let value = read_varint_u64_slice(reader.rest_mut())?;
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
			return Err(unexpected_eof(8, tail.len()));
		};
		let value = u64::from_be_bytes(*chunk);
		if value < MIN_9BYTE_VARINT {
			return Err(non_canonical_length(value));
		}
		*bytes = rest;
		return Ok(value);
	}
	let tag = first >> 6;
	let needed = (1usize << tag) - 1;
	let Some((head, rest)) = tail.split_at_checked(needed) else {
		return Err(unexpected_eof(needed, tail.len()));
	};
	let mut value = u64::from(first & 0x3f);
	for &byte in head {
		value = (value << 8) | u64::from(byte);
	}
	let minimum = if tag == 2 { 0x4000 } else { 0x4000_0000 };
	if value < minimum {
		return Err(non_canonical_length(value));
	}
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
pub(crate) fn skip_bytes(reader: &mut BinReader<'_>) -> BinResult<()> {
	let len = read_len(reader)?;
	reader.skip(len)
}

#[inline]
pub fn ensure_len_at(bytes: &[u8], offset: usize, len: usize) -> BinResult<()> {
	let remaining = bytes.len().saturating_sub(offset);
	if offset > bytes.len() || remaining < len {
		return Err(unexpected_eof(len, remaining));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn quic_varint_encoding_and_rejection() {
		let cases: &[(u64, &[u8])] = &[
			(0, &[0x00]),
			(63, &[0x3f]),
			(64, &[0x40, 0x40]),
			(16_383, &[0x7f, 0xff]),
			(16_384, &[0x80, 0x00, 0x40, 0x00]),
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

			let mut slice = buf.as_slice();
			assert_eq!(read_varint_u64_slice(&mut slice), Ok(val));
			assert!(slice.is_empty());

			if let Ok(len) = usize::try_from(val) {
				let mut len_buf = Vec::new();
				write_len(&mut len_buf, len);
				assert_eq!(len_buf, expected);
				assert_eq!(serialized_len_prefix(len), expected.len());
				let mut reader = BinReader::new(&len_buf);
				assert_eq!(read_len(&mut reader), Ok(len));
				assert!(reader.is_empty());
				let mut table = len_buf.as_slice();
				assert_eq!(read_table_len(&mut table), Ok(len));
				assert!(table.is_empty());
			}
		}

		// Non-canonical encodings across 2-, 4-, 8-, and 9-byte forms.
		let non_canonical: &[(&[u8], u64)] = &[
			(&[0x40, 0x01], 1),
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
		let mut buf = Vec::new();
		write_varint_u64(&mut buf, u64::from(u32::MAX));
		let mut r = BinReader::new(&buf);
		assert_eq!(read_varint_u32(&mut r), Ok(u32::MAX));
		assert!(r.is_empty());

		buf.clear();
		write_varint_u64(&mut buf, u64::from(u32::MAX) + 1);
		let mut r = BinReader::new(&buf);
		assert_eq!(
			read_varint_u32(&mut r),
			Err(BinError::LengthOverflow(u64::from(u32::MAX) + 1))
		);
		assert_eq!(r.remaining(), buf.len());
	}
}
