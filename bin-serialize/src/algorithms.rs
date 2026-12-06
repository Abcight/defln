use crate::format::*;
use crate::*;

use std::mem::{self, MaybeUninit};

struct ArrayInitGuard<T> {
	ptr: *mut T,
	initialized: usize,
}

impl<T> Drop for ArrayInitGuard<T> {
	fn drop(&mut self) {
		unsafe {
			std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(
				self.ptr,
				self.initialized,
			));
		}
	}
}

pub fn encode_region_via_serialize<T: BinSerialize + ?Sized>(
	value: &T,
	destination: &mut [u8],
) -> BinResult<()> {
	let mut bytes = Vec::with_capacity(destination.len());
	value.serialize(&mut bytes);
	if bytes.len() != destination.len() {
		return Err(BinError::InvalidRegionLength {
			expected: bytes.len(),
			actual: destination.len(),
		});
	}
	destination.copy_from_slice(&bytes);
	Ok(())
}

pub fn decode_region_via_deserialize<T: BinSerialize + ?Sized>(
	bytes: &[u8],
) -> BinResult<T::DeserTarget> {
	let mut reader = BinReader::new(bytes);
	let value = T::deserialize(&mut reader)?;
	if !reader.is_empty() {
		return Err(BinError::InvalidRegionLength {
			expected: reader.position(),
			actual: bytes.len(),
		});
	}
	Ok(value)
}

/// The general sequence algorithm for variable-width elements.
///
/// Encodes a canonical QUIC length prefix followed by each element back-to-back.
pub struct ScanningSequenceAlgorithm;

impl<T> BinarySequenceAlgorithm<T> for ScanningSequenceAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let estimate = serialized_len_prefix(values.len()).saturating_add(
			values.len().saturating_mul(mem::size_of::<T>().min(8)),
		);
		buffer.reserve(estimate);
		write_len(buffer, values.len());

		for value in values {
			value.serialize(buffer);
		}
	}

	fn serialized_len(values: &[T]) -> usize {
		serialized_len_prefix(values.len())
			+ values
				.iter()
				.map(BinSerialize::serialized_len)
				.sum::<usize>()
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let len = read_len(reader)?;
		let mut items = Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(
			len,
			reader.remaining(),
		));
		for _ in 0..len {
			items.push(T::deserialize(reader)?);
		}
		Ok(items)
	}
}

/// The sequence algorithm for values whose serialization has a known fixed
/// width.
///
/// Encodes a canonical QUIC element count followed by tightly packed fixed-width
/// regions, and validates the complete payload length before decoding any
/// element.
pub struct FixedSequenceAlgorithm;

impl<T> BinarySequenceAlgorithm<T> for FixedSequenceAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let width = T::FIXED_WIDTH
			.expect("fixed sequence algorithm used for variable-width type");
		let payload_len = values
			.len()
			.checked_mul(width)
			.expect("fixed sequence size overflows usize");
		let total_len = serialized_len_prefix(values.len())
			.checked_add(payload_len)
			.expect("fixed sequence size overflows usize");
		buffer.reserve(total_len);
		write_len(buffer, values.len());
		let start = buffer.len();
		let end = start
			.checked_add(payload_len)
			.expect("fixed sequence size overflows buffer length");
		buffer.resize(end, 0);
		if width == 0 {
			for value in values {
				value
					.encode_region(&mut [])
					.expect("fixed encoder produced the wrong size");
			}
		} else {
			for (value, region) in values
				.iter()
				.zip(buffer[start..end].chunks_exact_mut(width))
			{
				value
					.encode_region(region)
					.expect("fixed encoder produced the wrong size");
			}
		}
	}

	#[inline]
	fn serialized_len(values: &[T]) -> usize {
		let width = T::FIXED_WIDTH
			.expect("fixed sequence algorithm used for variable-width type");
		serialized_len_prefix(values.len())
			+ values
				.len()
				.checked_mul(width)
				.expect("fixed sequence size overflows usize")
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let width = T::FIXED_WIDTH
			.expect("fixed sequence algorithm used for variable-width type");
		let len = read_len(reader)?;
		let payload_len = len
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		let bytes = reader.read_exact(payload_len)?;
		if width == 0 {
			let mut items = Vec::with_capacity(len);
			for _ in 0..len {
				items.push(T::decode_region(&[])?);
			}
			return Ok(items);
		}
		if mem::size_of::<T::DeserTarget>() <= width.saturating_mul(4) {
			let mut items = Vec::<T::DeserTarget>::with_capacity(len);
			let mut guard = ArrayInitGuard {
				ptr: items.as_mut_ptr(),
				initialized: 0,
			};
			for region in bytes.chunks_exact(width) {
				let value = T::decode_region(region)?;
				unsafe {
					guard.ptr.add(guard.initialized).write(value);
				}
				guard.initialized += 1;
			}
			let initialized = guard.initialized;
			mem::forget(guard);
			unsafe {
				items.set_len(initialized);
			}
			return Ok(items);
		}
		let cap = bounded_capacity_for::<T::DeserTarget>(len, bytes.len());
		let mut items = Vec::with_capacity(cap);
		for region in bytes.chunks_exact(width) {
			items.push(T::decode_region(region)?);
		}
		Ok(items)
	}
}

/// A bulk-copy sequence algorithm for `u8` slices and vectors.
///
/// Encodes a canonical QUIC byte length followed by raw bytes.
pub struct ByteSequenceAlgorithm;

impl BinarySequenceAlgorithm<u8> for ByteSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[u8], buffer: &mut Vec<u8>) {
		buffer.reserve(serialized_len_prefix(values.len()) + values.len());
		write_len(buffer, values.len());
		buffer.extend_from_slice(values);
	}

	#[inline]
	fn serialized_len(values: &[u8]) -> usize {
		serialized_len_prefix(values.len()) + values.len()
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<u8>> {
		let len = read_len(reader)?;
		Ok(reader.read_exact(len)?.to_vec())
	}
}

/// A columnar sequence and array algorithm for `String` collections.
///
/// Stores all per-string canonical QUIC byte lengths upfront followed by a
/// single concatenated UTF-8 payload, allowing a single UTF-8 validation pass
/// over the entire payload and O(N) length scanning without touching string
/// bytes.
///
/// - `Vec<String>` / `[String]`: `[count] [len_0 .. len_{count-1}] [utf8_bytes]`
/// - `[String; N]`: `[len_0 .. len_{N-1}] [utf8_bytes]`
pub struct StringCollectionAlgorithm;

impl BinarySequenceAlgorithm<String> for StringCollectionAlgorithm {
	fn serialize(values: &[String], buffer: &mut Vec<u8>) {
		buffer.reserve(
			serialized_len_prefix(values.len()) + string_payload_len(values),
		);
		write_len(buffer, values.len());
		serialize_string_payload(values, buffer);
	}

	fn serialized_len(values: &[String]) -> usize {
		serialized_len_prefix(values.len()) + string_payload_len(values)
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let lengths_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let layout = string_sequence_layout(bytes, lengths_offset, count, None)?;
		layout.serialized_len_from(offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<String>> {
		let count = read_len(reader)?;
		let (lengths_bytes, text) = scan_string_payload(reader, count)?;
		let mut values = Vec::with_capacity(count);
		let mut start = 0;
		if lengths_bytes.len() == count {
			for &byte in lengths_bytes {
				let len = usize::from(byte);
				let end = start + len;
				let slice = text.get(start..end).ok_or(BinError::InvalidUtf8)?;
				values.push(slice.to_owned());
				start = end;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for _ in 0..count {
				let len = read_len(&mut len_reader)?;
				let end = start + len;
				let slice = text.get(start..end).ok_or(BinError::InvalidUtf8)?;
				values.push(slice.to_owned());
				start = end;
			}
		}
		Ok(values)
	}

	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<String> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let lengths_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let layout =
			string_sequence_layout(bytes, lengths_offset, count, Some(index))?;
		let payload =
			&bytes[layout.payload_offset..layout.payload_offset + layout.payload_len];
		let (start, len) = layout.element.expect("requested string element");
		Ok(validate_utf8(&payload[start..start + len])?.to_owned())
	}
}

impl<const N: usize> BinaryArrayAlgorithm<String, N> for StringCollectionAlgorithm {
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(values: &[String; N], buffer: &mut Vec<u8>) {
		buffer.reserve(string_payload_len(values));
		serialize_string_payload(values, buffer);
	}

	fn serialized_len(values: &[String; N]) -> usize {
		string_payload_len(values)
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let layout = string_sequence_layout(bytes, offset, N, None)?;
		layout.serialized_len_from(offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[String; N]> {
		let (lengths_bytes, text) = scan_string_payload(reader, N)?;
		let mut items = MaybeUninit::<[String; N]>::uninit();
		let mut guard = ArrayInitGuard {
			ptr: items.as_mut_ptr().cast::<String>(),
			initialized: 0,
		};
		let mut start = 0;
		if lengths_bytes.len() == N {
			for (index, &byte) in lengths_bytes.iter().enumerate() {
				let len = usize::from(byte);
				let end = start + len;
				let value =
					text.get(start..end).ok_or(BinError::InvalidUtf8)?.to_owned();
				unsafe {
					guard.ptr.add(index).write(value);
				}
				guard.initialized += 1;
				start = end;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for index in 0..N {
				let len = read_len(&mut len_reader)?;
				let end = start + len;
				let value =
					text.get(start..end).ok_or(BinError::InvalidUtf8)?.to_owned();
				unsafe {
					guard.ptr.add(index).write(value);
				}
				guard.initialized += 1;
				start = end;
			}
		}
		mem::forget(guard);
		Ok(unsafe { items.assume_init() })
	}

	fn encode_region(values: &[String; N], destination: &mut [u8]) -> BinResult<()> {
		encode_region_via_serialize(values, destination)
	}

	fn decode_region(bytes: &[u8]) -> BinResult<[String; N]> {
		decode_region_via_deserialize::<[String; N]>(bytes)
	}
}

struct StringSequenceLayout {
	payload_offset: usize,
	payload_len: usize,
	element: Option<(usize, usize)>,
}

impl StringSequenceLayout {
	fn serialized_len_from(&self, offset: usize) -> BinResult<usize> {
		self.payload_offset
			.checked_add(self.payload_len)
			.and_then(|end| end.checked_sub(offset))
			.ok_or(BinError::LengthOverflow(self.payload_len as u64))
	}
}

fn serialize_string_payload(values: &[String], buffer: &mut Vec<u8>) {
	for value in values {
		write_len(buffer, value.len());
	}
	for value in values {
		buffer.extend_from_slice(value.as_bytes());
	}
}

fn string_payload_len(values: &[String]) -> usize {
	values
		.iter()
		.map(|value| serialized_len_prefix(value.len()) + value.len())
		.sum()
}

fn string_sequence_layout(
	bytes: &[u8],
	lengths_offset: usize,
	count: usize,
	index: Option<usize>,
) -> BinResult<StringSequenceLayout> {
	ensure_len_at(bytes, lengths_offset, count)?;
	let mut cursor = lengths_offset;
	let mut payload_len = 0usize;
	let mut element = None;
	for current in 0..count {
		let (len, prefix_len) = read_len_at_with_prefix_len(bytes, cursor)?;
		if index == Some(current) {
			element = Some((payload_len, len));
		}
		payload_len = payload_len
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		cursor = cursor
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	}
	ensure_len_at(bytes, cursor, payload_len)?;
	Ok(StringSequenceLayout {
		payload_offset: cursor,
		payload_len,
		element,
	})
}

fn scan_string_payload<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], &'a str)> {
	if count > reader.remaining() {
		return Err(BinError::UnexpectedEof {
			needed: count,
			remaining: reader.remaining(),
		});
	}
	let lengths_start = reader.position();
	let mut payload_len = 0usize;
	for _ in 0..count {
		let len = read_len(reader)?;
		payload_len = payload_len
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	let lengths_end = reader.position();
	let payload = reader.read_exact(payload_len)?;
	Ok((
		&reader.bytes()[lengths_start..lengths_end],
		validate_utf8(payload)?,
	))
}

#[inline]
fn validate_utf8(bytes: &[u8]) -> BinResult<&str> {
	#[cfg(feature = "simd-utf8")]
	{
		simdutf8::basic::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)
	}

	#[cfg(not(feature = "simd-utf8"))]
	{
		std::str::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)
	}
}

/// The default fixed-length array algorithm.
///
/// Encodes `N` elements back-to-back with no length prefix. When `T` has a
/// fixed width and `width * N` does not overflow `usize`, `[T; N]` also has
/// `FIXED_WIDTH = Some(width * N)`.
pub struct StandardArrayAlgorithm;

impl<T, const N: usize> BinaryArrayAlgorithm<T, N> for StandardArrayAlgorithm
where
	T: BinSerialize,
{
	const FIXED_WIDTH: Option<usize> = match T::FIXED_WIDTH {
		Some(width) => width.checked_mul(N),
		None => None,
	};

	#[inline]
	fn serialize(values: &[T; N], buffer: &mut Vec<u8>) {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			buffer.reserve(width);
		}
		for value in values {
			value.serialize(buffer);
		}
	}

	#[inline]
	fn serialized_len(values: &[T; N]) -> usize {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			return width;
		}
		values.iter().map(BinSerialize::serialized_len).sum()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			ensure_len_at(bytes, offset, width)?;
			return Ok(width);
		}
		ensure_len_at(bytes, offset, 0)?;
		let mut cursor = offset;
		for _ in 0..N {
			cursor = advance_by_value::<T>(bytes, cursor)?;
		}
		Ok(cursor - offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		deserialize_array_values::<T, N>(reader)
	}

	#[inline]
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()> {
		let expected = Self::serialized_len(values);
		if destination.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: destination.len(),
			});
		}
		let mut cursor = 0;
		for value in values {
			let len = value.serialized_len();
			let end = cursor + len;
			value.encode_region(&mut destination[cursor..end])?;
			cursor = end;
		}
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]> {
		if <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH.is_some() {
			deserialize_array_region::<T, N>(bytes)
		} else {
			let expected =
				<Self as BinaryArrayAlgorithm<T, N>>::serialized_len_at(bytes, 0)?;
			if bytes.len() != expected {
				return Err(BinError::InvalidRegionLength {
					expected,
					actual: bytes.len(),
				});
			}
			let mut reader = BinReader::new(bytes);
			deserialize_array_values::<T, N>(&mut reader)
		}
	}
}

#[inline]
fn pack_8_bools(chunk: &[bool]) -> u8 {
	let word = u64::from_le_bytes([
		u8::from(chunk[0]),
		u8::from(chunk[1]),
		u8::from(chunk[2]),
		u8::from(chunk[3]),
		u8::from(chunk[4]),
		u8::from(chunk[5]),
		u8::from(chunk[6]),
		u8::from(chunk[7]),
	]);
	(word.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8
}

#[inline]
fn encode_packed_bools(values: &[bool], destination: &mut [u8]) {
	let mut chunks = values.chunks_exact(8);
	let mut dst = destination.iter_mut();
	for (chunk, byte) in chunks.by_ref().zip(dst.by_ref()) {
		*byte = pack_8_bools(chunk);
	}
	let rem = chunks.remainder();
	if !rem.is_empty()
		&& let Some(byte) = dst.next()
	{
		*byte = rem
			.iter()
			.enumerate()
			.fold(0, |acc, (bit, &value)| acc | (u8::from(value) << bit));
	}
}

#[inline]
fn decode_packed_bools<const N: usize>(bytes: &[u8]) -> [bool; N] {
	let mut out = [false; N];
	let mut chunks = out.chunks_exact_mut(8);
	for (chunk, &byte) in chunks.by_ref().zip(bytes) {
		let spread = u64::from(byte).wrapping_mul(0x0101_0101_0101_0101);
		let masked = spread & 0x8040_2010_0804_0201;
		let unpacked = ((masked.wrapping_add(0x7f7f_7f7f_7f7f_7f7f) >> 7)
			& 0x0101_0101_0101_0101)
			.to_le_bytes();
		chunk[0] = unpacked[0] != 0;
		chunk[1] = unpacked[1] != 0;
		chunk[2] = unpacked[2] != 0;
		chunk[3] = unpacked[3] != 0;
		chunk[4] = unpacked[4] != 0;
		chunk[5] = unpacked[5] != 0;
		chunk[6] = unpacked[6] != 0;
		chunk[7] = unpacked[7] != 0;
	}
	let rem = chunks.into_remainder();
	if !rem.is_empty() {
		let byte = bytes[N / 8];
		for (bit, slot) in rem.iter_mut().enumerate() {
			*slot = (byte & (1u8 << bit)) != 0;
		}
	}
	out
}

/// Bit-packed array algorithm for `[bool; N]`.
///
/// Packs `N` booleans LSB-first into `N.div_ceil(8)` bytes (`FIXED_WIDTH =
/// Some(N.div_ceil(8))`). Unused high bits in the final byte are zeroed on
/// serialization and ignored on deserialization.
pub struct PackedBoolArrayAlgorithm;

impl<const N: usize> BinaryArrayAlgorithm<bool, N> for PackedBoolArrayAlgorithm {
	const FIXED_WIDTH: Option<usize> = Some(N.div_ceil(8));

	#[inline]
	fn serialize(values: &[bool; N], buffer: &mut Vec<u8>) {
		buffer.reserve(N.div_ceil(8));
		let mut chunks = values.chunks_exact(8);
		for chunk in chunks.by_ref() {
			buffer.push(pack_8_bools(chunk));
		}
		let rem = chunks.remainder();
		if !rem.is_empty() {
			buffer.push(
				rem.iter()
					.enumerate()
					.fold(0, |acc, (bit, &value)| acc | (u8::from(value) << bit)),
			);
		}
	}

	#[inline]
	fn serialized_len(_: &[bool; N]) -> usize {
		N.div_ceil(8)
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let width = N.div_ceil(8);
		ensure_len_at(bytes, offset, width)?;
		Ok(width)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[bool; N]> {
		let bytes = reader.read_exact(N.div_ceil(8))?;
		Ok(decode_packed_bools(bytes))
	}

	#[inline]
	fn encode_region(values: &[bool; N], destination: &mut [u8]) -> BinResult<()> {
		let expected = N.div_ceil(8);
		if destination.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: destination.len(),
			});
		}
		encode_packed_bools(values, destination);
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[bool; N]> {
		let expected = N.div_ceil(8);
		if bytes.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: bytes.len(),
			});
		}
		Ok(decode_packed_bools(bytes))
	}
}

fn deserialize_array_values<T, const N: usize>(
	reader: &mut BinReader<'_>,
) -> BinResult<[T::DeserTarget; N]>
where
	T: BinSerialize,
{
	let mut items = MaybeUninit::<[T::DeserTarget; N]>::uninit();
	let mut guard = ArrayInitGuard {
		ptr: items.as_mut_ptr().cast::<T::DeserTarget>(),
		initialized: 0,
	};
	for index in 0..N {
		let value = T::deserialize(reader)?;
		unsafe {
			guard.ptr.add(index).write(value);
		}
		guard.initialized += 1;
	}
	mem::forget(guard);
	Ok(unsafe { items.assume_init() })
}

fn deserialize_array_region<T, const N: usize>(
	bytes: &[u8],
) -> BinResult<[T::DeserTarget; N]>
where
	T: BinSerialize,
{
	let element_width =
		T::FIXED_WIDTH.expect("variable array layout used for fixed region");
	let expected = element_width
		.checked_mul(N)
		.expect("fixed array size overflow");
	if bytes.len() != expected {
		return Err(BinError::InvalidRegionLength {
			expected,
			actual: bytes.len(),
		});
	}
	let mut items = MaybeUninit::<[T::DeserTarget; N]>::uninit();
	let mut guard = ArrayInitGuard {
		ptr: items.as_mut_ptr().cast::<T::DeserTarget>(),
		initialized: 0,
	};
	for index in 0..N {
		let region = if element_width == 0 {
			&[]
		} else {
			&bytes[index * element_width..(index + 1) * element_width]
		};
		let value = T::decode_region(region)?;
		unsafe {
			guard.ptr.add(index).write(value);
		}
		guard.initialized += 1;
	}
	mem::forget(guard);
	Ok(unsafe { items.assume_init() })
}
