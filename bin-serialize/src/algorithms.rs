use std::marker::PhantomData;
use std::mem;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor,
	ColumnarSequence, FixedWidth, ParColumnCursor, SequenceColumnExt,
	UnitEnumColumn, VecDequeCursor, advance_by_value, decode_column_cursor_par,
	sealed::{self, SequenceInternalExt},
};
use crate::direct::{
	DirectEncode, DirectLayout, Fallback, LengthWriter, Lengths, OptionWriter,
	OutputRegion, SliceWriter, append_reserved_vec,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, bounded_capacity_for, check_zero_width_collection_len, ensure_len_at,
	read_len, read_len_at_with_prefix_len, read_varint_u32,
	read_varint_u32_at_with_prefix_len, serialized_len_prefix,
	serialized_varint_u64_len, write_len, write_varint_u64,
};
use crate::reader::BinReader;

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

// ---------------------------------------------------------------------------
// ScanningSequenceAlgorithm
// ---------------------------------------------------------------------------

/// The general sequence algorithm for variable-width elements.
///
/// Encodes a canonical varint length prefix followed by each element back-to-back.
pub struct ScanningSequenceAlgorithm;

impl sealed::Sealed for ScanningSequenceAlgorithm {}

impl<T> SequenceColumnExt<T> for ScanningSequenceAlgorithm
where
	T: BinSerialize,
{
	type Cursor<'a> = VecDequeCursor<T::DeserTarget>;
	type ParCursor<'a> = VecDequeCursor<T::DeserTarget>;
	type Direct = Fallback;
	const IS_ZERO_WIRE_WIDTH: bool = T::WIRE_WIDTH.is_zero();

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
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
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
		if T::WIRE_WIDTH.is_zero() {
			check_zero_width_collection_len::<T::DeserTarget>(count)?;
		}
		let skip = |reader: &mut BinReader<'_>, n| {
			let size = <Self as SequenceColumnExt<T>>::column_serialized_len_at(
				reader.rest(),
				0,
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
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let prefix = serialized_len_prefix(values.len());
		let payload = match T::WIRE_WIDTH.as_fixed() {
			Some(width) => values.len().saturating_mul(width),
			None => values
				.len()
				.saturating_mul(mem::size_of::<T>().min(8))
				.min(crate::format::MAX_PREALLOC_BYTES),
		};
		buffer.reserve(prefix.saturating_add(payload));
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<T>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}

// ---------------------------------------------------------------------------
// FixedSequenceAlgorithm (enforces T: FixedWidth at compile time!)
// ---------------------------------------------------------------------------

/// The sequence algorithm for types implementing [`FixedWidth`].
///
/// Encodes a canonical varint element count followed by tightly packed
/// fixed-width regions, validating the complete payload length before decoding
/// any element.
pub struct FixedSequenceAlgorithm;

impl sealed::Sealed for FixedSequenceAlgorithm {}

#[inline]
fn write_fixed_regions<'a, T: FixedWidth + 'a>(
	writer: &mut SliceWriter<'_>,
	values: impl Iterator<Item = &'a T>,
) {
	let width = T::WIDTH;
	if width == 0 {
		for value in values {
			let _ = value.encode_region(&mut []);
		}
	} else {
		for value in values {
			let slot = writer.next_slice_mut(width);
			let res = value.encode_region(slot);
			debug_assert!(res.is_ok());
		}
	}
}

#[inline]
fn decode_fixed_region_par<T: FixedWidth>(region: &[u8]) -> BinResult<T::DeserTarget> {
	let mut elem_reader = BinReader::new(region);
	let value = T::deserialize_par(&mut elem_reader)?;
	if !elem_reader.is_empty() {
		return Err(BinError::InvalidRegionLength {
			expected: region.len() - elem_reader.remaining(),
			actual: region.len(),
		});
	}
	Ok(value)
}

#[inline(never)]
fn deserialize_fixed_column_with<T: FixedWidth>(
	reader: &mut BinReader<'_>,
	count: usize,
	mut decode: impl FnMut(&[u8]) -> BinResult<T::DeserTarget>,
) -> BinResult<Vec<T::DeserTarget>> {
	let width = T::WIDTH;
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
#[derive(Default)]
pub struct FixedDirect;

impl<T: FixedWidth> DirectEncode<T> for FixedDirect {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = DirectLayout::Fixed;

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		count * T::WIDTH
	}

	#[inline(always)]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> SliceWriter<'a> {
		dst.into_writer()
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut SliceWriter<'_>,
		values: impl Iterator<Item = &'a T> + Clone,
		_tile_len: usize,
	) where
		T: 'a,
	{
		write_fixed_regions(writer, values);
	}

	#[inline(always)]
	fn write_one(writer: &mut SliceWriter<'_>, value: &T) {
		let width = T::WIDTH;
		if width == 0 {
			let _ = value.encode_region(&mut []);
		} else {
			let slot = writer.next_slice_mut(width);
			let res = value.encode_region(slot);
			debug_assert!(res.is_ok());
		}
	}
}

#[doc(hidden)]
pub struct FixedCursor<'a, T> {
	bytes: &'a [u8],
	use_par: bool,
	_marker: PhantomData<fn() -> T>,
}

impl<T: FixedWidth> ColumnCursor for FixedCursor<'_, T> {
	type Item = T::DeserTarget;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<T::DeserTarget> {
		let width = T::WIDTH;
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
}

impl<T: FixedWidth> ParColumnCursor for FixedCursor<'_, T> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let width = T::WIDTH;
		if width == 0 {
			return Ok((
				Self {
					bytes: &[],
					use_par: self.use_par,
					_marker: PhantomData,
				},
				Self {
					bytes: &[],
					use_par: self.use_par,
					_marker: PhantomData,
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
				_marker: PhantomData,
			},
			Self {
				bytes: r,
				use_par: self.use_par,
				_marker: PhantomData,
			},
		))
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

#[allow(private_interfaces)]
impl<T: FixedWidth> SequenceColumnExt<T> for FixedSequenceAlgorithm {
	type Cursor<'a> = FixedCursor<'a, T>;
	type ParCursor<'a> = FixedCursor<'a, T>;
	type Direct = FixedDirect;
	const IS_ZERO_WIRE_WIDTH: bool = T::WIDTH == 0;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let payload_len = count
			.checked_mul(T::WIDTH)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let bytes = reader.read_exact(payload_len)?;
		Ok(FixedCursor {
			bytes,
			use_par: false,
			_marker: PhantomData,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let mut c = <Self as SequenceColumnExt<T>>::open_cursor(reader, count)?;
		c.use_par = true;
		Ok(c)
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		let width = T::WIDTH;
		if width == 0 {
			for value in values {
				let _ = value.encode_region(&mut []);
			}
			return;
		}
		let payload_len = count * width;
		let start = buffer.len();
		let end = start + payload_len;
		buffer.resize(end, 0);
		for (value, region) in values.zip(buffer[start..end].chunks_exact_mut(width)) {
			let res = value.encode_region(region);
			debug_assert!(res.is_ok());
		}
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		count * T::WIDTH
	}

	#[inline]
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		ensure_len_at(bytes, offset, 0)?;
		let payload_len = count
			.checked_mul(T::WIDTH)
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
		let width = T::WIDTH;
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

impl<T: FixedWidth> SequenceInternalExt<T> for FixedSequenceAlgorithm {
	type ArraySequenceAlgorithm<const N: usize> = FixedSequenceAlgorithm;

	#[inline]
	fn direct_write_slice(writer: &mut SliceWriter<'_>, values: &[T]) {
		write_fixed_regions(writer, values.iter());
	}

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		<Self as SequenceColumnExt<T>>::serialize_column(
			slices.flat_map(|slice| slice.iter()),
			total_elems,
			buffer,
		);
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		total_elems * T::WIDTH
	}
}

impl<T: FixedWidth> BinarySequenceAlgorithm<T> for FixedSequenceAlgorithm {
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let total_len = Self::serialized_len(values);
		buffer.reserve(total_len);
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<T>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}

// ---------------------------------------------------------------------------
// PrimitiveSequenceAlgorithm & ByteSequenceAlgorithm
// ---------------------------------------------------------------------------

/// A bulk-copy sequence algorithm for fixed-width numeric primitives
/// (`u8`..`u128`, `i8`..`i128`, `f32`, `f64`).
pub struct PrimitiveSequenceAlgorithm;

impl sealed::Sealed for PrimitiveSequenceAlgorithm {}

trait LePrimitive: FixedWidth<DeserTarget = Self> + Copy {
	fn write_le_direct(self, writer: &mut SliceWriter<'_>);
	fn write_le_iter(
		writer: &mut SliceWriter<'_>,
		count: usize,
		values: impl Iterator<Item = Self>,
	);
	fn from_le_slice(bytes: &[u8]) -> Self;

	#[inline]
	fn append_slice_le(values: &[Self], buffer: &mut Vec<u8>) {
		let byte_len = values.len() * mem::size_of::<Self>();
		append_reserved_vec(buffer, byte_len, |region| {
			let mut w = region.into_writer();
			Self::write_le_iter(&mut w, values.len(), values.iter().copied());
			w.finish();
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
				fn write_le_direct(self, writer: &mut SliceWriter<'_>) {
					writer.write_fixed(self.to_le_bytes());
				}

				#[inline(always)]
				fn write_le_iter(
					writer: &mut SliceWriter<'_>,
					count: usize,
					values: impl Iterator<Item = Self>,
				) {
					writer.write_arrays_iter(count, values, <$ty>::to_le_bytes);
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
#[derive(Default)]
pub struct PrimitiveDirect;

#[allow(private_bounds)]
impl<T: LePrimitive> DirectEncode<T> for PrimitiveDirect {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = DirectLayout::Fixed;

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		count * mem::size_of::<T>()
	}

	#[inline(always)]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> SliceWriter<'a> {
		dst.into_writer()
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut SliceWriter<'_>,
		values: impl Iterator<Item = &'a T> + Clone,
		tile_len: usize,
	) where
		T: 'a,
	{
		T::write_le_iter(writer, tile_len, values.copied());
	}

	#[inline(always)]
	fn write_one(writer: &mut SliceWriter<'_>, value: &T) {
		value.write_le_direct(writer);
	}
}

#[doc(hidden)]
pub struct PrimitiveCursor<'a, T> {
	bytes: &'a [u8],
	_marker: PhantomData<fn() -> T>,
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
}

impl<T: LePrimitive> ParColumnCursor for PrimitiveCursor<'_, T> {
	type Cursor = Self;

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
				_marker: PhantomData,
			},
			Self {
				bytes: r,
				_marker: PhantomData,
			},
		))
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

#[allow(private_bounds, private_interfaces)]
impl<T: LePrimitive> SequenceColumnExt<T> for PrimitiveSequenceAlgorithm {
	type Cursor<'a> = PrimitiveCursor<'a, T>;
	type ParCursor<'a> = PrimitiveCursor<'a, T>;
	type Direct = PrimitiveDirect;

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
			_marker: PhantomData,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		<Self as SequenceColumnExt<T>>::open_cursor(reader, count)
	}

	#[inline]
	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		let byte_len = count * mem::size_of::<T>();
		append_reserved_vec(buffer, byte_len, |region| {
			let mut w = region.into_writer();
			T::write_le_iter(&mut w, count, values.copied());
			w.finish();
		});
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		count * mem::size_of::<T>()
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

	#[inline]
	fn direct_write_slice(writer: &mut SliceWriter<'_>, values: &[T]) {
		T::write_le_iter(writer, values.len(), values.iter().copied());
	}

	#[inline]
	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		let byte_len = total_elems * mem::size_of::<T>();
		buffer.reserve(byte_len);
		for slice in slices {
			T::append_slice_le(slice, buffer);
		}
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		total_elems * mem::size_of::<T>()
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
				let end = pos + span;
				let slice = bytes.get(pos..end).ok_or(BinError::UnexpectedEof {
					needed: span,
					remaining: bytes.len().saturating_sub(pos),
				})?;
				out.push(T::decode_vec_le(slice));
				pos = end;
			}
		} else {
			let mut len_reader = BinReader::new(lengths_bytes);
			for _ in 0..count {
				let len = read_len(&mut len_reader)?;
				let span = len
					.checked_mul(width)
					.ok_or(BinError::LengthOverflow(len as u64))?;
				let end = pos
					.checked_add(span)
					.ok_or(BinError::LengthOverflow(span as u64))?;
				let slice = bytes.get(pos..end).ok_or(BinError::UnexpectedEof {
					needed: span,
					remaining: bytes.len().saturating_sub(pos),
				})?;
				out.push(T::decode_vec_le(slice));
				pos = end;
			}
		}
		Ok(out)
	}
}

#[allow(private_bounds)]
impl<T: LePrimitive> BinarySequenceAlgorithm<T> for PrimitiveSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let total_len = Self::serialized_len(values);
		buffer.reserve(total_len);
		write_len(buffer, values.len());
		T::append_slice_le(values, buffer);
	}
}

/// A bulk-copy sequence algorithm for `u8` slices and vectors.
pub type ByteSequenceAlgorithm = PrimitiveSequenceAlgorithm;

// ---------------------------------------------------------------------------
// StringCollectionAlgorithm (typed validated StringCursor vs RawStringCursor)
// ---------------------------------------------------------------------------

/// A columnar sequence and array algorithm for `String` collections.
///
/// - `Vec<String>` / `[String]`: `[count] [len_0 .. len_{count-1}] [utf8_bytes]`
/// - `[String; N]`: `[len_0 .. len_{N-1}] [utf8_bytes]`
pub struct StringCollectionAlgorithm;

impl sealed::Sealed for StringCollectionAlgorithm {}

#[inline]
fn split_quic_lengths<'a>(
	lengths: &'a [u8],
	all_1byte: bool,
	mid: usize,
) -> BinResult<(&'a [u8], &'a [u8], usize)> {
	if all_1byte {
		let Some((left, right)) = lengths.split_at_checked(mid) else {
			return Err(BinError::UnexpectedEof {
				needed: mid,
				remaining: lengths.len(),
			});
		};
		let sum: usize = left.iter().map(|&b| usize::from(b)).sum();
		return Ok((left, right, sum));
	}
	let mut reader = BinReader::new(lengths);
	let mut sum = 0usize;
	for _ in 0..mid {
		let len = read_len(&mut reader)?;
		sum = sum
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	let split_pos = lengths.len() - reader.remaining();
	Ok((&lengths[..split_pos], &lengths[split_pos..], sum))
}

/// Validated string column cursor — UTF-8 is validated on construction so
/// reading from unvalidated bytes is unrepresentable.
#[doc(hidden)]
pub struct StringCursor<'a> {
	lengths: BinReader<'a>,
	all_1byte: bool,
	rest: &'a str,
}

impl ColumnCursor for StringCursor<'_> {
	type Item = String;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<String> {
		let len = if self.all_1byte {
			usize::from(self.lengths.read_u8()?)
		} else {
			read_len(&mut self.lengths)?
		};
		take_utf8_str(&mut self.rest, len)
	}
}

/// Unvalidated parallel string column handle — supports splitting across worker
/// threads and must be converted into [`StringCursor`] via [`ParColumnCursor::into_cursor`]
/// (which validates UTF-8) before any strings can be read.
#[doc(hidden)]
pub struct RawStringCursor<'a> {
	lengths: &'a [u8],
	all_1byte: bool,
	payload: &'a [u8],
}

impl<'a> ParColumnCursor for RawStringCursor<'a> {
	type Cursor = StringCursor<'a>;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, byte_off) =
			split_quic_lengths(self.lengths, self.all_1byte, mid)?;
		let Some((left_p, right_p)) = self.payload.split_at_checked(byte_off) else {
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
			},
			Self {
				lengths: right_lens,
				all_1byte: self.all_1byte,
				payload: right_p,
			},
		))
	}

	#[inline]
	fn into_cursor(self) -> BinResult<StringCursor<'a>> {
		let rest = validate_utf8(self.payload)?;
		Ok(StringCursor {
			lengths: BinReader::new(self.lengths),
			all_1byte: self.all_1byte,
			rest,
		})
	}
}

impl DirectEncode<String> for Lengths {
	type Writer<'a> = LengthWriter<'a, SliceWriter<'a>>;
	const LAYOUT: DirectLayout = DirectLayout::Lengths;

	#[inline(always)]
	fn measure(&mut self, value: &String) {
		self.add(value.len());
	}

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		self.prefix_bytes(count) + self.total
	}

	#[inline]
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
	) -> LengthWriter<'a, SliceWriter<'a>> {
		self.split(dst, count, OutputRegion::into_writer)
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut LengthWriter<'_, SliceWriter<'_>>,
		values: impl Iterator<Item = &'a String> + Clone,
		_tile_len: usize,
	) where
		String: 'a,
	{
		if writer.all_1byte {
			for value in values {
				writer.lengths.write_u8(value.len() as u8);
				writer.data.write_short_bytes(value.as_bytes());
			}
		} else {
			for value in values {
				writer.lengths.write_quic_len(value.len());
				writer.data.write_bytes(value.as_bytes());
			}
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut LengthWriter<'_, SliceWriter<'_>>, value: &String) {
		if writer.all_1byte {
			writer.lengths.write_u8(value.len() as u8);
			writer.data.write_short_bytes(value.as_bytes());
		} else {
			writer.lengths.write_quic_len(value.len());
			writer.data.write_bytes(value.as_bytes());
		}
	}
}

#[allow(private_interfaces)]
impl SequenceColumnExt<String> for StringCollectionAlgorithm {
	type Cursor<'a> = StringCursor<'a>;
	type ParCursor<'a> = RawStringCursor<'a>;
	type Direct = Lengths;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let (lengths_bytes, rest) = scan_string_payload(reader, count)?;
		Ok(StringCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: BinReader::new(lengths_bytes),
			rest,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let (lengths_bytes, payload) = scan_string_payload_raw(reader, count)?;
		Ok(RawStringCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: lengths_bytes,
			payload,
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		let metrics = string_payload_metrics_iter(values.clone(), count);
		let payload_len = metrics.total_len();
		buffer.reserve(payload_len);
		serialize_string_payload_iter(values, metrics, payload_len, buffer);
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		string_payload_metrics_iter(values, count).total_len()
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
		let before = reader.remaining();
		let cursor = Self::open_par_cursor(reader, count)?;
		let wire_bytes = before - reader.remaining();
		decode_column_cursor_par(
			cursor,
			count,
			wire_bytes,
			|c, mid, total| c.split_at(mid, total),
			|raw, n| {
				let mut c = raw.into_cursor()?;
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
		string_payload_metrics_iter(values, count).total_len()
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

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		String: 'a,
		I: Iterator<Item = &'a [String]> + Clone,
	{
		<Self as SequenceColumnExt<String>>::serialize_column(
			slices.flat_map(|slice| slice.iter()),
			total_elems,
			buffer,
		);
	}

	fn column_serialized_len_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
	) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a [String]> + Clone,
	{
		string_payload_metrics_iter(slices.flat_map(|s| s.iter()), total_elems)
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
	fn serialize(values: &[String], buffer: &mut Vec<u8>) {
		let metrics = string_payload_metrics_iter(values.iter(), values.len());
		let payload_len = metrics.total_len();
		buffer.reserve(serialized_len_prefix(values.len()) + payload_len);
		write_len(buffer, values.len());
		serialize_string_payload_iter(values.iter(), metrics, payload_len, buffer);
	}
}

impl<const N: usize> BinaryArrayAlgorithm<String, N> for StringCollectionAlgorithm {
	const WIRE_WIDTH: WireWidth = if N == 0 {
		WireWidth::Zero
	} else {
		WireWidth::Variable
	};

	fn serialize(values: &[String; N], buffer: &mut Vec<u8>) {
		let metrics = string_payload_metrics_iter(values.iter(), N);
		let payload_len = metrics.total_len();
		buffer.reserve(payload_len);
		serialize_string_payload_iter(values.iter(), metrics, payload_len, buffer);
	}

	fn serialized_len(values: &[String; N]) -> usize {
		string_payload_metrics_iter(values.iter(), N).total_len()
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
	fn total_len(self) -> usize {
		self.prefixes_len + self.bytes_len
	}

	#[inline]
	fn classify(
		count: usize,
		bytes_len: usize,
		len_or: usize,
		len_min: usize,
		mixed_prefixes: impl FnOnce() -> usize,
	) -> Self {
		if len_or <= 0x3f {
			return Self {
				prefixes_len: count,
				bytes_len,
				class: StringLenClass::All1Byte,
			};
		}
		if len_min >= 0x40 && len_or <= 0x3fff {
			return Self {
				prefixes_len: count * 2,
				bytes_len,
				class: StringLenClass::All2Byte,
			};
		}
		Self {
			prefixes_len: mixed_prefixes(),
			bytes_len,
			class: StringLenClass::Mixed,
		}
	}
}

#[inline(always)]
fn take_utf8_str<'a>(rest: &mut &'a str, len: usize) -> BinResult<String> {
	let (slice, tail) = rest.split_at_checked(len).ok_or(BinError::InvalidUtf8)?;
	*rest = tail;
	Ok(slice.to_owned())
}

fn string_payload_metrics_iter<'a, I>(values: I, count: usize) -> StringPayloadMetrics
where
	I: Iterator<Item = &'a String> + Clone,
{
	let (mut bytes_len, mut len_or, mut len_min) = (0usize, 0usize, usize::MAX);
	for value in values.clone() {
		let len = value.len();
		len_or |= len;
		len_min = len_min.min(len);
		bytes_len += len;
	}
	StringPayloadMetrics::classify(count, bytes_len, len_or, len_min, || {
		values.map(|v| serialized_len_prefix(v.len())).sum()
	})
}

fn serialize_string_payload_iter<'a, I>(
	values: I,
	metrics: StringPayloadMetrics,
	payload_len: usize,
	buffer: &mut Vec<u8>,
) where
	I: Iterator<Item = &'a String>,
{
	if payload_len == 0 {
		return;
	}
	append_reserved_vec(buffer, payload_len, |region| {
		let (len_dst, data_dst) = region.split(metrics.prefixes_len);
		let mut len_w = len_dst.into_writer();
		let mut data_w = data_dst.into_writer();
		match metrics.class {
			StringLenClass::All1Byte => {
				for value in values {
					let bytes = value.as_bytes();
					len_w.write_u8(bytes.len() as u8);
					data_w.write_short_bytes(bytes);
				}
			}
			StringLenClass::All2Byte => {
				for value in values {
					let bytes = value.as_bytes();
					len_w.write_fixed(
						((bytes.len() as u16) | (0b01 << 14)).to_be_bytes(),
					);
					data_w.write_bytes(bytes);
				}
			}
			StringLenClass::Mixed => {
				for value in values {
					let bytes = value.as_bytes();
					if bytes.len() <= 0x3f {
						len_w.write_u8(bytes.len() as u8);
						data_w.write_short_bytes(bytes);
					} else {
						len_w.write_quic_len(bytes.len());
						data_w.write_bytes(bytes);
					}
				}
			}
		}
		len_w.finish();
		data_w.finish();
	});
}

fn string_sequence_layout(
	bytes: &[u8],
	lengths_offset: usize,
	count: usize,
	index: Option<usize>,
) -> BinResult<StringSequenceLayout> {
	ensure_len_at(bytes, lengths_offset, count)?;
	let candidate = &bytes[lengths_offset..lengths_offset + count];
	if count <= usize::MAX / 64 && candidate.iter().all(|&byte| byte < 0x40) {
		let payload_len: usize =
			candidate.iter().map(|&byte| usize::from(byte)).sum();
		let payload_offset = lengths_offset + count;
		ensure_len_at(bytes, payload_offset, payload_len)?;
		let element = index.map(|target| {
			let start: usize = candidate[..target]
				.iter()
				.map(|&byte| usize::from(byte))
				.sum();
			(start, usize::from(candidate[target]))
		});
		return Ok(StringSequenceLayout {
			payload_offset,
			payload_len,
			element,
		});
	}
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
	let start_rest = reader.rest();
	let Some(candidate) = start_rest.get(..count) else {
		return Err(BinError::UnexpectedEof {
			needed: count,
			remaining: start_rest.len(),
		});
	};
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
	let lengths_len = start_rest.len() - reader.remaining();
	let payload = reader.read_exact(payload_len)?;
	Ok((&start_rest[..lengths_len], payload))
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

// ---------------------------------------------------------------------------
// StandardArrayAlgorithm & PackedBoolArrayAlgorithm
// ---------------------------------------------------------------------------

/// The default fixed-length array algorithm.
pub struct StandardArrayAlgorithm;

impl<T, const N: usize> BinaryArrayAlgorithm<T, N> for StandardArrayAlgorithm
where
	T: BinSerialize,
{
	const WIRE_WIDTH: WireWidth = T::WIRE_WIDTH.checked_mul(N);

	#[inline]
	fn serialize(values: &[T; N], buffer: &mut Vec<u8>) {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			buffer.reserve(width);
		}
		for value in values {
			value.serialize(buffer);
		}
	}

	#[inline]
	fn serialized_len(values: &[T; N]) -> usize {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			return width;
		}
		let mut total = 0usize;
		for value in values {
			total += value.serialized_len();
		}
		total
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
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
		if let Some(width) = <Self as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed()
		{
			let bytes = reader.read_exact(width)?;
			let mut sub = BinReader::with_max_depth(bytes, reader.remaining_depth());
			return try_init_array(|_| T::deserialize(&mut sub));
		}
		try_init_array(|_| T::deserialize(reader))
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		try_init_array(|_| T::deserialize_par(reader))
	}

	#[inline]
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()>
	where
		T: FixedWidth,
	{
		let element_width = T::WIDTH;
		let expected = element_width
			.checked_mul(N)
			.ok_or(BinError::LengthOverflow(N as u64))?;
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
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		let element_width = T::WIDTH;
		let expected = element_width
			.checked_mul(N)
			.ok_or(BinError::LengthOverflow(N as u64))?;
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
pub struct PackedBoolArrayAlgorithm;

impl<const N: usize> BinaryArrayAlgorithm<bool, N> for PackedBoolArrayAlgorithm {
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(N.div_ceil(8));

	#[inline]
	fn serialize(values: &[bool; N], buffer: &mut Vec<u8>) {
		buffer.reserve(const { N.div_ceil(8) });
		push_packed_bools(values, buffer);
	}

	#[inline]
	fn serialized_len(_: &[bool; N]) -> usize {
		const { N.div_ceil(8) }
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

// ---------------------------------------------------------------------------
// Bitmap helpers & PackedBoolSequenceAlgorithm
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
pub struct PackedBoolSequenceAlgorithm;

impl sealed::Sealed for PackedBoolSequenceAlgorithm {}

#[doc(hidden)]
#[derive(Default)]
pub struct BoolDirect;

impl DirectEncode<bool> for BoolDirect {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = DirectLayout::Bitmap;

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		count.div_ceil(8)
	}

	#[inline(always)]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> SliceWriter<'a> {
		dst.into_writer()
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut SliceWriter<'_>,
		values: impl Iterator<Item = &'a bool> + Clone,
		tile_len: usize,
	) where
		bool: 'a,
	{
		writer.write_bitmask_tile(values.copied(), tile_len);
	}
}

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
}

impl ParColumnCursor for BitmapCursor<'_> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		self.split_bits(mid)
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

#[allow(private_interfaces)]
impl SequenceColumnExt<bool> for PackedBoolSequenceAlgorithm {
	type Cursor<'a> = BitmapCursor<'a>;
	type ParCursor<'a> = BitmapCursor<'a>;
	type Direct = BoolDirect;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let bytes = reader.read_exact(count.div_ceil(8))?;
		Ok(BitmapCursor::new(bytes))
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		Self::open_cursor(reader, count)
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		write_bitmask_iter(values.copied(), count, buffer);
	}

	#[inline]
	fn column_serialized_len<'a, I>(_values: I, count: usize) -> usize
	where
		bool: 'a,
		I: Iterator<Item = &'a bool> + Clone,
	{
		count.div_ceil(8)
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

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		bool: 'a,
		I: Iterator<Item = &'a [bool]> + Clone,
	{
		write_bitmask_iter(
			slices.flat_map(|slice| slice.iter().copied()),
			total_elems,
			buffer,
		);
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		_slices: I,
		total_elems: usize,
	) -> usize
	where
		bool: 'a,
		I: Iterator<Item = &'a [bool]> + Clone,
	{
		total_elems.div_ceil(8)
	}
}

impl BinarySequenceAlgorithm<bool> for PackedBoolSequenceAlgorithm {
	fn serialize(values: &[bool], buffer: &mut Vec<u8>) {
		let total_len = Self::serialized_len(values);
		buffer.reserve(total_len);
		write_len(buffer, values.len());
		push_packed_bools(values, buffer);
	}
}

// ---------------------------------------------------------------------------
// ColumnarOptionAlgorithm (typed OptionDirect + validated OptionCursor)
// ---------------------------------------------------------------------------

/// Columnar sequence algorithm for `Vec<Option<T>>` and `Option<T>` columns.
pub struct ColumnarOptionAlgorithm;

impl sealed::Sealed for ColumnarOptionAlgorithm {}

#[doc(hidden)]
pub struct OptionDirect<T: BinSerialize> {
	some_count: usize,
	inner: <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct,
}

impl<T: BinSerialize> Default for OptionDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			some_count: 0,
			inner: Default::default(),
		}
	}
}

impl<T: BinSerialize> DirectEncode<Option<T>> for OptionDirect<T> {
	type Writer<'a> = OptionWriter<
		'a,
		<<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct as DirectEncode<T>>::Writer<'a>,
	>;
	const LAYOUT: DirectLayout =
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT.byte_aligned() {
			DirectLayout::Optional
		} else {
			DirectLayout::Fallback
		};

	#[inline(always)]
	fn measure(&mut self, value: &Option<T>) {
		type Inner<T> = <<T as BinSerialize>::SequenceAlgorithm as SequenceColumnExt<T>>::Direct;
		if Inner::<T>::LAYOUT.needs_measure() {
			if let Some(inner) = value {
				self.some_count += 1;
				self.inner.measure(inner);
			}
		} else {
			self.some_count += usize::from(value.is_some());
		}
	}

	#[inline]
	fn measured_len(&self, count: usize) -> usize {
		let bitmap_len = count.div_ceil(8);
		let payload_len = if self.some_count > 0 {
			self.inner.measured_len(self.some_count)
		} else {
			0
		};
		bitmap_len + payload_len
	}

	#[inline]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, count: usize) -> Self::Writer<'a> {
		let bitmap_len = count.div_ceil(8);
		let (bitmap_dst, inner_dst) = dst.split(bitmap_len);
		let inner = if self.some_count == 0 {
			Default::default()
		} else {
			self.inner.init_writer(inner_dst, self.some_count)
		};
		OptionWriter {
			bitmap: bitmap_dst.into_writer(),
			inner,
		}
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut Self::Writer<'_>,
		mut values: impl Iterator<Item = &'a Option<T>> + Clone,
		tile_len: usize,
	) where
		Option<T>: 'a,
	{
		type Inner<T> = <<T as BinSerialize>::SequenceAlgorithm as SequenceColumnExt<T>>::Direct;
		let mut pack_byte = |bits: usize| -> u8 {
			let mut byte = 0u8;
			for bit in 0..bits {
				if let Some(Some(inner)) = values.next() {
					byte |= 1u8 << bit;
					Inner::<T>::write_one(&mut writer.inner, inner);
				}
			}
			byte
		};
		if tile_len == 64 {
			let mut mask_bytes = [0u8; 8];
			for slot in &mut mask_bytes {
				*slot = pack_byte(8);
			}
			writer.bitmap.write_fixed(mask_bytes);
		} else {
			for _ in 0..(tile_len / 8) {
				writer.bitmap.write_u8(pack_byte(8));
			}
			let rem = tile_len % 8;
			if rem > 0 {
				writer.bitmap.write_u8(pack_byte(rem));
			}
		}
	}
}

#[doc(hidden)]
pub struct OptionCursor<'a, C> {
	bitmap: BitmapCursor<'a>,
	inner: Option<C>,
}

impl<C: ColumnCursor> ColumnCursor for OptionCursor<'_, C> {
	type Item = Option<C::Item>;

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
}

#[doc(hidden)]
pub struct ParOptionCursor<'a, P> {
	bitmap: BitmapCursor<'a>,
	inner: Option<P>,
	some_total: usize,
}

impl<'a, P: ParColumnCursor> ParColumnCursor for ParOptionCursor<'a, P> {
	type Cursor = OptionCursor<'a, P::Cursor>;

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

	#[inline]
	fn into_cursor(self) -> BinResult<Self::Cursor> {
		let inner = match self.inner {
			Some(p) => Some(p.into_cursor()?),
			None => None,
		};
		Ok(OptionCursor {
			bitmap: self.bitmap,
			inner,
		})
	}
}

#[allow(private_interfaces)]
impl<T> SequenceColumnExt<Option<T>> for ColumnarOptionAlgorithm
where
	T: BinSerialize,
{
	type Cursor<'a> =
		OptionCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>;
	type ParCursor<'a> =
		ParOptionCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>>;
	type Direct = OptionDirect<T>;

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
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let (bitmap, some_count) = read_option_bitmap::<T>(reader, count)?;
		let inner = if some_count > 0 {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor(
					reader, some_count,
				)?,
			)
		} else {
			None
		};
		Ok(ParOptionCursor {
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
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		if count == 0 {
			return;
		}
		if option_payload_single_pass::<T>() {
			let direct =
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::default();
			let item_width = direct.measured_len(1);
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
						write_direct_one_to_vec::<T>(&direct, inner, item_width, buffer);
					}
				}
				buffer[bitmap_start + byte_idx] = byte;
			}
			return;
		}
		let bitmap_start = buffer.len();
		write_bitmask_iter(values.clone().map(Option::is_some), count, buffer);
		let some_count = count_bitmap_ones(&buffer[bitmap_start..], count);
		if some_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::serialize_column(
				values.filter_map(Option::as_ref),
				some_count,
				buffer,
			);
		}
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let some_count = values.clone().filter(|opt| opt.is_some()).count();
		let payload_len = if some_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len(
				values.filter_map(Option::as_ref),
				some_count,
			)
		} else {
			0
		};
		count.div_ceil(8) + payload_len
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

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		Option<T>: 'a,
		I: Iterator<Item = &'a [Option<T>]> + Clone,
	{
		<Self as SequenceColumnExt<Option<T>>>::serialize_column(
			slices.flat_map(|s| s.iter()),
			total_elems,
			buffer,
		);
	}

	fn column_serialized_len_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
	) -> usize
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
	fn serialize(values: &[Option<T>], buffer: &mut Vec<u8>) {
		let prefix = serialized_len_prefix(values.len());
		let min_needed = prefix.saturating_add(values.len().div_ceil(8));
		if option_payload_single_pass::<T>() {
			buffer.reserve(min_needed);
			write_len(buffer, values.len());
			serialize_option_slice_single_pass(values, buffer);
			return;
		}
		if buffer.capacity() - buffer.len() < min_needed {
			let hint = <Self as SequenceColumnExt<Option<T>>>::column_size_hint(
				values.iter(),
				values.len(),
			);
			buffer.reserve(prefix.saturating_add(hint));
		}
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<Option<T>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}

#[inline(always)]
const fn option_payload_single_pass<T: BinSerialize>() -> bool {
	<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT.is_fixed()
}

#[inline(always)]
fn write_direct_one_to_vec<T: BinSerialize>(
	direct: &<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct,
	value: &T,
	item_width: usize,
	buffer: &mut Vec<u8>,
) {
	type Inner<T> = <<T as BinSerialize>::SequenceAlgorithm as SequenceColumnExt<T>>::Direct;
	append_reserved_vec(buffer, item_width, |region| {
		let mut w = direct.init_writer(region, 1);
		Inner::<T>::write_one(&mut w, value);
		crate::direct::Finish::finish(w);
	});
}

fn serialize_option_slice_single_pass<T: BinSerialize>(
	values: &[Option<T>],
	buffer: &mut Vec<u8>,
) {
	type Inner<T> = <<T as BinSerialize>::SequenceAlgorithm as SequenceColumnExt<T>>::Direct;
	if values.is_empty() {
		return;
	}
	let direct = Inner::<T>::default();
	let item_width = direct.measured_len(1);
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
		if item_width > 0 && mask != 0 {
			let ones = mask.count_ones() as usize;
			let needed = ones * item_width;
			append_reserved_vec(buffer, needed, |region| {
				let mut w = direct.init_writer(region, ones);
				let mut m = mask;
				while m != 0 {
					let bit = m.trailing_zeros() as usize;
					m &= m - 1;
					if let Some(inner) = &chunk[bit] {
						Inner::<T>::write_one(&mut w, inner);
					}
				}
				crate::direct::Finish::finish(w);
			});
		}
	}
	if !rem.is_empty() {
		let mut mask = 0u8;
		for (bit, opt) in rem.iter().enumerate() {
			if let Some(inner) = opt {
				mask |= 1u8 << bit;
				if item_width > 0 {
					write_direct_one_to_vec::<T>(&direct, inner, item_width, buffer);
				}
			}
		}
		buffer[bitmap_start + chunks.len()] = mask;
	}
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
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor(
			reader, some_count,
		)?
		.into_cursor()?
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
			reader, some_count,
		)?
	};
	let mut scanner = BitmapSetBitScanner::new(bitmap, count);
	let out_slice = out.as_mut_slice();
	for _ in 0..some_count {
		let val = inner.next_item()?;
		let Some(row) = scanner.next_set_bit() else {
			return Err(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			});
		};
		let Some(slot) = out_slice.get_mut(row) else {
			return Err(BinError::IndexOutOfBounds {
				index: row,
				len: count,
			});
		};
		*slot = Some(val);
	}
	Ok(out)
}

// ---------------------------------------------------------------------------
// ColumnarResultAlgorithm
// ---------------------------------------------------------------------------

/// Columnar sequence algorithm for `Vec<Result<T, E>>` and `Result<T, E>` columns.
pub struct ColumnarResultAlgorithm;

impl sealed::Sealed for ColumnarResultAlgorithm {}

#[doc(hidden)]
pub struct ResultCursor<'a, OkC, ErrC> {
	bitmap: BitmapCursor<'a>,
	ok: Option<OkC>,
	err: Option<ErrC>,
}

impl<OkC: ColumnCursor, ErrC: ColumnCursor> ColumnCursor
	for ResultCursor<'_, OkC, ErrC>
{
	type Item = Result<OkC::Item, ErrC::Item>;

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
}

#[doc(hidden)]
pub struct ParResultCursor<'a, OkP, ErrP> {
	bitmap: BitmapCursor<'a>,
	ok: Option<OkP>,
	err: Option<ErrP>,
	ok_total: usize,
	err_total: usize,
}

impl<'a, OkP: ParColumnCursor, ErrP: ParColumnCursor> ParColumnCursor
	for ParResultCursor<'a, OkP, ErrP>
{
	type Cursor = ResultCursor<'a, OkP::Cursor, ErrP::Cursor>;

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

	#[inline]
	fn into_cursor(self) -> BinResult<Self::Cursor> {
		let ok = match self.ok {
			Some(p) => Some(p.into_cursor()?),
			None => None,
		};
		let err = match self.err {
			Some(p) => Some(p.into_cursor()?),
			None => None,
		};
		Ok(ResultCursor {
			bitmap: self.bitmap,
			ok,
			err,
		})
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
	type ParCursor<'a> = ParResultCursor<
		'a,
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>,
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::ParCursor<'a>,
	>;
	type Direct = Fallback;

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
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let bitmap = reader.read_exact(count.div_ceil(8))?;
		if count == 0 {
			return Ok(ParResultCursor {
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
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor(
					reader, ok_count,
				)?,
			)
		} else {
			None
		};
		let err = if err_count > 0 {
			Some(
				<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_par_cursor(
					reader, err_count,
				)?,
			)
		} else {
			None
		};
		Ok(ParResultCursor {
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
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Result<T, E>: 'a,
		I: Iterator<Item = &'a Result<T, E>> + Clone,
	{
		if count == 0 {
			return;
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
			);
		}
		if err_count > 0 {
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::serialize_column(
				values.filter_map(|r| r.as_ref().err()),
				err_count,
				buffer,
			);
		}
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		Result<T, E>: 'a,
		I: Iterator<Item = &'a Result<T, E>> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let err_count = values.clone().filter(|r| r.is_err()).count();
		let ok_count = count - err_count;
		let ok_len = if ok_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len(
				values.clone().filter_map(|r| r.as_ref().ok()),
				ok_count,
			)
		} else {
			0
		};
		let err_len = if err_count > 0 {
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::column_serialized_len(
				values.filter_map(|r| r.as_ref().err()),
				err_count,
			)
		} else {
			0
		};
		count.div_ceil(8) + ok_len + err_len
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
	fn serialize(values: &[Result<T, E>], buffer: &mut Vec<u8>) {
		buffer.reserve(
			serialized_len_prefix(values.len())
				.saturating_add(values.len().div_ceil(8)),
		);
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<Result<T, E>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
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
	let min_ok = if ok_count > 0 {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::min_column_bytes(ok_count)
			.ok_or(BinError::LengthOverflow(ok_count as u64))?
	} else {
		0
	};
	let min_err = if err_count > 0 {
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::min_column_bytes(err_count)
			.ok_or(BinError::LengthOverflow(err_count as u64))?
	} else {
		0
	};
	let min_payload = min_ok
		.checked_add(min_err)
		.ok_or(BinError::LengthOverflow(min_err as u64))?;
	if min_payload > reader.remaining() {
		return Err(BinError::UnexpectedEof {
			needed: min_payload,
			remaining: reader.remaining(),
		});
	}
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

// ---------------------------------------------------------------------------
// ColumnarVecAlgorithm
// ---------------------------------------------------------------------------

/// Columnar sequence algorithm for `Vec<Vec<T>>` and `Vec<T>` columns.
pub struct ColumnarVecAlgorithm;

fn write_quic_lengths<I>(lens: I, count: usize, buffer: &mut Vec<u8>) -> usize
where
	I: Iterator<Item = usize> + Clone,
{
	let (mut total_elems, mut len_or, mut len_min) = (0usize, 0usize, usize::MAX);
	for len in lens.clone() {
		len_or |= len;
		len_min = len_min.min(len);
		total_elems += len;
	}
	if len_or <= 0x3f {
		buffer.reserve(count);
		buffer.extend(lens.map(|len| len as u8));
	} else if len_min >= 0x40 && len_or <= 0x3fff {
		buffer.reserve(count * 2);
		buffer
			.extend(lens.flat_map(|len| ((len as u16) | (0b01 << 14)).to_be_bytes()));
	} else {
		for len in lens {
			write_len(buffer, len);
		}
	}
	total_elems
}

fn sum_quic_lengths(lens: impl Iterator<Item = usize>) -> (usize, usize) {
	let (mut prefixes_len, mut total_elems) = (0usize, 0usize);
	for len in lens {
		prefixes_len += serialized_len_prefix(len);
		total_elems += len;
	}
	(prefixes_len, total_elems)
}

fn scan_vec_lengths<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize)> {
	let start_rest = reader.rest();
	let Some(candidate) = start_rest.get(..count) else {
		return Err(BinError::UnexpectedEof {
			needed: count,
			remaining: start_rest.len(),
		});
	};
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
	let lengths_len = start_rest.len() - reader.remaining();
	Ok((&start_rest[..lengths_len], total_elems))
}

fn scan_vec_lengths_at(
	bytes: &[u8],
	offset: usize,
	count: usize,
	target_index: Option<usize>,
) -> BinResult<(usize, usize, Option<(usize, usize)>)> {
	ensure_len_at(bytes, offset, count)?;
	let candidate = &bytes[offset..offset + count];
	if count <= usize::MAX / 64 && candidate.iter().all(|&byte| byte < 0x40) {
		let total_elems: usize =
			candidate.iter().map(|&byte| usize::from(byte)).sum();
		let target = target_index.map(|idx| {
			let start: usize = candidate[..idx]
				.iter()
				.map(|&byte| usize::from(byte))
				.sum();
			(start, usize::from(candidate[idx]))
		});
		return Ok((offset + count, total_elems, target));
	}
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
pub struct VecDirect<T: BinSerialize> {
	lengths: Lengths,
	_marker: PhantomData<fn() -> T>,
}

impl<T: BinSerialize> Default for VecDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			lengths: Lengths::default(),
			_marker: PhantomData,
		}
	}
}

impl<T: BinSerialize> DirectEncode<Vec<T>> for VecDirect<T> {
	type Writer<'a> = LengthWriter<'a, SliceWriter<'a>>;
	const LAYOUT: DirectLayout =
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT.is_fixed() {
			DirectLayout::Lengths
		} else {
			DirectLayout::Fallback
		};

	#[inline(always)]
	fn measure(&mut self, value: &Vec<T>) {
		self.lengths.add(value.len());
	}

	#[inline]
	fn measured_len(&self, count: usize) -> usize {
		let inner_direct =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::default();
		let payload_len = if self.lengths.total > 0 {
			inner_direct.measured_len(self.lengths.total)
		} else {
			0
		};
		self.lengths.prefix_bytes(count) + payload_len
	}

	#[inline]
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
	) -> LengthWriter<'a, SliceWriter<'a>> {
		self.lengths.split(dst, count, OutputRegion::into_writer)
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut LengthWriter<'_, SliceWriter<'_>>,
		values: impl Iterator<Item = &'a Vec<T>> + Clone,
		_tile_len: usize,
	) where
		Vec<T>: 'a,
	{
		if writer.all_1byte {
			for value in values {
				writer.lengths.write_u8(value.len() as u8);
				if !value.is_empty() {
					<T::SequenceAlgorithm as SequenceInternalExt<T>>::direct_write_slice(
						&mut writer.data,
						value.as_slice(),
					);
				}
			}
		} else {
			for value in values {
				writer.lengths.write_quic_len(value.len());
				if !value.is_empty() {
					<T::SequenceAlgorithm as SequenceInternalExt<T>>::direct_write_slice(
						&mut writer.data,
						value.as_slice(),
					);
				}
			}
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut LengthWriter<'_, SliceWriter<'_>>, value: &Vec<T>) {
		if writer.all_1byte {
			writer.lengths.write_u8(value.len() as u8);
		} else {
			writer.lengths.write_quic_len(value.len());
		}
		if !value.is_empty() {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::direct_write_slice(
				&mut writer.data,
				value.as_slice(),
			);
		}
	}
}

#[doc(hidden)]
pub struct VecCursor<'a, C> {
	lengths: BinReader<'a>,
	all_1byte: bool,
	inner: Option<Box<C>>,
}

impl<C: ColumnCursor> ColumnCursor for VecCursor<'_, C> {
	type Item = Vec<C::Item>;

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
}

#[doc(hidden)]
pub struct ParVecCursor<'a, P> {
	lengths: &'a [u8],
	all_1byte: bool,
	inner: Option<Box<P>>,
	elem_total: usize,
}

impl<'a, P: ParColumnCursor> ParColumnCursor for ParVecCursor<'a, P> {
	type Cursor = VecCursor<'a, P::Cursor>;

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

	#[inline]
	fn into_cursor(self) -> BinResult<Self::Cursor> {
		let inner = match self.inner {
			Some(p) => Some(Box::new((*p).into_cursor()?)),
			None => None,
		};
		Ok(VecCursor {
			lengths: BinReader::new(self.lengths),
			all_1byte: self.all_1byte,
			inner,
		})
	}
}

#[inline]
fn ensure_vec_inner_zero_width<T: BinSerialize>(total_elems: usize) -> BinResult<()> {
	if <T::SequenceAlgorithm as SequenceColumnExt<T>>::IS_ZERO_WIRE_WIDTH {
		check_zero_width_collection_len::<T::DeserTarget>(total_elems)?;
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
	type ParCursor<'a> =
		ParVecCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>>;
	type Direct = VecDirect<T>;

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
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		if count == 0 {
			return Ok(ParVecCursor {
				lengths: &[],
				all_1byte: true,
				inner: None,
				elem_total: 0,
			});
		}
		let (lengths_bytes, total_elems) = scan_vec_lengths(reader, count)?;
		let inner = if total_elems > 0 {
			ensure_vec_inner_zero_width::<T>(total_elems)?;
			Some(Box::new(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor(
					reader,
					total_elems,
				)?,
			))
		} else {
			None
		};
		Ok(ParVecCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: lengths_bytes,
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
		let (_, rest, start) = split_quic_lengths(encoded, all_1byte, range.start)?;
		let (lengths, _, elem_total) = split_quic_lengths(rest, all_1byte, range.len())?;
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
			lengths: BinReader::new(lengths),
			all_1byte,
			inner,
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if count == 0 {
			return;
		}
		let total_elems =
			write_quic_lengths(values.clone().map(Vec::len), count, buffer);
		if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::serialize_flattened_slices(
				values.map(Vec::as_slice),
				total_elems,
				buffer,
			);
		}
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let (prefixes_len, total_elems) =
			sum_quic_lengths(values.clone().map(Vec::len));
		let payload_len = if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::column_serialized_len_flattened_slices(
				values.map(Vec::as_slice),
				total_elems,
			)
		} else {
			0
		};
		prefixes_len + payload_len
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
			prefixes_len = prefixes_len.saturating_add(serialized_len_prefix(v.len()));
			total_elems = total_elems.saturating_add(v.len());
		}
		if total_elems == 0 {
			return prefixes_len;
		}
		let payload_hint = match T::WIRE_WIDTH.as_fixed() {
			Some(width) => total_elems.saturating_mul(width),
			None => <T::SequenceAlgorithm as SequenceColumnExt<T>>::column_size_hint(
				values.flat_map(|v| v.iter()),
				total_elems,
			),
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
		ensure_vec_inner_zero_width::<T>(total_elems)?;
		if elem_len == 0 {
			return Ok(Vec::new());
		}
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

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		Vec<T>: 'a,
		I: Iterator<Item = &'a [Vec<T>]> + Clone,
	{
		if total_elems == 0 {
			return;
		}
		let inner_total = write_quic_lengths(
			slices.clone().flat_map(|s| s.iter().map(Vec::len)),
			total_elems,
			buffer,
		);
		if inner_total > 0 {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::serialize_flattened_slices(
				slices.flat_map(|slice| slice.iter().map(Vec::as_slice)),
				inner_total,
				buffer,
			);
		}
	}

	fn column_serialized_len_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
	) -> usize
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a [Vec<T>]> + Clone,
	{
		if total_elems == 0 {
			return 0;
		}
		let (prefixes_len, inner_total) =
			sum_quic_lengths(slices.clone().flat_map(|s| s.iter().map(Vec::len)));
		let payload_len = if inner_total > 0 {
			<T::SequenceAlgorithm as SequenceInternalExt<T>>::column_serialized_len_flattened_slices(
				slices.flat_map(|slice| slice.iter().map(Vec::as_slice)),
				inner_total,
			)
		} else {
			0
		};
		prefixes_len + payload_len
	}
}

impl<T> BinarySequenceAlgorithm<Vec<T>> for ColumnarVecAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[Vec<T>], buffer: &mut Vec<u8>) {
		let prefix = serialized_len_prefix(values.len());
		let min_needed = prefix.saturating_add(values.len());
		if buffer.capacity() - buffer.len() < min_needed {
			let hint = <Self as SequenceColumnExt<Vec<T>>>::column_size_hint(
				values.iter(),
				values.len(),
			);
			buffer.reserve(prefix.saturating_add(hint));
		}
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<Vec<T>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}

// ---------------------------------------------------------------------------
// ColumnarSequenceAlgorithm
// ---------------------------------------------------------------------------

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
	type ParCursor<'a> = VecDequeCursor<T::DeserTarget>;
	type Direct = Fallback;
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
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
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

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if count == 0 {
			return;
		}
		let mut refs = Vec::with_capacity(count);
		refs.extend(values);
		T::serialize_column_refs(&refs, buffer);
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if count == 0 {
			return 0;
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
	fn serialize_refs(values: &[&T], buffer: &mut Vec<u8>) {
		if !values.is_empty() {
			T::serialize_column_refs(values, buffer);
		}
	}

	#[inline]
	fn column_serialized_len_refs(values: &[&T]) -> usize {
		if values.is_empty() {
			0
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
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		T::serialize_slice_with_len(values, buffer);
	}

	#[inline]
	fn serialized_len(values: &[T]) -> usize {
		let col_len = if values.is_empty() {
			0
		} else {
			T::column_serialized_len_slice(values)
		};
		serialized_len_prefix(values.len()) + col_len
	}
}

// ---------------------------------------------------------------------------
// UnitEnumSequenceAlgorithm (stable canonical QUIC varint tags!)
// ---------------------------------------------------------------------------

/// Stable columnar sequence algorithm for unit-only derived enums.
///
/// Every element is encoded as its canonical QUIC varint discriminant tag
/// (`1` byte for tags `0..=63`, `2` bytes for `64..=16_383`, etc.). Because the
/// encoding depends only on each variant's discriminant tag—not on the enum's
/// total variant count—adding new variants preserves wire compatibility across
/// existing sequences.
pub struct UnitEnumSequenceAlgorithm;

impl sealed::Sealed for UnitEnumSequenceAlgorithm {}

#[cold]
#[inline(never)]
fn find_invalid_unit_enum_tag<T: UnitEnumColumn>(bytes: &[u8], count: usize) -> BinError {
	let mut reader = BinReader::new(bytes);
	for _ in 0..count {
		match read_varint_u32(&mut reader) {
			Ok(tag) => {
				if T::from_wire_tag(tag).is_none() {
					return BinError::InvalidEnumTag {
						type_name: std::any::type_name::<T>(),
						tag,
					};
				}
			}
			Err(err) => return err,
		}
	}
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag: T::MAX_TAG.saturating_add(1),
	}
}

#[inline]
fn invalid_unit_enum_tag<T: UnitEnumColumn>(tag: u32) -> BinError {
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag,
	}
}

#[doc(hidden)]
pub struct UnitEnumDirect<T: UnitEnumColumn> {
	extra_bytes: usize,
	_marker: PhantomData<fn() -> T>,
}

impl<T: UnitEnumColumn> Default for UnitEnumDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			extra_bytes: 0,
			_marker: PhantomData,
		}
	}
}

impl<T: UnitEnumColumn> DirectEncode<T> for UnitEnumDirect<T> {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = if T::ALL_TAGS_1BYTE {
		DirectLayout::Fixed
	} else {
		DirectLayout::Lengths
	};

	#[inline(always)]
	fn measure(&mut self, value: &T) {
		if !T::ALL_TAGS_1BYTE {
			let tag = value.to_wire_tag();
			if tag > 0x3f {
				self.extra_bytes += serialized_varint_u64_len(u64::from(tag)) - 1;
			}
		}
	}

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		if T::ALL_TAGS_1BYTE {
			count
		} else {
			count + self.extra_bytes
		}
	}

	#[inline(always)]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> SliceWriter<'a> {
		dst.into_writer()
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut SliceWriter<'_>,
		values: impl Iterator<Item = &'a T> + Clone,
		tile_len: usize,
	) where
		T: 'a,
	{
		if T::ALL_TAGS_1BYTE {
			writer.write_arrays_iter(tile_len, values, |v| [v.to_wire_tag() as u8]);
		} else {
			for v in values {
				writer.write_quic_len(v.to_wire_tag() as usize);
			}
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut SliceWriter<'_>, value: &T) {
		if T::ALL_TAGS_1BYTE {
			writer.write_u8(value.to_wire_tag() as u8);
		} else {
			writer.write_quic_len(value.to_wire_tag() as usize);
		}
	}
}

/// Validated unit-enum column cursor (stores exact tag bytes; no `BitmapCursor` reuse).
#[doc(hidden)]
pub struct UnitEnumCursor<'a, T> {
	tags: &'a [u8],
	all_1byte: bool,
	_marker: PhantomData<fn() -> T>,
}

impl<T: UnitEnumColumn> ColumnCursor for UnitEnumCursor<'_, T> {
	type Item = T;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<T> {
		let tag = if self.all_1byte {
			let Some((&b, tail)) = self.tags.split_first() else {
				return Err(BinError::UnexpectedEof {
					needed: 1,
					remaining: 0,
				});
			};
			self.tags = tail;
			u32::from(b)
		} else {
			let mut reader = BinReader::new(self.tags);
			let t = read_varint_u32(&mut reader)?;
			self.tags = reader.rest();
			t
		};
		T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))
	}
}

impl<T: UnitEnumColumn> ParColumnCursor for UnitEnumCursor<'_, T> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let (left, right) = if self.all_1byte {
			let Some((l, r)) = self.tags.split_at_checked(mid) else {
				return Err(BinError::UnexpectedEof {
					needed: mid,
					remaining: self.tags.len(),
				});
			};
			(l, r)
		} else {
			let mut reader = BinReader::new(self.tags);
			for _ in 0..mid {
				let _ = read_varint_u32(&mut reader)?;
			}
			let split_pos = self.tags.len() - reader.remaining();
			(&self.tags[..split_pos], &self.tags[split_pos..])
		};
		Ok((
			Self {
				tags: left,
				all_1byte: self.all_1byte,
				_marker: PhantomData,
			},
			Self {
				tags: right,
				all_1byte: self.all_1byte,
				_marker: PhantomData,
			},
		))
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

#[allow(private_interfaces)]
impl<T> SequenceColumnExt<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	type Cursor<'a> = UnitEnumCursor<'a, T>;
	type ParCursor<'a> = UnitEnumCursor<'a, T>;
	type Direct = UnitEnumDirect<T>;
	const IS_ZERO_WIRE_WIDTH: bool = false;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		if count == 0 {
			return Ok(UnitEnumCursor {
				tags: &[],
				all_1byte: true,
				_marker: PhantomData,
			});
		}
		let start_rest = reader.rest();
		if T::ALL_TAGS_1BYTE {
			let bytes = reader.read_exact(count)?;
			if T::DENSE_TAGS {
				let max_seen = bytes.iter().fold(0u8, |acc, &b| acc.max(b));
				if max_seen > T::MAX_TAG as u8 {
					return Err(find_invalid_unit_enum_tag::<T>(start_rest, count));
				}
			} else {
				for &b in bytes {
					if b >= 0x40 || T::from_wire_tag(u32::from(b)).is_none() {
						return Err(find_invalid_unit_enum_tag::<T>(start_rest, count));
					}
				}
			}
			return Ok(UnitEnumCursor {
				tags: bytes,
				all_1byte: true,
				_marker: PhantomData,
			});
		}
		for _ in 0..count {
			let tag = read_varint_u32(reader)?;
			if T::from_wire_tag(tag).is_none() {
				return Err(invalid_unit_enum_tag::<T>(tag));
			}
		}
		let consumed = start_rest.len() - reader.remaining();
		Ok(UnitEnumCursor {
			tags: &start_rest[..consumed],
			all_1byte: consumed == count,
			_marker: PhantomData,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		Self::open_cursor(reader, count)
	}

	#[inline]
	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if count == 0 {
			return;
		}
		if T::ALL_TAGS_1BYTE {
			append_reserved_vec(buffer, count, |region| {
				let mut w = region.into_writer();
				w.write_arrays_iter(count, values, |v| [v.to_wire_tag() as u8]);
				w.finish();
			});
		} else {
			buffer.reserve(count);
			for v in values {
				write_varint_u64(buffer, u64::from(v.to_wire_tag()));
			}
		}
	}

	#[inline]
	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if T::ALL_TAGS_1BYTE {
			count
		} else {
			values
				.map(|v| serialized_varint_u64_len(u64::from(v.to_wire_tag())))
				.sum()
		}
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count)
	}

	#[inline]
	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		Self::column_serialized_len(values, count)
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
		if T::ALL_TAGS_1BYTE {
			ensure_len_at(bytes, offset, count)?;
			let slice = &bytes[offset..offset + count];
			if T::DENSE_TAGS {
				let max_seen = slice.iter().fold(0u8, |acc, &b| acc.max(b));
				if max_seen > T::MAX_TAG as u8 {
					return Err(find_invalid_unit_enum_tag::<T>(
						&bytes[offset..],
						count,
					));
				}
			} else {
				for &b in slice {
					if b >= 0x40 || T::from_wire_tag(u32::from(b)).is_none() {
						return Err(find_invalid_unit_enum_tag::<T>(
							&bytes[offset..],
							count,
						));
					}
				}
			}
			return Ok(count);
		}
		let mut cursor = offset;
		for _ in 0..count {
			let (tag, prefix_len) = read_varint_u32_at_with_prefix_len(bytes, cursor)?;
			if T::from_wire_tag(tag).is_none() {
				return Err(invalid_unit_enum_tag::<T>(tag));
			}
			cursor = cursor
				.checked_add(prefix_len)
				.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		}
		Ok(cursor - offset)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T>> {
		if count == 0 {
			return Ok(Vec::new());
		}
		let start_rest = reader.rest();
		if T::ALL_TAGS_1BYTE {
			let bytes = reader.read_exact(count)?;
			if T::DENSE_TAGS {
				let max_tag = T::MAX_TAG as u8;
				let max_seen = bytes.iter().fold(0u8, |acc, &b| acc.max(b));
				if max_seen > max_tag {
					return Err(find_invalid_unit_enum_tag::<T>(start_rest, count));
				}
				// Every byte is validated `<= max_tag`; clamping with `.min(max_tag)`
				// lets LLVM prove the `None` arm of `from_wire_tag` unreachable and
				// auto-vectorize `collect()` over the `TrustedLen` slice iterator.
				return Ok(bytes
					.iter()
					.map(|&b| match T::from_wire_tag(u32::from(b.min(max_tag))) {
						Some(val) => val,
						None => unreachable!(),
					})
					.collect());
			}
			for &b in bytes {
				if b >= 0x40 || T::from_wire_tag(u32::from(b)).is_none() {
					return Err(find_invalid_unit_enum_tag::<T>(start_rest, count));
				}
			}
			let mut out = Vec::with_capacity(count);
			for &b in bytes {
				let Some(val) = T::from_wire_tag(u32::from(b)) else {
					return Err(invalid_unit_enum_tag::<T>(u32::from(b)));
				};
				out.push(val);
			}
			return Ok(out);
		}
		let mut out = Vec::with_capacity(bounded_capacity_for::<T>(
			count,
			reader.remaining(),
		));
		for _ in 0..count {
			let tag = read_varint_u32(reader)?;
			let val =
				T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))?;
			out.push(val);
		}
		Ok(out)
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
		if T::ALL_TAGS_1BYTE {
			ensure_len_at(bytes, offset, count)?;
			let b = bytes[offset + index];
			if b >= 0x40 {
				let (tag, _) = read_varint_u32_at_with_prefix_len(bytes, offset + index)?;
				return Err(invalid_unit_enum_tag::<T>(tag));
			}
			return T::from_wire_tag(u32::from(b))
				.ok_or_else(|| invalid_unit_enum_tag::<T>(u32::from(b)));
		}
		let mut cursor = offset;
		for _ in 0..index {
			let (_, prefix_len) = read_varint_u32_at_with_prefix_len(bytes, cursor)?;
			cursor = cursor
				.checked_add(prefix_len)
				.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		}
		let (tag, _) = read_varint_u32_at_with_prefix_len(bytes, cursor)?;
		T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))
	}
}

impl<T> SequenceInternalExt<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

	#[inline]
	fn direct_write_slice(writer: &mut SliceWriter<'_>, values: &[T]) {
		if T::ALL_TAGS_1BYTE {
			writer.write_arrays_iter(values.len(), values.iter(), |v| {
				[v.to_wire_tag() as u8]
			});
		} else {
			for v in values {
				writer.write_quic_len(v.to_wire_tag() as usize);
			}
		}
	}

	#[inline]
	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		<Self as SequenceColumnExt<T>>::serialize_column(
			slices.flat_map(|slice| slice.iter()),
			total_elems,
			buffer,
		);
	}

	#[inline]
	fn column_serialized_len_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
	) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a [T]> + Clone,
	{
		<Self as SequenceColumnExt<T>>::column_serialized_len(
			slices.flat_map(|slice| slice.iter()),
			total_elems,
		)
	}
}

impl<T> BinarySequenceAlgorithm<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let total = Self::serialized_len(values);
		buffer.reserve(total);
		write_len(buffer, values.len());
		if !values.is_empty() {
			<Self as SequenceColumnExt<T>>::serialize_column(
				values.iter(),
				values.len(),
				buffer,
			);
		}
	}
}
