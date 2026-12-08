use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ValidatedRegionMode,
	advance_by_value, decode_region_via_deserialize, encode_region_via_serialize,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	MAX_QUIC_LEN, bounded_capacity_for, ensure_collection_len, ensure_len_at,
	read_len, read_len_at_with_prefix_len, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

use std::mem;

#[inline]
fn try_init_array<T, E, const N: usize>(
	mut init: impl FnMut(usize) -> Result<T, E>,
) -> Result<[T; N], E> {
	if N.saturating_mul(mem::size_of::<Option<T>>()) <= 4096 {
		let mut error = None;
		let items: [Option<T>; N] = std::array::from_fn(|index| {
			if error.is_some() {
				return None;
			}
			match init(index) {
				Ok(value) => Some(value),
				Err(err) => {
					error = Some(err);
					None
				}
			}
		});
		if let Some(err) = error {
			return Err(err);
		}
		return Ok(items.map(|item| {
			item.expect("all array elements initialized without error")
		}));
	}
	let mut items = Vec::with_capacity(N);
	for index in 0..N {
		items.push(init(index)?);
	}
	Ok(items
		.try_into()
		.unwrap_or_else(|_| unreachable!("pushed exact array length")))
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
		let prefix = serialized_len_prefix(values.len());
		let payload_estimate = if let Some(width) = T::FIXED_WIDTH {
			values.len().saturating_mul(width)
		} else if values.len() >= 16 {
			// Sample up to 8 elements using an odd stride to avoid aliasing
			// power-of-two periodicities (e.g., sparse fields every 16/32/64 rows).
			let sample_count = 8usize;
			let step = (values.len() / sample_count) | 1;
			let mut sampled_bytes = 0usize;
			let mut count = 0usize;
			let mut index = 0usize;
			while count < sample_count && index < values.len() {
				sampled_bytes =
					sampled_bytes.saturating_add(values[index].serialized_len());
				count += 1;
				index += step;
			}
			let avg = sampled_bytes / count.max(1);
			let with_headroom = avg.saturating_add(avg / 8).max(1);
			values.len().saturating_mul(with_headroom)
		} else {
			values.len().saturating_mul(mem::size_of::<T>().min(8))
		};
		buffer.reserve(prefix.saturating_add(payload_estimate));
		write_len(buffer, values.len());

		for value in values {
			value.serialize(buffer);
		}
	}

	fn serialized_len(values: &[T]) -> usize {
		values
			.iter()
			.fold(serialized_len_prefix(values.len()), |acc, value| {
				acc.checked_add(value.serialized_len())
					.expect("sequence size overflows usize")
			})
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			0,
		)?;
		let mut items = Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(
			len,
			reader.remaining(),
		));
		for _ in 0..len {
			items.push(T::deserialize(reader)?);
		}
		Ok(items)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			0,
		)?;
		let mut items = Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(
			len,
			reader.remaining(),
		));
		for _ in 0..len {
			items.push(T::deserialize_par(reader)?);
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
		let payload_len = values
			.len()
			.checked_mul(width)
			.expect("fixed sequence size overflows usize");
		serialized_len_prefix(values.len())
			.checked_add(payload_len)
			.expect("fixed sequence size overflows usize")
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_fixed_sequence::<T>(reader)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_fixed_sequence_with::<T, _>(reader, |region| {
			let mut elem_reader = BinReader::new(region);
			let value = T::deserialize_par(&mut elem_reader)?;
			if !elem_reader.is_empty() {
				return Err(BinError::InvalidRegionLength {
					expected: elem_reader.position(),
					actual: region.len(),
				});
			}
			Ok(value)
		})
	}
}

#[inline(never)]
fn deserialize_fixed_sequence<T: BinSerialize>(
	reader: &mut BinReader<'_>,
) -> BinResult<Vec<T::DeserTarget>> {
	let width = T::FIXED_WIDTH
		.expect("fixed sequence algorithm used for variable-width type");
	let len = read_len(reader)?;
	let payload_len = len
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(len as u64))?;
	let bytes = reader.read_exact(payload_len)?;
	if width == 0 {
		ensure_collection_len::<T::DeserTarget>(len, 0, Some(0), 0)?;
		let cap = bounded_capacity_for::<T::DeserTarget>(len, bytes.len());
		let mut items = Vec::with_capacity(cap);
		for _ in 0..len {
			items.push(T::decode_region(&[])?);
		}
		return Ok(items);
	}
	match T::VALIDATED_REGION_MODE {
		ValidatedRegionMode::Infallible => {
			return Ok(bytes
				.chunks_exact(width)
				.map(T::decode_validated_region)
				.collect());
		}
		ValidatedRegionMode::ValidateFirst => {
			if width == 1 {
				let mut all_valid = true;
				for region in bytes.chunks_exact(1) {
					all_valid &= T::is_valid_region(region);
				}
				if !all_valid {
					return find_first_invalid_region::<T>(bytes, width);
				}
			} else if let Some(group_width) = width.checked_mul(4) {
				let groups = bytes.chunks_exact(group_width);
				let remainder = groups.remainder();
				for group in groups {
					let ok = T::is_valid_region(&group[..width])
						& T::is_valid_region(&group[width..width * 2])
						& T::is_valid_region(&group[width * 2..width * 3])
						& T::is_valid_region(&group[width * 3..]);
					if !ok {
						return find_first_invalid_region::<T>(bytes, width);
					}
				}
				for region in remainder.chunks_exact(width) {
					if !T::is_valid_region(region) {
						return find_first_invalid_region::<T>(bytes, width);
					}
				}
			} else {
				for region in bytes.chunks_exact(width) {
					T::validate_region(region)?;
				}
			}
			return Ok(bytes
				.chunks_exact(width)
				.map(T::decode_validated_region)
				.collect());
		}
		ValidatedRegionMode::Unsupported => {}
	}
	let cap = bounded_capacity_for::<T::DeserTarget>(len, bytes.len());
	let mut items = Vec::with_capacity(cap);
	for region in bytes.chunks_exact(width) {
		items.push(T::decode_region(region)?);
	}
	Ok(items)
}

#[cold]
#[inline(never)]
fn find_first_invalid_region<T: BinSerialize>(
	bytes: &[u8],
	width: usize,
) -> BinResult<Vec<T::DeserTarget>> {
	for region in bytes.chunks_exact(width) {
		T::validate_region(region)?;
	}
	unreachable!("is_valid_region returned false but validate_region succeeded")
}

#[inline(never)]
fn deserialize_fixed_sequence_with<T, F>(
	reader: &mut BinReader<'_>,
	mut decode: F,
) -> BinResult<Vec<T::DeserTarget>>
where
	T: BinSerialize,
	F: FnMut(&[u8]) -> BinResult<T::DeserTarget>,
{
	let width = T::FIXED_WIDTH
		.expect("fixed sequence algorithm used for variable-width type");
	let len = read_len(reader)?;
	let payload_len = len
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(len as u64))?;
	let bytes = reader.read_exact(payload_len)?;
	if width == 0 {
		ensure_collection_len::<T::DeserTarget>(len, 0, Some(0), 0)?;
		let cap = bounded_capacity_for::<T::DeserTarget>(len, bytes.len());
		let mut items = Vec::with_capacity(cap);
		for _ in 0..len {
			items.push(decode(&[])?);
		}
		return Ok(items);
	}
	let cap = bounded_capacity_for::<T::DeserTarget>(len, bytes.len());
	let mut items = Vec::with_capacity(cap);
	for region in bytes.chunks_exact(width) {
		items.push(decode(region)?);
	}
	Ok(items)
}

/// Sequence algorithm that selects [`FixedSequenceAlgorithm`] at compile time
/// when `T::FIXED_WIDTH.is_some()`, and [`ScanningSequenceAlgorithm`] otherwise.
///
/// Used by `[T; N]` so sequences of fixed-width arrays (such as `Vec<[f32; 3]>`
/// or `Vec<[bool; 16]>`) automatically use the fixed-width fast path while
/// sequences of variable-width arrays (such as `Vec<[String; 2]>`) fall back to
/// scanning.
pub struct AdaptiveSequenceAlgorithm;

impl<T> BinarySequenceAlgorithm<T> for AdaptiveSequenceAlgorithm
where
	T: BinSerialize,
{
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		if T::FIXED_WIDTH.is_some() {
			<FixedSequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialize(
				values, buffer,
			);
		} else {
			<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialize(
				values, buffer,
			);
		}
	}

	#[inline]
	fn serialized_len(values: &[T]) -> usize {
		if T::FIXED_WIDTH.is_some() {
			<FixedSequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialized_len(
				values,
			)
		} else {
			<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialized_len(
				values,
			)
		}
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		if T::FIXED_WIDTH.is_some() {
			<FixedSequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialized_len_at(
				bytes, offset,
			)
		} else {
			<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialized_len_at(
				bytes, offset,
			)
		}
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		if T::FIXED_WIDTH.is_some() {
			<FixedSequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize(
				reader,
			)
		} else {
			<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize(
				reader,
			)
		}
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		if T::FIXED_WIDTH.is_some() {
			<FixedSequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize_par(
				reader,
			)
		} else {
			<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize_par(
				reader,
			)
		}
	}

	#[inline]
	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		if T::FIXED_WIDTH.is_some() {
			<FixedSequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize_element(
				bytes, offset, index,
			)
		} else {
			<ScanningSequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize_element(
				bytes, offset, index,
			)
		}
	}
}

/// A bulk-copy sequence algorithm for fixed-width numeric primitives
/// (`u16`..`u128`, `i8`..`i128`, `f32`, `f64`).
///
/// Uses endian-agnostic `to_le_bytes`/`from_le_bytes` bulk iterators that
/// lower to a single byte copy on little-endian targets. The wire format is
/// identical to [`FixedSequenceAlgorithm`].
pub struct PrimitiveSequenceAlgorithm;

macro_rules! impl_primitive_sequence {
	($($ty:ty),* $(,)?) => {
		$(
			impl BinarySequenceAlgorithm<$ty> for PrimitiveSequenceAlgorithm {
				#[inline]
				fn serialize(values: &[$ty], buffer: &mut Vec<u8>) {
					let byte_len = values
						.len()
						.checked_mul(mem::size_of::<$ty>())
						.expect("primitive sequence size overflows usize");
					let total_len = serialized_len_prefix(values.len())
						.checked_add(byte_len)
						.expect("primitive sequence size overflows usize");
					buffer.reserve(total_len);
					write_len(buffer, values.len());
					buffer.extend(values.iter().flat_map(|value| value.to_le_bytes()));
				}

				#[inline]
				fn serialized_len(values: &[$ty]) -> usize {
					let byte_len = values
						.len()
						.checked_mul(mem::size_of::<$ty>())
						.expect("primitive sequence size overflows usize");
					serialized_len_prefix(values.len())
						.checked_add(byte_len)
						.expect("primitive sequence size overflows usize")
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<$ty>> {
					let len = read_len(reader)?;
					let byte_len = len
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(len as u64))?;
					let bytes = reader.read_exact(byte_len)?;
					let (chunks, _) = bytes.as_chunks::<{ mem::size_of::<$ty>() }>();
					Ok(chunks
						.iter()
						.map(|&chunk| <$ty>::from_le_bytes(chunk))
						.collect())
				}
			}
		)*
	};
}

impl_primitive_sequence!(u16, u32, u64, u128, i8, i16, i32, i64, i128, f32, f64,);

/// A bulk-copy sequence algorithm for `u8` slices and vectors.
///
/// Encodes a canonical QUIC byte length followed by raw bytes.
pub struct ByteSequenceAlgorithm;

impl BinarySequenceAlgorithm<u8> for ByteSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[u8], buffer: &mut Vec<u8>) {
		let total_len = serialized_len_prefix(values.len())
			.checked_add(values.len())
			.expect("byte sequence size overflows usize");
		buffer.reserve(total_len);
		write_len(buffer, values.len());
		buffer.extend_from_slice(values);
	}

	#[inline]
	fn serialized_len(values: &[u8]) -> usize {
		serialized_len_prefix(values.len())
			.checked_add(values.len())
			.expect("byte sequence size overflows usize")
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
		let (payload_len, len_class) = string_payload_metrics(values);
		let total = serialized_len_prefix(values.len())
			.checked_add(payload_len)
			.expect("string collection size overflows usize");
		buffer.reserve(total);
		write_len(buffer, values.len());
		serialize_string_payload(values, buffer, payload_len, len_class);
	}

	fn serialized_len(values: &[String]) -> usize {
		let (payload_len, _) = string_payload_metrics(values);
		serialized_len_prefix(values.len()) + payload_len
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
		let (lengths_bytes, mut rest) = scan_string_payload(reader, count)?;
		let mut values = Vec::with_capacity(count);
		if lengths_bytes.len() == count {
			for &byte in lengths_bytes {
				let len = usize::from(byte);
				let (slice, tail) =
					rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
				values.push(slice.to_owned());
				rest = tail;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for _ in 0..count {
				let len = read_len(&mut len_reader)?;
				let (slice, tail) =
					rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
				values.push(slice.to_owned());
				rest = tail;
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
		decode_owned_utf8(&payload[start..start + len])
	}
}

impl<const N: usize> BinaryArrayAlgorithm<String, N> for StringCollectionAlgorithm {
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(values: &[String; N], buffer: &mut Vec<u8>) {
		let (payload_len, len_class) = string_payload_metrics(values);
		buffer.reserve(payload_len);
		serialize_string_payload(values, buffer, payload_len, len_class);
	}

	fn serialized_len(values: &[String; N]) -> usize {
		string_payload_metrics(values).0
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let layout = string_sequence_layout(bytes, offset, N, None)?;
		layout.serialized_len_from(offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[String; N]> {
		let (lengths_bytes, payload) = scan_string_payload(reader, N)?;
		if lengths_bytes.len() == N {
			let mut cursor = 0usize;
			for &len_byte in lengths_bytes {
				cursor += usize::from(len_byte);
				if !payload.is_char_boundary(cursor) {
					return Err(BinError::InvalidUtf8);
				}
			}
			let mut offset = 0usize;
			Ok(std::array::from_fn(|index| {
				let len = usize::from(lengths_bytes[index]);
				let slice = &payload[offset..offset + len];
				offset += len;
				slice.to_owned()
			}))
		} else {
			let mut check_reader = BinReader::new(lengths_bytes);
			let mut cursor = 0usize;
			for _ in 0..N {
				cursor += read_len(&mut check_reader)?;
				if !payload.is_char_boundary(cursor) {
					return Err(BinError::InvalidUtf8);
				}
			}
			let mut len_reader = BinReader::new(lengths_bytes);
			let mut offset = 0usize;
			Ok(std::array::from_fn(|_| {
				let len = read_len(&mut len_reader)
					.expect("validated string array length prefix");
				let slice = &payload[offset..offset + len];
				offset += len;
				slice.to_owned()
			}))
		}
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

#[derive(Clone, Copy)]
enum StringLenClass {
	All1Byte,
	All2Byte,
	Mixed,
}

fn string_payload_metrics(values: &[String]) -> (usize, StringLenClass) {
	let mut bytes_len = 0usize;
	let mut len_or = 0usize;
	let mut len_min = usize::MAX;
	for value in values {
		let len = value.len();
		len_or |= len;
		len_min = len_min.min(len);
		bytes_len = bytes_len.saturating_add(len);
	}
	assert!(
		bytes_len < usize::MAX,
		"string collection size overflows usize"
	);
	if len_or <= 0x3f {
		let total = values
			.len()
			.checked_add(bytes_len)
			.expect("string collection size overflows usize");
		return (total, StringLenClass::All1Byte);
	}
	if len_min >= 0x40 && len_or <= 0x3fff {
		let prefixes_len = values
			.len()
			.checked_mul(2)
			.expect("string collection size overflows usize");
		let total = prefixes_len
			.checked_add(bytes_len)
			.expect("string collection size overflows usize");
		return (total, StringLenClass::All2Byte);
	}
	assert!(
		(len_or as u64) <= MAX_QUIC_LEN,
		"binary length exceeds QUIC varint maximum {MAX_QUIC_LEN}"
	);
	let prefixes_len: usize = values
		.iter()
		.map(|value| serialized_len_prefix(value.len()))
		.sum();
	let total = prefixes_len
		.checked_add(bytes_len)
		.expect("string collection size overflows usize");
	(total, StringLenClass::Mixed)
}

// Pre-reserved fast-path writer for short strings (<= 63 bytes).
// Each `capacity - len < k` early return lets LLVM prove `Vec::extend_from_slice`
// and `Vec::push` cannot reallocate, lowering fixed-width chunks to inline stores
// instead of `memcpy` + growth checks. Callers pre-reserve the exact payload size
// and assert `buffer.len() - start == payload_len` afterward, so any under-reserve
// fails loudly rather than truncating silently.
#[inline(always)]
fn push_short_bytes_in_capacity(buffer: &mut Vec<u8>, mut bytes: &[u8]) {
	if buffer.capacity() - buffer.len() < bytes.len() {
		return;
	}
	while bytes.len() >= 16 {
		let (chunk, rest) = bytes.split_at(16);
		if buffer.capacity() - buffer.len() < 16 {
			return;
		}
		buffer.extend_from_slice(chunk);
		bytes = rest;
	}
	if bytes.len() >= 8 {
		let (chunk, rest) = bytes.split_at(8);
		if buffer.capacity() - buffer.len() < 8 {
			return;
		}
		buffer.extend_from_slice(chunk);
		bytes = rest;
	}
	if bytes.len() >= 4 {
		let (chunk, rest) = bytes.split_at(4);
		if buffer.capacity() - buffer.len() < 4 {
			return;
		}
		buffer.extend_from_slice(chunk);
		bytes = rest;
	}
	if bytes.len() >= 2 {
		let (chunk, rest) = bytes.split_at(2);
		if buffer.capacity() - buffer.len() < 2 {
			return;
		}
		buffer.extend_from_slice(chunk);
		bytes = rest;
	}
	if let Some(&byte) = bytes.first() {
		if buffer.len() == buffer.capacity() {
			return;
		}
		buffer.push(byte);
	}
}

// Same pre-reserved capacity-elision pattern as `push_short_bytes_in_capacity`,
// verified by the post-loop `assert_eq!` in `serialize_string_payload`.
#[inline(always)]
fn push_len_in_capacity(buffer: &mut Vec<u8>, len: usize) {
	let value = len as u64;
	if value <= 0x3f {
		if buffer.len() == buffer.capacity() {
			return;
		}
		buffer.push(value as u8);
	} else if value <= 0x3fff {
		if buffer.capacity() - buffer.len() < 2 {
			return;
		}
		buffer.extend_from_slice(&((value as u16) | (0b01 << 14)).to_be_bytes());
	} else if value <= 0x3fff_ffff {
		if buffer.capacity() - buffer.len() < 4 {
			return;
		}
		buffer.extend_from_slice(&((value as u32) | (0b10 << 30)).to_be_bytes());
	} else {
		debug_assert!(value <= MAX_QUIC_LEN);
		if buffer.capacity() - buffer.len() < 8 {
			return;
		}
		buffer.extend_from_slice(&(value | (0b11 << 62)).to_be_bytes());
	}
}

fn serialize_string_payload(
	values: &[String],
	buffer: &mut Vec<u8>,
	payload_len: usize,
	len_class: StringLenClass,
) {
	let start = buffer.len();
	assert!(
		buffer.capacity() - start >= payload_len,
		"string payload buffer under-reserved"
	);
	match len_class {
		StringLenClass::All1Byte => {
			buffer.extend(values.iter().map(|value| value.len() as u8));
			for value in values {
				push_short_bytes_in_capacity(buffer, value.as_bytes());
			}
		}
		StringLenClass::All2Byte | StringLenClass::Mixed => {
			if matches!(len_class, StringLenClass::All2Byte) {
				buffer.extend(values.iter().flat_map(|value| {
					((value.len() as u16) | (0b01 << 14)).to_be_bytes()
				}));
			} else {
				for value in values {
					push_len_in_capacity(buffer, value.len());
				}
			}
			for value in values {
				let bytes = value.as_bytes();
				if buffer.capacity() - buffer.len() < bytes.len() {
					break;
				}
				buffer.extend_from_slice(bytes);
			}
		}
	}
	assert_eq!(
		buffer.len() - start,
		payload_len,
		"string payload length mismatch"
	);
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
	let candidate = &reader.bytes()[lengths_start..lengths_start + count];
	if count <= usize::MAX / 64 && candidate.iter().all(|&byte| byte < 0x40) {
		let payload_len: usize =
			candidate.iter().map(|&byte| usize::from(byte)).sum();
		reader.skip(count)?;
		let payload = reader.read_exact(payload_len)?;
		return Ok((candidate, validate_utf8(payload)?));
	}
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

#[cfg(feature = "simd-utf8")]
#[inline(never)]
fn validate_utf8_simd(bytes: &[u8]) -> BinResult<&str> {
	simdutf8::basic::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)
}

#[inline]
pub(crate) fn validate_utf8(bytes: &[u8]) -> BinResult<&str> {
	#[cfg(feature = "simd-utf8")]
	{
		if bytes.len() >= 32 {
			return validate_utf8_simd(bytes);
		}
	}

	std::str::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)
}

#[inline(always)]
fn copy_le16(dst: &mut [u8; 16], src: &[u8]) {
	let len = src.len();
	if len > 8 {
		dst[..8].copy_from_slice(&src[..8]);
		dst[len - 8..len].copy_from_slice(&src[len - 8..]);
	} else if len >= 4 {
		dst[..4].copy_from_slice(&src[..4]);
		dst[len - 4..len].copy_from_slice(&src[len - 4..]);
	} else if len > 0 {
		dst[0] = src[0];
		dst[len >> 1] = src[len >> 1];
		dst[len - 1] = src[len - 1];
	}
}

#[inline]
pub(crate) fn decode_owned_utf8(bytes: &[u8]) -> BinResult<String> {
	let len = bytes.len();
	if len <= 16 {
		if len == 0 {
			return Ok(String::new());
		}
		// Pad short strings with NUL bytes to a fixed 16-byte buffer and
		// validate in place. NUL is valid 1-byte UTF-8 and cannot complete a
		// truncated multi-byte sequence, so UTF-8 validity is preserved and
		// `len` is guaranteed to be a char boundary. Passing a fixed 16-byte
		// heap slice avoids `memcpy` and lets `str::from_utf8` take its
		// aligned 16-byte word-wise fast path with no alignment/tail loop.
		let mut buf = [0u8; 16];
		copy_le16(&mut buf, bytes);
		let mut text =
			String::from_utf8(Vec::from(buf)).map_err(|_| BinError::InvalidUtf8)?;
		text.truncate(len);
		return Ok(text);
	}
	Ok(validate_utf8(bytes)?.to_owned())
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
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		match <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			Some(_) => T::VALIDATED_REGION_MODE,
			None => ValidatedRegionMode::Unsupported,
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
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH
			&& !matches!(
				<Self as BinaryArrayAlgorithm<T, N>>::VALIDATED_REGION_MODE,
				ValidatedRegionMode::Unsupported
			) {
			let bytes = reader.read_exact(width)?;
			<Self as BinaryArrayAlgorithm<T, N>>::validate_region(bytes)?;
			return Ok(
				<Self as BinaryArrayAlgorithm<T, N>>::decode_validated_region(bytes),
			);
		}
		deserialize_array_values::<T, N, _>(reader, T::deserialize)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		deserialize_array_values::<T, N, _>(reader, T::deserialize_par)
	}

	#[inline]
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()> {
		if let Some(element_width) = T::FIXED_WIDTH {
			let expected = element_width
				.checked_mul(N)
				.expect("fixed array size overflow");
			if destination.len() != expected {
				return Err(BinError::InvalidRegionLength {
					expected,
					actual: destination.len(),
				});
			}
			if element_width == 0 {
				for value in values {
					value.encode_region(&mut [])?;
				}
			} else {
				for (value, region) in values
					.iter()
					.zip(destination.chunks_exact_mut(element_width))
				{
					value.encode_region(region)?;
				}
			}
			return Ok(());
		}
		encode_region_via_serialize(values, destination)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]> {
		if <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH.is_some() {
			deserialize_array_region::<T, N>(bytes)
		} else {
			decode_region_via_deserialize::<[T; N]>(bytes)
		}
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		if let Some(expected) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			if bytes.len() != expected {
				return Err(BinError::InvalidRegionLength {
					expected,
					actual: bytes.len(),
				});
			}
			if matches!(T::VALIDATED_REGION_MODE, ValidatedRegionMode::Infallible) {
				return Ok(());
			}
			let element_width =
				T::FIXED_WIDTH.expect("variable array layout used for fixed region");
			if element_width == 0 {
				for _ in 0..N {
					T::validate_region(&[])?;
				}
			} else {
				for region in bytes.chunks_exact(element_width) {
					T::validate_region(region)?;
				}
			}
			return Ok(());
		}
		<Self as BinaryArrayAlgorithm<T, N>>::decode_region(bytes).map(|_| ())
	}

	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		if let Some(expected) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			if bytes.len() != expected {
				return false;
			}
			if matches!(T::VALIDATED_REGION_MODE, ValidatedRegionMode::Infallible) {
				return true;
			}
			let element_width =
				T::FIXED_WIDTH.expect("variable array layout used for fixed region");
			if element_width == 0 {
				let mut ok = true;
				for _ in 0..N {
					ok &= T::is_valid_region(&[]);
				}
				return ok;
			}
			let mut ok = true;
			for region in bytes.chunks_exact(element_width) {
				ok &= T::is_valid_region(region);
			}
			return ok;
		}
		<Self as BinaryArrayAlgorithm<T, N>>::validate_region(bytes).is_ok()
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> [T::DeserTarget; N] {
		let element_width =
			T::FIXED_WIDTH.expect("variable array layout used for fixed region");
		let expected = element_width
			.checked_mul(N)
			.expect("fixed array size overflow");
		assert_eq!(bytes.len(), expected, "validated fixed array region length");
		if element_width == 0 {
			std::array::from_fn(|_| T::decode_validated_region(&[]))
		} else {
			let mut chunks = bytes.chunks_exact(element_width);
			std::array::from_fn(|_| {
				let region =
					chunks.next().expect("validated fixed array region length");
				T::decode_validated_region(region)
			})
		}
	}
}

const UNPACK_BOOL_TABLE: [[bool; 8]; 256] = {
	let mut table = [[false; 8]; 256];
	let mut byte = 0usize;
	while byte < 256 {
		let mut bit = 0usize;
		while bit < 8 {
			table[byte][bit] = (byte & (1 << bit)) != 0;
			bit += 1;
		}
		byte += 1;
	}
	table
};

// Pack 8 boolean bytes (`0` or `1`) into a single LSB-first bitmask byte using
// a SWAR multiply: byte `k` (at bit `8*k`) multiplied by `1 << (56 - 7*k)` lands
// at bit `56 + k`, so the top byte of the product holds all 8 bits.
#[inline]
fn pack_8_bools(chunk: &[bool; 8]) -> u8 {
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
	let (chunks, rem) = values.as_chunks::<8>();
	let mut dst = destination.iter_mut();
	for (chunk, byte) in chunks.iter().zip(dst.by_ref()) {
		*byte = pack_8_bools(chunk);
	}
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
	let (chunks, rem) = out.as_chunks_mut::<8>();
	for (chunk, &byte) in chunks.iter_mut().zip(bytes) {
		*chunk = UNPACK_BOOL_TABLE[usize::from(byte)];
	}
	if !rem.is_empty() {
		rem.copy_from_slice(
			&UNPACK_BOOL_TABLE[usize::from(bytes[N / 8])][..rem.len()],
		);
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
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

	#[inline]
	fn serialize(values: &[bool; N], buffer: &mut Vec<u8>) {
		buffer.reserve(N.div_ceil(8));
		let (chunks, rem) = values.as_chunks::<8>();
		for chunk in chunks {
			buffer.push(pack_8_bools(chunk));
		}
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

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		let expected = N.div_ceil(8);
		if bytes.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: bytes.len(),
			});
		}
		Ok(())
	}

	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		bytes.len() == N.div_ceil(8)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> [bool; N] {
		assert_eq!(
			bytes.len(),
			N.div_ceil(8),
			"validated packed bool region length"
		);
		decode_packed_bools(bytes)
	}
}

#[inline]
fn deserialize_array_values<T, const N: usize, F>(
	reader: &mut BinReader<'_>,
	mut decode: F,
) -> BinResult<[T::DeserTarget; N]>
where
	T: BinSerialize,
	F: FnMut(&mut BinReader<'_>) -> BinResult<T::DeserTarget>,
{
	try_init_array(|_| decode(reader))
}

fn deserialize_array_region<T, const N: usize>(
	bytes: &[u8],
) -> BinResult<[T::DeserTarget; N]>
where
	T: BinSerialize,
{
	if !matches!(
		<StandardArrayAlgorithm as BinaryArrayAlgorithm<T, N>>::VALIDATED_REGION_MODE,
		ValidatedRegionMode::Unsupported
	) {
		<StandardArrayAlgorithm as BinaryArrayAlgorithm<T, N>>::validate_region(
			bytes,
		)?;
		return Ok(
			<StandardArrayAlgorithm as BinaryArrayAlgorithm<T, N>>::decode_validated_region(bytes),
		);
	}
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
	if element_width == 0 {
		try_init_array(|_| T::decode_region(&[]))
	} else {
		let mut chunks = bytes.chunks_exact(element_width);
		try_init_array(|_| {
			let region = chunks.next().expect("validated fixed array region length");
			T::decode_region(region)
		})
	}
}
