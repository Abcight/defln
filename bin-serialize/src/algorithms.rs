use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnarSequence,
	DirectColumnMeasure, DirectColumnWriter, SequenceColumnExt, UninitSliceWriter,
	UnitEnumColumn, advance_by_value, decode_region_via_deserialize,
	encode_region_via_serialize,
	sealed::{self, SequenceInternalExt},
};
use crate::error::{BinError, BinResult};
use crate::format::{
	MAX_QUIC_LEN, bounded_capacity_for, ensure_collection_len, ensure_len_at,
	read_len, read_len_at_with_prefix_len, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

use std::mem::{self, MaybeUninit};

#[inline(always)]
const fn require_fixed_width<T: BinSerialize>() -> usize {
	const {
		match T::FIXED_WIDTH {
			Some(width) => width,
			None => panic!("fixed algorithm used for variable-width type"),
		}
	}
}

struct ArrayInitGuard<T, const N: usize> {
	data: [MaybeUninit<T>; N],
	initialized: usize,
}

impl<T, const N: usize> Drop for ArrayInitGuard<T, N> {
	fn drop(&mut self) {
		for item in &mut self.data[..self.initialized] {
			// SAFETY: Elements `0..self.initialized` were initialized via `write`.
			unsafe { item.assume_init_drop() };
		}
	}
}

#[inline]
fn try_init_array<T, E, const N: usize>(
	mut init: impl FnMut(usize) -> Result<T, E>,
) -> Result<[T; N], E> {
	let mut guard = ArrayInitGuard {
		data: [const { MaybeUninit::uninit() }; N],
		initialized: 0,
	};
	for index in 0..N {
		guard.data[index].write(init(index)?);
		guard.initialized = index + 1;
	}
	let manually = mem::ManuallyDrop::new(guard);
	// SAFETY: All `N` elements have been initialized above and `ManuallyDrop`
	// suppresses `ArrayInitGuard::drop`.
	Ok(unsafe { std::ptr::read(manually.data.as_ptr().cast::<[T; N]>()) })
}

/// The general sequence algorithm for variable-width elements.
///
/// Encodes a canonical QUIC length prefix followed by each element back-to-back.
pub struct ScanningSequenceAlgorithm;

impl sealed::Sealed for ScanningSequenceAlgorithm {}

impl<T> SequenceColumnExt<T> for ScanningSequenceAlgorithm
where
	T: BinSerialize,
{
	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		crate::api::deserialize_column_scanning_par::<T>(reader, count)
	}
}

impl<T> SequenceInternalExt<T> for ScanningSequenceAlgorithm
where
	T: BinSerialize,
{
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
}

impl<T> BinarySequenceAlgorithm<T> for ScanningSequenceAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[T], buffer: &mut Vec<u8>) -> BinResult<()> {
		let prefix = serialized_len_prefix(values.len())?;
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
					sampled_bytes.saturating_add(values[index].serialized_len()?);
				count += 1;
				index += step;
			}
			let avg = sampled_bytes / count.max(1);
			let with_headroom = avg.saturating_add(avg / 8).max(1);
			values.len().saturating_mul(with_headroom)
		} else {
			values.len().saturating_mul(
				const {
					let size = mem::size_of::<T>();
					if size < 8 { size } else { 8 }
				},
			)
		};
		buffer.reserve(prefix.saturating_add(payload_estimate));
		write_len(buffer, values.len())?;

		for value in values {
			value.serialize(buffer)?;
		}
		Ok(())
	}

	fn serialized_len(values: &[T]) -> BinResult<usize> {
		let mut total = serialized_len_prefix(values.len())?;
		for value in values {
			let len = value.serialized_len()?;
			total = total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
		Ok(total)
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
		crate::api::deserialize_column_scanning_par::<T>(reader, len)
	}
}

/// The sequence algorithm for values whose serialization has a known fixed
/// width.
///
/// Encodes a canonical QUIC element count followed by tightly packed fixed-width
/// regions, and validates the complete payload length before decoding any
/// element.
pub struct FixedSequenceAlgorithm;

#[inline(always)]
fn fixed_direct_write_one<T: BinSerialize>(
	writer: &mut DirectColumnWriter<'_>,
	value: &T,
	width: usize,
) -> BinResult<()> {
	if width == 0 {
		value.encode_region(&mut [])
	} else {
		let dst = writer.w0.reserve_zeroed(width)?;
		value.encode_region(dst)
	}
}

#[inline]
fn fixed_direct_write_tile<'a, T, I>(
	writer: &mut DirectColumnWriter<'_>,
	values: I,
	width: usize,
) -> BinResult<()>
where
	T: BinSerialize + 'a,
	I: Iterator<Item = &'a T>,
{
	if width == 0 {
		for value in values {
			value.encode_region(&mut [])?;
		}
	} else if width <= 128 {
		let mut tmp = [0u8; 128];
		for value in values {
			value.encode_region(&mut tmp[..width])?;
			writer.w0.write_bytes(&tmp[..width])?;
		}
	} else {
		for value in values {
			let dst = writer.w0.reserve_zeroed(width)?;
			value.encode_region(dst)?;
		}
	}
	Ok(())
}

#[inline]
fn fixed_direct_write_slice<T: BinSerialize>(
	writer: &mut UninitSliceWriter<'_>,
	values: &[T],
	width: usize,
) -> BinResult<()> {
	if width == 0 {
		for value in values {
			value.encode_region(&mut [])?;
		}
	} else if width <= 128 {
		let mut tmp = [0u8; 128];
		for value in values {
			value.encode_region(&mut tmp[..width])?;
			writer.write_bytes(&tmp[..width])?;
		}
	} else {
		for value in values {
			let dst = writer.reserve_zeroed(width)?;
			value.encode_region(dst)?;
		}
	}
	Ok(())
}

fn fixed_serialize_slice<T: BinSerialize>(
	values: &[T],
	width: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<()> {
	let payload_len = values
		.len()
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(values.len() as u64))?;
	let total_len = serialized_len_prefix(values.len())?
		.checked_add(payload_len)
		.ok_or(BinError::LengthOverflow(payload_len as u64))?;
	buffer.reserve(total_len);
	write_len(buffer, values.len())?;
	let start = buffer.len();
	let end = start
		.checked_add(payload_len)
		.ok_or(BinError::LengthOverflow(payload_len as u64))?;
	buffer.resize(end, 0);
	if width == 0 {
		for value in values {
			value.encode_region(&mut [])?;
		}
	} else {
		for (value, region) in values
			.iter()
			.zip(buffer[start..end].chunks_exact_mut(width))
		{
			value.encode_region(region)?;
		}
	}
	Ok(())
}

#[inline]
fn fixed_serialized_len<T: BinSerialize>(
	values: &[T],
	width: usize,
) -> BinResult<usize> {
	let payload_len = values
		.len()
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(values.len() as u64))?;
	serialized_len_prefix(values.len())?
		.checked_add(payload_len)
		.ok_or(BinError::LengthOverflow(payload_len as u64))
}

fn fixed_serialize_column<'a, T, I>(
	values: I,
	count: usize,
	width: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<()>
where
	T: BinSerialize + 'a,
	I: Iterator<Item = &'a T>,
{
	let payload_len = count
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(count as u64))?;
	buffer.reserve(payload_len);
	let start = buffer.len();
	let end = start
		.checked_add(payload_len)
		.ok_or(BinError::LengthOverflow(payload_len as u64))?;
	buffer.resize(end, 0);
	if width == 0 {
		for value in values {
			value.encode_region(&mut [])?;
		}
	} else {
		for (value, region) in values.zip(buffer[start..end].chunks_exact_mut(width))
		{
			value.encode_region(region)?;
		}
	}
	Ok(())
}

#[inline]
fn fixed_column_serialized_len_at<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
	count: usize,
	width: usize,
) -> BinResult<usize> {
	ensure_len_at(bytes, offset, 0)?;
	ensure_collection_len::<T::DeserTarget>(
		count,
		bytes.len() - offset,
		Some(width),
		0,
	)?;
	let payload_len = count
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(count as u64))?;
	ensure_len_at(bytes, offset, payload_len)?;
	Ok(payload_len)
}

fn fixed_decode_column_into<T, F>(
	reader: &mut BinReader<'_>,
	count: usize,
	width: usize,
	mut write_at: F,
) -> BinResult<()>
where
	T: BinSerialize,
	F: FnMut(usize, T::DeserTarget),
{
	let payload_len = count
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(count as u64))?;
	let bytes = reader.read_exact(payload_len)?;
	if width == 0 {
		ensure_collection_len::<T::DeserTarget>(count, 0, Some(0), 0)?;
		for idx in 0..count {
			write_at(idx, T::decode_region(&[])?);
		}
		return Ok(());
	}
	for (idx, region) in bytes.chunks_exact(width).enumerate() {
		write_at(idx, T::decode_region(region)?);
	}
	Ok(())
}

fn fixed_decode_column_par_into<T, F>(
	reader: &mut BinReader<'_>,
	count: usize,
	width: usize,
	mut write_at: F,
) -> BinResult<()>
where
	T: BinSerialize,
	F: FnMut(usize, T::DeserTarget),
{
	let payload_len = count
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(count as u64))?;
	let bytes = reader.read_exact(payload_len)?;
	if width == 0 {
		ensure_collection_len::<T::DeserTarget>(count, 0, Some(0), 0)?;
		for idx in 0..count {
			let mut elem_reader = BinReader::new(&[]);
			write_at(idx, T::deserialize_par(&mut elem_reader)?);
		}
		return Ok(());
	}
	for (idx, region) in bytes.chunks_exact(width).enumerate() {
		let mut elem_reader = BinReader::new(region);
		let value = T::deserialize_par(&mut elem_reader)?;
		if !elem_reader.is_empty() {
			return Err(BinError::InvalidRegionLength {
				expected: elem_reader.position(),
				actual: region.len(),
			});
		}
		write_at(idx, value);
	}
	Ok(())
}

fn fixed_deserialize_column_element<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
	count: usize,
	index: usize,
	width: usize,
) -> BinResult<T::DeserTarget> {
	if index >= count {
		return Err(BinError::IndexOutOfBounds { index, len: count });
	}
	ensure_len_at(bytes, offset, 0)?;
	ensure_collection_len::<T::DeserTarget>(
		count,
		bytes.len() - offset,
		Some(width),
		0,
	)?;
	let distance = index
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(index as u64))?;
	let elem_offset = offset
		.checked_add(distance)
		.ok_or(BinError::LengthOverflow(distance as u64))?;
	ensure_len_at(bytes, elem_offset, width)?;
	T::decode_region(&bytes[elem_offset..elem_offset + width])
}

impl sealed::Sealed for FixedSequenceAlgorithm {}

impl<T> SequenceColumnExt<T> for FixedSequenceAlgorithm
where
	T: BinSerialize,
{
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = true;

	#[inline]
	fn direct_measured_len(
		count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		count
			.checked_mul(require_fixed_width::<T>())
			.ok_or(BinError::LengthOverflow(count as u64))
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: &'a mut [MaybeUninit<u8>],
		_count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		Ok(DirectColumnWriter::single(dst))
	}

	#[inline]
	fn direct_write_tile<'a, I>(
		writer: &mut DirectColumnWriter<'_>,
		values: I,
		_tile_len: usize,
	) -> BinResult<()>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		fixed_direct_write_tile(writer, values, require_fixed_width::<T>())
	}

	#[inline]
	fn direct_write_one(
		writer: &mut DirectColumnWriter<'_>,
		value: &T,
	) -> BinResult<()> {
		fixed_direct_write_one(writer, value, require_fixed_width::<T>())
	}

	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		fixed_serialize_column(values, count, require_fixed_width::<T>(), buffer)
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> BinResult<usize>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		count
			.checked_mul(require_fixed_width::<T>())
			.ok_or(BinError::LengthOverflow(count as u64))
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		fixed_column_serialized_len_at::<T>(
			bytes,
			offset,
			count,
			require_fixed_width::<T>(),
		)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_fixed_column::<T>(reader, count, require_fixed_width::<T>())
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_fixed_column_par::<T>(reader, count, require_fixed_width::<T>())
	}

	fn decode_column_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, T::DeserTarget),
	{
		fixed_decode_column_into::<T, F>(
			reader,
			count,
			require_fixed_width::<T>(),
			write_at,
		)
	}

	fn decode_column_par_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, T::DeserTarget),
	{
		fixed_decode_column_par_into::<T, F>(
			reader,
			count,
			require_fixed_width::<T>(),
			write_at,
		)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		fixed_deserialize_column_element::<T>(
			bytes,
			offset,
			count,
			index,
			require_fixed_width::<T>(),
		)
	}
}

impl<T> SequenceInternalExt<T> for FixedSequenceAlgorithm
where
	T: BinSerialize,
{
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;
	const DIRECT_SLOTS: usize = 1;

	#[inline]
	fn direct_write_slice(
		writer: &mut UninitSliceWriter<'_>,
		values: &[T],
	) -> BinResult<()> {
		fixed_direct_write_slice(writer, values, require_fixed_width::<T>())
	}

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		fixed_serialize_column(
			slices.flat_map(|slice| slice.iter()),
			total_elems,
			require_fixed_width::<T>(),
			buffer,
		)
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> BinResult<usize>
	where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		total_elems
			.checked_mul(require_fixed_width::<T>())
			.ok_or(BinError::LengthOverflow(total_elems as u64))
	}
}

impl<T> BinarySequenceAlgorithm<T> for FixedSequenceAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[T], buffer: &mut Vec<u8>) -> BinResult<()> {
		fixed_serialize_slice(values, require_fixed_width::<T>(), buffer)
	}

	#[inline]
	fn serialized_len(values: &[T]) -> BinResult<usize> {
		fixed_serialized_len(values, require_fixed_width::<T>())
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let len = read_len(reader)?;
		deserialize_fixed_column::<T>(reader, len, require_fixed_width::<T>())
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let len = read_len(reader)?;
		deserialize_fixed_column_par::<T>(reader, len, require_fixed_width::<T>())
	}
}

struct PartialVecGuard<T> {
	vec: Vec<T>,
	written: usize,
}

impl<T> Drop for PartialVecGuard<T> {
	fn drop(&mut self) {
		// SAFETY: Elements `0..self.written` were initialized into `vec`'s spare capacity.
		unsafe {
			self.vec.set_len(self.written);
		}
	}
}

#[inline]
fn try_decode_chunks_exact<T: BinSerialize>(
	bytes: &[u8],
	width: usize,
	len: usize,
	mut decode: impl FnMut(&[u8]) -> BinResult<T::DeserTarget>,
) -> BinResult<Vec<T::DeserTarget>> {
	let mut guard = PartialVecGuard {
		vec: Vec::<T::DeserTarget>::with_capacity(len),
		written: 0,
	};
	let base = guard.vec.as_mut_ptr();
	for (idx, region) in bytes.chunks_exact(width).take(len).enumerate() {
		let value = decode(region)?;
		// SAFETY: `idx < len <= guard.vec.capacity()`, writing to disjoint uninit slot.
		unsafe {
			base.add(idx).write(value);
		}
		guard.written = idx + 1;
	}
	let mut vec = mem::take(&mut guard.vec);
	let written = guard.written;
	guard.written = 0;
	// SAFETY: Elements `0..written` were initialized above.
	unsafe {
		vec.set_len(written);
	}
	Ok(vec)
}

#[inline(never)]
fn deserialize_fixed_column<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	len: usize,
	width: usize,
) -> BinResult<Vec<T::DeserTarget>> {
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
	try_decode_chunks_exact::<T>(bytes, width, len, T::decode_region)
}

fn deserialize_fixed_column_par<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	len: usize,
	width: usize,
) -> BinResult<Vec<T::DeserTarget>> {
	deserialize_fixed_column_with::<T, _>(reader, len, width, |region| {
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

#[inline(never)]
fn deserialize_fixed_column_with<T, F>(
	reader: &mut BinReader<'_>,
	len: usize,
	width: usize,
	mut decode: F,
) -> BinResult<Vec<T::DeserTarget>>
where
	T: BinSerialize,
	F: FnMut(&[u8]) -> BinResult<T::DeserTarget>,
{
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

/// A bulk-copy sequence algorithm for fixed-width numeric primitives
/// (`u16`..`u128`, `i8`..`i128`, `f32`, `f64`).
///
/// Uses endian-agnostic `to_le_bytes`/`from_le_bytes` bulk iterators that
/// lower to a single byte copy on little-endian targets. The wire format is
/// identical to [`FixedSequenceAlgorithm`].
pub struct PrimitiveSequenceAlgorithm;

impl sealed::Sealed for PrimitiveSequenceAlgorithm {}

macro_rules! impl_primitive_sequence {
	($($ty:ty),* $(,)?) => {
		$(
			impl SequenceColumnExt<$ty> for PrimitiveSequenceAlgorithm {
				const SUPPORTS_DIRECT_ENCODE: bool = true;
				const DIRECT_NEEDS_MEASURE: bool = false;
				const DIRECT_BYTE_ALIGNED: bool = true;

				#[inline]
				fn direct_measured_len(
					count: usize,
					_measure: &DirectColumnMeasure,
				) -> BinResult<usize> {
					count
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(count as u64))
				}

				#[inline]
				fn direct_init_writer<'a>(
					dst: &'a mut [MaybeUninit<u8>],
					_count: usize,
					_measure: &DirectColumnMeasure,
				) -> BinResult<DirectColumnWriter<'a>> {
					Ok(DirectColumnWriter::single(dst))
				}

				#[inline]
				fn direct_write_tile<'a, I>(
					writer: &mut DirectColumnWriter<'_>,
					values: I,
					tile_len: usize,
				) -> BinResult<()>
				where
					$ty: 'a,
					I: Iterator<Item = &'a $ty> + Clone,
				{
					const WIDTH: usize = mem::size_of::<$ty>();
					let byte_len = tile_len
						.checked_mul(WIDTH)
						.ok_or(BinError::LengthOverflow(tile_len as u64))?;
					let dst = writer.w0.take_uninit(byte_len)?;
					for (slot, value) in dst.chunks_exact_mut(WIDTH).zip(values) {
						let bytes = value.to_le_bytes();
						// SAFETY: `slot.len() == WIDTH` and `MaybeUninit<u8>` has
						// identical layout to `u8`.
						unsafe {
							std::ptr::copy_nonoverlapping(
								bytes.as_ptr(),
								slot.as_mut_ptr().cast::<u8>(),
								WIDTH,
							);
						}
					}
					Ok(())
				}

				#[inline(always)]
				fn direct_write_one(
					writer: &mut DirectColumnWriter<'_>,
					value: &$ty,
				) -> BinResult<()> {
					writer.w0.write_fixed(value.to_le_bytes())
				}

				#[inline]
				fn serialize_column<'a, I>(
					values: I,
					count: usize,
					buffer: &mut Vec<u8>,
				) -> BinResult<()>
				where
					$ty: 'a,
					I: Iterator<Item = &'a $ty> + Clone,
				{
					const WIDTH: usize = mem::size_of::<$ty>();
					let byte_len = count
						.checked_mul(WIDTH)
						.ok_or(BinError::LengthOverflow(count as u64))?;
					buffer.reserve(byte_len);
					let start = buffer.len();
					let spare = buffer.spare_capacity_mut();
					let spare_len = spare.len();
					let dst = spare.get_mut(..byte_len).ok_or(
						BinError::InvalidRegionLength {
							expected: byte_len,
							actual: spare_len,
						},
					)?;
					let mut written = 0usize;
					for (slot, value) in dst.chunks_exact_mut(WIDTH).zip(values) {
						let bytes = value.to_le_bytes();
						// SAFETY: `slot.len() == WIDTH` and `MaybeUninit<u8>` has
						// identical layout to `u8`.
						unsafe {
							std::ptr::copy_nonoverlapping(
								bytes.as_ptr(),
								slot.as_mut_ptr().cast::<u8>(),
								WIDTH,
							);
						}
						written += WIDTH;
					}
					if written != byte_len {
						return Err(BinError::InvalidRegionLength {
							expected: byte_len,
							actual: written,
						});
					}
					// SAFETY: All `byte_len` bytes in `start..start + byte_len` were initialized above.
					unsafe {
						buffer.set_len(start + byte_len);
					}
					Ok(())
				}

				#[inline]
				fn column_serialized_len<'a, I>(
					_values: I,
					count: usize,
				) -> BinResult<usize>
				where
					$ty: 'a,
					I: Iterator<Item = &'a $ty> + Clone,
				{
					count
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(count as u64))
				}

				#[inline]
				fn column_serialized_len_at(
					bytes: &[u8],
					offset: usize,
					count: usize,
				) -> BinResult<usize> {
					let byte_len = count
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(count as u64))?;
					ensure_len_at(bytes, offset, byte_len)?;
					Ok(byte_len)
				}

				#[inline]
				fn deserialize_column(
					reader: &mut BinReader<'_>,
					count: usize,
				) -> BinResult<Vec<$ty>> {
					let byte_len = count
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(count as u64))?;
					let bytes = reader.read_exact(byte_len)?;
					let (chunks, _) =
						bytes.as_chunks::<{ mem::size_of::<$ty>() }>();
					Ok(chunks
						.iter()
						.map(|&chunk| <$ty>::from_le_bytes(chunk))
						.collect())
				}

				#[inline]
				fn decode_column_into<F>(
					reader: &mut BinReader<'_>,
					count: usize,
					mut write_at: F,
				) -> BinResult<()>
				where
					F: FnMut(usize, $ty),
				{
					let byte_len = count
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(count as u64))?;
					let bytes = reader.read_exact(byte_len)?;
					let (chunks, _) =
						bytes.as_chunks::<{ mem::size_of::<$ty>() }>();
					for (idx, &chunk) in chunks.iter().enumerate() {
						write_at(idx, <$ty>::from_le_bytes(chunk));
					}
					Ok(())
				}

				#[inline]
				fn deserialize_column_element(
					bytes: &[u8],
					offset: usize,
					count: usize,
					index: usize,
				) -> BinResult<$ty> {
					if index >= count {
						return Err(BinError::IndexOutOfBounds {
							index,
							len: count,
						});
					}
					const WIDTH: usize = mem::size_of::<$ty>();
					let distance = index
						.checked_mul(WIDTH)
						.ok_or(BinError::LengthOverflow(index as u64))?;
					let elem_offset = offset
						.checked_add(distance)
						.ok_or(BinError::LengthOverflow(distance as u64))?;
					ensure_len_at(bytes, elem_offset, WIDTH)?;
					let chunk: [u8; WIDTH] = bytes
						[elem_offset..elem_offset + WIDTH]
						.try_into()
						.map_err(|_| BinError::InvalidRegionLength {
							expected: WIDTH,
							actual: bytes.len().saturating_sub(elem_offset),
						})?;
					Ok(<$ty>::from_le_bytes(chunk))
				}
			}

			impl SequenceInternalExt<$ty> for PrimitiveSequenceAlgorithm {
				type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;
				const DIRECT_SLOTS: usize = 1;

				#[inline]
				fn direct_write_slice(
					writer: &mut UninitSliceWriter<'_>,
					values: &[$ty],
				) -> BinResult<()> {
					#[cfg(target_endian = "little")]
					{
						let byte_len = values
							.len()
							.checked_mul(mem::size_of::<$ty>())
							.ok_or(BinError::LengthOverflow(values.len() as u64))?;
						// SAFETY: `$ty` is a primitive integer or float with no padding;
						// on little-endian targets its in-memory bytes equal LE wire bytes.
						let bytes = unsafe {
							std::slice::from_raw_parts(
								values.as_ptr().cast::<u8>(),
								byte_len,
							)
						};
						writer.write_bytes(bytes)
					}
					#[cfg(not(target_endian = "little"))]
					{
						for value in values {
							writer.write_fixed(value.to_le_bytes())?;
						}
						Ok(())
					}
				}

				#[inline]
				fn serialize_flattened_slices<'a, I>(
					slices: I,
					total_elems: usize,
					buffer: &mut Vec<u8>,
				) -> BinResult<()>
				where
					$ty: 'a,
					I: Iterator<Item = &'a [$ty]> + Clone,
				{
					let byte_len = total_elems
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(total_elems as u64))?;
					buffer.reserve(byte_len);
					for slice in slices {
						#[cfg(target_endian = "little")]
						{
							let slice_bytes = slice
								.len()
								.checked_mul(mem::size_of::<$ty>())
								.ok_or(BinError::LengthOverflow(slice.len() as u64))?;
							// SAFETY: `$ty` is a primitive integer or float with no padding.
							let bytes = unsafe {
								std::slice::from_raw_parts(
									slice.as_ptr().cast::<u8>(),
									slice_bytes,
								)
							};
							buffer.extend_from_slice(bytes);
						}
						#[cfg(not(target_endian = "little"))]
						{
							buffer.extend(
								slice.iter().flat_map(|value| value.to_le_bytes()),
							);
						}
					}
					Ok(())
				}

				#[inline]
				fn column_serialized_len_flattened_slices<'a, I>(
					_slices: I,
					total_elems: usize,
				) -> BinResult<usize>
				where
					$ty: 'a,
					I: Iterator<Item = &'a [$ty]> + Clone,
				{
					total_elems
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(total_elems as u64))
				}

				fn deserialize_flattened_slices(
					reader: &mut BinReader<'_>,
					lengths_bytes: &[u8],
					count: usize,
					total_elems: usize,
				) -> BinResult<Vec<Vec<$ty>>> {
					let mut out = Vec::with_capacity(count);
					<Self as SequenceInternalExt<$ty>>::decode_flattened_slices_into(
						reader,
						lengths_bytes,
						count,
						total_elems,
						|_, val| out.push(val),
					)?;
					Ok(out)
				}

				fn decode_flattened_slices_into<F>(
					reader: &mut BinReader<'_>,
					lengths_bytes: &[u8],
					count: usize,
					total_elems: usize,
					mut write_at: F,
				) -> BinResult<()>
				where
					F: FnMut(usize, Vec<$ty>),
				{
					const WIDTH: usize = mem::size_of::<$ty>();
					let byte_len = total_elems
						.checked_mul(WIDTH)
						.ok_or(BinError::LengthOverflow(total_elems as u64))?;
					let bytes = reader.read_exact(byte_len)?;
					let (chunks, _) = bytes.as_chunks::<WIDTH>();
					let mut pos = 0usize;
					if lengths_bytes.len() == count {
						for (idx, &len_byte) in lengths_bytes.iter().enumerate() {
							let len = usize::from(len_byte);
							write_at(
								idx,
								chunks[pos..pos + len]
									.iter()
									.map(|&c| <$ty>::from_le_bytes(c))
									.collect(),
							);
							pos += len;
						}
					} else {
						let mut len_reader = BinReader::new(lengths_bytes);
						for idx in 0..count {
							let len = read_len(&mut len_reader)?;
							write_at(
								idx,
								chunks[pos..pos + len]
									.iter()
									.map(|&c| <$ty>::from_le_bytes(c))
									.collect(),
							);
							pos += len;
						}
					}
					Ok(())
				}

				#[inline]
				fn decode_flattened_slices_par_into<F>(
					reader: &mut BinReader<'_>,
					lengths_bytes: &[u8],
					count: usize,
					total_elems: usize,
					write_at: F,
				) -> BinResult<()>
				where
					F: FnMut(usize, Vec<$ty>),
				{
					<Self as SequenceInternalExt<$ty>>::decode_flattened_slices_into(
						reader,
						lengths_bytes,
						count,
						total_elems,
						write_at,
					)
				}
			}

			impl BinarySequenceAlgorithm<$ty> for PrimitiveSequenceAlgorithm {
				#[inline]
				fn serialize(values: &[$ty], buffer: &mut Vec<u8>) -> BinResult<()> {
					let byte_len = values
						.len()
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(values.len() as u64))?;
					let total_len = serialized_len_prefix(values.len())?
						.checked_add(byte_len)
						.ok_or(BinError::LengthOverflow(byte_len as u64))?;
					buffer.reserve(total_len);
					write_len(buffer, values.len())?;
					#[cfg(target_endian = "little")]
					{
						// SAFETY: `$ty` is a primitive integer or float with no padding;
						// on little-endian targets its in-memory bytes equal LE wire bytes.
						let bytes = unsafe {
							std::slice::from_raw_parts(
								values.as_ptr().cast::<u8>(),
								byte_len,
							)
						};
						buffer.extend_from_slice(bytes);
					}
					#[cfg(not(target_endian = "little"))]
					{
						buffer.extend(values.iter().flat_map(|value| value.to_le_bytes()));
					}
					Ok(())
				}

				#[inline]
				fn serialized_len(values: &[$ty]) -> BinResult<usize> {
					let byte_len = values
						.len()
						.checked_mul(mem::size_of::<$ty>())
						.ok_or(BinError::LengthOverflow(values.len() as u64))?;
					serialized_len_prefix(values.len())?
						.checked_add(byte_len)
						.ok_or(BinError::LengthOverflow(byte_len as u64))
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<$ty>> {
					let len = read_len(reader)?;
					<Self as SequenceColumnExt<$ty>>::deserialize_column(reader, len)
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

impl sealed::Sealed for ByteSequenceAlgorithm {}

impl SequenceColumnExt<u8> for ByteSequenceAlgorithm {
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = true;

	#[inline]
	fn direct_measured_len(
		count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		Ok(count)
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: &'a mut [MaybeUninit<u8>],
		_count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		Ok(DirectColumnWriter::single(dst))
	}

	#[inline]
	fn direct_write_tile<'a, I>(
		writer: &mut DirectColumnWriter<'_>,
		values: I,
		tile_len: usize,
	) -> BinResult<()>
	where
		u8: 'a,
		I: Iterator<Item = &'a u8> + Clone,
	{
		let dst = writer.w0.take_uninit(tile_len)?;
		for (slot, &byte) in dst.iter_mut().zip(values) {
			slot.write(byte);
		}
		Ok(())
	}

	#[inline(always)]
	fn direct_write_one(
		writer: &mut DirectColumnWriter<'_>,
		value: &u8,
	) -> BinResult<()> {
		writer.w0.write_u8(*value)
	}

	#[inline]
	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		u8: 'a,
		I: Iterator<Item = &'a u8> + Clone,
	{
		buffer.reserve(count);
		buffer.extend(values.copied());
		Ok(())
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> BinResult<usize>
	where
		u8: 'a,
		I: Iterator<Item = &'a u8> + Clone,
	{
		Ok(count)
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		ensure_len_at(bytes, offset, count)?;
		Ok(count)
	}

	#[inline]
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<u8>> {
		Ok(reader.read_exact(count)?.to_vec())
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count)
	}

	#[inline]
	fn decode_column_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, u8),
	{
		let bytes = reader.read_exact(count)?;
		for (idx, &byte) in bytes.iter().enumerate() {
			write_at(idx, byte);
		}
		Ok(())
	}

	#[inline]
	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<u8> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let elem_offset = offset
			.checked_add(index)
			.ok_or(BinError::LengthOverflow(index as u64))?;
		ensure_len_at(bytes, elem_offset, 1)?;
		Ok(bytes[elem_offset])
	}
}

impl SequenceInternalExt<u8> for ByteSequenceAlgorithm {
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;
	const DIRECT_SLOTS: usize = 1;

	#[inline]
	fn direct_write_slice(
		writer: &mut UninitSliceWriter<'_>,
		values: &[u8],
	) -> BinResult<()> {
		writer.write_bytes(values)
	}

	#[inline]
	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		u8: 'a,
		I: Iterator<Item = &'a [u8]> + Clone,
	{
		buffer.reserve(total_elems);
		for slice in slices {
			buffer.extend_from_slice(slice);
		}
		Ok(())
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> BinResult<usize>
	where
		u8: 'a,
		I: Iterator<Item = &'a [u8]> + Clone,
	{
		Ok(total_elems)
	}

	fn deserialize_flattened_slices(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<u8>>> {
		let mut out = Vec::with_capacity(count);
		<Self as SequenceInternalExt<u8>>::decode_flattened_slices_into(
			reader,
			lengths_bytes,
			count,
			total_elems,
			|_, val| out.push(val),
		)?;
		Ok(out)
	}

	fn decode_flattened_slices_into<F>(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Vec<u8>),
	{
		let payload = reader.read_exact(total_elems)?;
		let mut pos = 0usize;
		if lengths_bytes.len() == count {
			for (idx, &len_byte) in lengths_bytes.iter().enumerate() {
				let len = usize::from(len_byte);
				write_at(idx, payload[pos..pos + len].to_vec());
				pos += len;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for idx in 0..count {
				let len = read_len(&mut len_reader)?;
				write_at(idx, payload[pos..pos + len].to_vec());
				pos += len;
			}
		}
		Ok(())
	}

	#[inline]
	fn decode_flattened_slices_par_into<F>(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
		write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Vec<u8>),
	{
		<Self as SequenceInternalExt<u8>>::decode_flattened_slices_into(
			reader,
			lengths_bytes,
			count,
			total_elems,
			write_at,
		)
	}
}

impl BinarySequenceAlgorithm<u8> for ByteSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[u8], buffer: &mut Vec<u8>) -> BinResult<()> {
		let total_len = serialized_len_prefix(values.len())?
			.checked_add(values.len())
			.ok_or(BinError::LengthOverflow(values.len() as u64))?;
		buffer.reserve(total_len);
		write_len(buffer, values.len())?;
		buffer.extend_from_slice(values);
		Ok(())
	}

	#[inline]
	fn serialized_len(values: &[u8]) -> BinResult<usize> {
		serialized_len_prefix(values.len())?
			.checked_add(values.len())
			.ok_or(BinError::LengthOverflow(values.len() as u64))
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

impl sealed::Sealed for StringCollectionAlgorithm {}

impl SequenceColumnExt<String> for StringCollectionAlgorithm {
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = true;
	const DIRECT_BYTE_ALIGNED: bool = true;

	#[inline(always)]
	fn direct_measure_one(
		value: &String,
		measure: &mut DirectColumnMeasure,
	) -> BinResult<()> {
		let len = value.len();
		measure.total_bytes_or_elems = measure
			.total_bytes_or_elems
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		measure.len_or |= len;
		if len > 0x3f {
			let extra = serialized_len_prefix(len)? - 1;
			measure.extra_prefix_bytes = measure
				.extra_prefix_bytes
				.checked_add(extra)
				.ok_or(BinError::LengthOverflow(extra as u64))?;
		}
		Ok(())
	}

	#[inline]
	fn direct_measured_len(
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		if (measure.len_or as u64) > MAX_QUIC_LEN {
			return Err(BinError::LengthOverflow(measure.len_or as u64));
		}
		let prefixes_len = count
			.checked_add(measure.extra_prefix_bytes)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		prefixes_len
			.checked_add(measure.total_bytes_or_elems)
			.ok_or(BinError::LengthOverflow(
				measure.total_bytes_or_elems as u64,
			))
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: &'a mut [MaybeUninit<u8>],
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		let prefixes_len = count
			.checked_add(measure.extra_prefix_bytes)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let actual = dst.len();
		let (len_dst, data_dst) = dst.split_at_mut_checked(prefixes_len).ok_or(
			BinError::InvalidRegionLength {
				expected: prefixes_len,
				actual,
			},
		)?;
		Ok(DirectColumnWriter {
			w0: UninitSliceWriter::new(len_dst),
			w1: UninitSliceWriter::new(data_dst),
			w2: UninitSliceWriter::empty(),
			all_1byte: measure.len_or <= 0x3f,
		})
	}

	#[inline]
	fn direct_write_tile<'a, I>(
		writer: &mut DirectColumnWriter<'_>,
		values: I,
		_tile_len: usize,
	) -> BinResult<()>
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		if writer.all_1byte {
			for value in values {
				writer.w0.write_u8(value.len() as u8)?;
				writer.w1.write_short_bytes(value.as_bytes())?;
			}
		} else {
			for value in values {
				writer.w0.write_quic_len(value.len())?;
				writer.w1.write_bytes(value.as_bytes())?;
			}
		}
		Ok(())
	}

	#[inline(always)]
	fn direct_write_one(
		writer: &mut DirectColumnWriter<'_>,
		value: &String,
	) -> BinResult<()> {
		if writer.all_1byte {
			writer.w0.write_u8(value.len() as u8)?;
			writer.w1.write_short_bytes(value.as_bytes())
		} else {
			writer.w0.write_quic_len(value.len())?;
			writer.w1.write_bytes(value.as_bytes())
		}
	}

	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		let metrics = string_payload_metrics_iter(values.clone(), count)?;
		let payload_len = metrics.total_len()?;
		buffer.reserve(payload_len);
		serialize_string_payload_iter(values, metrics, payload_len, buffer)
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> BinResult<usize>
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		string_payload_metrics_iter(values, count)?.total_len()
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let layout = string_sequence_layout(bytes, offset, count, None)?;
		layout.serialized_len_from(offset)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<String>> {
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

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count)
	}

	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		string_payload_metrics_iter(values, count)
			.and_then(StringPayloadMetrics::total_len)
			.unwrap_or(usize::MAX)
	}

	fn decode_column_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, String),
	{
		let (lengths_bytes, mut rest) = scan_string_payload(reader, count)?;
		if lengths_bytes.len() == count {
			for (idx, &byte) in lengths_bytes.iter().enumerate() {
				let len = usize::from(byte);
				let (slice, tail) =
					rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
				write_at(idx, slice.to_owned());
				rest = tail;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for idx in 0..count {
				let len = read_len(&mut len_reader)?;
				let (slice, tail) =
					rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
				write_at(idx, slice.to_owned());
				rest = tail;
			}
		}
		Ok(())
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<String> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let layout = string_sequence_layout(bytes, offset, count, Some(index))?;
		let payload =
			&bytes[layout.payload_offset..layout.payload_offset + layout.payload_len];
		let (start, len) = layout
			.element
			.ok_or(BinError::IndexOutOfBounds { index, len: count })?;
		decode_owned_utf8(&payload[start..start + len])
	}
}

impl SequenceInternalExt<String> for StringCollectionAlgorithm {
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const DIRECT_SLOTS: usize = 2;

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		String: 'a,
		I: Iterator<Item = &'a [String]> + Clone,
	{
		if total_elems == 0 {
			return Ok(());
		}
		let metrics =
			string_payload_metrics_flattened_slices(slices.clone(), total_elems)?;
		let payload_len = metrics.total_len()?;
		buffer.reserve(payload_len);
		serialize_string_payload_flattened_slices(
			slices,
			metrics,
			payload_len,
			buffer,
		)
	}

	fn column_serialized_len_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
	) -> BinResult<usize>
	where
		String: 'a,
		I: Iterator<Item = &'a [String]> + Clone,
	{
		string_payload_metrics_flattened_slices(slices, total_elems)?.total_len()
	}

	fn deserialize_flattened_slices(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<String>>> {
		let mut out = Vec::with_capacity(count);
		<Self as SequenceInternalExt<String>>::decode_flattened_slices_into(
			reader,
			lengths_bytes,
			count,
			total_elems,
			|_, val| out.push(val),
		)?;
		Ok(out)
	}

	fn deserialize_flattened_slices_par(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<String>>> {
		<Self as SequenceInternalExt<String>>::deserialize_flattened_slices(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
	}

	fn decode_flattened_slices_into<F>(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Vec<String>),
	{
		let (str_lengths, mut rest) = scan_string_payload(reader, total_elems)?;
		if lengths_bytes.len() == count && str_lengths.len() == total_elems {
			let mut str_idx = 0usize;
			for (idx, &vec_len_byte) in lengths_bytes.iter().enumerate() {
				let vec_len = usize::from(vec_len_byte);
				let end = str_idx + vec_len;
				let slice_lens =
					str_lengths
						.get(str_idx..end)
						.ok_or(BinError::UnexpectedEof {
							needed: end,
							remaining: str_lengths.len(),
						})?;
				str_idx = end;
				let mut inner = Vec::with_capacity(vec_len);
				for &len_byte in slice_lens {
					let len = usize::from(len_byte);
					let (slice, tail) =
						rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
					inner.push(slice.to_owned());
					rest = tail;
				}
				write_at(idx, inner);
			}
			return Ok(());
		}
		let mut outer_reader = BinReader::new(lengths_bytes);
		let fast_str = str_lengths.len() == total_elems;
		let mut str_idx = 0usize;
		let mut str_reader = BinReader::new(str_lengths);
		for idx in 0..count {
			let vec_len = if lengths_bytes.len() == count {
				usize::from(lengths_bytes[idx])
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
					let len = usize::from(len_byte);
					let (slice, tail) =
						rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
					inner.push(slice.to_owned());
					rest = tail;
				}
			} else {
				for _ in 0..vec_len {
					let len = read_len(&mut str_reader)?;
					let (slice, tail) =
						rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
					inner.push(slice.to_owned());
					rest = tail;
				}
			}
			write_at(idx, inner);
		}
		Ok(())
	}

	fn decode_flattened_slices_par_into<F>(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
		write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Vec<String>),
	{
		<Self as SequenceInternalExt<String>>::decode_flattened_slices_into(
			reader,
			lengths_bytes,
			count,
			total_elems,
			write_at,
		)
	}
}

impl BinarySequenceAlgorithm<String> for StringCollectionAlgorithm {
	fn serialize(values: &[String], buffer: &mut Vec<u8>) -> BinResult<()> {
		let metrics = string_payload_metrics(values)?;
		let payload_len = metrics.total_len()?;
		let total = serialized_len_prefix(values.len())?
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))?;
		buffer.reserve(total);
		write_len(buffer, values.len())?;
		serialize_string_payload(values, buffer, metrics, payload_len)
	}

	fn serialized_len(values: &[String]) -> BinResult<usize> {
		let payload_len = string_payload_metrics(values)?.total_len()?;
		serialized_len_prefix(values.len())?
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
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
		Self::deserialize_column(reader, count)
	}

	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<String> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let lengths_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		Self::deserialize_column_element(bytes, lengths_offset, count, index)
	}
}

impl<const N: usize> BinaryArrayAlgorithm<String, N> for StringCollectionAlgorithm {
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(values: &[String; N], buffer: &mut Vec<u8>) -> BinResult<()> {
		let metrics = string_payload_metrics(values)?;
		let payload_len = metrics.total_len()?;
		buffer.reserve(payload_len);
		serialize_string_payload(values, buffer, metrics, payload_len)
	}

	fn serialized_len(values: &[String; N]) -> BinResult<usize> {
		string_payload_metrics(values)?.total_len()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let layout = string_sequence_layout(bytes, offset, N, None)?;
		layout.serialized_len_from(offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[String; N]> {
		let (lengths_bytes, mut rest) = scan_string_payload(reader, N)?;
		if lengths_bytes.len() == N {
			try_init_array(|index| {
				let len = usize::from(lengths_bytes[index]);
				let (slice, tail) =
					rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
				rest = tail;
				Ok(slice.to_owned())
			})
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			try_init_array(|_| {
				let len = read_len(&mut len_reader)?;
				let (slice, tail) =
					rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
				rest = tail;
				Ok(slice.to_owned())
			})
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

#[derive(Clone, Copy)]
struct StringPayloadMetrics {
	prefixes_len: usize,
	bytes_len: usize,
	class: StringLenClass,
}

impl StringPayloadMetrics {
	#[inline(always)]
	fn total_len(self) -> BinResult<usize> {
		self.prefixes_len
			.checked_add(self.bytes_len)
			.ok_or(BinError::LengthOverflow(self.bytes_len as u64))
	}
}

fn string_payload_metrics(values: &[String]) -> BinResult<StringPayloadMetrics> {
	string_payload_metrics_iter(values.iter(), values.len())
}

fn string_payload_metrics_iter<'a, I>(
	values: I,
	count: usize,
) -> BinResult<StringPayloadMetrics>
where
	I: Iterator<Item = &'a String> + Clone,
{
	let mut bytes_len = 0usize;
	let mut len_or = 0usize;
	let mut len_min = usize::MAX;
	for value in values.clone() {
		let len = value.len();
		len_or |= len;
		len_min = len_min.min(len);
		bytes_len = bytes_len
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	if len_or <= 0x3f {
		return Ok(StringPayloadMetrics {
			prefixes_len: count,
			bytes_len,
			class: StringLenClass::All1Byte,
		});
	}
	if len_min >= 0x40 && len_or <= 0x3fff {
		let prefixes_len = count
			.checked_mul(2)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		return Ok(StringPayloadMetrics {
			prefixes_len,
			bytes_len,
			class: StringLenClass::All2Byte,
		});
	}
	if (len_or as u64) > MAX_QUIC_LEN {
		return Err(BinError::LengthOverflow(len_or as u64));
	}
	let mut prefixes_len = 0usize;
	for value in values {
		let prefix = serialized_len_prefix(value.len())?;
		prefixes_len = prefixes_len
			.checked_add(prefix)
			.ok_or(BinError::LengthOverflow(prefix as u64))?;
	}
	Ok(StringPayloadMetrics {
		prefixes_len,
		bytes_len,
		class: StringLenClass::Mixed,
	})
}

fn string_payload_metrics_flattened_slices<'a, I>(
	slices: I,
	total_elems: usize,
) -> BinResult<StringPayloadMetrics>
where
	I: Iterator<Item = &'a [String]> + Clone,
{
	let mut bytes_len = 0usize;
	let mut len_or = 0usize;
	let mut len_min = usize::MAX;
	for slice in slices.clone() {
		for value in slice {
			let len = value.len();
			len_or |= len;
			len_min = len_min.min(len);
			bytes_len = bytes_len
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
	}
	if len_or <= 0x3f {
		return Ok(StringPayloadMetrics {
			prefixes_len: total_elems,
			bytes_len,
			class: StringLenClass::All1Byte,
		});
	}
	if len_min >= 0x40 && len_or <= 0x3fff {
		let prefixes_len = total_elems
			.checked_mul(2)
			.ok_or(BinError::LengthOverflow(total_elems as u64))?;
		return Ok(StringPayloadMetrics {
			prefixes_len,
			bytes_len,
			class: StringLenClass::All2Byte,
		});
	}
	if (len_or as u64) > MAX_QUIC_LEN {
		return Err(BinError::LengthOverflow(len_or as u64));
	}
	let mut prefixes_len = 0usize;
	for slice in slices {
		for value in slice {
			let prefix = serialized_len_prefix(value.len())?;
			prefixes_len = prefixes_len
				.checked_add(prefix)
				.ok_or(BinError::LengthOverflow(prefix as u64))?;
		}
	}
	Ok(StringPayloadMetrics {
		prefixes_len,
		bytes_len,
		class: StringLenClass::Mixed,
	})
}

fn serialize_string_payload(
	values: &[String],
	buffer: &mut Vec<u8>,
	metrics: StringPayloadMetrics,
	payload_len: usize,
) -> BinResult<()> {
	serialize_string_payload_iter(values.iter(), metrics, payload_len, buffer)
}

fn serialize_string_payload_iter<'a, I>(
	values: I,
	metrics: StringPayloadMetrics,
	payload_len: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<()>
where
	I: Iterator<Item = &'a String>,
{
	if payload_len == 0 {
		return Ok(());
	}
	let start = buffer.len();
	let spare_len = buffer.capacity() - start;
	if spare_len < payload_len {
		return Err(BinError::InvalidRegionLength {
			expected: payload_len,
			actual: spare_len,
		});
	}
	let dst = &mut buffer.spare_capacity_mut()[..payload_len];
	let (len_dst, data_dst) = dst.split_at_mut_checked(metrics.prefixes_len).ok_or(
		BinError::InvalidRegionLength {
			expected: metrics.prefixes_len,
			actual: payload_len,
		},
	)?;
	let mut len_w = UninitSliceWriter::new(len_dst);
	let mut data_w = UninitSliceWriter::new(data_dst);
	match metrics.class {
		StringLenClass::All1Byte => {
			for value in values {
				let bytes = value.as_bytes();
				len_w.write_u8(bytes.len() as u8)?;
				data_w.write_short_bytes(bytes)?;
			}
		}
		StringLenClass::All2Byte => {
			for value in values {
				let bytes = value.as_bytes();
				len_w.write_fixed(
					((bytes.len() as u16) | (0b01 << 14)).to_be_bytes(),
				)?;
				data_w.write_bytes(bytes)?;
			}
		}
		StringLenClass::Mixed => {
			for value in values {
				let bytes = value.as_bytes();
				len_w.write_quic_len(bytes.len())?;
				data_w.write_bytes(bytes)?;
			}
		}
	}
	len_w.finish()?;
	data_w.finish()?;
	// SAFETY: `len_w.finish()` and `data_w.finish()` verified every byte in
	// `buffer.spare_capacity_mut()[..payload_len]` was initialized.
	unsafe {
		buffer.set_len(start + payload_len);
	}
	Ok(())
}

fn serialize_string_payload_flattened_slices<'a, I>(
	slices: I,
	metrics: StringPayloadMetrics,
	payload_len: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<()>
where
	I: Iterator<Item = &'a [String]>,
{
	if payload_len == 0 {
		return Ok(());
	}
	let start = buffer.len();
	let spare_len = buffer.capacity() - start;
	if spare_len < payload_len {
		return Err(BinError::InvalidRegionLength {
			expected: payload_len,
			actual: spare_len,
		});
	}
	let dst = &mut buffer.spare_capacity_mut()[..payload_len];
	let (len_dst, data_dst) = dst.split_at_mut_checked(metrics.prefixes_len).ok_or(
		BinError::InvalidRegionLength {
			expected: metrics.prefixes_len,
			actual: payload_len,
		},
	)?;
	let mut len_w = UninitSliceWriter::new(len_dst);
	let mut data_w = UninitSliceWriter::new(data_dst);
	match metrics.class {
		StringLenClass::All1Byte => {
			for slice in slices {
				for value in slice {
					let bytes = value.as_bytes();
					len_w.write_u8(bytes.len() as u8)?;
					data_w.write_short_bytes(bytes)?;
				}
			}
		}
		StringLenClass::All2Byte => {
			for slice in slices {
				for value in slice {
					let bytes = value.as_bytes();
					len_w.write_fixed(
						((bytes.len() as u16) | (0b01 << 14)).to_be_bytes(),
					)?;
					data_w.write_bytes(bytes)?;
				}
			}
		}
		StringLenClass::Mixed => {
			for slice in slices {
				for value in slice {
					let bytes = value.as_bytes();
					len_w.write_quic_len(bytes.len())?;
					data_w.write_bytes(bytes)?;
				}
			}
		}
	}
	len_w.finish()?;
	data_w.finish()?;
	// SAFETY: `len_w.finish()` and `data_w.finish()` verified every byte in
	// `buffer.spare_capacity_mut()[..payload_len]` was initialized.
	unsafe {
		buffer.set_len(start + payload_len);
	}
	Ok(())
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

	#[inline]
	fn serialize(values: &[T; N], buffer: &mut Vec<u8>) -> BinResult<()> {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			buffer.reserve(width);
		}
		for value in values {
			value.serialize(buffer)?;
		}
		Ok(())
	}

	#[inline]
	fn serialized_len(values: &[T; N]) -> BinResult<usize> {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			return Ok(width);
		}
		let mut total = 0usize;
		for value in values {
			let len = value.serialized_len()?;
			total = total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
		Ok(total)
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
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
			let bytes = reader.read_exact(width)?;
			return deserialize_array_region::<T, N>(bytes);
		}
		deserialize_array_values::<T, N, _>(reader, T::deserialize)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		deserialize_array_values::<T, N, _>(reader, T::deserialize_par)
	}

	#[inline]
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()> {
		let fixed = const {
			match T::FIXED_WIDTH {
				Some(element_width) => match element_width.checked_mul(N) {
					Some(expected) => Ok(Some((element_width, expected))),
					None => Err(BinError::LengthOverflow(N as u64)),
				},
				None => Ok(None),
			}
		}?;
		if let Some((element_width, expected)) = fixed {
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
		if const { <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH.is_some() } {
			deserialize_array_region::<T, N>(bytes)
		} else {
			decode_region_via_deserialize::<[T; N]>(bytes)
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
	if const { N % 8 != 0 } {
		rem.copy_from_slice(
			&UNPACK_BOOL_TABLE[usize::from(bytes[const { N / 8 }])][..rem.len()],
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

	#[inline]
	fn serialize(values: &[bool; N], buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.reserve(const { N.div_ceil(8) });
		let (chunks, rem) = values.as_chunks::<8>();
		for chunk in chunks {
			buffer.push(pack_8_bools(chunk));
		}
		if const { N % 8 != 0 } {
			buffer.push(
				rem.iter()
					.enumerate()
					.fold(0, |acc, (bit, &value)| acc | (u8::from(value) << bit)),
			);
		}
		Ok(())
	}

	#[inline]
	fn serialized_len(_: &[bool; N]) -> BinResult<usize> {
		Ok(const { N.div_ceil(8) })
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let width = const { N.div_ceil(8) };
		ensure_len_at(bytes, offset, width)?;
		Ok(width)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[bool; N]> {
		let bytes = reader.read_exact(const { N.div_ceil(8) })?;
		Ok(decode_packed_bools(bytes))
	}

	#[inline]
	fn encode_region(values: &[bool; N], destination: &mut [u8]) -> BinResult<()> {
		let expected = const { N.div_ceil(8) };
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
		let expected = const { N.div_ceil(8) };
		if bytes.len() != expected {
			return Err(BinError::InvalidRegionLength {
				expected,
				actual: bytes.len(),
			});
		}
		Ok(decode_packed_bools(bytes))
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
	let (element_width, expected) = const {
		match T::FIXED_WIDTH {
			Some(element_width) => match element_width.checked_mul(N) {
				Some(expected) => Ok((element_width, expected)),
				None => Err(BinError::LengthOverflow(N as u64)),
			},
			None => Err(BinError::InvalidValue {
				type_name: "StandardArrayAlgorithm",
				detail: "fixed array region decode used for variable-width type",
			}),
		}
	}?;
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
			let region = chunks.next().ok_or(BinError::InvalidRegionLength {
				expected,
				actual: bytes.len(),
			})?;
			T::decode_region(region)
		})
	}
}

// ---------------------------------------------------------------------------
// Bitmap helpers & columnar sequence algorithms
// ---------------------------------------------------------------------------

#[inline]
pub fn write_bitmask_iter(
	mut bits: impl Iterator<Item = bool>,
	count: usize,
	buffer: &mut Vec<u8>,
) {
	let byte_len = count.div_ceil(8);
	buffer.reserve(byte_len);
	let full_bytes = count / 8;
	for _ in 0..full_bytes {
		let mut byte = 0u8;
		for bit in 0..8 {
			byte |= u8::from(bits.next().unwrap_or(false)) << bit;
		}
		buffer.push(byte);
	}
	let rem = count % 8;
	if rem > 0 {
		let mut byte = 0u8;
		for bit in 0..rem {
			byte |= u8::from(bits.next().unwrap_or(false)) << bit;
		}
		buffer.push(byte);
	}
}

#[inline]
pub fn count_bitmap_ones(bitmap: &[u8], count: usize) -> usize {
	let full = count / 8;
	let rem = count % 8;
	let (words, tail) = bitmap[..full].as_chunks::<8>();
	let mut total: usize = words
		.iter()
		.map(|&w| u64::from_le_bytes(w).count_ones() as usize)
		.sum();
	total += tail
		.iter()
		.map(|&byte| byte.count_ones() as usize)
		.sum::<usize>();
	if rem > 0 {
		let mask = (1u8 << rem) - 1;
		total += (bitmap[full] & mask).count_ones() as usize;
	}
	total
}

struct BitmapSetBitScanner<'a> {
	words: &'a [[u8; 8]],
	tail: &'a [u8],
	count: usize,
	word_idx: usize,
	current_word: u64,
	word_base: usize,
	tail_loaded: bool,
}

impl<'a> BitmapSetBitScanner<'a> {
	#[inline]
	fn new(bitmap: &'a [u8], count: usize) -> Self {
		let byte_len = count.div_ceil(8);
		let full_words = count / 64;
		let full_word_bytes = full_words * 8;
		let (words, _) = bitmap[..full_word_bytes].as_chunks::<8>();
		let tail = &bitmap[full_word_bytes..byte_len];
		Self {
			words,
			tail,
			count,
			word_idx: 0,
			current_word: 0,
			word_base: 0,
			tail_loaded: false,
		}
	}

	#[inline(always)]
	fn next_set_bit(&mut self) -> Option<usize> {
		while self.current_word == 0 {
			if let Some(&chunk) = self.words.get(self.word_idx) {
				self.word_base = self.word_idx * 64;
				self.word_idx += 1;
				self.current_word = u64::from_le_bytes(chunk);
			} else if !self.tail_loaded {
				self.tail_loaded = true;
				let base = self.words.len() * 64;
				let valid_bits = self.count.saturating_sub(base);
				if valid_bits == 0 {
					return None;
				}
				let mut w = 0u64;
				for (i, &b) in self.tail.iter().enumerate() {
					w |= u64::from(b) << (i * 8);
				}
				if valid_bits < 64 {
					w &= (1u64 << valid_bits) - 1;
				}
				self.word_base = base;
				self.current_word = w;
				if w == 0 {
					return None;
				}
			} else {
				return None;
			}
		}
		let tz = self.current_word.trailing_zeros() as usize;
		self.current_word &= self.current_word - 1;
		Some(self.word_base + tz)
	}
}

#[inline]
pub fn read_bit_at(bitmap: &[u8], index: usize) -> bool {
	(bitmap[index / 8] >> (index % 8)) & 1 != 0
}

#[inline]
pub(crate) fn unpack_bool_bytes(bytes: &[u8], count: usize) -> Vec<bool> {
	let mut out = vec![false; count];
	let (chunks, rem) = out.as_chunks_mut::<8>();
	for (chunk, &byte) in chunks.iter_mut().zip(bytes) {
		*chunk = UNPACK_BOOL_TABLE[usize::from(byte)];
	}
	if !rem.is_empty() {
		rem.copy_from_slice(
			&UNPACK_BOOL_TABLE[usize::from(bytes[count / 8])][..rem.len()],
		);
	}
	out
}

/// Bit-packed sequence algorithm for `Vec<bool>` and `bool` columns.
///
/// Packs `count` booleans LSB-first into `count.div_ceil(8)` bytes, with unused
/// high bits in the final byte zeroed on encode and ignored on decode.
pub struct PackedBoolSequenceAlgorithm;

impl sealed::Sealed for PackedBoolSequenceAlgorithm {}

impl SequenceColumnExt<bool> for PackedBoolSequenceAlgorithm {
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = false;

	#[inline]
	fn direct_measured_len(
		count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		Ok(count.div_ceil(8))
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: &'a mut [MaybeUninit<u8>],
		_count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		Ok(DirectColumnWriter::single(dst))
	}

	#[inline]
	fn direct_write_tile<'a, I>(
		writer: &mut DirectColumnWriter<'_>,
		values: I,
		tile_len: usize,
	) -> BinResult<()>
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		writer.w0.write_bitmask_tile(values.copied(), tile_len)?;
		Ok(())
	}

	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		write_bitmask_iter(values.copied(), count, buffer);
		Ok(())
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> BinResult<usize>
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		Ok(count.div_ceil(8))
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let byte_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, byte_len)?;
		Ok(byte_len)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<bool>> {
		let byte_len = count.div_ceil(8);
		let bytes = reader.read_exact(byte_len)?;
		Ok(unpack_bool_bytes(bytes, count))
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count.div_ceil(8))
	}

	#[inline]
	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		count.div_ceil(8)
	}

	fn decode_column_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, bool),
	{
		let byte_len = count.div_ceil(8);
		let bytes = reader.read_exact(byte_len)?;
		let full = count / 8;
		let rem = count % 8;
		for (chunk_idx, &byte) in bytes[..full].iter().enumerate() {
			let base = chunk_idx * 8;
			let table = UNPACK_BOOL_TABLE[usize::from(byte)];
			for bit in 0..8 {
				write_at(base + bit, table[bit]);
			}
		}
		if rem > 0 {
			let base = full * 8;
			let table = UNPACK_BOOL_TABLE[usize::from(bytes[full])];
			for bit in 0..rem {
				write_at(base + bit, table[bit]);
			}
		}
		Ok(())
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<bool> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let byte_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, byte_len)?;
		Ok(read_bit_at(&bytes[offset..offset + byte_len], index))
	}
}

impl SequenceInternalExt<bool> for PackedBoolSequenceAlgorithm {
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;
	const DIRECT_SLOTS: usize = 1;

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		bool: 'a,
		I: Iterator<Item = &'a [bool]> + Clone,
	{
		write_bitmask_iter(
			slices.flat_map(|slice| slice.iter().copied()),
			total_elems,
			buffer,
		);
		Ok(())
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> BinResult<usize>
	where
		bool: 'a,
		I: Iterator<Item = &'a [bool]> + Clone,
	{
		Ok(total_elems.div_ceil(8))
	}
}

impl BinarySequenceAlgorithm<bool> for PackedBoolSequenceAlgorithm {
	fn serialize(values: &[bool], buffer: &mut Vec<u8>) -> BinResult<()> {
		let payload_len = values.len().div_ceil(8);
		let total_len = serialized_len_prefix(values.len())?
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))?;
		buffer.reserve(total_len);
		write_len(buffer, values.len())?;
		let (chunks, rem) = values.as_chunks::<8>();
		buffer.extend(chunks.iter().map(pack_8_bools));
		if !rem.is_empty() {
			buffer.push(
				rem.iter()
					.enumerate()
					.fold(0, |acc, (bit, &value)| acc | (u8::from(value) << bit)),
			);
		}
		Ok(())
	}

	#[inline]
	fn serialized_len(values: &[bool]) -> BinResult<usize> {
		let payload_len = values.len().div_ceil(8);
		serialized_len_prefix(values.len())?
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let payload_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let payload_len =
			Self::column_serialized_len_at(bytes, payload_offset, count)?;
		prefix_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<bool>> {
		let count = read_len(reader)?;
		Self::deserialize_column(reader, count)
	}

	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<bool> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let payload_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		Self::deserialize_column_element(bytes, payload_offset, count, index)
	}
}

/// Columnar sequence algorithm for `Vec<Option<T>>` and `Option<T>` columns.
///
/// Stores a bit-packed presence bitmap (`count.div_ceil(8)` bytes, LSB-first,
/// `1` = `Some`, `0` = `None`) followed by only the `Some` payloads encoded via
/// `T::SequenceAlgorithm`.
pub struct ColumnarOptionAlgorithm;

impl sealed::Sealed for ColumnarOptionAlgorithm {}

impl<T> SequenceColumnExt<Option<T>> for ColumnarOptionAlgorithm
where
	T: BinSerialize,
{
	const SUPPORTS_DIRECT_ENCODE: bool =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::DIRECT_BYTE_ALIGNED
			&& !<T::SequenceAlgorithm as SequenceInternalExt<T>>::DIRECT_IS_OPTION
			&& <T::SequenceAlgorithm as SequenceInternalExt<T>>::DIRECT_SLOTS <= 2;
	const DIRECT_NEEDS_MEASURE: bool = true;
	const DIRECT_BYTE_ALIGNED: bool = false;

	#[inline(always)]
	fn direct_measure_one(
		value: &Option<T>,
		measure: &mut DirectColumnMeasure,
	) -> BinResult<()> {
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::DIRECT_NEEDS_MEASURE {
			if let Some(inner) = value {
				measure.opt_some_count += 1;
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_measure_one(
					inner, measure,
				)?;
			}
		} else {
			measure.opt_some_count += usize::from(value.is_some());
		}
		Ok(())
	}

	#[inline]
	fn direct_measured_len(
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		let bitmap_len = count.div_ceil(8);
		let payload_len = if measure.opt_some_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_measured_len(
				measure.opt_some_count,
				measure,
			)?
		} else {
			0
		};
		bitmap_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: &'a mut [MaybeUninit<u8>],
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		let bitmap_len = count.div_ceil(8);
		let actual = dst.len();
		let (bitmap_dst, inner_dst) = dst.split_at_mut_checked(bitmap_len).ok_or(
			BinError::InvalidRegionLength {
				expected: bitmap_len,
				actual,
			},
		)?;
		if measure.opt_some_count == 0 {
			Ok(DirectColumnWriter::single(bitmap_dst))
		} else {
			let inner =
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_init_writer(
					inner_dst,
					measure.opt_some_count,
					measure,
				)?;
			Ok(DirectColumnWriter {
				w0: UninitSliceWriter::new(bitmap_dst),
				w1: inner.w0,
				w2: inner.w1,
				all_1byte: inner.all_1byte,
			})
		}
	}

	#[inline]
	fn direct_write_tile<'a, I>(
		writer: &mut DirectColumnWriter<'_>,
		mut values: I,
		tile_len: usize,
	) -> BinResult<()>
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		let mut inner_writer = DirectColumnWriter {
			w0: mem::replace(&mut writer.w1, UninitSliceWriter::empty()),
			w1: mem::replace(&mut writer.w2, UninitSliceWriter::empty()),
			w2: UninitSliceWriter::empty(),
			all_1byte: writer.all_1byte,
		};
		if tile_len == 64 {
			let mut mask_bytes = [0u8; 8];
			for byte_slot in &mut mask_bytes {
				let mut byte = 0u8;
				for bit in 0..8 {
					if let Some(Some(inner)) = values.next() {
						byte |= 1u8 << bit;
						<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_one(
							&mut inner_writer,
							inner,
						)?;
					}
				}
				*byte_slot = byte;
			}
			writer.w0.write_fixed(mask_bytes)?;
		} else {
			let full = tile_len / 8;
			let rem = tile_len % 8;
			for _ in 0..full {
				let mut byte = 0u8;
				for bit in 0..8 {
					if let Some(Some(inner)) = values.next() {
						byte |= 1u8 << bit;
						<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_one(
							&mut inner_writer,
							inner,
						)?;
					}
				}
				writer.w0.write_u8(byte)?;
			}
			if rem > 0 {
				let mut byte = 0u8;
				for bit in 0..rem {
					if let Some(Some(inner)) = values.next() {
						byte |= 1u8 << bit;
						<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_one(
							&mut inner_writer,
							inner,
						)?;
					}
				}
				writer.w0.write_u8(byte)?;
			}
		}
		writer.w1 = inner_writer.w0;
		writer.w2 = inner_writer.w1;
		Ok(())
	}

	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		if count == 0 {
			return Ok(());
		}
		if option_payload_single_pass::<T>() {
			let item_width =
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_measured_len(
					1,
					&DirectColumnMeasure::default(),
				)?;
			let bitmap_len = count.div_ceil(8);
			let bitmap_start = buffer.len();
			buffer.resize(bitmap_start + bitmap_len, 0);
			let full = count / 8;
			let rem = count % 8;
			let mut iter = values;
			for byte_idx in 0..full {
				let mut byte = 0u8;
				for bit in 0..8 {
					if let Some(Some(inner)) = iter.next() {
						byte |= 1u8 << bit;
						if item_width > 0 {
							write_direct_one_to_vec::<T>(inner, item_width, buffer)?;
						}
					}
				}
				buffer[bitmap_start + byte_idx] = byte;
			}
			if rem > 0 {
				let mut byte = 0u8;
				for bit in 0..rem {
					if let Some(Some(inner)) = iter.next() {
						byte |= 1u8 << bit;
						if item_width > 0 {
							write_direct_one_to_vec::<T>(inner, item_width, buffer)?;
						}
					}
				}
				buffer[bitmap_start + full] = byte;
			}
			return Ok(());
		}
		let bitmap_start = buffer.len();
		write_bitmask_iter(values.clone().map(Option::is_some), count, buffer);
		let some_count = count_bitmap_ones(&buffer[bitmap_start..], count);
		if some_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::serialize_column(
				values.filter_map(Option::as_ref),
				some_count,
				buffer,
			)?;
		}
		Ok(())
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> BinResult<usize>
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		if count == 0 {
			return Ok(0);
		}
		let some_count = values.clone().filter(|opt| opt.is_some()).count();
		let payload_len = if some_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len(
				values.filter_map(Option::as_ref),
				some_count,
			)?
		} else {
			0
		};
		count
			.div_ceil(8)
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		if count == 0 {
			return Ok(0);
		}
		let bitmap = &bytes[offset..offset + bitmap_len];
		let some_count = count_bitmap_ones(bitmap, count);
		let payload_offset = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		let payload_len = if some_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
				bytes,
				payload_offset,
				some_count,
			)?
		} else {
			0
		};
		bitmap_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Option<T::DeserTarget>>> {
		deserialize_option_column_with::<T>(reader, count, false)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Option<T::DeserTarget>>> {
		deserialize_option_column_with::<T>(reader, count, true)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count.div_ceil(8))
	}

	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		let bitmap_len = count.div_ceil(8);
		let some_count = values.clone().filter(|opt| opt.is_some()).count();
		if some_count == 0 {
			return bitmap_len;
		}
		let payload_hint =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_size_hint(
				values.filter_map(Option::as_ref),
				some_count,
			);
		bitmap_len.saturating_add(payload_hint)
	}

	fn decode_column_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Option<T::DeserTarget>),
	{
		decode_option_column_into_with::<T, F>(reader, count, false, write_at)
	}

	fn decode_column_par_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Option<T::DeserTarget>),
	{
		decode_option_column_into_with::<T, F>(reader, count, true, write_at)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Option<T::DeserTarget>> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		let bitmap = &bytes[offset..offset + bitmap_len];
		if !read_bit_at(bitmap, index) {
			return Ok(None);
		}
		let some_rank = count_bitmap_ones(bitmap, index);
		let some_count = count_bitmap_ones(bitmap, count);
		let payload_offset = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_element(
			bytes,
			payload_offset,
			some_count,
			some_rank,
		)
		.map(Some)
	}
}

impl<T> SequenceInternalExt<Option<T>> for ColumnarOptionAlgorithm
where
	T: BinSerialize,
{
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const DIRECT_SLOTS: usize =
		1 + <T::SequenceAlgorithm as SequenceInternalExt<T>>::DIRECT_SLOTS;
	const DIRECT_IS_OPTION: bool = true;
}

impl<T> BinarySequenceAlgorithm<Option<T>> for ColumnarOptionAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[Option<T>], buffer: &mut Vec<u8>) -> BinResult<()> {
		if option_payload_single_pass::<T>() {
			let prefix = serialized_len_prefix(values.len())?;
			let bitmap_len = values.len().div_ceil(8);
			buffer.reserve(prefix.saturating_add(bitmap_len));
			write_len(buffer, values.len())?;
			return serialize_option_slice_single_pass(values, buffer);
		}
		let prefix = serialized_len_prefix(values.len())?;
		let min_needed = prefix.saturating_add(values.len().div_ceil(8));
		if buffer.capacity() - buffer.len() < min_needed {
			let hint = <Self as SequenceColumnExt<Option<T>>>::column_size_hint(
				values.iter(),
				values.len(),
			);
			buffer.reserve(prefix.saturating_add(hint));
		}
		write_len(buffer, values.len())?;
		<Self as SequenceColumnExt<Option<T>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		)
	}

	fn serialized_len(values: &[Option<T>]) -> BinResult<usize> {
		let prefix = serialized_len_prefix(values.len())?;
		let col_len = <Self as SequenceColumnExt<Option<T>>>::column_serialized_len(
			values.iter(),
			values.len(),
		)?;
		prefix
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let col_len =
			<Self as SequenceColumnExt<Option<T>>>::column_serialized_len_at(
				bytes, col_offset, count,
			)?;
		prefix_len
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	fn deserialize(
		reader: &mut BinReader<'_>,
	) -> BinResult<Vec<Option<T::DeserTarget>>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<Option<T>>>::deserialize_column(reader, count)
	}

	fn deserialize_par(
		reader: &mut BinReader<'_>,
	) -> BinResult<Vec<Option<T::DeserTarget>>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<Option<T>>>::deserialize_column_par(reader, count)
	}

	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<Option<T::DeserTarget>> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		<Self as SequenceColumnExt<Option<T>>>::deserialize_column_element(
			bytes, col_offset, count, index,
		)
	}
}

#[inline(always)]
const fn option_payload_single_pass<T: BinSerialize>() -> bool {
	<T::SequenceAlgorithm as SequenceColumnExt<T>>::SUPPORTS_DIRECT_ENCODE
		&& <T::SequenceAlgorithm as SequenceColumnExt<T>>::DIRECT_BYTE_ALIGNED
		&& !<T::SequenceAlgorithm as SequenceColumnExt<T>>::DIRECT_NEEDS_MEASURE
		&& <T::SequenceAlgorithm as SequenceInternalExt<T>>::DIRECT_SLOTS == 1
}

#[inline(always)]
fn write_direct_one_to_vec<T: BinSerialize>(
	value: &T,
	item_width: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<()> {
	buffer.reserve(item_width);
	let start = buffer.len();
	let spare = &mut buffer.spare_capacity_mut()[..item_width];
	let mut w = DirectColumnWriter::single(spare);
	<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_one(&mut w, value)?;
	w.finish()?;
	// SAFETY: `w.finish()` verified all `item_width` bytes in `spare` were written.
	unsafe {
		buffer.set_len(start + item_width);
	}
	Ok(())
}

fn serialize_option_slice_single_pass<T: BinSerialize>(
	values: &[Option<T>],
	buffer: &mut Vec<u8>,
) -> BinResult<()> {
	if values.is_empty() {
		return Ok(());
	}
	let item_width =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_measured_len(
			1,
			&DirectColumnMeasure::default(),
		)?;
	let bitmap_len = values.len().div_ceil(8);
	let bitmap_start = buffer.len();
	buffer.resize(bitmap_start + bitmap_len, 0);
	let (chunks, rem) = values.as_chunks::<8>();
	for (byte_idx, chunk) in chunks.iter().enumerate() {
		let mask = u8::from(chunk[0].is_some())
			| (u8::from(chunk[1].is_some()) << 1)
			| (u8::from(chunk[2].is_some()) << 2)
			| (u8::from(chunk[3].is_some()) << 3)
			| (u8::from(chunk[4].is_some()) << 4)
			| (u8::from(chunk[5].is_some()) << 5)
			| (u8::from(chunk[6].is_some()) << 6)
			| (u8::from(chunk[7].is_some()) << 7);
		buffer[bitmap_start + byte_idx] = mask;
		if mask != 0 && item_width > 0 {
			let ones = mask.count_ones() as usize;
			let needed = ones
				.checked_mul(item_width)
				.ok_or(BinError::LengthOverflow(ones as u64))?;
			buffer.reserve(needed);
			let start = buffer.len();
			let spare = &mut buffer.spare_capacity_mut()[..needed];
			let mut w = DirectColumnWriter::single(spare);
			let mut m = mask;
			while m != 0 {
				let bit = m.trailing_zeros() as usize;
				m &= m - 1;
				if let Some(inner) = &chunk[bit] {
					<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_one(
						&mut w, inner,
					)?;
				}
			}
			w.finish()?;
			// SAFETY: `w.finish()` verified all `needed` bytes in `spare` were written.
			unsafe {
				buffer.set_len(start + needed);
			}
		}
	}
	if !rem.is_empty() {
		let mut mask = 0u8;
		for (bit, opt) in rem.iter().enumerate() {
			if let Some(inner) = opt {
				mask |= 1u8 << bit;
				if item_width > 0 {
					write_direct_one_to_vec::<T>(inner, item_width, buffer)?;
				}
			}
		}
		buffer[bitmap_start + chunks.len()] = mask;
	}
	Ok(())
}

fn deserialize_option_column_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
) -> BinResult<Vec<Option<T::DeserTarget>>> {
	let bitmap_len = count.div_ceil(8);
	let bitmap = reader.read_exact(bitmap_len)?;
	if count == 0 {
		return Ok(Vec::new());
	}
	let some_count = count_bitmap_ones(bitmap, count);
	if some_count > 0 {
		if let Some(min_bytes) =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::min_column_bytes(
				some_count,
			) {
			if min_bytes > reader.remaining() {
				return Err(BinError::UnexpectedEof {
					needed: min_bytes,
					remaining: reader.remaining(),
				});
			}
		}
	}
	let mut out: Vec<Option<T::DeserTarget>> = Vec::with_capacity(count);
	out.resize_with(count, || None);
	if some_count == 0 {
		return Ok(out);
	}
	let mut scanner = BitmapSetBitScanner::new(bitmap, count);
	let out_slice = out.as_mut_slice();
	let mut write_some = |_: usize, val: T::DeserTarget| {
		if let Some(row) = scanner.next_set_bit() {
			if let Some(slot) = out_slice.get_mut(row) {
				*slot = Some(val);
			}
		}
	};
	if use_par {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::decode_column_par_into(
			reader,
			some_count,
			&mut write_some,
		)?;
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::decode_column_into(
			reader,
			some_count,
			&mut write_some,
		)?;
	}
	Ok(out)
}

fn decode_option_column_into_with<T, F>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
	mut write_at: F,
) -> BinResult<()>
where
	T: BinSerialize,
	F: FnMut(usize, Option<T::DeserTarget>),
{
	let bitmap_len = count.div_ceil(8);
	let bitmap = reader.read_exact(bitmap_len)?;
	if count == 0 {
		return Ok(());
	}
	let some_count = count_bitmap_ones(bitmap, count);
	if some_count == 0 {
		for idx in 0..count {
			write_at(idx, None);
		}
		return Ok(());
	}
	if let Some(min_bytes) =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::min_column_bytes(some_count)
	{
		if min_bytes > reader.remaining() {
			return Err(BinError::UnexpectedEof {
				needed: min_bytes,
				remaining: reader.remaining(),
			});
		}
	}
	let mut row = 0usize;
	let mut scanner = BitmapSetBitScanner::new(bitmap, count);
	let mut emit_some = |_: usize, val: T::DeserTarget| {
		if let Some(some_row) = scanner.next_set_bit() {
			while row < some_row {
				write_at(row, None);
				row += 1;
			}
			write_at(some_row, Some(val));
			row = some_row + 1;
		}
	};
	if use_par {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::decode_column_par_into(
			reader,
			some_count,
			&mut emit_some,
		)?;
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::decode_column_into(
			reader,
			some_count,
			&mut emit_some,
		)?;
	}
	while row < count {
		write_at(row, None);
		row += 1;
	}
	Ok(())
}

/// Columnar sequence algorithm for `Vec<Result<T, E>>` and `Result<T, E>` columns.
///
/// Stores a bit-packed tag bitmap (`count.div_ceil(8)` bytes, LSB-first, `0` = `Ok`,
/// `1` = `Err`), followed by all `Ok` payloads via `T::SequenceAlgorithm` and all
/// `Err` payloads via `E::SequenceAlgorithm`.
pub struct ColumnarResultAlgorithm;

impl sealed::Sealed for ColumnarResultAlgorithm {}

impl<T, E> SequenceColumnExt<Result<T, E>> for ColumnarResultAlgorithm
where
	T: BinSerialize,
	E: BinSerialize,
{
	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		Result<T, E>: 'a,
		I: Iterator<Item = &'a Result<T, E>> + Clone,
	{
		if count == 0 {
			return Ok(());
		}
		let bitmap_start = buffer.len();
		write_bitmask_iter(values.clone().map(Result::is_err), count, buffer);
		let err_count = count_bitmap_ones(&buffer[bitmap_start..], count);
		let ok_count = count - err_count;
		if ok_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::serialize_column(
				values.clone().filter_map(|r| r.as_ref().ok()),
				ok_count,
				buffer,
			)?;
		}
		if err_count > 0 {
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::serialize_column(
				values.filter_map(|r| r.as_ref().err()),
				err_count,
				buffer,
			)?;
		}
		Ok(())
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> BinResult<usize>
	where
		Result<T, E>: 'a,
		I: Iterator<Item = &'a Result<T, E>> + Clone,
	{
		if count == 0 {
			return Ok(0);
		}
		let err_count = values.clone().filter(|r| r.is_err()).count();
		let ok_count = count - err_count;
		let ok_len = if ok_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len(
				values.clone().filter_map(|r| r.as_ref().ok()),
				ok_count,
			)?
		} else {
			0
		};
		let err_len = if err_count > 0 {
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::column_serialized_len(
				values.filter_map(|r| r.as_ref().err()),
				err_count,
			)?
		} else {
			0
		};
		count
			.div_ceil(8)
			.checked_add(ok_len)
			.and_then(|n| n.checked_add(err_len))
			.ok_or(BinError::LengthOverflow(err_len as u64))
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		if count == 0 {
			return Ok(0);
		}
		let bitmap = &bytes[offset..offset + bitmap_len];
		let err_count = count_bitmap_ones(bitmap, count);
		let ok_count = count - err_count;
		let mut cursor = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		if ok_count > 0 {
			let ok_len =
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
					bytes, cursor, ok_count,
				)?;
			cursor = cursor
				.checked_add(ok_len)
				.ok_or(BinError::LengthOverflow(ok_len as u64))?;
		}
		if err_count > 0 {
			let err_len =
				<E::SequenceAlgorithm as SequenceColumnExt<E>>::column_serialized_len_at(
					bytes, cursor, err_count,
				)?;
			cursor = cursor
				.checked_add(err_len)
				.ok_or(BinError::LengthOverflow(err_len as u64))?;
		}
		Ok(cursor - offset)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
		deserialize_result_column_with::<T, E>(reader, count, false)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
		deserialize_result_column_with::<T, E>(reader, count, true)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count.div_ceil(8))
	}

	#[inline]
	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		Result<T, E>: 'a,
		I: Iterator<Item = &'a Result<T, E>> + Clone,
	{
		count.div_ceil(8)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Result<T::DeserTarget, E::DeserTarget>> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		let bitmap = &bytes[offset..offset + bitmap_len];
		let is_err = read_bit_at(bitmap, index);
		let err_count = count_bitmap_ones(bitmap, count);
		let ok_count = count - err_count;
		let err_before = count_bitmap_ones(bitmap, index);
		let ok_offset = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		if !is_err {
			let ok_rank = index - err_before;
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_element(
				bytes, ok_offset, ok_count, ok_rank,
			)
			.map(Ok)
		} else {
			let ok_len = if ok_count > 0 {
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
					bytes, ok_offset, ok_count,
				)?
			} else {
				0
			};
			let err_offset = ok_offset
				.checked_add(ok_len)
				.ok_or(BinError::LengthOverflow(ok_len as u64))?;
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::deserialize_column_element(
				bytes, err_offset, err_count, err_before,
			)
			.map(Err)
		}
	}
}

impl<T, E> SequenceInternalExt<Result<T, E>> for ColumnarResultAlgorithm
where
	T: BinSerialize,
	E: BinSerialize,
{
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
}

impl<T, E> BinarySequenceAlgorithm<Result<T, E>> for ColumnarResultAlgorithm
where
	T: BinSerialize,
	E: BinSerialize,
{
	fn serialize(values: &[Result<T, E>], buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.reserve(
			serialized_len_prefix(values.len())?
				.saturating_add(values.len().div_ceil(8)),
		);
		write_len(buffer, values.len())?;
		<Self as SequenceColumnExt<Result<T, E>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		)
	}

	fn serialized_len(values: &[Result<T, E>]) -> BinResult<usize> {
		let prefix = serialized_len_prefix(values.len())?;
		let col_len =
			<Self as SequenceColumnExt<Result<T, E>>>::column_serialized_len(
				values.iter(),
				values.len(),
			)?;
		prefix
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let col_len =
			<Self as SequenceColumnExt<Result<T, E>>>::column_serialized_len_at(
				bytes, col_offset, count,
			)?;
		prefix_len
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	fn deserialize(
		reader: &mut BinReader<'_>,
	) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<Result<T, E>>>::deserialize_column(reader, count)
	}

	fn deserialize_par(
		reader: &mut BinReader<'_>,
	) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<Result<T, E>>>::deserialize_column_par(
			reader, count,
		)
	}

	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<Result<T::DeserTarget, E::DeserTarget>> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		<Self as SequenceColumnExt<Result<T, E>>>::deserialize_column_element(
			bytes, col_offset, count, index,
		)
	}
}

fn deserialize_result_column_with<T: BinSerialize, E: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
	let bitmap_len = count.div_ceil(8);
	let bitmap = reader.read_exact(bitmap_len)?;
	if count == 0 {
		return Ok(Vec::new());
	}
	let err_count = count_bitmap_ones(bitmap, count);
	let ok_count = count - err_count;
	let oks = if ok_count == 0 {
		Vec::new()
	} else if use_par {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_par(
			reader, ok_count,
		)?
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column(
			reader, ok_count,
		)?
	};
	let errs = if err_count == 0 {
		Vec::new()
	} else if use_par {
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::deserialize_column_par(
			reader, err_count,
		)?
	} else {
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::deserialize_column(
			reader, err_count,
		)?
	};
	let mut ok_iter = oks.into_iter();
	let mut err_iter = errs.into_iter();
	let mut out = Vec::with_capacity(count);
	for i in 0..count {
		if read_bit_at(bitmap, i) {
			out.push(Err(err_iter.next().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?));
		} else {
			out.push(Ok(ok_iter.next().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?));
		}
	}
	Ok(out)
}

/// Columnar sequence algorithm for `Vec<Vec<T>>` and `Vec<T>` columns.
///
/// Stores all inner element counts upfront (`[len_0 .. len_{count-1}]`) followed
/// by all inner `T` elements flattened into a single `T::SequenceAlgorithm` column.
pub struct ColumnarVecAlgorithm;

fn write_vec_lengths<'a, T: 'a, I>(
	values: I,
	count: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<usize>
where
	I: Iterator<Item = &'a Vec<T>> + Clone,
{
	let mut total_elems = 0usize;
	let mut len_or = 0usize;
	let mut len_min = usize::MAX;
	for v in values.clone() {
		let len = v.len();
		len_or |= len;
		len_min = len_min.min(len);
		total_elems = total_elems
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	if len_or <= 0x3f {
		buffer.reserve(count);
		buffer.extend(values.map(|v| v.len() as u8));
	} else if len_min >= 0x40 && len_or <= 0x3fff {
		buffer.reserve(
			count
				.checked_mul(2)
				.ok_or(BinError::LengthOverflow(count as u64))?,
		);
		buffer.extend(
			values.flat_map(|v| ((v.len() as u16) | (0b01 << 14)).to_be_bytes()),
		);
	} else {
		for v in values {
			write_len(buffer, v.len())?;
		}
	}
	Ok(total_elems)
}

fn scan_vec_lengths<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize)> {
	if count > reader.remaining() {
		return Err(BinError::UnexpectedEof {
			needed: count,
			remaining: reader.remaining(),
		});
	}
	let lengths_start = reader.position();
	let candidate = &reader.bytes()[lengths_start..lengths_start + count];
	if count <= usize::MAX / 64 && candidate.iter().all(|&byte| byte < 0x40) {
		let total_elems: usize =
			candidate.iter().map(|&byte| usize::from(byte)).sum();
		reader.skip(count)?;
		return Ok((candidate, total_elems));
	}
	let mut total_elems = 0usize;
	for _ in 0..count {
		let len = read_len(reader)?;
		total_elems = total_elems
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	let lengths_end = reader.position();
	Ok((&reader.bytes()[lengths_start..lengths_end], total_elems))
}

fn scan_vec_lengths_at(
	bytes: &[u8],
	offset: usize,
	count: usize,
	target_index: Option<usize>,
) -> BinResult<(usize, usize, Option<(usize, usize)>)> {
	ensure_len_at(bytes, offset, count)?;
	let mut cursor = offset;
	let mut total_elems = 0usize;
	let mut target = None;
	for current in 0..count {
		let (len, prefix_len) = read_len_at_with_prefix_len(bytes, cursor)?;
		if target_index == Some(current) {
			target = Some((total_elems, len));
		}
		total_elems = total_elems
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		cursor = cursor
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	}
	Ok((cursor, total_elems, target))
}

impl sealed::Sealed for ColumnarVecAlgorithm {}

impl<T> SequenceColumnExt<Vec<T>> for ColumnarVecAlgorithm
where
	T: BinSerialize,
{
	const SUPPORTS_DIRECT_ENCODE: bool =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::DIRECT_BYTE_ALIGNED
			&& <T::SequenceAlgorithm as SequenceInternalExt<T>>::DIRECT_SLOTS == 1;
	const DIRECT_NEEDS_MEASURE: bool = true;
	const DIRECT_BYTE_ALIGNED: bool = true;

	#[inline(always)]
	fn direct_measure_one(
		value: &Vec<T>,
		measure: &mut DirectColumnMeasure,
	) -> BinResult<()> {
		let len = value.len();
		measure.total_bytes_or_elems = measure
			.total_bytes_or_elems
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		measure.len_or |= len;
		if len > 0x3f {
			let extra = serialized_len_prefix(len)? - 1;
			measure.extra_prefix_bytes = measure
				.extra_prefix_bytes
				.checked_add(extra)
				.ok_or(BinError::LengthOverflow(extra as u64))?;
		}
		Ok(())
	}

	#[inline]
	fn direct_measured_len(
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		let prefixes_len = count
			.checked_add(measure.extra_prefix_bytes)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let payload_len = if measure.total_bytes_or_elems > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_measured_len(
				measure.total_bytes_or_elems,
				&DirectColumnMeasure::default(),
			)?
		} else {
			0
		};
		prefixes_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: &'a mut [MaybeUninit<u8>],
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		let prefixes_len = count
			.checked_add(measure.extra_prefix_bytes)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let actual = dst.len();
		let (len_dst, data_dst) = dst.split_at_mut_checked(prefixes_len).ok_or(
			BinError::InvalidRegionLength {
				expected: prefixes_len,
				actual,
			},
		)?;
		Ok(DirectColumnWriter {
			w0: UninitSliceWriter::new(len_dst),
			w1: UninitSliceWriter::new(data_dst),
			w2: UninitSliceWriter::empty(),
			all_1byte: measure.len_or <= 0x3f,
		})
	}

	#[inline]
	fn direct_write_tile<'a, I>(
		writer: &mut DirectColumnWriter<'_>,
		values: I,
		_tile_len: usize,
	) -> BinResult<()>
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if writer.all_1byte {
			for value in values {
				writer.w0.write_u8(value.len() as u8)?;
				if !value.is_empty() {
					<T::SequenceAlgorithm as SequenceInternalExt<T>>::direct_write_slice(
						&mut writer.w1,
						value.as_slice(),
					)?;
				}
			}
		} else {
			for value in values {
				writer.w0.write_quic_len(value.len())?;
				if !value.is_empty() {
					<T::SequenceAlgorithm as SequenceInternalExt<T>>::direct_write_slice(
						&mut writer.w1,
						value.as_slice(),
					)?;
				}
			}
		}
		Ok(())
	}

	#[inline(always)]
	fn direct_write_one(
		writer: &mut DirectColumnWriter<'_>,
		value: &Vec<T>,
	) -> BinResult<()> {
		if writer.all_1byte {
			writer.w0.write_u8(value.len() as u8)?;
		} else {
			writer.w0.write_quic_len(value.len())?;
		}
		if !value.is_empty() {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::direct_write_slice(
				&mut writer.w1,
				value.as_slice(),
			)?;
		}
		Ok(())
	}

	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if count == 0 {
			return Ok(());
		}
		let total_elems = write_vec_lengths(values.clone(), count, buffer)?;
		if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::serialize_flattened_slices(
				values.map(Vec::as_slice),
				total_elems,
				buffer,
			)?;
		}
		Ok(())
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> BinResult<usize>
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if count == 0 {
			return Ok(0);
		}
		let mut prefixes_len = 0usize;
		let mut total_elems = 0usize;
		for v in values.clone() {
			let prefix = serialized_len_prefix(v.len())?;
			prefixes_len = prefixes_len
				.checked_add(prefix)
				.ok_or(BinError::LengthOverflow(prefix as u64))?;
			total_elems = total_elems
				.checked_add(v.len())
				.ok_or(BinError::LengthOverflow(v.len() as u64))?;
		}
		let payload_len = if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::column_serialized_len_flattened_slices(
				values.map(Vec::as_slice),
				total_elems,
			)?
		} else {
			0
		};
		prefixes_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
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
		let (payload_offset, total_elems, _) =
			scan_vec_lengths_at(bytes, offset, count, None)?;
		let payload_len = if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
				bytes,
				payload_offset,
				total_elems,
			)?
		} else {
			0
		};
		payload_offset
			.checked_add(payload_len)
			.and_then(|end| end.checked_sub(offset))
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		if count == 0 {
			return Ok(Vec::new());
		}
		let (lengths_bytes, total_elems) = scan_vec_lengths(reader, count)?;
		if total_elems == 0 {
			return Ok((0..count).map(|_| Vec::new()).collect());
		}
		<T::SequenceAlgorithm as SequenceInternalExt<T>>::deserialize_flattened_slices(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		if count == 0 {
			return Ok(Vec::new());
		}
		let (lengths_bytes, total_elems) = scan_vec_lengths(reader, count)?;
		if total_elems == 0 {
			return Ok((0..count).map(|_| Vec::new()).collect());
		}
		<T::SequenceAlgorithm as SequenceInternalExt<T>>::deserialize_flattened_slices_par(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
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
			prefixes_len = prefixes_len
				.saturating_add(serialized_len_prefix(v.len()).unwrap_or(8));
			total_elems = total_elems.saturating_add(v.len());
		}
		if total_elems == 0 {
			return prefixes_len;
		}
		let payload_hint = if let Some(width) = T::FIXED_WIDTH {
			total_elems.saturating_mul(width)
		} else {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_size_hint(
				values.flat_map(|v| v.iter()),
				total_elems,
			)
		};
		prefixes_len.saturating_add(payload_hint)
	}

	fn decode_column_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Vec<T::DeserTarget>),
	{
		if count == 0 {
			return Ok(());
		}
		let (lengths_bytes, total_elems) = scan_vec_lengths(reader, count)?;
		if total_elems == 0 {
			for idx in 0..count {
				write_at(idx, Vec::new());
			}
			return Ok(());
		}
		<T::SequenceAlgorithm as SequenceInternalExt<T>>::decode_flattened_slices_into(
			reader,
			lengths_bytes,
			count,
			total_elems,
			write_at,
		)
	}

	fn decode_column_par_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Vec<T::DeserTarget>),
	{
		if count == 0 {
			return Ok(());
		}
		let (lengths_bytes, total_elems) = scan_vec_lengths(reader, count)?;
		if total_elems == 0 {
			for idx in 0..count {
				write_at(idx, Vec::new());
			}
			return Ok(());
		}
		<T::SequenceAlgorithm as SequenceInternalExt<T>>::decode_flattened_slices_par_into(
			reader,
			lengths_bytes,
			count,
			total_elems,
			write_at,
		)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let (payload_offset, total_elems, target) =
			scan_vec_lengths_at(bytes, offset, count, Some(index))?;
		let (elem_start, elem_len) =
			target.ok_or(BinError::IndexOutOfBounds { index, len: count })?;
		if elem_len == 0 {
			return Ok(Vec::new());
		}
		let mut out = Vec::with_capacity(elem_len);
		for i in elem_start..elem_start + elem_len {
			out.push(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_element(
					bytes,
					payload_offset,
					total_elems,
					i,
				)?,
			);
		}
		Ok(out)
	}
}

fn write_vec_lengths_flattened<'a, T: 'a, I>(
	slices: I,
	total_elems: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<usize>
where
	I: Iterator<Item = &'a [Vec<T>]> + Clone,
{
	let mut inner_total = 0usize;
	let mut len_or = 0usize;
	let mut len_min = usize::MAX;
	for slice in slices.clone() {
		for v in slice {
			let len = v.len();
			len_or |= len;
			len_min = len_min.min(len);
			inner_total = inner_total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
	}
	if len_or <= 0x3f {
		buffer.reserve(total_elems);
		for slice in slices {
			buffer.extend(slice.iter().map(|v| v.len() as u8));
		}
	} else if len_min >= 0x40 && len_or <= 0x3fff {
		buffer.reserve(
			total_elems
				.checked_mul(2)
				.ok_or(BinError::LengthOverflow(total_elems as u64))?,
		);
		for slice in slices {
			buffer.extend(
				slice
					.iter()
					.flat_map(|v| ((v.len() as u16) | (0b01 << 14)).to_be_bytes()),
			);
		}
	} else {
		for slice in slices {
			for v in slice {
				write_len(buffer, v.len())?;
			}
		}
	}
	Ok(inner_total)
}

struct OuterVecStreamBuilder<'a, Item, F> {
	lengths_bytes: &'a [u8],
	count: usize,
	fast_1byte: bool,
	len_reader: BinReader<'a>,
	outer_idx: usize,
	cur: Vec<Item>,
	cur_target: usize,
	write_at: F,
	error: Option<BinError>,
}

impl<'a, Item, F> OuterVecStreamBuilder<'a, Item, F>
where
	F: FnMut(usize, Vec<Item>),
{
	#[inline]
	fn new(lengths_bytes: &'a [u8], count: usize, write_at: F) -> Self {
		Self {
			lengths_bytes,
			count,
			fast_1byte: lengths_bytes.len() == count,
			len_reader: BinReader::new(lengths_bytes),
			outer_idx: 0,
			cur: Vec::new(),
			cur_target: 0,
			write_at,
			error: None,
		}
	}

	#[inline]
	fn read_next_outer_len(&mut self) -> BinResult<usize> {
		if self.fast_1byte {
			self.lengths_bytes
				.get(self.outer_idx)
				.copied()
				.map(usize::from)
				.ok_or(BinError::UnexpectedEof {
					needed: self.outer_idx + 1,
					remaining: self.lengths_bytes.len(),
				})
		} else {
			read_len(&mut self.len_reader)
		}
	}

	#[inline]
	fn advance_to_next_nonempty(&mut self) {
		while self.outer_idx < self.count && self.cur_target == 0 {
			match self.read_next_outer_len() {
				Ok(0) => {
					(self.write_at)(self.outer_idx, Vec::new());
					self.outer_idx += 1;
				}
				Ok(len) => {
					self.cur = Vec::with_capacity(len);
					self.cur_target = len;
					return;
				}
				Err(err) => {
					self.error = Some(err);
					return;
				}
			}
		}
	}

	#[inline]
	fn push(&mut self, item: Item) {
		if self.cur_target == 0 {
			self.advance_to_next_nonempty();
			if self.cur_target == 0 {
				return;
			}
		}
		self.cur.push(item);
		if self.cur.len() == self.cur_target {
			let finished = mem::take(&mut self.cur);
			(self.write_at)(self.outer_idx, finished);
			self.outer_idx += 1;
			self.cur_target = 0;
			self.advance_to_next_nonempty();
		}
	}

	#[inline]
	fn finish(mut self) -> BinResult<()> {
		if let Some(err) = self.error {
			return Err(err);
		}
		self.advance_to_next_nonempty();
		if let Some(err) = self.error {
			return Err(err);
		}
		if self.outer_idx != self.count
			|| !self.cur.is_empty()
			|| self.cur_target != 0
		{
			return Err(BinError::UnexpectedEof {
				needed: self.count,
				remaining: self.outer_idx,
			});
		}
		Ok(())
	}
}

impl<T> SequenceInternalExt<Vec<T>> for ColumnarVecAlgorithm
where
	T: BinSerialize,
{
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const DIRECT_SLOTS: usize = 2;

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a [Vec<T>]> + Clone,
	{
		if total_elems == 0 {
			return Ok(());
		}
		let inner_total =
			write_vec_lengths_flattened(slices.clone(), total_elems, buffer)?;
		if inner_total > 0 {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::serialize_flattened_slices(
				slices.flat_map(|slice| slice.iter().map(Vec::as_slice)),
				inner_total,
				buffer,
			)?;
		}
		Ok(())
	}

	fn column_serialized_len_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
	) -> BinResult<usize>
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a [Vec<T>]> + Clone,
	{
		if total_elems == 0 {
			return Ok(0);
		}
		let mut prefixes_len = 0usize;
		let mut inner_total = 0usize;
		for slice in slices.clone() {
			for v in slice {
				let prefix = serialized_len_prefix(v.len())?;
				prefixes_len = prefixes_len
					.checked_add(prefix)
					.ok_or(BinError::LengthOverflow(prefix as u64))?;
				inner_total = inner_total
					.checked_add(v.len())
					.ok_or(BinError::LengthOverflow(v.len() as u64))?;
			}
		}
		let payload_len = if inner_total > 0 {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::column_serialized_len_flattened_slices(
				slices.flat_map(|slice| slice.iter().map(Vec::as_slice)),
				inner_total,
			)?
		} else {
			0
		};
		prefixes_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	fn deserialize_flattened_slices(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<Vec<T::DeserTarget>>>> {
		let mut out = Vec::with_capacity(count);
		<Self as SequenceInternalExt<Vec<T>>>::decode_flattened_slices_into(
			reader,
			lengths_bytes,
			count,
			total_elems,
			|_, val| out.push(val),
		)?;
		Ok(out)
	}

	fn deserialize_flattened_slices_par(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<Vec<T::DeserTarget>>>> {
		let mut out = Vec::with_capacity(count);
		<Self as SequenceInternalExt<Vec<T>>>::decode_flattened_slices_par_into(
			reader,
			lengths_bytes,
			count,
			total_elems,
			|_, val| out.push(val),
		)?;
		Ok(out)
	}

	fn decode_flattened_slices_into<F>(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Vec<Vec<T::DeserTarget>>),
	{
		let (inner_lengths, inner_total) = scan_vec_lengths(reader, total_elems)?;
		if inner_total == 0 {
			let fast_1byte = lengths_bytes.len() == count;
			let mut outer_reader = BinReader::new(lengths_bytes);
			for idx in 0..count {
				let outer_len = if fast_1byte {
					usize::from(lengths_bytes[idx])
				} else {
					read_len(&mut outer_reader)?
				};
				write_at(idx, (0..outer_len).map(|_| Vec::new()).collect());
			}
			return Ok(());
		}
		let mut builder = OuterVecStreamBuilder::new(lengths_bytes, count, write_at);
		<T::SequenceAlgorithm as SequenceInternalExt<T>>::decode_flattened_slices_into(
			reader,
			inner_lengths,
			total_elems,
			inner_total,
			|_, val| builder.push(val),
		)?;
		builder.finish()
	}

	fn decode_flattened_slices_par_into<F>(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, Vec<Vec<T::DeserTarget>>),
	{
		let (inner_lengths, inner_total) = scan_vec_lengths(reader, total_elems)?;
		if inner_total == 0 {
			let fast_1byte = lengths_bytes.len() == count;
			let mut outer_reader = BinReader::new(lengths_bytes);
			for idx in 0..count {
				let outer_len = if fast_1byte {
					usize::from(lengths_bytes[idx])
				} else {
					read_len(&mut outer_reader)?
				};
				write_at(idx, (0..outer_len).map(|_| Vec::new()).collect());
			}
			return Ok(());
		}
		let mut builder = OuterVecStreamBuilder::new(lengths_bytes, count, write_at);
		<T::SequenceAlgorithm as SequenceInternalExt<T>>::decode_flattened_slices_par_into(
			reader,
			inner_lengths,
			total_elems,
			inner_total,
			|_, val| builder.push(val),
		)?;
		builder.finish()
	}
}

impl<T> BinarySequenceAlgorithm<Vec<T>> for ColumnarVecAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[Vec<T>], buffer: &mut Vec<u8>) -> BinResult<()> {
		let prefix = serialized_len_prefix(values.len())?;
		let min_needed = prefix.saturating_add(values.len());
		if buffer.capacity() - buffer.len() < min_needed {
			let hint = <Self as SequenceColumnExt<Vec<T>>>::column_size_hint(
				values.iter(),
				values.len(),
			);
			buffer.reserve(prefix.saturating_add(hint));
		}
		write_len(buffer, values.len())?;
		<Self as SequenceColumnExt<Vec<T>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		)
	}

	fn serialized_len(values: &[Vec<T>]) -> BinResult<usize> {
		let prefix = serialized_len_prefix(values.len())?;
		let col_len = <Self as SequenceColumnExt<Vec<T>>>::column_serialized_len(
			values.iter(),
			values.len(),
		)?;
		prefix
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let col_len = <Self as SequenceColumnExt<Vec<T>>>::column_serialized_len_at(
			bytes, col_offset, count,
		)?;
		prefix_len
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	fn deserialize(
		reader: &mut BinReader<'_>,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<Vec<T>>>::deserialize_column(reader, count)
	}

	fn deserialize_par(
		reader: &mut BinReader<'_>,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<Vec<T>>>::deserialize_column_par(reader, count)
	}

	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		<Self as SequenceColumnExt<Vec<T>>>::deserialize_column_element(
			bytes, col_offset, count, index,
		)
	}
}

/// Columnar sequence algorithm for derived non-fixed structs, derived enums,
/// and tuples implementing [`ColumnarSequence`].
pub struct ColumnarSequenceAlgorithm;

impl sealed::Sealed for ColumnarSequenceAlgorithm {}

impl<T> SequenceColumnExt<T> for ColumnarSequenceAlgorithm
where
	T: ColumnarSequence,
{
	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if count == 0 {
			return Ok(());
		}
		let mut refs = Vec::with_capacity(count);
		refs.extend(values);
		T::serialize_column_refs(&refs, buffer)
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> BinResult<usize>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if count == 0 {
			return Ok(0);
		}
		let mut refs = Vec::with_capacity(count);
		refs.extend(values);
		T::column_serialized_len_refs(&refs)
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		ensure_len_at(bytes, offset, 0)?;
		ensure_collection_len::<T::DeserTarget>(
			count,
			bytes.len() - offset,
			const {
				if T::HAS_ZERO_WIRE_WIDTH {
					Some(0)
				} else {
					None
				}
			},
			0,
		)?;
		if count == 0 {
			return Ok(0);
		}
		T::column_serialized_len_at(bytes, offset, count)
	}

	#[inline]
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		ensure_collection_len::<T::DeserTarget>(
			count,
			reader.remaining(),
			const {
				if T::HAS_ZERO_WIRE_WIDTH {
					Some(0)
				} else {
					None
				}
			},
			0,
		)?;
		if count == 0 {
			return Ok(Vec::new());
		}
		T::deserialize_column(reader, count)
	}

	#[inline]
	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		ensure_collection_len::<T::DeserTarget>(
			count,
			reader.remaining(),
			const {
				if T::HAS_ZERO_WIRE_WIDTH {
					Some(0)
				} else {
					None
				}
			},
			0,
		)?;
		if count == 0 {
			return Ok(Vec::new());
		}
		T::deserialize_column_par(reader, count)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		T::min_column_bytes(count)
	}

	#[inline]
	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		T::min_column_bytes(count).unwrap_or(usize::MAX)
	}

	#[inline]
	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		ensure_len_at(bytes, offset, 0)?;
		ensure_collection_len::<T::DeserTarget>(
			count,
			bytes.len() - offset,
			const {
				if T::HAS_ZERO_WIRE_WIDTH {
					Some(0)
				} else {
					None
				}
			},
			0,
		)?;
		T::deserialize_column_element(bytes, offset, count, index)
	}
}

impl<T> SequenceInternalExt<T> for ColumnarSequenceAlgorithm
where
	T: ColumnarSequence,
{
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

	#[inline]
	fn serialize_refs(values: &[&T], buffer: &mut Vec<u8>) -> BinResult<()> {
		if !values.is_empty() {
			T::serialize_column_refs(values, buffer)?;
		}
		Ok(())
	}

	#[inline]
	fn column_serialized_len_refs(values: &[&T]) -> BinResult<usize> {
		if values.is_empty() {
			Ok(0)
		} else {
			T::column_serialized_len_refs(values)
		}
	}
}

impl<T> BinarySequenceAlgorithm<T> for ColumnarSequenceAlgorithm
where
	T: ColumnarSequence,
{
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) -> BinResult<()> {
		T::serialize_slice_with_len(values, buffer)
	}

	#[inline]
	fn serialized_len(values: &[T]) -> BinResult<usize> {
		let col_len = if values.is_empty() {
			0
		} else {
			T::column_serialized_len_slice(values)?
		};
		serialized_len_prefix(values.len())?
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let col_len = <Self as SequenceColumnExt<T>>::column_serialized_len_at(
			bytes, col_offset, count,
		)?;
		prefix_len
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<T>>::deserialize_column(reader, count)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<T>>::deserialize_column_par(reader, count)
	}

	#[inline]
	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		<Self as SequenceColumnExt<T>>::deserialize_column_element(
			bytes, col_offset, count, index,
		)
	}
}

/// Zero-allocation columnar sequence algorithm for unit-only derived enums.
///
/// Encodes dense variant tags directly from an iterator without materializing a
/// temporary `&T` slice:
/// - `1` variant: 0 bytes
/// - `2` variants: bit-packed (`count.div_ceil(8)` bytes, LSB-first)
/// - `3..=256` variants: 1 `u8` per element
/// - `257..=65_536` variants: 1 `u16` LE per element
/// - `> 65_536` variants: 1 `u32` LE per element
pub struct UnitEnumSequenceAlgorithm;

impl sealed::Sealed for UnitEnumSequenceAlgorithm {}

#[inline(always)]
const fn unit_enum_variant_count<T: UnitEnumColumn>() -> usize {
	const {
		assert!(
			T::VARIANT_COUNT >= 1,
			"UnitEnumColumn requires at least one variant"
		);
		T::VARIANT_COUNT
	}
}

#[inline(always)]
const fn unit_enum_byte_aligned_tag_width<T: UnitEnumColumn>() -> BinResult<usize> {
	const {
		match unit_enum_variant_count::<T>() {
			1 => Ok(0),
			2 => Err(BinError::InvalidValue {
				type_name: "UnitEnumSequenceAlgorithm",
				detail: "2-variant unit enum is bit-packed, not byte-aligned",
			}),
			3..=256 => Ok(1),
			257..=65_536 => Ok(2),
			_ => Ok(4),
		}
	}
}

#[inline]
const fn unit_enum_tag_bytes(variant_count: usize, count: usize) -> Option<usize> {
	match variant_count {
		0 | 1 => Some(0),
		2 => Some(count.div_ceil(8)),
		3..=256 => Some(count),
		257..=65_536 => count.checked_mul(2),
		_ => count.checked_mul(4),
	}
}

#[cold]
#[inline(never)]
fn find_invalid_u8_enum_tag<T: UnitEnumColumn>(
	bytes: &[u8],
	max_v: usize,
) -> BinError {
	let tag = bytes
		.iter()
		.copied()
		.find(|&b| usize::from(b) >= max_v)
		.map_or(max_v as u32, u32::from);
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag,
	}
}

#[inline]
fn validate_u8_enum_tags<T: UnitEnumColumn>(bytes: &[u8]) -> BinResult<()> {
	let max_v = unit_enum_variant_count::<T>();
	if max_v >= 256 {
		return Ok(());
	}
	let max_seen = bytes.iter().copied().fold(0u8, u8::max);
	if usize::from(max_seen) >= max_v {
		return Err(find_invalid_u8_enum_tag::<T>(bytes, max_v));
	}
	Ok(())
}

#[cold]
#[inline(never)]
fn find_invalid_u16_enum_tag<T: UnitEnumColumn>(
	bytes: &[u8],
	max_v: usize,
) -> BinError {
	let (chunks, _) = bytes.as_chunks::<2>();
	let tag = chunks
		.iter()
		.map(|&c| u16::from_le_bytes(c))
		.find(|&t| usize::from(t) >= max_v)
		.map_or(max_v as u32, u32::from);
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag,
	}
}

#[inline]
fn validate_u16_enum_tags<T: UnitEnumColumn>(bytes: &[u8]) -> BinResult<()> {
	let max_v = unit_enum_variant_count::<T>();
	if max_v >= 65_536 {
		return Ok(());
	}
	let (chunks, _) = bytes.as_chunks::<2>();
	let max_seen = chunks
		.iter()
		.fold(0u16, |acc, &c| acc.max(u16::from_le_bytes(c)));
	if usize::from(max_seen) >= max_v {
		return Err(find_invalid_u16_enum_tag::<T>(bytes, max_v));
	}
	Ok(())
}

#[cold]
#[inline(never)]
fn find_invalid_u32_enum_tag<T: UnitEnumColumn>(
	bytes: &[u8],
	max_v: usize,
) -> BinError {
	let (chunks, _) = bytes.as_chunks::<4>();
	let tag = chunks
		.iter()
		.map(|&c| u32::from_le_bytes(c))
		.find(|&t| (t as usize) >= max_v)
		.unwrap_or(max_v as u32);
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag,
	}
}

#[inline]
fn validate_u32_enum_tags<T: UnitEnumColumn>(bytes: &[u8]) -> BinResult<()> {
	let max_v = unit_enum_variant_count::<T>();
	let (chunks, _) = bytes.as_chunks::<4>();
	let max_seen = chunks
		.iter()
		.fold(0u32, |acc, &c| acc.max(u32::from_le_bytes(c)));
	if (max_seen as usize) >= max_v {
		return Err(find_invalid_u32_enum_tag::<T>(bytes, max_v));
	}
	Ok(())
}

impl<T> SequenceColumnExt<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = T::VARIANT_COUNT != 2;

	#[inline]
	fn direct_measured_len(
		count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		unit_enum_tag_bytes(unit_enum_variant_count::<T>(), count)
			.ok_or(BinError::LengthOverflow(count as u64))
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: &'a mut [MaybeUninit<u8>],
		_count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		Ok(DirectColumnWriter::single(dst))
	}

	#[inline]
	fn direct_write_tile<'a, I>(
		writer: &mut DirectColumnWriter<'_>,
		values: I,
		tile_len: usize,
	) -> BinResult<()>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		match unit_enum_variant_count::<T>() {
			1 => {}
			2 => {
				writer.w0.write_bitmask_tile(
					values.map(|v| v.to_dense_tag() == 1),
					tile_len,
				)?;
			}
			3..=256 => {
				let dst = writer.w0.take_uninit(tile_len)?;
				for (slot, value) in dst.iter_mut().zip(values) {
					slot.write(value.to_dense_tag() as u8);
				}
			}
			257..=65_536 => {
				for value in values {
					writer
						.w0
						.write_fixed((value.to_dense_tag() as u16).to_le_bytes())?;
				}
			}
			_ => {
				for value in values {
					writer
						.w0
						.write_fixed((value.to_dense_tag() as u32).to_le_bytes())?;
				}
			}
		}
		Ok(())
	}

	#[inline]
	fn direct_write_one(
		writer: &mut DirectColumnWriter<'_>,
		value: &T,
	) -> BinResult<()> {
		match unit_enum_byte_aligned_tag_width::<T>()? {
			0 => Ok(()),
			1 => writer.w0.write_u8(value.to_dense_tag() as u8),
			2 => writer
				.w0
				.write_fixed((value.to_dense_tag() as u16).to_le_bytes()),
			_ => writer
				.w0
				.write_fixed((value.to_dense_tag() as u32).to_le_bytes()),
		}
	}

	#[inline]
	fn serialize_column<'a, I>(
		values: I,
		count: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		let variant_count = unit_enum_variant_count::<T>();
		if count == 0 {
			return Ok(());
		}
		match variant_count {
			1 => {}
			2 => {
				write_bitmask_iter(
					values.map(|value| value.to_dense_tag() == 1),
					count,
					buffer,
				);
			}
			3..=256 => {
				buffer.reserve(count);
				buffer.extend(values.map(|value| value.to_dense_tag() as u8));
			}
			257..=65_536 => {
				let byte_len = count
					.checked_mul(2)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				buffer.reserve(byte_len);
				buffer.extend(
					values.flat_map(|value| {
						(value.to_dense_tag() as u16).to_le_bytes()
					}),
				);
			}
			_ => {
				let byte_len = count
					.checked_mul(4)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				buffer.reserve(byte_len);
				buffer.extend(
					values.flat_map(|value| {
						(value.to_dense_tag() as u32).to_le_bytes()
					}),
				);
			}
		}
		Ok(())
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> BinResult<usize>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		unit_enum_tag_bytes(unit_enum_variant_count::<T>(), count)
			.ok_or(BinError::LengthOverflow(count as u64))
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		unit_enum_tag_bytes(unit_enum_variant_count::<T>(), count)
	}

	#[inline]
	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		unit_enum_tag_bytes(unit_enum_variant_count::<T>(), count)
			.unwrap_or(usize::MAX)
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let max_v = unit_enum_variant_count::<T>();
		ensure_len_at(bytes, offset, 0)?;
		if count == 0 {
			return Ok(0);
		}
		match max_v {
			1 => {
				ensure_collection_len::<T>(count, bytes.len() - offset, Some(0), 0)?;
				Ok(0)
			}
			2 => {
				let byte_len = count.div_ceil(8);
				ensure_len_at(bytes, offset, byte_len)?;
				Ok(byte_len)
			}
			3..=256 => {
				ensure_len_at(bytes, offset, count)?;
				validate_u8_enum_tags::<T>(&bytes[offset..offset + count])?;
				Ok(count)
			}
			257..=65_536 => {
				let byte_len = count
					.checked_mul(2)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				ensure_len_at(bytes, offset, byte_len)?;
				validate_u16_enum_tags::<T>(&bytes[offset..offset + byte_len])?;
				Ok(byte_len)
			}
			_ => {
				let byte_len = count
					.checked_mul(4)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				ensure_len_at(bytes, offset, byte_len)?;
				validate_u32_enum_tags::<T>(&bytes[offset..offset + byte_len])?;
				Ok(byte_len)
			}
		}
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T>> {
		let max_v = unit_enum_variant_count::<T>();
		if count == 0 {
			return Ok(Vec::new());
		}
		match max_v {
			1 => {
				ensure_collection_len::<T>(count, reader.remaining(), Some(0), 0)?;
				Ok((0..count).map(|_| T::from_dense_tag_or_first(0)).collect())
			}
			2 => {
				let byte_len = count.div_ceil(8);
				let bytes = reader.read_exact(byte_len)?;
				let full = count / 8;
				let rem = count % 8;
				let mut out = Vec::with_capacity(count);
				for &byte in &bytes[..full] {
					let table = UNPACK_BOOL_TABLE[usize::from(byte)];
					out.extend(
						table
							.into_iter()
							.map(|bit| T::from_dense_tag_or_first(usize::from(bit))),
					);
				}
				if rem > 0 {
					let table = UNPACK_BOOL_TABLE[usize::from(bytes[full])];
					out.extend(
						table[..rem]
							.iter()
							.map(|&bit| T::from_dense_tag_or_first(usize::from(bit))),
					);
				}
				Ok(out)
			}
			3..=256 => {
				let bytes = reader.read_exact(count)?;
				validate_u8_enum_tags::<T>(bytes)?;
				Ok(bytes
					.iter()
					.map(|&b| T::from_dense_tag_or_first(usize::from(b)))
					.collect())
			}
			257..=65_536 => {
				let byte_len = count
					.checked_mul(2)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				let bytes = reader.read_exact(byte_len)?;
				validate_u16_enum_tags::<T>(bytes)?;
				let (chunks, _) = bytes.as_chunks::<2>();
				Ok(chunks
					.iter()
					.map(|&c| {
						T::from_dense_tag_or_first(usize::from(u16::from_le_bytes(c)))
					})
					.collect())
			}
			_ => {
				let byte_len = count
					.checked_mul(4)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				let bytes = reader.read_exact(byte_len)?;
				validate_u32_enum_tags::<T>(bytes)?;
				let (chunks, _) = bytes.as_chunks::<4>();
				Ok(chunks
					.iter()
					.map(|&c| {
						T::from_dense_tag_or_first(u32::from_le_bytes(c) as usize)
					})
					.collect())
			}
		}
	}

	fn decode_column_into<F>(
		reader: &mut BinReader<'_>,
		count: usize,
		mut write_at: F,
	) -> BinResult<()>
	where
		F: FnMut(usize, T),
	{
		let max_v = unit_enum_variant_count::<T>();
		if count == 0 {
			return Ok(());
		}
		match max_v {
			1 => {
				ensure_collection_len::<T>(count, reader.remaining(), Some(0), 0)?;
				for idx in 0..count {
					write_at(idx, T::from_dense_tag_or_first(0));
				}
				Ok(())
			}
			2 => {
				let byte_len = count.div_ceil(8);
				let bytes = reader.read_exact(byte_len)?;
				let full = count / 8;
				let rem = count % 8;
				for (chunk_idx, &byte) in bytes[..full].iter().enumerate() {
					let base = chunk_idx * 8;
					let table = UNPACK_BOOL_TABLE[usize::from(byte)];
					for bit in 0..8 {
						write_at(
							base + bit,
							T::from_dense_tag_or_first(usize::from(table[bit])),
						);
					}
				}
				if rem > 0 {
					let base = full * 8;
					let table = UNPACK_BOOL_TABLE[usize::from(bytes[full])];
					for bit in 0..rem {
						write_at(
							base + bit,
							T::from_dense_tag_or_first(usize::from(table[bit])),
						);
					}
				}
				Ok(())
			}
			3..=256 => {
				let bytes = reader.read_exact(count)?;
				validate_u8_enum_tags::<T>(bytes)?;
				for (idx, &b) in bytes.iter().enumerate() {
					write_at(idx, T::from_dense_tag_or_first(usize::from(b)));
				}
				Ok(())
			}
			257..=65_536 => {
				let byte_len = count
					.checked_mul(2)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				let bytes = reader.read_exact(byte_len)?;
				validate_u16_enum_tags::<T>(bytes)?;
				let (chunks, _) = bytes.as_chunks::<2>();
				for (idx, &c) in chunks.iter().enumerate() {
					write_at(
						idx,
						T::from_dense_tag_or_first(usize::from(u16::from_le_bytes(
							c,
						))),
					);
				}
				Ok(())
			}
			_ => {
				let byte_len = count
					.checked_mul(4)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				let bytes = reader.read_exact(byte_len)?;
				validate_u32_enum_tags::<T>(bytes)?;
				let (chunks, _) = bytes.as_chunks::<4>();
				for (idx, &c) in chunks.iter().enumerate() {
					write_at(
						idx,
						T::from_dense_tag_or_first(u32::from_le_bytes(c) as usize),
					);
				}
				Ok(())
			}
		}
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T> {
		let max_v = unit_enum_variant_count::<T>();
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		match max_v {
			1 => {
				ensure_len_at(bytes, offset, 0)?;
				ensure_collection_len::<T>(count, bytes.len() - offset, Some(0), 0)?;
				T::from_dense_tag(0).ok_or_else(|| BinError::InvalidEnumTag {
					type_name: std::any::type_name::<T>(),
					tag: 0,
				})
			}
			2 => {
				let byte_len = count.div_ceil(8);
				ensure_len_at(bytes, offset, byte_len)?;
				let bit = read_bit_at(&bytes[offset..offset + byte_len], index);
				let tag = usize::from(bit);
				T::from_dense_tag(tag).ok_or_else(|| BinError::InvalidEnumTag {
					type_name: std::any::type_name::<T>(),
					tag: tag as u32,
				})
			}
			3..=256 => {
				ensure_len_at(bytes, offset, count)?;
				let b = bytes[offset + index];
				T::from_dense_tag(usize::from(b)).ok_or_else(|| {
					BinError::InvalidEnumTag {
						type_name: std::any::type_name::<T>(),
						tag: u32::from(b),
					}
				})
			}
			257..=65_536 => {
				let byte_len = count
					.checked_mul(2)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				ensure_len_at(bytes, offset, byte_len)?;
				let pos = offset + index * 2;
				let t = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
				T::from_dense_tag(usize::from(t)).ok_or_else(|| {
					BinError::InvalidEnumTag {
						type_name: std::any::type_name::<T>(),
						tag: u32::from(t),
					}
				})
			}
			_ => {
				let byte_len = count
					.checked_mul(4)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				ensure_len_at(bytes, offset, byte_len)?;
				let pos = offset + index * 4;
				let t = u32::from_le_bytes([
					bytes[pos],
					bytes[pos + 1],
					bytes[pos + 2],
					bytes[pos + 3],
				]);
				T::from_dense_tag(t as usize).ok_or_else(|| {
					BinError::InvalidEnumTag {
						type_name: std::any::type_name::<T>(),
						tag: t,
					}
				})
			}
		}
	}
}

impl<T> SequenceInternalExt<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const DIRECT_SLOTS: usize = 1;

	#[inline]
	fn direct_write_slice(
		writer: &mut UninitSliceWriter<'_>,
		values: &[T],
	) -> BinResult<()> {
		match unit_enum_byte_aligned_tag_width::<T>()? {
			0 => {}
			1 => {
				for value in values {
					writer.write_u8(value.to_dense_tag() as u8)?;
				}
			}
			2 => {
				for value in values {
					writer
						.write_fixed((value.to_dense_tag() as u16).to_le_bytes())?;
				}
			}
			_ => {
				for value in values {
					writer
						.write_fixed((value.to_dense_tag() as u32).to_le_bytes())?;
				}
			}
		}
		Ok(())
	}

	#[inline]
	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		<Self as SequenceColumnExt<T>>::serialize_column(
			slices.flat_map(|slice| slice.iter()),
			total_elems,
			buffer,
		)
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> BinResult<usize>
	where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		unit_enum_tag_bytes(unit_enum_variant_count::<T>(), total_elems)
			.ok_or(BinError::LengthOverflow(total_elems as u64))
	}
}

impl<T> BinarySequenceAlgorithm<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) -> BinResult<()> {
		let tag_bytes =
			unit_enum_tag_bytes(unit_enum_variant_count::<T>(), values.len())
				.ok_or(BinError::LengthOverflow(values.len() as u64))?;
		let total = serialized_len_prefix(values.len())?
			.checked_add(tag_bytes)
			.ok_or(BinError::LengthOverflow(tag_bytes as u64))?;
		buffer.reserve(total);
		write_len(buffer, values.len())?;
		if !values.is_empty() {
			<Self as SequenceColumnExt<T>>::serialize_column(
				values.iter(),
				values.len(),
				buffer,
			)?;
		}
		Ok(())
	}

	#[inline]
	fn serialized_len(values: &[T]) -> BinResult<usize> {
		let tag_bytes =
			unit_enum_tag_bytes(unit_enum_variant_count::<T>(), values.len())
				.ok_or(BinError::LengthOverflow(values.len() as u64))?;
		serialized_len_prefix(values.len())?
			.checked_add(tag_bytes)
			.ok_or(BinError::LengthOverflow(tag_bytes as u64))
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let col_len = <Self as SequenceColumnExt<T>>::column_serialized_len_at(
			bytes, col_offset, count,
		)?;
		prefix_len
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T>> {
		let count = read_len(reader)?;
		<Self as SequenceColumnExt<T>>::deserialize_column(reader, count)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T>> {
		<Self as BinarySequenceAlgorithm<T>>::deserialize(reader)
	}

	#[inline]
	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		<Self as SequenceColumnExt<T>>::deserialize_column_element(
			bytes, col_offset, count, index,
		)
	}
}
