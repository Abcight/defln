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

pub struct ScanningSequenceAlgorithm;

impl<T> BinarySequenceAlgorithm<T> for ScanningSequenceAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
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
/// width. It validates the complete payload before decoding any element.
pub struct FixedSequenceAlgorithm;

impl<T> BinarySequenceAlgorithm<T> for FixedSequenceAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let width = T::FIXED_WIDTH
			.expect("fixed sequence algorithm used for variable-width type");
		write_len(buffer, values.len());
		let payload_len = values
			.len()
			.checked_mul(width)
			.expect("fixed sequence size overflows usize");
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
		let cap = if mem::size_of::<T::DeserTarget>() <= width.saturating_mul(4) {
			len
		} else {
			bounded_capacity_for::<T::DeserTarget>(len, bytes.len())
		};
		let mut items = Vec::with_capacity(cap);
		for region in bytes.chunks_exact(width) {
			items.push(T::decode_region(region)?);
		}
		Ok(items)
	}
}

/// A bulk-copy sequence algorithm for bytes.
pub struct ByteSequenceAlgorithm;

impl BinarySequenceAlgorithm<u8> for ByteSequenceAlgorithm {
	fn serialize(values: &[u8], buffer: &mut Vec<u8>) {
		buffer.reserve(serialized_len_prefix(values.len()) + values.len());
		write_len(buffer, values.len());
		buffer.extend_from_slice(values);
	}

	fn serialized_len(values: &[u8]) -> usize {
		serialized_len_prefix(values.len()) + values.len()
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<u8>> {
		let len = read_len(reader)?;
		Ok(reader.read_exact(len)?.to_vec())
	}
}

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
		let (lengths, text) = read_string_payload(reader, count)?;
		let mut values = Vec::with_capacity(count);
		let mut start = 0;
		for len in lengths {
			values.push(string_at(text, start, len)?.to_owned());
			start += len;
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
		let (lengths, text) = read_string_payload(reader, N)?;
		let mut items = MaybeUninit::<[String; N]>::uninit();
		let mut guard = ArrayInitGuard {
			ptr: items.as_mut_ptr().cast::<String>(),
			initialized: 0,
		};
		let mut start = 0;
		for (index, len) in lengths.into_iter().enumerate() {
			let value = string_at(text, start, len)?.to_owned();
			unsafe {
				guard.ptr.add(index).write(value);
			}
			guard.initialized += 1;
			start += len;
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

fn read_string_payload<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(Vec<usize>, &'a str)> {
	if count > reader.remaining() {
		return Err(BinError::UnexpectedEof {
			needed: count,
			remaining: reader.remaining(),
		});
	}
	let mut lengths =
		Vec::with_capacity(bounded_capacity_for::<usize>(count, reader.remaining()));
	let mut payload_len = 0usize;
	for _ in 0..count {
		let len = read_len(reader)?;
		payload_len = payload_len
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		lengths.push(len);
	}
	let payload = reader.read_exact(payload_len)?;
	Ok((lengths, validate_utf8(payload)?))
}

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

fn string_at(text: &str, start: usize, len: usize) -> BinResult<&str> {
	let end = start
		.checked_add(len)
		.ok_or(BinError::LengthOverflow(len as u64))?;
	text.get(start..end).ok_or(BinError::InvalidUtf8)
}

pub struct StandardArrayAlgorithm;

impl<T, const N: usize> BinaryArrayAlgorithm<T, N> for StandardArrayAlgorithm
where
	T: BinSerialize,
{
	const FIXED_WIDTH: Option<usize> = match T::FIXED_WIDTH {
		Some(width) => width.checked_mul(N),
		None => None,
	};

	fn serialize(values: &[T; N], buffer: &mut Vec<u8>) {
		for value in values {
			value.serialize(buffer);
		}
	}

	fn serialized_len(values: &[T; N]) -> usize {
		values.iter().map(BinSerialize::serialized_len).sum()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		ensure_len_at(bytes, offset, 0)?;
		let mut cursor = offset;
		for _ in 0..N {
			cursor = advance_by_value::<T>(bytes, cursor)?;
		}
		Ok(cursor - offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		deserialize_array_values::<T, N>(reader)
	}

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

fn encode_packed_bools(values: &[bool], destination: &mut [u8]) {
	for (byte, chunk) in destination.iter_mut().zip(values.chunks(8)) {
		*byte = chunk
			.iter()
			.enumerate()
			.fold(0, |byte, (bit, value)| byte | (u8::from(*value) << bit));
	}
}

fn decode_packed_bools<const N: usize>(bytes: &[u8]) -> [bool; N] {
	std::array::from_fn(|index| bytes[index / 8] & (1 << (index % 8)) != 0)
}

pub struct PackedBoolArrayAlgorithm;
impl<const N: usize> BinaryArrayAlgorithm<bool, N> for PackedBoolArrayAlgorithm {
	const FIXED_WIDTH: Option<usize> = Some(N.div_ceil(8));

	fn serialize(values: &[bool; N], buffer: &mut Vec<u8>) {
		let start = buffer.len();
		let end = start
			.checked_add(N.div_ceil(8))
			.expect("packed boolean array size overflows buffer length");
		buffer.resize(end, 0);
		encode_packed_bools(values, &mut buffer[start..end]);
	}

	fn serialized_len(_: &[bool; N]) -> usize {
		N.div_ceil(8)
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let width = N.div_ceil(8);
		ensure_len_at(bytes, offset, width)?;
		Ok(width)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[bool; N]> {
		let bytes = reader.read_exact(N.div_ceil(8))?;
		Ok(decode_packed_bools(bytes))
	}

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
