use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor,
	ColumnarSequence, DirectColumnMeasure, DirectColumnWriter, OutputRegion,
	SequenceColumnExt, SliceWriter, UnitEnumColumn, VecDequeCursor, advance_by_value,
	append_atomic, append_reserved_vec, decode_column_cursor_par,
	decode_region_via_deserialize, encode_region_via_serialize,
	sealed::{self, SequenceInternalExt},
};
use crate::error::{BinError, BinResult};
use crate::format::{
	MAX_QUIC_LEN, bounded_capacity_for, ensure_collection_len, ensure_len_at,
	read_len, read_len_at_with_prefix_len, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

use std::mem;
use std::ops::Range;

#[inline(always)]
const fn require_fixed_width<T: BinSerialize>() -> usize {
	const {
		match T::FIXED_WIDTH {
			Some(width) => width,
			None => panic!("fixed algorithm used for variable-width type"),
		}
	}
}

#[inline]
fn try_init_array<T, E, const N: usize>(
	mut init: impl FnMut(usize) -> Result<T, E>,
) -> Result<[T; N], E> {
	let mut arr = [const { None }; N];
	for (index, slot) in arr.iter_mut().enumerate() {
		*slot = Some(init(index)?);
	}
	Ok(arr.map(Option::unwrap))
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
	type Cursor<'a> = VecDequeCursor<T::DeserTarget>;
	const IS_ZERO_WIRE_WIDTH: bool = matches!(T::FIXED_WIDTH, Some(0));

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(VecDequeCursor(
			<Self as SequenceColumnExt<T>>::deserialize_column(reader, count)?.into(),
		))
	}

	#[inline]
	fn open_cursor_par<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(VecDequeCursor(
			<Self as SequenceColumnExt<T>>::deserialize_column_par(reader, count)?
				.into(),
		))
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		if matches!(T::FIXED_WIDTH, Some(0)) {
			crate::check_zero_width_collection_len::<T::DeserTarget>(count)?;
		}
		let skip = |reader: &mut BinReader<'_>, n| {
			let size = <Self as SequenceColumnExt<T>>::column_serialized_len_at(
				reader.bytes(),
				reader.position(),
				n,
			)?;
			reader.skip(size)
		};
		skip(reader, range.start)?;
		let rows = crate::api::deserialize_column_scanning::<T>(reader, range.len())?;
		skip(reader, count - range.end)?;
		Ok(VecDequeCursor(rows.into()))
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		crate::api::deserialize_column_scanning_par::<T>(reader, count)
	}

	fn deserialize_column_range(
		bytes: &[u8],
		offset: usize,
		count: usize,
		start: usize,
		len: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		crate::api::deserialize_column_range_scanning::<T>(
			bytes, offset, count, start, len,
		)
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
		if <Self as SequenceColumnExt<T>>::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(values.len(), 0, Some(0), 0)?;
		}
		let prefix = serialized_len_prefix(values.len())?;
		// A sample can be dominated by a single outlier. Only reserve exact
		// fixed sizes or a bounded initial estimate for variable-width items.
		let payload = match T::FIXED_WIDTH {
			Some(width) => values
				.len()
				.checked_mul(width)
				.ok_or(BinError::LengthOverflow(values.len() as u64))?,
			None => values
				.len()
				.saturating_mul(mem::size_of::<T>().min(8))
				.min(crate::format::MAX_PREALLOC_BYTES),
		};
		buffer.reserve(
			prefix
				.checked_add(payload)
				.ok_or(BinError::LengthOverflow(payload as u64))?,
		);
		append_atomic(buffer, |buffer| {
			write_len(buffer, values.len())?;
			<Self as SequenceColumnExt<T>>::serialize_column(
				values.iter(),
				values.len(),
				buffer,
			)
		})
	}
}

/// The sequence algorithm for values whose serialization has a known fixed
/// width.
///
/// Encodes a canonical QUIC element count followed by tightly packed fixed-width
/// regions, and validates the complete payload length before decoding any
/// element.
pub struct FixedSequenceAlgorithm;

impl sealed::Sealed for FixedSequenceAlgorithm {}

#[inline]
fn write_fixed_regions<'a, T: BinSerialize + 'a>(
	writer: &mut SliceWriter<'_>,
	values: impl Iterator<Item = &'a T>,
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
		let mut tmp = vec![0u8; width];
		for value in values {
			value.encode_region(&mut tmp)?;
			writer.write_bytes(&tmp)?;
		}
	}
	Ok(())
}

#[inline]
fn decode_fixed_region_par<T: BinSerialize>(
	region: &[u8],
) -> BinResult<T::DeserTarget> {
	let mut elem_reader = BinReader::new(region);
	let value = T::deserialize_par(&mut elem_reader)?;
	if !elem_reader.is_empty() {
		return Err(BinError::InvalidRegionLength {
			expected: elem_reader.position(),
			actual: region.len(),
		});
	}
	Ok(value)
}

#[inline(never)]
fn deserialize_fixed_column_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	mut decode: impl FnMut(&[u8]) -> BinResult<T::DeserTarget>,
) -> BinResult<Vec<T::DeserTarget>> {
	let width = require_fixed_width::<T>();
	let payload_len = count
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(count as u64))?;
	let bytes = reader.read_exact(payload_len)?;
	if width == 0 {
		let mut items =
			Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(count, 0));
		for _ in 0..count {
			items.push(decode(&[])?);
		}
		return Ok(items);
	}
	let mut items = Vec::with_capacity(count);
	for region in bytes.chunks_exact(width) {
		let value = decode(region)?;
		if items.len() == items.capacity() {
			return Err(BinError::LengthOverflow(count as u64));
		}
		items.push(value);
	}
	Ok(items)
}

#[doc(hidden)]
pub struct FixedCursor<'a, T> {
	bytes: &'a [u8],
	use_par: bool,
	_marker: std::marker::PhantomData<fn() -> T>,
}

impl<T: BinSerialize> ColumnCursor for FixedCursor<'_, T> {
	type Item = T::DeserTarget;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<T::DeserTarget> {
		let width = require_fixed_width::<T>();
		let slice = if width == 0 {
			&[]
		} else {
			let Some((head, tail)) = self.bytes.split_at_checked(width) else {
				return Err(BinError::UnexpectedEof {
					needed: width,
					remaining: self.bytes.len(),
				});
			};
			self.bytes = tail;
			head
		};
		if self.use_par {
			decode_fixed_region_par::<T>(slice)
		} else {
			T::decode_region(slice)
		}
	}

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let width = require_fixed_width::<T>();
		if width == 0 {
			return Ok((
				Self {
					bytes: &[],
					use_par: self.use_par,
					_marker: std::marker::PhantomData,
				},
				Self {
					bytes: &[],
					use_par: self.use_par,
					_marker: std::marker::PhantomData,
				},
			));
		}
		let byte_mid = mid
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(mid as u64))?;
		let Some((l, r)) = self.bytes.split_at_checked(byte_mid) else {
			return Err(BinError::UnexpectedEof {
				needed: byte_mid,
				remaining: self.bytes.len(),
			});
		};
		Ok((
			Self {
				bytes: l,
				use_par: self.use_par,
				_marker: std::marker::PhantomData,
			},
			Self {
				bytes: r,
				use_par: self.use_par,
				_marker: std::marker::PhantomData,
			},
		))
	}
}

#[allow(private_interfaces)]
impl<T> SequenceColumnExt<T> for FixedSequenceAlgorithm
where
	T: BinSerialize,
{
	type Cursor<'a> = FixedCursor<'a, T>;
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = true;
	const IS_ZERO_WIRE_WIDTH: bool = matches!(T::FIXED_WIDTH, Some(0));

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let width = require_fixed_width::<T>();
		let payload_len = count
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let bytes = reader.read_exact(payload_len)?;
		Ok(FixedCursor {
			bytes,
			use_par: false,
			_marker: std::marker::PhantomData,
		})
	}

	#[inline]
	fn open_cursor_par<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let mut c = <Self as SequenceColumnExt<T>>::open_cursor(reader, count)?;
		c.use_par = true;
		Ok(c)
	}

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
		dst: OutputRegion<'a>,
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
		write_fixed_regions(&mut writer.w0, values, require_fixed_width::<T>())
	}

	#[inline]
	fn direct_write_one(
		writer: &mut DirectColumnWriter<'_>,
		value: &T,
	) -> BinResult<()> {
		write_fixed_regions(
			&mut writer.w0,
			std::iter::once(value),
			require_fixed_width::<T>(),
		)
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
		let width = require_fixed_width::<T>();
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
			for (value, region) in
				values.zip(buffer[start..end].chunks_exact_mut(width))
			{
				value.encode_region(region)?;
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
		let width = require_fixed_width::<T>();
		ensure_len_at(bytes, offset, 0)?;
		let payload_len = count
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		ensure_len_at(bytes, offset, payload_len)?;
		Ok(payload_len)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_fixed_column_with::<T>(reader, count, T::decode_region)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_fixed_column_with::<T>(
			reader,
			count,
			decode_fixed_region_par::<T>,
		)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		let width = require_fixed_width::<T>();
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		ensure_len_at(bytes, offset, 0)?;
		let payload_len = count
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		ensure_len_at(bytes, offset, payload_len)?;
		let distance = index
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(index as u64))?;
		let elem_offset = offset
			.checked_add(distance)
			.ok_or(BinError::LengthOverflow(distance as u64))?;
		ensure_len_at(bytes, elem_offset, width)?;
		T::decode_region(&bytes[elem_offset..elem_offset + width])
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
		writer: &mut SliceWriter<'_>,
		values: &[T],
	) -> BinResult<()> {
		write_fixed_regions(writer, values.iter(), require_fixed_width::<T>())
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
		append_atomic(buffer, |buffer| {
			if require_fixed_width::<T>() == 0 {
				ensure_collection_len::<T::DeserTarget>(values.len(), 0, Some(0), 0)?;
			}
			let total_len = Self::serialized_len(values)?;
			buffer.reserve(total_len);
			write_len(buffer, values.len())?;
			<Self as SequenceColumnExt<T>>::serialize_column(
				values.iter(),
				values.len(),
				buffer,
			)
		})
	}

	fn serialized_len(values: &[T]) -> BinResult<usize> {
		if require_fixed_width::<T>() == 0 {
			ensure_collection_len::<T::DeserTarget>(values.len(), 0, Some(0), 0)?;
		}
		let prefix = serialized_len_prefix(values.len())?;
		let col_len = <Self as SequenceColumnExt<T>>::column_serialized_len(
			values.iter(),
			values.len(),
		)?;
		prefix
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}
}

/// A bulk-copy sequence algorithm for fixed-width numeric primitives
/// (`u16`..`u128`, `i8`..`i128`, `f32`, `f64`).
///
/// Uses endian-agnostic `to_le_bytes`/`from_le_bytes` bulk copies that lower
/// to a single byte copy on little-endian targets. The wire format is identical
/// to [`FixedSequenceAlgorithm`].
pub struct PrimitiveSequenceAlgorithm;

impl sealed::Sealed for PrimitiveSequenceAlgorithm {}

trait LePrimitive: BinSerialize<DeserTarget = Self> + Copy {
	fn write_le_direct(self, writer: &mut SliceWriter<'_>) -> BinResult<()>;
	fn write_le_iter(
		writer: &mut SliceWriter<'_>,
		count: usize,
		values: impl Iterator<Item = Self>,
	) -> BinResult<()>;
	fn from_le_slice(bytes: &[u8]) -> Self;

	#[inline]
	fn append_slice_le(values: &[Self], buffer: &mut Vec<u8>) {
		let byte_len = values.len() * mem::size_of::<Self>();
		let _ = append_reserved_vec(buffer, byte_len, |region| {
			let mut w = region.into_writer();
			Self::write_le_iter(&mut w, values.len(), values.iter().copied())?;
			w.finish()
		});
	}

	#[inline]
	fn decode_vec_le(bytes: &[u8]) -> Vec<Self> {
		let width = mem::size_of::<Self>();
		bytes.chunks_exact(width).map(Self::from_le_slice).collect()
	}
}

macro_rules! impl_le_primitive {
	($($ty:ty),* $(,)?) => {
		$(
			impl LePrimitive for $ty {
				#[inline(always)]
				fn write_le_direct(
					self,
					writer: &mut SliceWriter<'_>,
				) -> BinResult<()> {
					writer.write_fixed(self.to_le_bytes())
				}

				#[inline(always)]
				fn write_le_iter(
					writer: &mut SliceWriter<'_>,
					count: usize,
					values: impl Iterator<Item = Self>,
				) -> BinResult<()> {
					writer.write_arrays_iter(count, values, <$ty>::to_le_bytes)
				}

				#[inline(always)]
				fn from_le_slice(bytes: &[u8]) -> Self {
					let mut chunk = [0u8; mem::size_of::<$ty>()];
					chunk.copy_from_slice(bytes);
					<$ty>::from_le_bytes(chunk)
				}
			}
		)*
	};
}

impl_le_primitive!(u8, u16, u32, u64, u128, i8, i16, i32, i64, i128, f32, f64);

#[doc(hidden)]
pub struct PrimitiveCursor<'a, T> {
	bytes: &'a [u8],
	_marker: std::marker::PhantomData<fn() -> T>,
}

impl<T: LePrimitive> ColumnCursor for PrimitiveCursor<'_, T> {
	type Item = T;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<T> {
		let width = mem::size_of::<T>();
		let Some((head, tail)) = self.bytes.split_at_checked(width) else {
			return Err(BinError::UnexpectedEof {
				needed: width,
				remaining: self.bytes.len(),
			});
		};
		self.bytes = tail;
		Ok(T::from_le_slice(head))
	}

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let byte_mid = mid
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(mid as u64))?;
		let Some((l, r)) = self.bytes.split_at_checked(byte_mid) else {
			return Err(BinError::UnexpectedEof {
				needed: byte_mid,
				remaining: self.bytes.len(),
			});
		};
		Ok((
			Self {
				bytes: l,
				_marker: std::marker::PhantomData,
			},
			Self {
				bytes: r,
				_marker: std::marker::PhantomData,
			},
		))
	}
}

#[allow(private_bounds, private_interfaces)]
impl<T: LePrimitive> SequenceColumnExt<T> for PrimitiveSequenceAlgorithm {
	type Cursor<'a> = PrimitiveCursor<'a, T>;
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = true;
	const IS_ZERO_WIRE_WIDTH: bool = matches!(T::FIXED_WIDTH, Some(0));

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let byte_len = count
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let bytes = reader.read_exact(byte_len)?;
		Ok(PrimitiveCursor {
			bytes,
			_marker: std::marker::PhantomData,
		})
	}

	#[inline]
	fn direct_measured_len(
		count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		count
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(count as u64))
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: OutputRegion<'a>,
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
		T::write_le_iter(&mut writer.w0, tile_len, values.copied())
	}

	#[inline(always)]
	fn direct_write_one(
		writer: &mut DirectColumnWriter<'_>,
		value: &T,
	) -> BinResult<()> {
		value.write_le_direct(&mut writer.w0)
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
		let byte_len = count
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(count as u64))?;
		append_reserved_vec(buffer, byte_len, |region| {
			let mut w = region.into_writer();
			T::write_le_iter(&mut w, count, values.copied())?;
			w.finish()
		})
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> BinResult<usize>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		count
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(count as u64))
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let byte_len = count
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(count as u64))?;
		ensure_len_at(bytes, offset, byte_len)?;
		Ok(byte_len)
	}

	#[inline]
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T>> {
		let byte_len = count
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(count as u64))?;
		Ok(T::decode_vec_le(reader.read_exact(byte_len)?))
	}

	#[inline]
	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let width = mem::size_of::<T>();
		let distance = index
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(index as u64))?;
		let elem_offset = offset
			.checked_add(distance)
			.ok_or(BinError::LengthOverflow(distance as u64))?;
		ensure_len_at(bytes, elem_offset, width)?;
		Ok(T::from_le_slice(&bytes[elem_offset..elem_offset + width]))
	}
}

#[allow(private_bounds)]
impl<T: LePrimitive> SequenceInternalExt<T> for PrimitiveSequenceAlgorithm {
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;
	const DIRECT_SLOTS: usize = 1;

	#[inline]
	fn direct_write_slice(
		writer: &mut SliceWriter<'_>,
		values: &[T],
	) -> BinResult<()> {
		T::write_le_iter(writer, values.len(), values.iter().copied())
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
		let byte_len = total_elems
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(total_elems as u64))?;
		buffer.reserve(byte_len);
		for slice in slices {
			T::append_slice_le(slice, buffer);
		}
		Ok(())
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
			.checked_mul(mem::size_of::<T>())
			.ok_or(BinError::LengthOverflow(total_elems as u64))
	}

	fn deserialize_flattened_slices(
		reader: &mut BinReader<'_>,
		lengths_bytes: &[u8],
		count: usize,
		total_elems: usize,
	) -> BinResult<Vec<Vec<T>>> {
		let width = mem::size_of::<T>();
		let byte_len = total_elems
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(total_elems as u64))?;
		let bytes = reader.read_exact(byte_len)?;
		let mut out = Vec::with_capacity(count);
		let mut pos = 0usize;
		if lengths_bytes.len() == count {
			for &len_byte in lengths_bytes {
				let span = usize::from(len_byte) * width;
				out.push(T::decode_vec_le(&bytes[pos..pos + span]));
				pos += span;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for _ in 0..count {
				let span = read_len(&mut len_reader)? * width;
				out.push(T::decode_vec_le(&bytes[pos..pos + span]));
				pos += span;
			}
		}
		Ok(out)
	}
}

#[allow(private_bounds)]
impl<T: LePrimitive> BinarySequenceAlgorithm<T> for PrimitiveSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) -> BinResult<()> {
		let total_len = Self::serialized_len(values)?;
		buffer.reserve(total_len);
		write_len(buffer, values.len())?;
		T::append_slice_le(values, buffer);
		Ok(())
	}
}

/// A bulk-copy sequence algorithm for `u8` slices and vectors.
///
/// Alias for [`PrimitiveSequenceAlgorithm`]: encodes a canonical QUIC byte
/// length followed by raw bytes.
pub type ByteSequenceAlgorithm = PrimitiveSequenceAlgorithm;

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

#[inline]
fn split_quic_lengths<'a>(
	mut lengths: BinReader<'a>,
	all_1byte: bool,
	mid: usize,
) -> BinResult<(BinReader<'a>, BinReader<'a>, usize)> {
	let start = lengths.position();
	let rem = &lengths.bytes()[start..];
	if all_1byte {
		let Some((left, right)) = rem.split_at_checked(mid) else {
			return Err(BinError::UnexpectedEof {
				needed: mid,
				remaining: rem.len(),
			});
		};
		let sum: usize = left.iter().map(|&b| usize::from(b)).sum();
		return Ok((BinReader::new(left), BinReader::new(right), sum));
	}
	let mut sum = 0usize;
	for _ in 0..mid {
		let len = read_len(&mut lengths)?;
		sum = sum
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	let split_pos = lengths.position();
	Ok((
		BinReader::new(&lengths.bytes()[start..split_pos]),
		BinReader::new(&lengths.bytes()[split_pos..]),
		sum,
	))
}

#[doc(hidden)]
pub struct StringCursor<'a> {
	lengths: BinReader<'a>,
	all_1byte: bool,
	payload: &'a [u8],
	rest: &'a str,
	validated: bool,
}

impl ColumnCursor for StringCursor<'_> {
	type Item = String;

	#[inline]
	fn prepare(&mut self) -> BinResult<()> {
		if !self.validated {
			self.rest = validate_utf8(self.payload)?;
			self.validated = true;
		}
		Ok(())
	}

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<String> {
		let len = if self.all_1byte {
			usize::from(self.lengths.read_u8()?)
		} else {
			read_len(&mut self.lengths)?
		};
		take_utf8_str(&mut self.rest, len)
	}

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, byte_off) =
			split_quic_lengths(self.lengths, self.all_1byte, mid)?;
		if self.validated {
			let Some((left_str, right_str)) = self.rest.split_at_checked(byte_off)
			else {
				return Err(BinError::InvalidUtf8);
			};
			Ok((
				Self {
					lengths: left_lens,
					all_1byte: self.all_1byte,
					payload: left_str.as_bytes(),
					rest: left_str,
					validated: true,
				},
				Self {
					lengths: right_lens,
					all_1byte: self.all_1byte,
					payload: right_str.as_bytes(),
					rest: right_str,
					validated: true,
				},
			))
		} else {
			let Some((left_p, right_p)) = self.payload.split_at_checked(byte_off)
			else {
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
					rest: "",
					validated: false,
				},
				Self {
					lengths: right_lens,
					all_1byte: self.all_1byte,
					payload: right_p,
					rest: "",
					validated: false,
				},
			))
		}
	}
}

#[allow(private_interfaces)]
impl SequenceColumnExt<String> for StringCollectionAlgorithm {
	type Cursor<'a> = StringCursor<'a>;
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = true;
	const DIRECT_BYTE_ALIGNED: bool = true;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let (lengths_bytes, rest) = scan_string_payload(reader, count)?;
		Ok(StringCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: BinReader::new(lengths_bytes),
			payload: rest.as_bytes(),
			rest,
			validated: true,
		})
	}

	#[inline]
	fn open_cursor_par<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let (lengths_bytes, payload) = scan_string_payload_raw(reader, count)?;
		Ok(StringCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: BinReader::new(lengths_bytes),
			payload,
			rest: "",
			validated: false,
		})
	}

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
		dst: OutputRegion<'a>,
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		let prefixes_len = count
			.checked_add(measure.extra_prefix_bytes)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let (len_dst, data_dst) = dst.split(prefixes_len)?;
		Ok(DirectColumnWriter {
			w0: len_dst.into_writer(),
			w1: data_dst.into_writer(),
			w2: SliceWriter::empty(),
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
		let start = reader.position();
		let cursor = Self::open_cursor_par(reader, count)?;
		let wire_bytes = reader.position() - start;
		decode_column_cursor_par(
			cursor,
			count,
			wire_bytes,
			|c, mid, total| c.split_at(mid, total),
			|mut c, n| {
				c.prepare()?;
				let mut out = Vec::with_capacity(n);
				for _ in 0..n {
					out.push(c.next_item()?);
				}
				Ok(out)
			},
		)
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
		<Self as SequenceColumnExt<String>>::serialize_column(
			slices.flat_map(|slice| slice.iter()),
			total_elems,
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
		string_payload_metrics_iter(slices.flat_map(|s| s.iter()), total_elems)?
			.total_len()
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
		for idx in 0..count {
			let vec_len = if fast_outer {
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
		<Self as SequenceInternalExt<String>>::deserialize_flattened_slices(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
	}
}

impl BinarySequenceAlgorithm<String> for StringCollectionAlgorithm {
	fn serialize(values: &[String], buffer: &mut Vec<u8>) -> BinResult<()> {
		let metrics = string_payload_metrics_iter(values.iter(), values.len())?;
		let payload_len = metrics.total_len()?;
		let total = serialized_len_prefix(values.len())?
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))?;
		buffer.reserve(total);
		write_len(buffer, values.len())?;
		serialize_string_payload_iter(values.iter(), metrics, payload_len, buffer)
	}
}

impl<const N: usize> BinaryArrayAlgorithm<String, N> for StringCollectionAlgorithm {
	const FIXED_WIDTH: Option<usize> = if N == 0 { Some(0) } else { None };

	fn serialize(values: &[String; N], buffer: &mut Vec<u8>) -> BinResult<()> {
		let metrics = string_payload_metrics_iter(values.iter(), N)?;
		let payload_len = metrics.total_len()?;
		buffer.reserve(payload_len);
		serialize_string_payload_iter(values.iter(), metrics, payload_len, buffer)
	}

	fn serialized_len(values: &[String; N]) -> BinResult<usize> {
		string_payload_metrics_iter(values.iter(), N)?.total_len()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let layout = string_sequence_layout(bytes, offset, N, None)?;
		layout.serialized_len_from(offset)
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

	#[inline]
	fn classify(
		count: usize,
		bytes_len: usize,
		len_or: usize,
		len_min: usize,
		mixed_prefixes: impl FnOnce() -> BinResult<usize>,
	) -> BinResult<Self> {
		if len_or <= 0x3f {
			return Ok(Self {
				prefixes_len: count,
				bytes_len,
				class: StringLenClass::All1Byte,
			});
		}
		if len_min >= 0x40 && len_or <= 0x3fff {
			let prefixes_len = count
				.checked_mul(2)
				.ok_or(BinError::LengthOverflow(count as u64))?;
			return Ok(Self {
				prefixes_len,
				bytes_len,
				class: StringLenClass::All2Byte,
			});
		}
		if (len_or as u64) > MAX_QUIC_LEN {
			return Err(BinError::LengthOverflow(len_or as u64));
		}
		Ok(Self {
			prefixes_len: mixed_prefixes()?,
			bytes_len,
			class: StringLenClass::Mixed,
		})
	}
}

#[inline(always)]
fn take_utf8_str<'a>(rest: &mut &'a str, len: usize) -> BinResult<String> {
	let (slice, tail) = rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
	*rest = tail;
	Ok(slice.to_owned())
}

fn string_payload_metrics_iter<'a, I>(
	values: I,
	count: usize,
) -> BinResult<StringPayloadMetrics>
where
	I: Iterator<Item = &'a String> + Clone,
{
	let (mut bytes_len, mut len_or, mut len_min) = (0usize, 0usize, usize::MAX);
	for value in values.clone() {
		let len = value.len();
		len_or |= len;
		len_min = len_min.min(len);
		bytes_len = bytes_len
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	StringPayloadMetrics::classify(count, bytes_len, len_or, len_min, || {
		let mut prefixes_len = 0usize;
		for value in values {
			let prefix = serialized_len_prefix(value.len())?;
			prefixes_len = prefixes_len
				.checked_add(prefix)
				.ok_or(BinError::LengthOverflow(prefix as u64))?;
		}
		Ok(prefixes_len)
	})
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
	append_reserved_vec(buffer, payload_len, |region| {
		let (len_dst, data_dst) = region.split(metrics.prefixes_len)?;
		let mut len_w = len_dst.into_writer();
		let mut data_w = data_dst.into_writer();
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
					if bytes.len() <= 0x3f {
						len_w.write_u8(bytes.len() as u8)?;
						data_w.write_short_bytes(bytes)?;
					} else {
						len_w.write_quic_len(bytes.len())?;
						data_w.write_bytes(bytes)?;
					}
				}
			}
		}
		len_w.finish()?;
		data_w.finish()
	})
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

fn scan_string_payload_raw<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], &'a [u8])> {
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
		return Ok((candidate, payload));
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
	Ok((&reader.bytes()[lengths_start..lengths_end], payload))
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

#[inline]
pub(crate) fn decode_owned_utf8(bytes: &[u8]) -> BinResult<String> {
	let len = bytes.len();
	if len <= 16 {
		if len == 0 {
			return Ok(String::new());
		}
		// Pad short strings with NUL bytes to a fixed 16-byte buffer and
		// validate in place so `str::from_utf8` takes its aligned 16-byte fast path.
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
	const FIXED_WIDTH: Option<usize> = if N == 0 {
		Some(0)
	} else {
		match T::FIXED_WIDTH {
			Some(width) => width.checked_mul(N),
			None => None,
		}
	};

	#[inline]
	fn serialize(values: &[T; N], buffer: &mut Vec<u8>) -> BinResult<()> {
		append_atomic(buffer, |buffer| {
			if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH {
				buffer.reserve(width);
			}
			for value in values {
				value.serialize(buffer)?;
			}
			Ok(())
		})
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
		try_init_array(|_| T::deserialize(reader))
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		try_init_array(|_| T::deserialize_par(reader))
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
		if <Self as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH.is_some() {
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
fn push_packed_bools(values: &[bool], buffer: &mut Vec<u8>) {
	let (chunks, rem) = values.as_chunks::<8>();
	buffer.extend(chunks.iter().map(pack_8_bools));
	if !rem.is_empty() {
		buffer.push(
			rem.iter()
				.enumerate()
				.fold(0, |acc, (bit, &value)| acc | (u8::from(value) << bit)),
		);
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
		push_packed_bools(values, buffer);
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
			None if N == 0 => Ok((0, 0)),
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
fn unpack_bits_into(
	bytes: &[u8],
	count: usize,
	mut write_at: impl FnMut(usize, bool),
) {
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

#[doc(hidden)]
pub struct BitmapCursor<'a> {
	bytes: &'a [u8],
	cur: u8,
	bits_left: u8,
}

impl<'a> BitmapCursor<'a> {
	#[inline]
	fn new(bytes: &'a [u8]) -> Self {
		Self {
			bytes,
			cur: 0,
			bits_left: 0,
		}
	}

	#[inline(always)]
	fn next_bit(&mut self) -> BinResult<bool> {
		if self.bits_left == 0 {
			let Some((&b, tail)) = self.bytes.split_first() else {
				return Err(BinError::UnexpectedEof {
					needed: 1,
					remaining: 0,
				});
			};
			self.bytes = tail;
			self.cur = b;
			self.bits_left = 8;
		}
		let bit = (self.cur & 1) != 0;
		self.cur >>= 1;
		self.bits_left -= 1;
		Ok(bit)
	}
	#[inline]
	fn count_ones_prefix(&self, count: usize) -> BinResult<usize> {
		let b = usize::from(self.bits_left);
		if count <= b {
			let mask = if count == 8 {
				u8::MAX
			} else {
				(1u8 << count) - 1
			};
			return Ok((self.cur & mask).count_ones() as usize);
		}
		let mut ones = if b == 8 {
			self.cur.count_ones() as usize
		} else {
			(self.cur & ((1u8 << b) - 1)).count_ones() as usize
		};
		let rem = count - b;
		let need_bytes = rem.div_ceil(8);
		if need_bytes > self.bytes.len() {
			return Err(BinError::UnexpectedEof {
				needed: need_bytes,
				remaining: self.bytes.len(),
			});
		}
		ones += count_bitmap_ones(self.bytes, rem);
		Ok(ones)
	}

	#[inline]
	fn split_bits(self, mid: usize) -> BinResult<(Self, Self)> {
		if self.bits_left == 0 && mid.is_multiple_of(8) {
			let byte_mid = mid / 8;
			let Some((l, r)) = self.bytes.split_at_checked(byte_mid) else {
				return Err(BinError::UnexpectedEof {
					needed: byte_mid,
					remaining: self.bytes.len(),
				});
			};
			return Ok((Self::new(l), Self::new(r)));
		}
		let b = usize::from(self.bits_left);
		if mid <= b {
			let left = Self {
				bytes: &[],
				cur: self.cur,
				bits_left: mid as u8,
			};
			let right_cur = if mid == 8 { 0 } else { self.cur >> mid };
			let right = Self {
				bytes: self.bytes,
				cur: right_cur,
				bits_left: (b - mid) as u8,
			};
			return Ok((left, right));
		}
		let rem = mid - b;
		let full_bytes = rem / 8;
		let rem_bits = rem % 8;
		let left_bytes_len = full_bytes + usize::from(rem_bits > 0);
		if left_bytes_len > self.bytes.len() {
			return Err(BinError::UnexpectedEof {
				needed: left_bytes_len,
				remaining: self.bytes.len(),
			});
		}
		let left = Self {
			bytes: &self.bytes[..left_bytes_len],
			cur: self.cur,
			bits_left: self.bits_left,
		};
		let right = if rem_bits == 0 {
			Self::new(&self.bytes[full_bytes..])
		} else {
			Self {
				bytes: &self.bytes[full_bytes + 1..],
				cur: self.bytes[full_bytes] >> rem_bits,
				bits_left: (8 - rem_bits) as u8,
			}
		};
		Ok((left, right))
	}
}

impl ColumnCursor for BitmapCursor<'_> {
	type Item = bool;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<bool> {
		self.next_bit()
	}

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		self.split_bits(mid)
	}
}

#[allow(private_interfaces)]
impl SequenceColumnExt<bool> for PackedBoolSequenceAlgorithm {
	type Cursor<'a> = BitmapCursor<'a>;
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = false;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let bytes = reader.read_exact(count.div_ceil(8))?;
		Ok(BitmapCursor::new(bytes))
	}

	#[inline]
	fn direct_measured_len(
		count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		Ok(count.div_ceil(8))
	}

	#[inline]
	fn direct_init_writer<'a>(
		dst: OutputRegion<'a>,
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
		let total_len = Self::serialized_len(values)?;
		buffer.reserve(total_len);
		write_len(buffer, values.len())?;
		push_packed_bools(values, buffer);
		Ok(())
	}
}

/// Columnar sequence algorithm for `Vec<Option<T>>` and `Option<T>` columns.
///
/// Stores a bit-packed presence bitmap (`count.div_ceil(8)` bytes, LSB-first,
/// `1` = `Some`, `0` = `None`) followed by only the `Some` payloads encoded via
/// `T::SequenceAlgorithm`.
pub struct ColumnarOptionAlgorithm;

impl sealed::Sealed for ColumnarOptionAlgorithm {}

#[doc(hidden)]
pub struct OptionCursor<'a, C> {
	bitmap: BitmapCursor<'a>,
	inner: Option<C>,
	some_total: usize,
}

impl<C: ColumnCursor> ColumnCursor for OptionCursor<'_, C> {
	type Item = Option<C::Item>;

	#[inline]
	fn prepare(&mut self) -> BinResult<()> {
		if let Some(inner) = &mut self.inner {
			inner.prepare()?;
		}
		Ok(())
	}

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<Option<C::Item>> {
		if self.bitmap.next_bit()? {
			let inner = self.inner.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Some(inner.next_item()?))
		} else {
			Ok(None)
		}
	}

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let left_some = self.bitmap.count_ones_prefix(mid)?;
		let right_some = self.some_total.saturating_sub(left_some);
		let (left_bm, right_bm) = self.bitmap.split_bits(mid)?;
		let (left_inner, right_inner) = if left_some == 0 {
			(None, self.inner)
		} else if right_some == 0 {
			(self.inner, None)
		} else {
			let inner = self.inner.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (li, ri) = inner.split_at(left_some, self.some_total)?;
			(Some(li), Some(ri))
		};
		Ok((
			Self {
				bitmap: left_bm,
				inner: left_inner,
				some_total: left_some,
			},
			Self {
				bitmap: right_bm,
				inner: right_inner,
				some_total: right_some,
			},
		))
	}
}

#[allow(private_interfaces)]
impl<T> SequenceColumnExt<Option<T>> for ColumnarOptionAlgorithm
where
	T: BinSerialize,
{
	type Cursor<'a> =
		OptionCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>;
	const SUPPORTS_DIRECT_ENCODE: bool =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::SUPPORTS_DIRECT_ENCODE
			&& <T::SequenceAlgorithm as SequenceColumnExt<T>>::DIRECT_BYTE_ALIGNED
			&& !<T::SequenceAlgorithm as SequenceInternalExt<T>>::DIRECT_IS_OPTION
			&& <T::SequenceAlgorithm as SequenceInternalExt<T>>::DIRECT_SLOTS <= 2;
	const DIRECT_NEEDS_MEASURE: bool = true;
	const DIRECT_BYTE_ALIGNED: bool = false;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, some_count) = read_option_bitmap::<T>(reader, count)?;
		let inner = if some_count > 0 {
			Some(<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
				reader, some_count,
			)?)
		} else {
			None
		};
		Ok(OptionCursor {
			bitmap: BitmapCursor::new(bitmap),
			inner,
			some_total: some_count,
		})
	}

	#[inline]
	fn open_cursor_par<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, some_count) = read_option_bitmap::<T>(reader, count)?;
		let inner = if some_count > 0 {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_par(
					reader, some_count,
				)?,
			)
		} else {
			None
		};
		Ok(OptionCursor {
			bitmap: BitmapCursor::new(bitmap),
			inner,
			some_total: some_count,
		})
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, total) = read_option_bitmap::<T>(reader, count)?;
		let selected = count_bitmap_ones(bitmap, range.start)
			..count_bitmap_ones(bitmap, range.end);
		let some_total = selected.len();
		let inner = if total > 0 {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader, total, selected,
				)?,
			)
		} else {
			None
		};
		Ok(OptionCursor {
			bitmap: BitmapCursor::new(bitmap).split_bits(range.start)?.1,
			inner,
			some_total,
		})
	}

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
		dst: OutputRegion<'a>,
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		let bitmap_len = count.div_ceil(8);
		let (bitmap_dst, inner_dst) = dst.split(bitmap_len)?;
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
				w0: bitmap_dst.into_writer(),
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
			w0: mem::replace(&mut writer.w1, SliceWriter::empty()),
			w1: mem::replace(&mut writer.w2, SliceWriter::empty()),
			w2: SliceWriter::empty(),
			all_1byte: writer.all_1byte,
		};
		if tile_len == 64 {
			let mut mask_bytes = [0u8; 8];
			for byte_slot in &mut mask_bytes {
				*byte_slot =
					pack_option_bits::<T>(&mut values, &mut inner_writer, 8)?;
			}
			writer.w0.write_fixed(mask_bytes)?;
		} else {
			for _ in 0..(tile_len / 8) {
				writer.w0.write_u8(pack_option_bits::<T>(
					&mut values,
					&mut inner_writer,
					8,
				)?)?;
			}
			let rem = tile_len % 8;
			if rem > 0 {
				writer.w0.write_u8(pack_option_bits::<T>(
					&mut values,
					&mut inner_writer,
					rem,
				)?)?;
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
			let mut iter = values;
			for byte_idx in 0..bitmap_len {
				let bits = (count - byte_idx * 8).min(8);
				let mut byte = 0u8;
				for bit in 0..bits {
					if let Some(Some(inner)) = iter.next() {
						byte |= 1u8 << bit;
						write_direct_one_to_vec::<T>(inner, item_width, buffer)?;
					}
				}
				buffer[bitmap_start + byte_idx] = byte;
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

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) -> BinResult<()>
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a [Option<T>]> + Clone,
	{
		<Self as SequenceColumnExt<Option<T>>>::serialize_column(
			slices.flat_map(|s| s.iter()),
			total_elems,
			buffer,
		)
	}

	fn column_serialized_len_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
	) -> BinResult<usize>
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a [Option<T>]> + Clone,
	{
		<Self as SequenceColumnExt<Option<T>>>::column_serialized_len(
			slices.flat_map(|s| s.iter()),
			total_elems,
		)
	}
}

impl<T> BinarySequenceAlgorithm<Option<T>> for ColumnarOptionAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[Option<T>], buffer: &mut Vec<u8>) -> BinResult<()> {
		append_atomic(buffer, |buffer| {
			let prefix = serialized_len_prefix(values.len())?;
			let min_needed = prefix.saturating_add(values.len().div_ceil(8));
			if option_payload_single_pass::<T>() {
				buffer.reserve(min_needed);
				write_len(buffer, values.len())?;
				return serialize_option_slice_single_pass(values, buffer);
			}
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
		})
	}
}

#[inline(always)]
fn pack_option_bits<'a, T: BinSerialize + 'a>(
	values: &mut impl Iterator<Item = &'a Option<T>>,
	inner_writer: &mut DirectColumnWriter<'_>,
	bits: usize,
) -> BinResult<u8> {
	let mut byte = 0u8;
	for bit in 0..bits {
		if let Some(Some(inner)) = values.next() {
			byte |= 1u8 << bit;
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_one(
				inner_writer,
				inner,
			)?;
		}
	}
	Ok(byte)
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
	append_reserved_vec(buffer, item_width, |region| {
		let mut w = DirectColumnWriter::single(region);
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_one(
			&mut w, value,
		)?;
		w.finish()
	})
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
		if item_width == 0 {
			// A fixed-size walk lets the compiler erase no-op writes for ()
			// while still running fallible encoders for custom zero-width types.
			for inner in chunk.iter().flatten() {
				write_direct_one_to_vec::<T>(inner, 0, buffer)?;
			}
		} else if mask != 0 {
			let ones = mask.count_ones() as usize;
			let needed = ones
				.checked_mul(item_width)
				.ok_or(BinError::LengthOverflow(ones as u64))?;
			append_reserved_vec(buffer, needed, |region| {
				let mut w = DirectColumnWriter::single(region);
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
				w.finish()
			})?;
		}
	}
	if !rem.is_empty() {
		let mut mask = 0u8;
		for (bit, opt) in rem.iter().enumerate() {
			if let Some(inner) = opt {
				mask |= 1u8 << bit;
				write_direct_one_to_vec::<T>(inner, item_width, buffer)?;
			}
		}
		buffer[bitmap_start + chunks.len()] = mask;
	}
	Ok(())
}

fn read_option_bitmap<'a, T: BinSerialize>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize)> {
	let bitmap = reader.read_exact(count.div_ceil(8))?;
	if count == 0 {
		return Ok((bitmap, 0));
	}
	let some_count = count_bitmap_ones(bitmap, count);
	if some_count > 0
		&& let Some(min_bytes) =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::min_column_bytes(
				some_count,
			) && min_bytes > reader.remaining()
	{
		return Err(BinError::UnexpectedEof {
			needed: min_bytes,
			remaining: reader.remaining(),
		});
	}
	Ok((bitmap, some_count))
}

fn deserialize_option_column_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
) -> BinResult<Vec<Option<T::DeserTarget>>> {
	let (bitmap, some_count) = read_option_bitmap::<T>(reader, count)?;
	if count == 0 {
		return Ok(Vec::new());
	}
	let mut out: Vec<Option<T::DeserTarget>> = Vec::with_capacity(count);
	out.resize_with(count, || None);
	if some_count == 0 {
		return Ok(out);
	}
	let mut inner = if use_par {
		let mut c = <T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_par(
			reader, some_count,
		)?;
		c.prepare()?;
		c
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
			reader, some_count,
		)?
	};
	let mut scanner = BitmapSetBitScanner::new(bitmap, count);
	let out_slice = out.as_mut_slice();
	for _ in 0..some_count {
		let val = inner.next_item()?;
		if let Some(row) = scanner.next_set_bit()
			&& let Some(slot) = out_slice.get_mut(row)
		{
			*slot = Some(val);
		}
	}
	Ok(out)
}

/// Columnar sequence algorithm for `Vec<Result<T, E>>` and `Result<T, E>` columns.
///
/// Stores a bit-packed tag bitmap (`count.div_ceil(8)` bytes, LSB-first, `0` = `Ok`,
/// `1` = `Err`), followed by all `Ok` payloads via `T::SequenceAlgorithm` and all
/// `Err` payloads via `E::SequenceAlgorithm`.
pub struct ColumnarResultAlgorithm;

impl sealed::Sealed for ColumnarResultAlgorithm {}

#[doc(hidden)]
pub struct ResultCursor<'a, OkC, ErrC> {
	bitmap: BitmapCursor<'a>,
	ok: Option<OkC>,
	err: Option<ErrC>,
	ok_total: usize,
	err_total: usize,
}

impl<OkC: ColumnCursor, ErrC: ColumnCursor> ColumnCursor
	for ResultCursor<'_, OkC, ErrC>
{
	type Item = Result<OkC::Item, ErrC::Item>;

	#[inline]
	fn prepare(&mut self) -> BinResult<()> {
		if let Some(ok) = &mut self.ok {
			ok.prepare()?;
		}
		if let Some(err) = &mut self.err {
			err.prepare()?;
		}
		Ok(())
	}

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<Result<OkC::Item, ErrC::Item>> {
		if self.bitmap.next_bit()? {
			let err = self.err.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Err(err.next_item()?))
		} else {
			let ok = self.ok.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Ok(ok.next_item()?))
		}
	}

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let left_err = self.bitmap.count_ones_prefix(mid)?;
		let left_ok = mid.saturating_sub(left_err);
		let right_err = self.err_total.saturating_sub(left_err);
		let right_ok = self.ok_total.saturating_sub(left_ok);
		let (left_bm, right_bm) = self.bitmap.split_bits(mid)?;
		let (left_ok_c, right_ok_c) = if left_ok == 0 {
			(None, self.ok)
		} else if right_ok == 0 {
			(self.ok, None)
		} else {
			let ok = self.ok.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (l, r) = ok.split_at(left_ok, self.ok_total)?;
			(Some(l), Some(r))
		};
		let (left_err_c, right_err_c) = if left_err == 0 {
			(None, self.err)
		} else if right_err == 0 {
			(self.err, None)
		} else {
			let err = self.err.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (l, r) = err.split_at(left_err, self.err_total)?;
			(Some(l), Some(r))
		};
		Ok((
			Self {
				bitmap: left_bm,
				ok: left_ok_c,
				err: left_err_c,
				ok_total: left_ok,
				err_total: left_err,
			},
			Self {
				bitmap: right_bm,
				ok: right_ok_c,
				err: right_err_c,
				ok_total: right_ok,
				err_total: right_err,
			},
		))
	}
}

#[allow(private_interfaces)]
impl<T, E> SequenceColumnExt<Result<T, E>> for ColumnarResultAlgorithm
where
	T: BinSerialize,
	E: BinSerialize,
{
	type Cursor<'a> = ResultCursor<
		'a,
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>,
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::Cursor<'a>,
	>;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let bitmap = reader.read_exact(count.div_ceil(8))?;
		if count == 0 {
			return Ok(ResultCursor {
				bitmap: BitmapCursor::new(bitmap),
				ok: None,
				err: None,
				ok_total: 0,
				err_total: 0,
			});
		}
		let err_count = count_bitmap_ones(bitmap, count);
		let ok_count = count - err_count;
		let ok = if ok_count > 0 {
			Some(<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
				reader, ok_count,
			)?)
		} else {
			None
		};
		let err = if err_count > 0 {
			Some(<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_cursor(
				reader, err_count,
			)?)
		} else {
			None
		};
		Ok(ResultCursor {
			bitmap: BitmapCursor::new(bitmap),
			ok,
			err,
			ok_total: ok_count,
			err_total: err_count,
		})
	}

	#[inline]
	fn open_cursor_par<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let bitmap = reader.read_exact(count.div_ceil(8))?;
		if count == 0 {
			return Ok(ResultCursor {
				bitmap: BitmapCursor::new(bitmap),
				ok: None,
				err: None,
				ok_total: 0,
				err_total: 0,
			});
		}
		let err_count = count_bitmap_ones(bitmap, count);
		let ok_count = count - err_count;
		let ok = if ok_count > 0 {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_par(
					reader, ok_count,
				)?,
			)
		} else {
			None
		};
		let err = if err_count > 0 {
			Some(
				<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_cursor_par(
					reader, err_count,
				)?,
			)
		} else {
			None
		};
		Ok(ResultCursor {
			bitmap: BitmapCursor::new(bitmap),
			ok,
			err,
			ok_total: ok_count,
			err_total: err_count,
		})
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let bitmap = reader.read_exact(count.div_ceil(8))?;
		let errors = count_bitmap_ones(bitmap, count);
		let err_range = count_bitmap_ones(bitmap, range.start)
			..count_bitmap_ones(bitmap, range.end);
		let ok_range = range.start - err_range.start..range.end - err_range.end;
		let ok_total = ok_range.len();
		let err_total = err_range.len();
		let ok = if count > errors {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader,
					count - errors,
					ok_range,
				)?,
			)
		} else {
			None
		};
		let err = if errors > 0 {
			Some(
				<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_cursor_range(
					reader, errors, err_range,
				)?,
			)
		} else {
			None
		};
		Ok(ResultCursor {
			bitmap: BitmapCursor::new(bitmap).split_bits(range.start)?.1,
			ok,
			err,
			ok_total,
			err_total,
		})
	}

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
		append_atomic(buffer, |buffer| {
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
		})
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

fn write_quic_lengths<I>(
	lens: I,
	count: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<usize>
where
	I: Iterator<Item = usize> + Clone,
{
	let (mut total_elems, mut len_or, mut len_min) = (0usize, 0usize, usize::MAX);
	for len in lens.clone() {
		len_or |= len;
		len_min = len_min.min(len);
		total_elems = total_elems
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	if len_or <= 0x3f {
		buffer.reserve(count);
		buffer.extend(lens.map(|len| len as u8));
	} else if len_min >= 0x40 && len_or <= 0x3fff {
		buffer.reserve(
			count
				.checked_mul(2)
				.ok_or(BinError::LengthOverflow(count as u64))?,
		);
		buffer
			.extend(lens.flat_map(|len| ((len as u16) | (0b01 << 14)).to_be_bytes()));
	} else {
		for len in lens {
			write_len(buffer, len)?;
		}
	}
	Ok(total_elems)
}

fn sum_quic_lengths(lens: impl Iterator<Item = usize>) -> BinResult<(usize, usize)> {
	let (mut prefixes_len, mut total_elems) = (0usize, 0usize);
	for len in lens {
		let prefix = serialized_len_prefix(len)?;
		prefixes_len = prefixes_len
			.checked_add(prefix)
			.ok_or(BinError::LengthOverflow(prefix as u64))?;
		total_elems = total_elems
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	Ok((prefixes_len, total_elems))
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

#[doc(hidden)]
pub struct VecCursor<'a, C> {
	lengths: BinReader<'a>,
	all_1byte: bool,
	inner: Option<Box<C>>,
	elem_total: usize,
}

impl<C: ColumnCursor> ColumnCursor for VecCursor<'_, C> {
	type Item = Vec<C::Item>;

	#[inline]
	fn prepare(&mut self) -> BinResult<()> {
		if let Some(inner) = &mut self.inner {
			inner.prepare()?;
		}
		Ok(())
	}

	#[inline]
	fn next_item(&mut self) -> BinResult<Vec<C::Item>> {
		let len = if self.all_1byte {
			usize::from(self.lengths.read_u8()?)
		} else {
			read_len(&mut self.lengths)?
		};
		if len == 0 {
			return Ok(Vec::new());
		}
		let inner = self.inner.as_mut().ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		let mut out = Vec::with_capacity(len);
		for _ in 0..len {
			let item = inner.next_item()?;
			if out.len() == out.capacity() {
				return Err(BinError::LengthOverflow(len as u64));
			}
			out.push(item);
		}
		Ok(out)
	}

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, left_elems) =
			split_quic_lengths(self.lengths, self.all_1byte, mid)?;
		let right_elems = self.elem_total.saturating_sub(left_elems);
		let (left_inner, right_inner) = if left_elems == 0 {
			(None, self.inner)
		} else if right_elems == 0 {
			(self.inner, None)
		} else {
			let inner = self.inner.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (li, ri) = (*inner).split_at(left_elems, self.elem_total)?;
			(Some(Box::new(li)), Some(Box::new(ri)))
		};
		Ok((
			Self {
				lengths: left_lens,
				all_1byte: self.all_1byte,
				inner: left_inner,
				elem_total: left_elems,
			},
			Self {
				lengths: right_lens,
				all_1byte: self.all_1byte,
				inner: right_inner,
				elem_total: right_elems,
			},
		))
	}
}

#[inline]
fn ensure_vec_inner_zero_width<T: BinSerialize>(total_elems: usize) -> BinResult<()> {
	if <T::SequenceAlgorithm as SequenceColumnExt<T>>::IS_ZERO_WIRE_WIDTH {
		ensure_collection_len::<T::DeserTarget>(total_elems, 0, Some(0), 0)?;
	}
	Ok(())
}

#[allow(private_interfaces)]
impl<T> SequenceColumnExt<Vec<T>> for ColumnarVecAlgorithm
where
	T: BinSerialize,
{
	type Cursor<'a> =
		VecCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>;
	const SUPPORTS_DIRECT_ENCODE: bool =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::SUPPORTS_DIRECT_ENCODE
			&& <T::SequenceAlgorithm as SequenceColumnExt<T>>::DIRECT_BYTE_ALIGNED
			&& <T::SequenceAlgorithm as SequenceInternalExt<T>>::DIRECT_SLOTS == 1;
	const DIRECT_NEEDS_MEASURE: bool = true;
	const DIRECT_BYTE_ALIGNED: bool =
		<Self as SequenceColumnExt<Vec<T>>>::SUPPORTS_DIRECT_ENCODE;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		if count == 0 {
			return Ok(VecCursor {
				lengths: BinReader::new(&[]),
				all_1byte: true,
				inner: None,
				elem_total: 0,
			});
		}
		let (lengths_bytes, total_elems) = scan_vec_lengths(reader, count)?;
		let inner = if total_elems > 0 {
			ensure_vec_inner_zero_width::<T>(total_elems)?;
			Some(Box::new(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
					reader,
					total_elems,
				)?,
			))
		} else {
			None
		};
		Ok(VecCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: BinReader::new(lengths_bytes),
			inner,
			elem_total: total_elems,
		})
	}

	#[inline]
	fn open_cursor_par<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		if count == 0 {
			return Ok(VecCursor {
				lengths: BinReader::new(&[]),
				all_1byte: true,
				inner: None,
				elem_total: 0,
			});
		}
		let (lengths_bytes, total_elems) = scan_vec_lengths(reader, count)?;
		let inner = if total_elems > 0 {
			ensure_vec_inner_zero_width::<T>(total_elems)?;
			Some(Box::new(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_par(
					reader,
					total_elems,
				)?,
			))
		} else {
			None
		};
		Ok(VecCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: BinReader::new(lengths_bytes),
			inner,
			elem_total: total_elems,
		})
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (encoded, total) = scan_vec_lengths(reader, count)?;
		ensure_vec_inner_zero_width::<T>(total)?;
		let all_1byte = encoded.len() == count;
		let (_, rest, start) =
			split_quic_lengths(BinReader::new(encoded), all_1byte, range.start)?;
		let (lengths, _, elem_total) =
			split_quic_lengths(rest, all_1byte, range.len())?;
		let inner = if total > 0 {
			let selected = start..start + elem_total;
			let cursor =
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader, total, selected,
				)?;
			Some(Box::new(cursor))
		} else {
			None
		};
		Ok(VecCursor {
			lengths,
			all_1byte,
			inner,
			elem_total,
		})
	}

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
		ensure_vec_inner_zero_width::<T>(measure.total_bytes_or_elems)?;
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
		dst: OutputRegion<'a>,
		count: usize,
		measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		let prefixes_len = count
			.checked_add(measure.extra_prefix_bytes)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let (len_dst, data_dst) = dst.split(prefixes_len)?;
		Ok(DirectColumnWriter {
			w0: len_dst.into_writer(),
			w1: data_dst.into_writer(),
			w2: SliceWriter::empty(),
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
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::IS_ZERO_WIRE_WIDTH {
			let mut total = 0usize;
			for v in values.clone() {
				total = total
					.checked_add(v.len())
					.ok_or(BinError::LengthOverflow(v.len() as u64))?;
			}
			ensure_vec_inner_zero_width::<T>(total)?;
		}
		let total_elems =
			write_quic_lengths(values.clone().map(Vec::len), count, buffer)?;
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
		let (prefixes_len, total_elems) =
			sum_quic_lengths(values.clone().map(Vec::len))?;
		ensure_vec_inner_zero_width::<T>(total_elems)?;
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
		ensure_vec_inner_zero_width::<T>(total_elems)?;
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
		deserialize_vec_column_with::<T>(reader, count, false)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		deserialize_vec_column_with::<T>(reader, count, true)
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
			ensure_vec_inner_zero_width::<T>(total_elems)?;
			return Ok(Vec::new());
		}
		ensure_vec_inner_zero_width::<T>(total_elems)?;
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_range(
			bytes,
			payload_offset,
			total_elems,
			elem_start,
			elem_len,
		)
	}
}

fn deserialize_vec_column_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
) -> BinResult<Vec<Vec<T::DeserTarget>>> {
	if count == 0 {
		return Ok(Vec::new());
	}
	let (lengths_bytes, total_elems) = scan_vec_lengths(reader, count)?;
	if total_elems == 0 {
		return Ok((0..count).map(|_| Vec::new()).collect());
	}
	ensure_vec_inner_zero_width::<T>(total_elems)?;
	if use_par {
		<T::SequenceAlgorithm as SequenceInternalExt<T>>::deserialize_flattened_slices_par(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
	} else {
		<T::SequenceAlgorithm as SequenceInternalExt<T>>::deserialize_flattened_slices(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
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
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::IS_ZERO_WIRE_WIDTH {
			let mut total = 0usize;
			for slice in slices.clone() {
				for v in slice {
					total = total
						.checked_add(v.len())
						.ok_or(BinError::LengthOverflow(v.len() as u64))?;
				}
			}
			ensure_vec_inner_zero_width::<T>(total)?;
		}
		let inner_total = write_quic_lengths(
			slices.clone().flat_map(|s| s.iter().map(Vec::len)),
			total_elems,
			buffer,
		)?;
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
		let (prefixes_len, inner_total) =
			sum_quic_lengths(slices.clone().flat_map(|s| s.iter().map(Vec::len)))?;
		ensure_vec_inner_zero_width::<T>(inner_total)?;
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
}

impl<T> BinarySequenceAlgorithm<Vec<T>> for ColumnarVecAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[Vec<T>], buffer: &mut Vec<u8>) -> BinResult<()> {
		let start = buffer.len();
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
		let res = <Self as SequenceColumnExt<Vec<T>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
		if res.is_err() {
			buffer.truncate(start);
		}
		res
	}
}

/// Columnar sequence algorithm for derived non-fixed structs, derived enums,
/// and tuples implementing [`ColumnarSequence`].
pub struct ColumnarSequenceAlgorithm;

impl sealed::Sealed for ColumnarSequenceAlgorithm {}

#[inline(always)]
fn ensure_columnar_min_bytes<T: ColumnarSequence>(
	count: usize,
	remaining: usize,
) -> BinResult<()> {
	if count == 0 || T::HAS_ZERO_WIRE_WIDTH {
		return Ok(());
	}
	match T::min_column_bytes(count) {
		None => Err(BinError::LengthOverflow(count as u64)),
		Some(0) => Ok(()),
		Some(needed) => {
			if needed > remaining {
				return Err(BinError::UnexpectedEof { needed, remaining });
			}
			Ok(())
		}
	}
}

impl<T> SequenceColumnExt<T> for ColumnarSequenceAlgorithm
where
	T: ColumnarSequence,
{
	type Cursor<'a> = VecDequeCursor<T::DeserTarget>;
	const IS_ZERO_WIRE_WIDTH: bool = T::HAS_ZERO_WIRE_WIDTH;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(VecDequeCursor(
			<Self as SequenceColumnExt<T>>::deserialize_column(reader, count)?.into(),
		))
	}

	#[inline]
	fn open_cursor_par<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Ok(VecDequeCursor(
			<Self as SequenceColumnExt<T>>::deserialize_column_par(reader, count)?
				.into(),
		))
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		ensure_columnar_min_bytes::<T>(count, reader.remaining())?;
		let rows = if range == (0..count) {
			T::deserialize_column(reader, count)?
		} else {
			T::deserialize_column_range(reader, count, range)?
		};
		Ok(VecDequeCursor(rows.into()))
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
		ensure_columnar_min_bytes::<T>(count, bytes.len() - offset)?;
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
		ensure_columnar_min_bytes::<T>(count, reader.remaining())?;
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
		ensure_columnar_min_bytes::<T>(count, reader.remaining())?;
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
		ensure_columnar_min_bytes::<T>(count, bytes.len() - offset)?;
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
		append_atomic(buffer, |buffer| {
			if T::HAS_ZERO_WIRE_WIDTH {
				ensure_collection_len::<T::DeserTarget>(values.len(), 0, Some(0), 0)?;
			}
			T::serialize_slice_with_len(values, buffer)
		})
	}

	#[inline]
	fn serialized_len(values: &[T]) -> BinResult<usize> {
		if T::HAS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(values.len(), 0, Some(0), 0)?;
		}
		let col_len = if values.is_empty() {
			0
		} else {
			T::column_serialized_len_slice(values)?
		};
		serialized_len_prefix(values.len())?
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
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

trait EnumTagInt: LePrimitive + Ord {
	const ZERO: Self;
	const MAX_EXHAUSTIVE: usize;
	fn from_tag(tag: usize) -> Self;
	fn to_usize(self) -> usize;
	fn to_u32(self) -> u32;
}

impl EnumTagInt for u8 {
	const ZERO: Self = 0;
	const MAX_EXHAUSTIVE: usize = 256;
	#[inline(always)]
	fn from_tag(tag: usize) -> Self {
		tag as u8
	}
	#[inline(always)]
	fn to_usize(self) -> usize {
		usize::from(self)
	}
	#[inline(always)]
	fn to_u32(self) -> u32 {
		u32::from(self)
	}
}

impl EnumTagInt for u16 {
	const ZERO: Self = 0;
	const MAX_EXHAUSTIVE: usize = 65_536;
	#[inline(always)]
	fn from_tag(tag: usize) -> Self {
		tag as u16
	}
	#[inline(always)]
	fn to_usize(self) -> usize {
		usize::from(self)
	}
	#[inline(always)]
	fn to_u32(self) -> u32 {
		u32::from(self)
	}
}

impl EnumTagInt for u32 {
	const ZERO: Self = 0;
	const MAX_EXHAUSTIVE: usize = usize::MAX;
	#[inline(always)]
	fn from_tag(tag: usize) -> Self {
		tag as u32
	}
	#[inline(always)]
	fn to_usize(self) -> usize {
		self as usize
	}
	#[inline(always)]
	fn to_u32(self) -> u32 {
		self
	}
}

#[cold]
#[inline(never)]
fn find_invalid_enum_tag<T: UnitEnumColumn, Tag: EnumTagInt>(
	bytes: &[u8],
	max_v: usize,
) -> BinError {
	let tag = bytes
		.chunks_exact(mem::size_of::<Tag>())
		.map(Tag::from_le_slice)
		.find(|t| t.to_usize() >= max_v)
		.map_or(max_v as u32, Tag::to_u32);
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag,
	}
}

#[inline]
fn validate_enum_tags<T: UnitEnumColumn, Tag: EnumTagInt>(
	bytes: &[u8],
) -> BinResult<()> {
	let max_v = unit_enum_variant_count::<T>();
	if max_v >= Tag::MAX_EXHAUSTIVE {
		return Ok(());
	}
	let max_seen = bytes
		.chunks_exact(mem::size_of::<Tag>())
		.fold(Tag::ZERO, |acc, c| acc.max(Tag::from_le_slice(c)));
	if max_seen.to_usize() >= max_v {
		return Err(find_invalid_enum_tag::<T, Tag>(bytes, max_v));
	}
	Ok(())
}

#[inline]
fn write_enum_tags<'a, T: UnitEnumColumn + 'a, Tag: EnumTagInt>(
	values: impl Iterator<Item = &'a T>,
	count: usize,
	buffer: &mut Vec<u8>,
) -> BinResult<()> {
	let byte_len = count
		.checked_mul(mem::size_of::<Tag>())
		.ok_or(BinError::LengthOverflow(count as u64))?;
	append_reserved_vec(buffer, byte_len, |region| {
		let mut w = region.into_writer();
		Tag::write_le_iter(
			&mut w,
			count,
			values.map(|v| Tag::from_tag(v.to_dense_tag())),
		)?;
		w.finish()
	})
}

#[inline]
fn validate_enum_column_at<T: UnitEnumColumn, Tag: EnumTagInt>(
	bytes: &[u8],
	offset: usize,
	count: usize,
) -> BinResult<usize> {
	let byte_len = count
		.checked_mul(mem::size_of::<Tag>())
		.ok_or(BinError::LengthOverflow(count as u64))?;
	ensure_len_at(bytes, offset, byte_len)?;
	validate_enum_tags::<T, Tag>(&bytes[offset..offset + byte_len])?;
	Ok(byte_len)
}

#[inline]
fn decode_enum_tags_vec<T: UnitEnumColumn, Tag: EnumTagInt>(
	reader: &mut BinReader<'_>,
	count: usize,
) -> BinResult<Vec<T>> {
	let width = mem::size_of::<Tag>();
	let byte_len = count
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(count as u64))?;
	let bytes = reader.read_exact(byte_len)?;
	validate_enum_tags::<T, Tag>(bytes)?;
	Ok(bytes
		.chunks_exact(width)
		.map(|c| T::from_dense_tag_or_first(Tag::from_le_slice(c).to_usize()))
		.collect())
}

#[inline]
fn read_enum_tag_at<Tag: EnumTagInt>(
	bytes: &[u8],
	offset: usize,
	count: usize,
	index: usize,
) -> BinResult<u32> {
	let width = mem::size_of::<Tag>();
	let byte_len = count
		.checked_mul(width)
		.ok_or(BinError::LengthOverflow(count as u64))?;
	ensure_len_at(bytes, offset, byte_len)?;
	let pos = offset + index * width;
	Ok(Tag::from_le_slice(&bytes[pos..pos + width]).to_u32())
}

#[doc(hidden)]
pub struct UnitEnumCursor<'a, T> {
	inner: BitmapCursor<'a>,
	_marker: std::marker::PhantomData<fn() -> T>,
}

impl<T: UnitEnumColumn> ColumnCursor for UnitEnumCursor<'_, T> {
	type Item = T;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<T> {
		match const { unit_enum_variant_count::<T>() } {
			1 => Ok(T::from_dense_tag_or_first(0)),
			2 => Ok(T::from_dense_tag_or_first(usize::from(
				self.inner.next_bit()?,
			))),
			3..=256 => {
				let Some((&b, tail)) = self.inner.bytes.split_first() else {
					return Err(BinError::UnexpectedEof {
						needed: 1,
						remaining: 0,
					});
				};
				self.inner.bytes = tail;
				Ok(T::from_dense_tag_or_first(usize::from(b)))
			}
			257..=65_536 => {
				let Some((h, tail)) = self.inner.bytes.split_at_checked(2) else {
					return Err(BinError::UnexpectedEof {
						needed: 2,
						remaining: self.inner.bytes.len(),
					});
				};
				self.inner.bytes = tail;
				Ok(T::from_dense_tag_or_first(usize::from(u16::from_le_slice(
					h,
				))))
			}
			_ => {
				let Some((h, tail)) = self.inner.bytes.split_at_checked(4) else {
					return Err(BinError::UnexpectedEof {
						needed: 4,
						remaining: self.inner.bytes.len(),
					});
				};
				self.inner.bytes = tail;
				Ok(T::from_dense_tag_or_first(u32::from_le_slice(h) as usize))
			}
		}
	}

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let (l, r) = match const { unit_enum_variant_count::<T>() } {
			1 => (BitmapCursor::new(&[]), BitmapCursor::new(&[])),
			2 => self.inner.split_bits(mid)?,
			n => {
				let width = if n <= 256 {
					1
				} else if n <= 65_536 {
					2
				} else {
					4
				};
				let byte_mid = mid
					.checked_mul(width)
					.ok_or(BinError::LengthOverflow(mid as u64))?;
				let Some((lb, rb)) = self.inner.bytes.split_at_checked(byte_mid)
				else {
					return Err(BinError::UnexpectedEof {
						needed: byte_mid,
						remaining: self.inner.bytes.len(),
					});
				};
				(BitmapCursor::new(lb), BitmapCursor::new(rb))
			}
		};
		Ok((
			Self {
				inner: l,
				_marker: std::marker::PhantomData,
			},
			Self {
				inner: r,
				_marker: std::marker::PhantomData,
			},
		))
	}
}

#[allow(private_interfaces)]
impl<T> SequenceColumnExt<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	type Cursor<'a> = UnitEnumCursor<'a, T>;
	const SUPPORTS_DIRECT_ENCODE: bool = true;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = T::VARIANT_COUNT != 2;
	const IS_ZERO_WIRE_WIDTH: bool = T::VARIANT_COUNT == 1;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let bytes = match const { unit_enum_variant_count::<T>() } {
			1 => &[],
			2 => reader.read_exact(count.div_ceil(8))?,
			3..=256 => {
				let b = reader.read_exact(count)?;
				validate_enum_tags::<T, u8>(b)?;
				b
			}
			257..=65_536 => {
				let byte_len = count
					.checked_mul(2)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				let b = reader.read_exact(byte_len)?;
				validate_enum_tags::<T, u16>(b)?;
				b
			}
			_ => {
				let byte_len = count
					.checked_mul(4)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				let b = reader.read_exact(byte_len)?;
				validate_enum_tags::<T, u32>(b)?;
				b
			}
		};
		Ok(UnitEnumCursor {
			inner: BitmapCursor::new(bytes),
			_marker: std::marker::PhantomData,
		})
	}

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
		dst: OutputRegion<'a>,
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
				writer.w0.write_arrays_iter(tile_len, values, |v| {
					[v.to_dense_tag() as u8]
				})?;
			}
			257..=65_536 => {
				writer.w0.write_arrays_iter(tile_len, values, |v| {
					(v.to_dense_tag() as u16).to_le_bytes()
				})?;
			}
			_ => {
				writer.w0.write_arrays_iter(tile_len, values, |v| {
					(v.to_dense_tag() as u32).to_le_bytes()
				})?;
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
			2 => (value.to_dense_tag() as u16).write_le_direct(&mut writer.w0),
			_ => (value.to_dense_tag() as u32).write_le_direct(&mut writer.w0),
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
		if count == 0 {
			return Ok(());
		}
		match unit_enum_variant_count::<T>() {
			1 => Ok(()),
			2 => {
				write_bitmask_iter(
					values.map(|value| value.to_dense_tag() == 1),
					count,
					buffer,
				);
				Ok(())
			}
			3..=256 => write_enum_tags::<T, u8>(values, count, buffer),
			257..=65_536 => write_enum_tags::<T, u16>(values, count, buffer),
			_ => write_enum_tags::<T, u32>(values, count, buffer),
		}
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
		ensure_len_at(bytes, offset, 0)?;
		if count == 0 {
			return Ok(0);
		}
		match unit_enum_variant_count::<T>() {
			1 => Ok(0),
			2 => {
				let byte_len = count.div_ceil(8);
				ensure_len_at(bytes, offset, byte_len)?;
				Ok(byte_len)
			}
			3..=256 => validate_enum_column_at::<T, u8>(bytes, offset, count),
			257..=65_536 => validate_enum_column_at::<T, u16>(bytes, offset, count),
			_ => validate_enum_column_at::<T, u32>(bytes, offset, count),
		}
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T>> {
		if count == 0 {
			return Ok(Vec::new());
		}
		match unit_enum_variant_count::<T>() {
			1 => Ok((0..count).map(|_| T::from_dense_tag_or_first(0)).collect()),
			2 => {
				let bytes = reader.read_exact(count.div_ceil(8))?;
				let mut out = Vec::with_capacity(count);
				unpack_bits_into(bytes, count, |_, bit| {
					out.push(T::from_dense_tag_or_first(usize::from(bit)));
				});
				Ok(out)
			}
			3..=256 => decode_enum_tags_vec::<T, u8>(reader, count),
			257..=65_536 => decode_enum_tags_vec::<T, u16>(reader, count),
			_ => decode_enum_tags_vec::<T, u32>(reader, count),
		}
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let tag = match unit_enum_variant_count::<T>() {
			1 => {
				ensure_len_at(bytes, offset, 0)?;
				0u32
			}
			2 => {
				let byte_len = count.div_ceil(8);
				ensure_len_at(bytes, offset, byte_len)?;
				u32::from(read_bit_at(&bytes[offset..offset + byte_len], index))
			}
			3..=256 => read_enum_tag_at::<u8>(bytes, offset, count, index)?,
			257..=65_536 => read_enum_tag_at::<u16>(bytes, offset, count, index)?,
			_ => read_enum_tag_at::<u32>(bytes, offset, count, index)?,
		};
		T::from_dense_tag(tag as usize).ok_or_else(|| BinError::InvalidEnumTag {
			type_name: std::any::type_name::<T>(),
			tag,
		})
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
		writer: &mut SliceWriter<'_>,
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
		let total = Self::serialized_len(values)?;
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
}
