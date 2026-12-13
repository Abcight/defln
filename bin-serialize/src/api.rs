use crate::error::{BinError, BinReflectError, BinResult};
use crate::format::{
	ensure_collection_len, ensure_len_at, read_len, read_len_at_with_prefix_len,
	serialized_len_prefix, write_len,
};
use crate::reader::BinReader;
use std::collections::VecDeque;
use std::ops::Range;
#[cfg(feature = "parallel")]
use std::sync::{Arc, mpsc};

pub(crate) const U8_SIZE: usize = std::mem::size_of::<u8>();
pub(crate) const U16_SIZE: usize = std::mem::size_of::<u16>();
pub(crate) const U32_SIZE: usize = std::mem::size_of::<u32>();
pub(crate) const U64_SIZE: usize = std::mem::size_of::<u64>();
pub(crate) const U128_SIZE: usize = std::mem::size_of::<u128>();
pub(crate) const I8_SIZE: usize = std::mem::size_of::<i8>();
pub(crate) const I16_SIZE: usize = std::mem::size_of::<i16>();
pub(crate) const I32_SIZE: usize = std::mem::size_of::<i32>();
pub(crate) const I64_SIZE: usize = std::mem::size_of::<i64>();
pub(crate) const I128_SIZE: usize = std::mem::size_of::<i128>();
pub(crate) const F32_SIZE: usize = std::mem::size_of::<f32>();
pub(crate) const F64_SIZE: usize = std::mem::size_of::<f64>();

/// Binary serialization and deserialization trait.
///
/// Most user types should use `#[derive(BinSerialize)]` (see crate-level docs
/// for wire-format layout rules and derive attributes).
pub trait BinSerialize {
	/// Owned type produced when deserializing `Self` (for example `String` for
	/// `str`, `Vec<T::DeserTarget>` for `[T]`, and `Self` for owned types).
	type DeserTarget;
	/// Strategy used to serialize and deserialize `[Self; N]`.
	type ArrayAlgorithm<const N: usize>: BinaryArrayAlgorithm<Self, N>
	where
		Self: Sized;
	/// Strategy used to serialize and deserialize `Vec<Self>` and `[Self]`.
	type SequenceAlgorithm: BinarySequenceAlgorithm<Self>
	where
		Self: Sized;

	/// `Some(width)` when every serialized value occupies exactly that many
	/// bytes. Use `Some(0)` for values that always encode to zero bytes.
	/// `None` denotes an unknown width of at least one byte.
	const FIXED_WIDTH: Option<usize>;

	/// Appends the serialized representation of `self` to `buffer`.
	/// On error, implementations must restore the original buffer length
	/// and leave the existing prefix untouched.
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()>;

	/// Clears `buffer` and serializes `self` into it, reusing the existing
	/// allocation. An error leaves the buffer empty.
	#[inline]
	fn serialize_into(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.clear();
		append_atomic(buffer, |buffer| self.serialize(buffer))
	}

	/// Convenience wrapper around [`to_bytes`].
	#[inline]
	fn to_bytes(&self) -> BinResult<Vec<u8>> {
		to_bytes(self)
	}

	/// Returns the exact number of bytes [`Self::serialize`] will write.
	fn serialized_len(&self) -> BinResult<usize> {
		if let Some(width) = Self::FIXED_WIDTH {
			return Ok(width);
		}
		let mut buffer = Vec::new();
		self.serialize(&mut buffer)?;
		Ok(buffer.len())
	}

	/// Returns the serialized byte length of the value starting at `offset` in
	/// `bytes` without fully materializing it where possible.
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		if let Some(width) = Self::FIXED_WIDTH {
			ensure_len_at(bytes, offset, width)?;
			return Ok(width);
		}
		ensure_len_at(bytes, offset, 0)?;
		let mut reader = BinReader::new(&bytes[offset..]);
		let _ = Self::deserialize(&mut reader)?;
		Ok(reader.position())
	}

	/// Reads one value from `reader`, advancing its cursor.
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget>;

	/// Encodes `self` directly into an exact-sized `destination` slice.
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		encode_region_via_serialize(self, destination)
	}

	/// Decodes one value from an exact-sized `bytes` slice.
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		decode_region_via_deserialize::<Self>(bytes)
	}

	/// Deserializes `self` using parallel decoding for structs annotated with
	/// `#[bin_serialize(par)]`. Defaults to [`Self::deserialize`].
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Self::deserialize(reader)
	}

	/// Convenience wrapper around [`from_bytes`].
	#[inline]
	fn from_bytes(bytes: &[u8]) -> BinResult<Self::DeserTarget>
	where
		Self: Sized,
	{
		from_bytes::<Self>(bytes)
	}

	/// Convenience wrapper around [`from_bytes_prefix`].
	#[inline]
	fn from_bytes_prefix(bytes: &[u8]) -> BinResult<(Self::DeserTarget, usize)>
	where
		Self: Sized,
	{
		from_bytes_prefix::<Self>(bytes)
	}

	/// Convenience wrapper around [`from_bytes_par`].
	#[inline]
	fn from_bytes_par(bytes: &[u8]) -> BinResult<Self::DeserTarget>
	where
		Self: Sized,
	{
		from_bytes_par::<Self>(bytes)
	}
}

impl<'a> BinReader<'a> {
	/// Deserializes one `T` from the current cursor position with type
	/// inference.
	///
	/// For types where `DeserTarget != Self`, call [`BinSerialize::deserialize`]
	/// directly.
	#[inline]
	pub fn read<T: BinSerialize<DeserTarget = T>>(&mut self) -> BinResult<T> {
		T::deserialize(self)
	}

	/// Deserializes one `T` from the current cursor position using
	/// [`BinSerialize::deserialize_par`] with type inference.
	#[inline]
	pub fn read_par<T: BinSerialize<DeserTarget = T>>(&mut self) -> BinResult<T> {
		T::deserialize_par(self)
	}
}

/// Roll back a fallible append, including any prefixes and completed fields.
#[doc(hidden)]
#[inline]
pub fn append_atomic<E>(
	buffer: &mut Vec<u8>,
	write: impl FnOnce(&mut Vec<u8>) -> Result<(), E>,
) -> Result<(), E> {
	let start = buffer.len();
	let result = write(buffer);
	if result.is_err() {
		buffer.truncate(start);
	}
	result
}

pub(crate) fn encode_region_via_serialize<T: BinSerialize + ?Sized>(
	value: &T,
	destination: &mut [u8],
) -> BinResult<()> {
	let mut bytes = Vec::with_capacity(destination.len());
	value.serialize(&mut bytes)?;
	if bytes.len() != destination.len() {
		return Err(BinError::InvalidRegionLength {
			expected: bytes.len(),
			actual: destination.len(),
		});
	}
	destination.copy_from_slice(&bytes);
	Ok(())
}

pub(crate) fn decode_region_via_deserialize<T: BinSerialize + ?Sized>(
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

#[inline]
pub(crate) fn ensure_progress<T: BinSerialize + ?Sized>(
	before: usize,
	after: usize,
) -> BinResult<()> {
	if T::FIXED_WIDTH.is_none() && before == after {
		return Err(undeclared_zero_width::<T>());
	}
	Ok(())
}

#[cold]
fn undeclared_zero_width<T: ?Sized>() -> BinError {
	BinError::InvalidValue {
		type_name: std::any::type_name::<T>(),
		detail: "zero-byte values require FIXED_WIDTH = Some(0)",
	}
}

#[inline]
pub(crate) fn advance_by_value<T: BinSerialize + ?Sized>(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let len = T::serialized_len_at(bytes, offset)?;
	ensure_progress::<T>(0, len)?;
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
	node_overhead: usize,
) -> BinResult<usize> {
	let (len, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
	let values_offset = offset
		.checked_add(prefix_len)
		.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	let col_len = column_serialized_len_at_scanning::<T>(
		bytes,
		values_offset,
		len,
		node_overhead,
	)?;
	prefix_len
		.checked_add(col_len)
		.ok_or(BinError::LengthOverflow(col_len as u64))
}

pub(crate) mod sealed {
	use super::*;

	pub trait Sealed {}

	pub trait SequenceInternalExt<T: BinSerialize>:
		Sealed + SequenceColumnExt<T>
	{
		type ArraySequenceAlgorithm<const N: usize>: BinarySequenceAlgorithm<[T; N]>
		where
			T: Sized;
		const DIRECT_SLOTS: usize = 0;
		const DIRECT_IS_OPTION: bool = false;

		fn serialize_refs(values: &[&T], buffer: &mut Vec<u8>) -> BinResult<()> {
			Self::serialize_column(values.iter().copied(), values.len(), buffer)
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
			if total_elems == 0 {
				return Ok(());
			}
			let mut refs = Vec::with_capacity(total_elems);
			for slice in slices {
				refs.extend(slice.iter());
			}
			Self::serialize_refs(&refs, buffer)
		}

		fn column_serialized_len_refs(values: &[&T]) -> BinResult<usize> {
			Self::column_serialized_len(values.iter().copied(), values.len())
		}

		fn column_serialized_len_flattened_slices<'a, I>(
			slices: I,
			total_elems: usize,
		) -> BinResult<usize>
		where
			T: 'a,
			I: Iterator<Item = &'a [T]> + Clone,
		{
			if total_elems == 0 {
				return Ok(0);
			}
			let mut refs = Vec::with_capacity(total_elems);
			for slice in slices {
				refs.extend(slice.iter());
			}
			Self::column_serialized_len_refs(&refs)
		}

		fn deserialize_flattened_slices(
			reader: &mut BinReader<'_>,
			lengths_bytes: &[u8],
			count: usize,
			total_elems: usize,
		) -> BinResult<Vec<Vec<T::DeserTarget>>> {
			let flat = Self::deserialize_column(reader, total_elems)?;
			split_flat_vec(flat, lengths_bytes, count)
		}

		fn deserialize_flattened_slices_par(
			reader: &mut BinReader<'_>,
			lengths_bytes: &[u8],
			count: usize,
			total_elems: usize,
		) -> BinResult<Vec<Vec<T::DeserTarget>>> {
			let flat = Self::deserialize_column_par(reader, total_elems)?;
			split_flat_vec(flat, lengths_bytes, count)
		}

		#[inline]
		fn direct_write_slice(
			_writer: &mut SliceWriter<'_>,
			_values: &[T],
		) -> BinResult<()> {
			const {
				Err(BinError::InvalidValue {
					type_name: "BinarySequenceAlgorithm",
					detail: "direct_write_slice called on non-byte-aligned algorithm",
				})
			}
		}
	}
}

/// Lazy wire-slice cursor decoding one column element at a time.
#[doc(hidden)]
pub trait ColumnCursor: Sized {
	type Item;

	#[inline]
	fn prepare(&mut self) -> BinResult<()> {
		Ok(())
	}

	fn next_item(&mut self) -> BinResult<Self::Item>;

	fn split_at(self, mid: usize, total: usize) -> BinResult<(Self, Self)>;
}

#[doc(hidden)]
pub struct VecDequeCursor<T>(pub VecDeque<T>);

impl<T> ColumnCursor for VecDequeCursor<T> {
	type Item = T;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<T> {
		self.0.pop_front().ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})
	}

	#[inline]
	fn split_at(mut self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		if mid > self.0.len() {
			return Err(BinError::UnexpectedEof {
				needed: mid,
				remaining: self.0.len(),
			});
		}
		let right = self.0.split_off(mid);
		Ok((Self(self.0), Self(right)))
	}
}

/// Sealed extension trait providing columnar and direct-scatter operations
/// invoked by `#[derive(BinSerialize)]` generated code.
///
/// Not exported at the crate root; accessible only via `bin_serialize::__private`.
#[doc(hidden)]
#[allow(private_bounds)]
pub trait SequenceColumnExt<T: BinSerialize>: sealed::Sealed {
	type Cursor<'a>: ColumnCursor<Item = T::DeserTarget>;
	const SUPPORTS_DIRECT_ENCODE: bool = false;
	const DIRECT_NEEDS_MEASURE: bool = false;
	const DIRECT_BYTE_ALIGNED: bool = false;
	const IS_ZERO_WIRE_WIDTH: bool = false;

	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>>;

	#[inline]
	fn open_cursor_par<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Self::open_cursor(reader, count)
	}

	/// Consume the complete encoded column, materializing only the selected rows.
	/// Lazy cursors can simply split the borrowed input before decoding.
	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let mut cursor = Self::open_cursor_par(reader, count)?;
		if range.start > 0 {
			cursor = cursor.split_at(range.start, count)?.1;
		}
		if range.end < count {
			cursor = cursor.split_at(range.len(), count - range.start)?.0;
		}
		Ok(cursor)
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
		if Self::IS_ZERO_WIRE_WIDTH {
			crate::check_zero_width_collection_len::<T::DeserTarget>(count)?;
		}
		append_atomic(buffer, |buffer| {
			for value in values {
				let before = buffer.len();
				value.serialize(buffer)?;
				ensure_progress::<T>(before, buffer.len())?;
			}
			Ok(())
		})
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> BinResult<usize>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if Self::IS_ZERO_WIRE_WIDTH {
			crate::check_zero_width_collection_len::<T::DeserTarget>(count)?;
		}
		let mut total = 0usize;
		for value in values {
			let len = value.serialized_len()?;
			ensure_progress::<T>(0, len)?;
			total = total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
		Ok(total)
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		column_serialized_len_at_scanning::<T>(bytes, offset, count, 0)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		deserialize_column_scanning::<T>(reader, count)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		Self::deserialize_column(reader, count)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		deserialize_column_element_scanning::<T>(bytes, offset, count, index)
	}

	fn deserialize_column_range(
		bytes: &[u8],
		offset: usize,
		count: usize,
		start: usize,
		len: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		let end = start
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		if end > count {
			return Err(BinError::IndexOutOfBounds {
				index: end.saturating_sub(1),
				len: count,
			});
		}
		ensure_len_at(bytes, offset, 0)?;
		if len == 0 {
			return Ok(Vec::new());
		}
		let mut reader = BinReader::new(&bytes[offset..]);
		Self::read_column_range(&mut reader, count, start..end)
	}

	fn read_column_range(
		reader: &mut BinReader<'_>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Vec<T::DeserTarget>> {
		if range.is_empty() {
			let size = Self::column_serialized_len_at(
				reader.bytes(),
				reader.position(),
				count,
			)?;
			reader.skip(size)?;
			return Ok(Vec::new());
		}
		let len = range.len();
		let mut cursor = Self::open_cursor_range(reader, count, range)?;
		cursor.prepare()?;
		let mut out = Vec::with_capacity(len);
		for _ in 0..len {
			let item = cursor.next_item()?;
			if out.len() == out.capacity() {
				return Err(BinError::LengthOverflow(len as u64));
			}
			out.push(item);
		}
		Ok(out)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		match T::FIXED_WIDTH {
			Some(width) => count.checked_mul(width),
			None => Some(count),
		}
	}

	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if let Some(width) = T::FIXED_WIDTH {
			count.saturating_mul(width)
		} else {
			count
		}
	}

	#[inline]
	fn direct_measure_one(
		_value: &T,
		_measure: &mut DirectColumnMeasure,
	) -> BinResult<()> {
		Ok(())
	}

	#[inline]
	fn direct_measured_len(
		_count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<usize> {
		const {
			Err(BinError::InvalidValue {
				type_name: "BinarySequenceAlgorithm",
				detail: "direct_measured_len called on non-direct algorithm",
			})
		}
	}

	#[inline]
	fn direct_init_writer<'a>(
		_dst: OutputRegion<'a>,
		_count: usize,
		_measure: &DirectColumnMeasure,
	) -> BinResult<DirectColumnWriter<'a>> {
		const {
			Err(BinError::InvalidValue {
				type_name: "BinarySequenceAlgorithm",
				detail: "direct_init_writer called on non-direct algorithm",
			})
		}
	}

	#[inline]
	fn direct_write_tile<'a, I>(
		_writer: &mut DirectColumnWriter<'_>,
		_values: I,
		_tile_len: usize,
	) -> BinResult<()>
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		const {
			Err(BinError::InvalidValue {
				type_name: "BinarySequenceAlgorithm",
				detail: "direct_write_tile called on non-direct algorithm",
			})
		}
	}

	#[inline]
	fn direct_write_one(
		_writer: &mut DirectColumnWriter<'_>,
		_value: &T,
	) -> BinResult<()> {
		const {
			Err(BinError::InvalidValue {
				type_name: "BinarySequenceAlgorithm",
				detail: "direct_write_one called on non-byte-aligned algorithm",
			})
		}
	}
}

/// Selects how a `Vec<T>` or `[T]` is encoded and decoded.
///
/// The selection belongs to `T`, so a generic `Vec<T>` implementation can use
/// specialized paths (such as [`FixedSequenceAlgorithm`](crate::FixedSequenceAlgorithm),
/// [`ByteSequenceAlgorithm`](crate::ByteSequenceAlgorithm),
/// [`StringCollectionAlgorithm`](crate::StringCollectionAlgorithm), or
/// [`ColumnarSequenceAlgorithm`](crate::ColumnarSequenceAlgorithm)) without
/// overlapping Rust trait implementations.
#[allow(private_bounds)]
pub trait BinarySequenceAlgorithm<T: BinSerialize>:
	sealed::SequenceInternalExt<T>
{
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) -> BinResult<()> {
		append_atomic(buffer, |buffer| {
			if Self::IS_ZERO_WIRE_WIDTH {
				ensure_collection_len::<T::DeserTarget>(values.len(), 0, Some(0), 0)?;
			}
			write_len(buffer, values.len())?;
			Self::serialize_column(values.iter(), values.len(), buffer)
		})
	}

	#[inline]
	fn serialized_len(values: &[T]) -> BinResult<usize> {
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(values.len(), 0, Some(0), 0)?;
		}
		let prefix = serialized_len_prefix(values.len())?;
		let col_len = Self::column_serialized_len(values.iter(), values.len())?;
		prefix
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(count, 0, Some(0), 0)?;
		}
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		let col_len = Self::column_serialized_len_at(bytes, col_offset, count)?;
		prefix_len
			.checked_add(col_len)
			.ok_or(BinError::LengthOverflow(col_len as u64))
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let count = read_len(reader)?;
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(count, 0, Some(0), 0)?;
		}
		Self::deserialize_column(reader, count)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let count = read_len(reader)?;
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(count, 0, Some(0), 0)?;
		}
		Self::deserialize_column_par(reader, count)
	}

	#[inline]
	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(count, 0, Some(0), 0)?;
		}
		let col_offset = offset
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		Self::deserialize_column_element(bytes, col_offset, count, index)
	}
}

#[doc(hidden)]
pub trait ColumnarSequence: BinSerialize + Sized {
	const HAS_ZERO_WIRE_WIDTH: bool = false;

	#[inline]
	fn min_column_bytes(_count: usize) -> Option<usize> {
		Some(0)
	}

	#[inline]
	fn column_size_hint_slice(values: &[Self]) -> usize {
		Self::min_column_bytes(values.len()).unwrap_or(usize::MAX)
	}

	#[inline]
	fn serialize_slice_with_len(
		values: &[Self],
		buffer: &mut Vec<u8>,
	) -> BinResult<()> {
		let prefix = crate::format::serialized_len_prefix(values.len())?;
		if !values.is_empty() {
			let min_needed = prefix.saturating_add(
				Self::min_column_bytes(values.len()).unwrap_or(usize::MAX),
			);
			if buffer.capacity() - buffer.len() < min_needed {
				buffer.reserve(
					prefix.saturating_add(Self::column_size_hint_slice(values)),
				);
			}
		}
		crate::format::write_len(buffer, values.len())?;
		if !values.is_empty() {
			Self::serialize_column_slice(values, buffer)?;
		}
		Ok(())
	}

	fn serialize_column_slice(values: &[Self], buffer: &mut Vec<u8>)
	-> BinResult<()>;
	fn serialize_column_refs(values: &[&Self], buffer: &mut Vec<u8>)
	-> BinResult<()>;
	fn column_serialized_len_slice(values: &[Self]) -> BinResult<usize>;
	fn column_serialized_len_refs(values: &[&Self]) -> BinResult<usize>;
	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize>;
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Self::DeserTarget>>;
	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Self::DeserTarget>> {
		Self::deserialize_column(reader, count)
	}

	fn deserialize_column_range(
		reader: &mut BinReader<'_>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Vec<Self::DeserTarget>> {
		let bytes = reader.bytes();
		let offset = reader.position();
		reader.skip(Self::column_serialized_len_at(bytes, offset, count)?)?;
		range
			.map(|index| {
				Self::deserialize_column_element(bytes, offset, count, index)
			})
			.collect()
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Self::DeserTarget>;
}

#[doc(hidden)]
#[derive(Clone, Copy, Default)]
pub struct DirectColumnMeasure {
	pub opt_some_count: usize,
	pub total_bytes_or_elems: usize,
	pub len_or: usize,
	pub extra_prefix_bytes: usize,
}

/// Safe, disjoint slice of output bytes reserved by [`append_reserved_vec`].
#[doc(hidden)]
pub struct OutputRegion<'a> {
	dst: &'a mut [u8],
}

impl<'a> OutputRegion<'a> {
	#[inline]
	pub fn split(self, len: usize) -> BinResult<(Self, Self)> {
		let actual = self.dst.len();
		let (left, right) = self.dst.split_at_mut_checked(len).ok_or(
			BinError::InvalidRegionLength {
				expected: len,
				actual,
			},
		)?;
		Ok((Self { dst: left }, Self { dst: right }))
	}

	#[inline]
	pub fn take_prefix(&mut self, len: usize) -> BinResult<Self> {
		let full = std::mem::take(&mut self.dst);
		let actual = full.len();
		let (left, right) =
			full.split_at_mut_checked(len)
				.ok_or(BinError::InvalidRegionLength {
					expected: len,
					actual,
				})?;
		self.dst = right;
		Ok(Self { dst: left })
	}

	#[inline]
	pub fn into_writer(self) -> SliceWriter<'a> {
		SliceWriter {
			dst: self.dst,
			pos: 0,
		}
	}
}

/// Extends `buffer` by `len` bytes, invokes `write` with a splittable
/// [`OutputRegion`], and truncates `buffer` back to its previous length on
/// error.
#[doc(hidden)]
#[inline]
pub fn append_reserved_vec(
	buffer: &mut Vec<u8>,
	len: usize,
	write: impl FnOnce(OutputRegion<'_>) -> BinResult<()>,
) -> BinResult<()> {
	if len == 0 {
		return write(OutputRegion { dst: &mut [] });
	}
	let start = buffer.len();
	let end = start
		.checked_add(len)
		.ok_or(BinError::LengthOverflow(len as u64))?;
	buffer.resize(end, 0);
	let result = write(OutputRegion {
		dst: &mut buffer[start..end],
	});
	if result.is_err() {
		buffer.truncate(start);
	}
	result
}

#[doc(hidden)]
pub struct SliceWriter<'a> {
	dst: &'a mut [u8],
	pos: usize,
}

impl<'a> SliceWriter<'a> {
	#[inline]
	pub fn empty() -> Self {
		Self {
			dst: &mut [],
			pos: 0,
		}
	}

	#[inline(always)]
	fn reserve_span(&mut self, len: usize) -> BinResult<(usize, usize)> {
		let pos = self.pos;
		let Some(end) = pos.checked_add(len) else {
			return Err(BinError::LengthOverflow(len as u64));
		};
		if end > self.dst.len() {
			return Err(BinError::InvalidRegionLength {
				expected: self.dst.len(),
				actual: end,
			});
		}
		Ok((pos, end))
	}

	#[inline(always)]
	pub fn write_u8(&mut self, byte: u8) -> BinResult<()> {
		let pos = self.pos;
		let Some(slot) = self.dst.get_mut(pos) else {
			return Err(BinError::InvalidRegionLength {
				expected: self.dst.len(),
				actual: pos.saturating_add(1),
			});
		};
		*slot = byte;
		self.pos = pos + 1;
		Ok(())
	}

	#[inline(always)]
	pub fn write_fixed<const N: usize>(&mut self, bytes: [u8; N]) -> BinResult<()> {
		let (pos, end) = self.reserve_span(N)?;
		self.dst[pos..end].copy_from_slice(&bytes);
		self.pos = end;
		Ok(())
	}

	#[inline(always)]
	pub fn write_bytes(&mut self, src: &[u8]) -> BinResult<()> {
		let len = src.len();
		if len == 0 {
			return Ok(());
		}
		let (pos, end) = self.reserve_span(len)?;
		self.dst[pos..end].copy_from_slice(src);
		self.pos = end;
		Ok(())
	}

	#[inline(always)]
	fn copy_head_tail<const N: usize>(src: &[u8], dst: &mut [u8]) {
		if let (Some(sh), Some(dh)) =
			(src.first_chunk::<N>(), dst.first_chunk_mut::<N>())
		{
			*dh = *sh;
		}
		if let (Some(st), Some(dt)) =
			(src.last_chunk::<N>(), dst.last_chunk_mut::<N>())
		{
			*dt = *st;
		}
	}

	#[inline(always)]
	pub fn write_short_bytes(&mut self, src: &[u8]) -> BinResult<()> {
		let len = src.len();
		let (pos, end) = self.reserve_span(len)?;
		let dst = &mut self.dst[pos..end];
		if len >= 16 {
			let (sc, _) = src.as_chunks::<16>();
			let (dc, _) = dst.as_chunks_mut::<16>();
			for (sa, da) in sc.iter().zip(dc.iter_mut()) {
				*da = *sa;
			}
			if let (Some(st), Some(dt)) =
				(src.last_chunk::<16>(), dst.last_chunk_mut::<16>())
			{
				*dt = *st;
			}
		} else if len >= 8 {
			Self::copy_head_tail::<8>(src, dst);
		} else if len >= 4 {
			Self::copy_head_tail::<4>(src, dst);
		} else if len >= 2 {
			Self::copy_head_tail::<2>(src, dst);
		} else if let (Some(&b), Some(slot)) = (src.first(), dst.first_mut()) {
			*slot = b;
		}
		self.pos = end;
		Ok(())
	}

	#[inline(always)]
	pub fn write_quic_len(&mut self, len: usize) -> BinResult<()> {
		let value = len as u64;
		if value <= 0x3f {
			self.write_u8(value as u8)
		} else if value <= 0x3fff {
			self.write_fixed(((value as u16) | (0b01 << 14)).to_be_bytes())
		} else if value <= 0x3fff_ffff {
			self.write_fixed(((value as u32) | (0b10 << 30)).to_be_bytes())
		} else if value <= crate::format::MAX_QUIC_LEN {
			self.write_fixed((value | (0b11 << 62)).to_be_bytes())
		} else {
			Err(BinError::LengthOverflow(value))
		}
	}

	/// Packs `tile_len` booleans LSB-first into `tile_len.div_ceil(8)` bytes and
	/// returns the number of `true` bits written.
	#[inline]
	pub fn write_bitmask_tile(
		&mut self,
		mut bits: impl Iterator<Item = bool>,
		tile_len: usize,
	) -> BinResult<usize> {
		let mut ones = 0usize;
		let mut next_byte = |n: usize| -> u8 {
			let mut byte = 0u8;
			for bit in 0..n {
				byte |= u8::from(bits.next().unwrap_or(false)) << bit;
			}
			ones += byte.count_ones() as usize;
			byte
		};
		if tile_len == 64 {
			let mut out = [0u8; 8];
			for slot in &mut out {
				*slot = next_byte(8);
			}
			self.write_fixed(out)?;
		} else {
			for _ in 0..(tile_len / 8) {
				self.write_u8(next_byte(8))?;
			}
			let rem = tile_len % 8;
			if rem > 0 {
				self.write_u8(next_byte(rem))?;
			}
		}
		Ok(ones)
	}

	#[inline]
	pub fn write_arrays_iter<T, const N: usize>(
		&mut self,
		count: usize,
		values: impl Iterator<Item = T>,
		mut to_bytes: impl FnMut(T) -> [u8; N],
	) -> BinResult<()> {
		if N == 0 {
			return Ok(());
		}
		let byte_len = count
			.checked_mul(N)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		let (pos, end) = self.reserve_span(byte_len)?;
		let mut written = 0usize;
		for (slot, value) in self.dst[pos..end].chunks_exact_mut(N).zip(values) {
			slot.copy_from_slice(&to_bytes(value));
			written += N;
		}
		if written != byte_len {
			return Err(BinError::InvalidRegionLength {
				expected: byte_len,
				actual: written,
			});
		}
		self.pos = end;
		Ok(())
	}

	#[inline]
	pub fn finish(self) -> BinResult<()> {
		if self.pos != self.dst.len() {
			return Err(BinError::InvalidRegionLength {
				expected: self.dst.len(),
				actual: self.pos,
			});
		}
		Ok(())
	}
}

#[doc(hidden)]
pub struct DirectColumnWriter<'a> {
	pub w0: SliceWriter<'a>,
	pub w1: SliceWriter<'a>,
	pub w2: SliceWriter<'a>,
	pub all_1byte: bool,
}

impl<'a> DirectColumnWriter<'a> {
	#[inline]
	pub fn empty() -> Self {
		Self {
			w0: SliceWriter::empty(),
			w1: SliceWriter::empty(),
			w2: SliceWriter::empty(),
			all_1byte: true,
		}
	}

	#[inline]
	pub fn single(region: OutputRegion<'a>) -> Self {
		Self {
			w0: region.into_writer(),
			w1: SliceWriter::empty(),
			w2: SliceWriter::empty(),
			all_1byte: true,
		}
	}

	#[inline]
	pub fn finish(self) -> BinResult<()> {
		self.w0.finish()?;
		self.w1.finish()?;
		self.w2.finish()
	}
}

#[doc(hidden)]
pub trait UnitEnumColumn: BinSerialize<DeserTarget = Self> + Sized {
	const VARIANT_COUNT: usize;

	fn to_dense_tag(&self) -> usize;
	fn from_dense_tag(tag: usize) -> Option<Self>;
	fn from_dense_tag_or_first(tag: usize) -> Self;
}

#[doc(hidden)]
#[inline(always)]
pub fn assert_send<T: Send>() {}

/// Decodes `count` items from a splittable cursor in parallel row chunks when
/// the `parallel` feature is enabled and the workload exceeds the parallelism
/// threshold; otherwise decodes sequentially in a single allocation.
#[doc(hidden)]
#[inline]
pub fn decode_column_cursor_par<C, T, S, D>(
	cursor: C,
	count: usize,
	wire_bytes: usize,
	split: S,
	decode_chunk: D,
) -> BinResult<Vec<T>>
where
	C: Send,
	T: Send,
	S: Fn(C, usize, usize) -> BinResult<(C, C)> + Sync,
	D: Fn(C, usize) -> BinResult<Vec<T>> + Sync,
{
	#[cfg(feature = "parallel")]
	{
		const PAR_MIN_ROWS: usize = 512;
		const PAR_MIN_BYTES: usize = 128 * 1024;
		if count >= PAR_MIN_ROWS && wire_bytes >= PAR_MIN_BYTES {
			let threads = rayon::current_num_threads().max(1);
			if threads > 1 {
				let min_chunk = (count / threads).div_ceil(64).max(4) * 64;
				if count > min_chunk {
					fn rec<C, T, S, D>(
						cursor: C,
						count: usize,
						min_chunk: usize,
						split: &S,
						decode_chunk: &D,
					) -> BinResult<Vec<Vec<T>>>
					where
						C: Send,
						T: Send,
						S: Fn(C, usize, usize) -> BinResult<(C, C)> + Sync,
						D: Fn(C, usize) -> BinResult<Vec<T>> + Sync,
					{
						if count <= min_chunk {
							return Ok(vec![decode_chunk(cursor, count)?]);
						}
						let mid = (count / 2) & !63;
						if mid == 0 || mid >= count {
							return Ok(vec![decode_chunk(cursor, count)?]);
						}
						let (left, right) = split(cursor, mid, count)?;
						let (l_res, r_res) = rayon::join(
							|| rec(left, mid, min_chunk, split, decode_chunk),
							|| {
								rec(
									right,
									count - mid,
									min_chunk,
									split,
									decode_chunk,
								)
							},
						);
						let mut parts = l_res?;
						parts.extend(r_res?);
						Ok(parts)
					}

					let parts = rec(cursor, count, min_chunk, &split, &decode_chunk)?;
					let mut out = Vec::with_capacity(count);
					for part in parts {
						out.extend(part);
					}
					return Ok(out);
				}
			}
		}
	}
	let _ = (wire_bytes, split);
	decode_chunk(cursor, count)
}

fn column_serialized_len_at_scanning<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
	count: usize,
	node_overhead: usize,
) -> BinResult<usize> {
	ensure_len_at(bytes, offset, 0)?;
	ensure_collection_len::<T::DeserTarget>(
		count,
		bytes.len() - offset,
		T::FIXED_WIDTH,
		node_overhead,
	)?;
	if count == 0 {
		return Ok(0);
	}
	if let Some(width) = T::FIXED_WIDTH {
		let total = count
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		ensure_len_at(bytes, offset, total)?;
		return Ok(total);
	}
	let mut cursor = offset;
	for _ in 0..count {
		cursor = advance_by_value::<T>(bytes, cursor)?;
	}
	Ok(cursor - offset)
}

fn deserialize_column_scanning_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	mut decode: impl FnMut(&mut BinReader<'_>) -> BinResult<T::DeserTarget>,
) -> BinResult<Vec<T::DeserTarget>> {
	ensure_collection_len::<T::DeserTarget>(
		count,
		reader.remaining(),
		T::FIXED_WIDTH,
		0,
	)?;
	let mut items = Vec::with_capacity(crate::format::bounded_capacity_for::<
		T::DeserTarget,
	>(count, reader.remaining()));
	for _ in 0..count {
		let before = reader.position();
		items.push(decode(reader)?);
		ensure_progress::<T>(before, reader.position())?;
	}
	Ok(items)
}

pub(crate) fn deserialize_column_scanning<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
) -> BinResult<Vec<T::DeserTarget>> {
	deserialize_column_scanning_with::<T>(reader, count, T::deserialize)
}

pub(crate) fn deserialize_column_scanning_par<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
) -> BinResult<Vec<T::DeserTarget>> {
	deserialize_column_scanning_with::<T>(reader, count, T::deserialize_par)
}

pub(crate) fn deserialize_column_element_scanning<T: BinSerialize>(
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
		T::FIXED_WIDTH,
		0,
	)?;
	let value_offset = sequence_value_offset::<T>(bytes, offset, index)?;
	ensure_len_at(bytes, value_offset, 0)?;
	let mut reader = BinReader::new(&bytes[value_offset..]);
	let item = T::deserialize(&mut reader)?;
	ensure_progress::<T>(0, reader.position())?;
	Ok(item)
}

pub(crate) fn deserialize_column_range_scanning<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
	count: usize,
	start: usize,
	len: usize,
) -> BinResult<Vec<T::DeserTarget>> {
	let end = start
		.checked_add(len)
		.ok_or(BinError::LengthOverflow(len as u64))?;
	if end > count {
		return Err(BinError::IndexOutOfBounds {
			index: end.saturating_sub(1),
			len: count,
		});
	}
	ensure_len_at(bytes, offset, 0)?;
	ensure_collection_len::<T::DeserTarget>(
		count,
		bytes.len() - offset,
		T::FIXED_WIDTH,
		0,
	)?;
	if len == 0 {
		return Ok(Vec::new());
	}
	let start_offset = sequence_value_offset::<T>(bytes, offset, start)?;
	ensure_len_at(bytes, start_offset, 0)?;
	let mut reader = BinReader::new(&bytes[start_offset..]);
	deserialize_column_scanning::<T>(&mut reader, len)
}

pub(crate) fn split_flat_vec<T>(
	mut flat: Vec<T>,
	lengths_bytes: &[u8],
	count: usize,
) -> BinResult<Vec<Vec<T>>> {
	let mut out = Vec::with_capacity(count);
	let mut take_tail = |len: usize| -> BinResult<Vec<T>> {
		let split_at =
			flat.len().checked_sub(len).ok_or(BinError::UnexpectedEof {
				needed: len,
				remaining: flat.len(),
			})?;
		Ok(if len == 0 {
			Vec::new()
		} else {
			flat.split_off(split_at)
		})
	};
	if lengths_bytes.len() == count {
		for &len_byte in lengths_bytes.iter().rev() {
			out.push(take_tail(usize::from(len_byte))?);
		}
	} else {
		let mut len_reader = BinReader::new(lengths_bytes);
		let mut lens = Vec::with_capacity(count);
		for _ in 0..count {
			lens.push(read_len(&mut len_reader)?);
		}
		for len in lens.into_iter().rev() {
			out.push(take_tail(len)?);
		}
	}
	out.reverse();
	Ok(out)
}

/// Selects how a fixed-length array `[T; N]` is encoded and decoded.
///
/// The selection belongs to `T`, allowing specialized layouts such as
/// [`PackedBoolArrayAlgorithm`](crate::PackedBoolArrayAlgorithm) for `[bool; N]`
/// and [`StringCollectionAlgorithm`](crate::StringCollectionAlgorithm) for
/// `[String; N]` without overlapping Rust trait implementations.
pub trait BinaryArrayAlgorithm<T: BinSerialize, const N: usize> {
	const FIXED_WIDTH: Option<usize>;

	fn serialize(values: &[T; N], buffer: &mut Vec<u8>) -> BinResult<()>;
	fn serialized_len(values: &[T; N]) -> BinResult<usize>;
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize>;
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]>;
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		Self::deserialize(reader)
	}
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()>;
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>;
}

/// Runtime field/variant metadata and binary field-level get/set access.
///
/// Usually derived via `#[derive(BinReflect)]` or `#[derive(BinFormat)]`.
pub trait BinReflect {
	/// Number of reflected fields (structs) or variants (enums).
	fn field_count() -> usize
	where
		Self: Sized;

	/// Name of the field or variant at `index`, if in bounds.
	fn field_name(index: usize) -> Option<&'static str>
	where
		Self: Sized;

	/// Stringified Rust type name of the field or variant payload at `index`.
	fn field_type_name(index: usize) -> Option<&'static str>
	where
		Self: Sized;

	/// Index of the active enum variant, or `None` for non-enum values.
	fn active_variant(&self) -> Option<usize> {
		None
	}

	/// Appends the serialized field or active variant payload at `index` to
	/// `buffer` without clearing existing contents.
	fn get_field(
		&self,
		index: usize,
		buffer: &mut Vec<u8>,
	) -> Result<(), BinReflectError>;

	/// Deserializes `data` and replaces the field or enum variant at `index`.
	fn set_field(&mut self, index: usize, data: &[u8])
	-> Result<(), BinReflectError>;
}

/// Convenience supertrait combining [`BinSerialize`] and [`BinReflect`].
pub trait BinFormat: BinSerialize + BinReflect {}

impl<T> BinFormat for T where T: BinSerialize + BinReflect {}

/// Trait for versioned enums that upgrade any historical variant to `Latest`.
///
/// Usually derived via `#[derive(BinVersioned)]` with
/// `#[bin_versioned(latest = TargetType)]`.
pub trait BinVersioned {
	/// Target latest schema type.
	type Latest;

	/// Migrates `self` into the latest schema version.
	fn latest(self) -> Self::Latest;
}

/// Serializes `value` into a newly allocated byte vector.
#[inline]
pub fn to_bytes<T: BinSerialize + ?Sized>(value: &T) -> BinResult<Vec<u8>> {
	let mut bytes = match T::FIXED_WIDTH {
		Some(width) => Vec::with_capacity(width),
		None => Vec::new(),
	};
	value.serialize(&mut bytes)?;
	Ok(bytes)
}

/// Deserializes a complete `T` from `bytes`, failing with
/// [`BinError::TrailingBytes`] if any bytes remain unconsumed.
#[inline]
pub fn from_bytes<T: BinSerialize>(bytes: &[u8]) -> BinResult<T::DeserTarget> {
	let mut reader = BinReader::new(bytes);
	let value = T::deserialize(&mut reader)?;
	if !reader.is_empty() {
		return Err(BinError::TrailingBytes(reader.remaining()));
	}
	Ok(value)
}

/// Deserializes one `T` from the start of `bytes`, returning the decoded value
/// and the number of bytes consumed. Trailing bytes are ignored.
#[inline]
pub fn from_bytes_prefix<T: BinSerialize>(
	bytes: &[u8],
) -> BinResult<(T::DeserTarget, usize)> {
	let mut reader = BinReader::new(bytes);
	let value = T::deserialize(&mut reader)?;
	Ok((value, reader.position()))
}

/// Deserializes a complete `T` from `bytes` using parallel field decoding for
/// structs marked `#[bin_serialize(par)]`, failing with
/// [`BinError::TrailingBytes`] if any bytes remain unconsumed.
#[inline]
pub fn from_bytes_par<T: BinSerialize>(bytes: &[u8]) -> BinResult<T::DeserTarget> {
	let mut reader = BinReader::new(bytes);
	let value = T::deserialize_par(&mut reader)?;
	if !reader.is_empty() {
		return Err(BinError::TrailingBytes(reader.remaining()));
	}
	Ok(value)
}

/// Projects element `index` from a serialized `Vec<T>`. Nested vectors
/// materialize the selected rows only. Locating them can still require
/// scanning lengths or tags. Manual implementations using the default
/// [`BinSerialize::serialized_len_at`] may decode values while scanning.
/// Use [`from_bytes`] to validate the entire message.
pub fn deserialize_vec_element<T>(
	bytes: &[u8],
	index: usize,
) -> BinResult<T::DeserTarget>
where
	T: BinSerialize,
{
	<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize_element(
		bytes, 0, index,
	)
}

/// Handle to a background deserialization task started by
/// [`spawn_deserialize_range`].
#[cfg(feature = "parallel")]
pub struct BinDeserializePromise<T> {
	receiver: Option<mpsc::Receiver<BinResult<T>>>,
}

#[cfg(feature = "parallel")]
impl<T> std::fmt::Debug for BinDeserializePromise<T> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("BinDeserializePromise")
			.finish_non_exhaustive()
	}
}

#[cfg(feature = "parallel")]
impl<T> BinDeserializePromise<T> {
	/// Non-blocking poll for the deserialized result.
	///
	/// Returns `None` while work is still in flight or after the result has
	/// already been taken.
	pub fn try_take(&mut self) -> Option<BinResult<T>> {
		let receiver = self.receiver.as_ref()?;
		match receiver.try_recv() {
			Ok(value) => {
				self.receiver = None;
				Some(value)
			}
			Err(mpsc::TryRecvError::Empty) => None,
			Err(mpsc::TryRecvError::Disconnected) => {
				self.receiver = None;
				Some(Err(BinError::PromiseCanceled))
			}
		}
	}

	/// Blocks until the background task finishes and returns its result.
	///
	/// When called from inside a Rayon thread pool, this drives pending pool
	/// tasks via `rayon::yield_now` instead of blocking the worker thread,
	/// avoiding deadlocks in single-worker or saturated pools.
	pub fn wait(self) -> BinResult<T> {
		let Some(receiver) = self.receiver else {
			return Err(BinError::PromiseCanceled);
		};
		if rayon::current_thread_index().is_some() {
			let mut idle_spins = 0u32;
			loop {
				match receiver.try_recv() {
					Ok(value) => return value,
					Err(mpsc::TryRecvError::Disconnected) => {
						return Err(BinError::PromiseCanceled);
					}
					Err(mpsc::TryRecvError::Empty) => match rayon::yield_now() {
						Some(rayon::Yield::Executed) => {
							idle_spins = 0;
						}
						Some(rayon::Yield::Idle) => {
							if idle_spins < 16 {
								idle_spins += 1;
								std::thread::yield_now();
							} else {
								std::thread::sleep(std::time::Duration::from_micros(
									50,
								));
							}
						}
						None => break,
					},
				}
			}
		}
		match receiver.recv() {
			Ok(value) => value,
			Err(_) => Err(BinError::PromiseCanceled),
		}
	}
}

/// Spawns deserialization of `&bytes[range]` onto the current Rayon thread pool
/// (or the global pool when called outside Rayon).
///
/// [`BinDeserializePromise::wait`] yields back into the current Rayon pool when
/// called from a worker thread so spawning and waiting inside a single-worker or
/// saturated pool does not deadlock.
///
/// Invalid ranges (`range.start > range.end` or `range.end > bytes.len()`) do
/// not panic; instead, the returned [`BinDeserializePromise`] immediately
/// resolves to [`BinError::IndexOutOfBounds`] or [`BinError::UnexpectedEof`].
#[cfg(feature = "parallel")]
pub fn spawn_deserialize_range<T>(
	bytes: Arc<[u8]>,
	range: Range<usize>,
) -> BinDeserializePromise<T>
where
	T: BinSerialize<DeserTarget = T> + Send + 'static,
{
	let (sender, receiver) = mpsc::sync_channel(1);
	if range.start > range.end {
		let _ = sender.send(Err(BinError::IndexOutOfBounds {
			index: range.start,
			len: range.end,
		}));
		return BinDeserializePromise {
			receiver: Some(receiver),
		};
	}
	if range.end > bytes.len() {
		let _ = sender.send(Err(BinError::UnexpectedEof {
			needed: range.end - range.start,
			remaining: bytes.len().saturating_sub(range.start),
		}));
		return BinDeserializePromise {
			receiver: Some(receiver),
		};
	}
	rayon::spawn(move || {
		let value = from_bytes::<T>(&bytes[range]);
		let _ = sender.send(value);
	});
	BinDeserializePromise {
		receiver: Some(receiver),
	}
}
