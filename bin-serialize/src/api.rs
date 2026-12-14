use std::collections::VecDeque;
use std::ops::Range;
#[cfg(feature = "parallel")]
use std::sync::{Arc, mpsc};

use crate::direct::{DirectEncode, SliceWriter};
use crate::error::{BinError, BinReflectError, BinResult};
use crate::format::{
	WireWidth, bounded_capacity_for, ensure_collection_len, ensure_len_at, read_len,
	read_len_at_with_prefix_len, serialized_len_prefix, write_len,
};
use crate::reader::{BinReader, SafeCount};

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

	/// Compile-time classification of this type's wire width: [`WireWidth::Zero`],
	/// [`WireWidth::Fixed`], or [`WireWidth::Variable`].
	const WIRE_WIDTH: WireWidth;

	/// Appends the serialized representation of `self` to `buffer`.
	fn serialize(&self, buffer: &mut Vec<u8>);

	/// Clears `buffer` and serializes `self` into it, reusing the existing
	/// allocation.
	#[inline]
	fn serialize_into(&self, buffer: &mut Vec<u8>) {
		buffer.clear();
		self.serialize(buffer);
	}

	/// Convenience wrapper around [`to_bytes`].
	#[inline]
	fn to_bytes(&self) -> Vec<u8> {
		to_bytes(self)
	}

	/// Returns the exact number of bytes [`Self::serialize`] will write.
	fn serialized_len(&self) -> usize {
		if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
			return width;
		}
		let mut buffer = Vec::new();
		self.serialize(&mut buffer);
		buffer.len()
	}

	/// Returns the serialized byte length of the value starting at `offset` in
	/// `bytes` without fully materializing it where possible.
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
			ensure_len_at(bytes, offset, width)?;
			return Ok(width);
		}
		ensure_len_at(bytes, offset, 0)?;
		let slice = &bytes[offset..];
		let mut reader = BinReader::new(slice);
		let _ = Self::deserialize(&mut reader)?;
		Ok(slice.len() - reader.remaining())
	}

	/// Reads one value from `reader`, advancing its cursor.
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget>;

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

/// Trait for types whose serialized wire representation has a compile-time
/// constant byte width (including zero-width types like `()`).
///
/// `#[bin_serialize(fixed)]` enforces `FixedWidth` on every active field at
/// type-check time and implements `FixedWidth` for the struct.
pub trait FixedWidth: BinSerialize {
	/// Exact serialized byte width of every value of `Self`.
	const WIDTH: usize;

	/// Encodes `self` directly into an exact-sized `destination` slice of
	/// length `Self::WIDTH`.
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()>;

	/// Decodes one value from an exact-sized `bytes` slice of length
	/// `Self::WIDTH`.
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget>;
}

impl<'a> BinReader<'a> {
	/// Deserializes one `T` from the current position with type inference.
	///
	/// For types where `DeserTarget != Self`, call [`BinSerialize::deserialize`]
	/// directly.
	#[inline]
	pub fn read<T: BinSerialize<DeserTarget = T>>(&mut self) -> BinResult<T> {
		T::deserialize(self)
	}

	/// Deserializes one `T` from the current position using
	/// [`BinSerialize::deserialize_par`] with type inference.
	#[inline]
	pub fn read_par<T: BinSerialize<DeserTarget = T>>(&mut self) -> BinResult<T> {
		T::deserialize_par(self)
	}

	/// Reads a collection length prefix and validates it against remaining
	/// input bytes and zero-width limits for element type `T`.
	#[inline]
	pub fn read_collection_len<T: BinSerialize>(&mut self) -> BinResult<SafeCount> {
		self.read_collection_len_with::<T>(0)
	}

	#[inline]
	pub(crate) fn read_collection_len_with<T: BinSerialize>(
		&mut self,
		node_overhead: usize,
	) -> BinResult<SafeCount> {
		let len = read_len(self)?;
		let remaining = self.remaining();
		ensure_collection_len::<T::DeserTarget>(
			len,
			remaining,
			T::WIRE_WIDTH,
			node_overhead,
		)?;
		let cap = match T::WIRE_WIDTH {
			WireWidth::Fixed(_) => len,
			WireWidth::Zero | WireWidth::Variable => {
				bounded_capacity_for::<T::DeserTarget>(len, remaining)
			}
		};
		Ok(SafeCount::new(len, cap))
	}
}

#[inline(always)]
pub(crate) fn ensure_progress<T: BinSerialize + ?Sized>(
	before_remaining: usize,
	after_remaining: usize,
) -> BinResult<()> {
	if matches!(T::WIRE_WIDTH, WireWidth::Variable)
		&& before_remaining == after_remaining
	{
		return Err(undeclared_zero_width::<T>());
	}
	Ok(())
}

#[cold]
fn undeclared_zero_width<T: ?Sized>() -> BinError {
	BinError::InvalidValue {
		type_name: std::any::type_name::<T>(),
		detail: "zero-byte values require WIRE_WIDTH = WireWidth::Zero",
	}
}

#[inline]
pub(crate) fn advance_by_value<T: BinSerialize + ?Sized>(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let len = T::serialized_len_at(bytes, offset)?;
	if matches!(T::WIRE_WIDTH, WireWidth::Variable) && len == 0 {
		return Err(undeclared_zero_width::<T>());
	}
	offset
		.checked_add(len)
		.ok_or(BinError::LengthOverflow(len as u64))
}

pub(crate) fn sequence_value_offset<T: BinSerialize>(
	bytes: &[u8],
	values_offset: usize,
	index: usize,
) -> BinResult<usize> {
	if let Some(width) = T::WIRE_WIDTH.as_fixed() {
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

		fn serialize_refs(values: &[&T], buffer: &mut Vec<u8>) {
			Self::serialize_column(values.iter().copied(), values.len(), buffer);
		}

		fn serialize_flattened_slices<'a, I>(
			slices: I,
			total_elems: usize,
			buffer: &mut Vec<u8>,
		) where
			T: 'a,
			I: Iterator<Item = &'a [T]> + Clone,
		{
			if total_elems == 0 {
				return;
			}
			let mut refs = Vec::with_capacity(total_elems);
			for slice in slices {
				refs.extend(slice.iter());
			}
			Self::serialize_refs(&refs, buffer);
		}

		fn column_serialized_len_refs(values: &[&T]) -> usize {
			Self::column_serialized_len(values.iter().copied(), values.len())
		}

		fn column_serialized_len_flattened_slices<'a, I>(
			slices: I,
			total_elems: usize,
		) -> usize
		where
			T: 'a,
			I: Iterator<Item = &'a [T]> + Clone,
		{
			if total_elems == 0 {
				return 0;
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
		fn direct_write_slice(_writer: &mut SliceWriter<'_>, _values: &[T]) {
			unreachable!("direct_write_slice called on non-fixed-slice algorithm")
		}
	}
}

/// Validated wire-slice cursor decoding one column element at a time.
///
/// Every `ColumnCursor` is validated at construction time (e.g., UTF-8 is
/// already validated for `StringCursor`), making reads from unvalidated state
/// unrepresentable.
#[doc(hidden)]
pub trait ColumnCursor: Sized {
	type Item;

	fn next_item(&mut self) -> BinResult<Self::Item>;
}

/// Splittable column handle used for parallel row-chunk decoding and range
/// slicing. Cannot yield items until explicitly converted into a validated
/// [`ColumnCursor`] via [`Self::into_cursor`].
#[doc(hidden)]
pub trait ParColumnCursor: Sized {
	type Cursor: ColumnCursor;

	fn split_at(self, mid: usize, total: usize) -> BinResult<(Self, Self)>;

	fn into_cursor(self) -> BinResult<Self::Cursor>;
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
}

impl<T> ParColumnCursor for VecDequeCursor<T> {
	type Cursor = Self;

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

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

/// Sealed extension trait providing columnar and direct-scatter operations
/// invoked by `#[derive(BinSerialize)]` generated code.
#[doc(hidden)]
#[allow(private_bounds)]
pub trait SequenceColumnExt<T: BinSerialize>: sealed::Sealed {
	type Cursor<'a>: ColumnCursor<Item = T::DeserTarget>;
	type ParCursor<'a>: ParColumnCursor<Cursor = Self::Cursor<'a>>;
	type Direct: DirectEncode<T>;
	const IS_ZERO_WIRE_WIDTH: bool = false;

	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>>;

	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>>;

	/// Consume the complete encoded column, returning a validated cursor over
	/// only the selected row `range`.
	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let mut par = Self::open_par_cursor(reader, count)?;
		if range.start > 0 {
			par = par.split_at(range.start, count)?.1;
		}
		if range.end < count {
			par = par.split_at(range.len(), count - range.start)?.0;
		}
		par.into_cursor()
	}

	fn serialize_column<'a, I>(values: I, _count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		for value in values {
			value.serialize(buffer);
		}
	}

	fn column_serialized_len<'a, I>(values: I, _count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		let mut total = 0usize;
		for value in values {
			total += value.serialized_len();
		}
		total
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
			let size = Self::column_serialized_len_at(reader.rest(), 0, count)?;
			reader.skip(size)?;
			return Ok(Vec::new());
		}
		let len = range.len();
		let mut cursor = Self::open_cursor_range(reader, count, range)?;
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
		match T::WIRE_WIDTH {
			WireWidth::Zero => Some(0),
			WireWidth::Fixed(width) => count.checked_mul(width.get()),
			WireWidth::Variable => Some(count),
		}
	}

	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		match T::WIRE_WIDTH {
			WireWidth::Zero => 0,
			WireWidth::Fixed(width) => count.saturating_mul(width.get()),
			WireWidth::Variable => count,
		}
	}
}

/// Selects how a `Vec<T>` or `[T]` is encoded and decoded.
#[allow(private_bounds)]
pub trait BinarySequenceAlgorithm<T: BinSerialize>:
	sealed::SequenceInternalExt<T>
{
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		write_len(buffer, values.len());
		Self::serialize_column(values.iter(), values.len(), buffer);
	}

	#[inline]
	fn serialized_len(values: &[T]) -> usize {
		serialized_len_prefix(values.len())
			+ Self::column_serialized_len(values.iter(), values.len())
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(count, 0, WireWidth::Zero, 0)?;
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
		let mut reader = reader.enter_nested()?;
		let count = read_len(&mut reader)?;
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(count, 0, WireWidth::Zero, 0)?;
		}
		Self::deserialize_column(&mut reader, count)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let mut reader = reader.enter_nested()?;
		let count = read_len(&mut reader)?;
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(count, 0, WireWidth::Zero, 0)?;
		}
		Self::deserialize_column_par(&mut reader, count)
	}

	#[inline]
	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		let (count, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
		if Self::IS_ZERO_WIRE_WIDTH {
			ensure_collection_len::<T::DeserTarget>(count, 0, WireWidth::Zero, 0)?;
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
	fn serialize_slice_with_len(values: &[Self], buffer: &mut Vec<u8>) {
		let prefix = serialized_len_prefix(values.len());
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
		write_len(buffer, values.len());
		if !values.is_empty() {
			Self::serialize_column_slice(values, buffer);
		}
	}

	fn serialize_column_slice(values: &[Self], buffer: &mut Vec<u8>);
	fn serialize_column_refs(values: &[&Self], buffer: &mut Vec<u8>);
	fn column_serialized_len_slice(values: &[Self]) -> usize;
	fn column_serialized_len_refs(values: &[&Self]) -> usize;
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
		let slice = reader.rest();
		reader.skip(Self::column_serialized_len_at(slice, 0, count)?)?;
		range
			.map(|index| Self::deserialize_column_element(slice, 0, count, index))
			.collect()
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Self::DeserTarget>;
}

/// Column interface for unit-only derived enums using stable canonical QUIC
/// varint discriminant tags.
#[doc(hidden)]
pub trait UnitEnumColumn: BinSerialize<DeserTarget = Self> + Sized {
	/// `true` when every variant's discriminant tag fits in 1 byte (`<= 63`).
	const ALL_TAGS_1BYTE: bool;
	/// Highest valid discriminant tag value.
	const MAX_TAG: u32;
	/// `true` when valid tags are densely `0..=MAX_TAG` with no gaps.
	const DENSE_TAGS: bool;

	fn to_wire_tag(&self) -> u32;
	fn from_wire_tag(tag: u32) -> Option<Self>;
}

#[doc(hidden)]
#[inline(always)]
pub fn assert_send<T: Send>() {}

/// Iteratively splits a parallel column cursor into row chunks and decodes them
/// in parallel when the `parallel` feature is enabled and the workload exceeds
/// the parallelism threshold; otherwise decodes sequentially in a single allocation.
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
		use rayon::prelude::*;

		const PAR_MIN_ROWS: usize = 512;
		const PAR_MIN_BYTES: usize = 128 * 1024;
		if count >= PAR_MIN_ROWS && wire_bytes >= PAR_MIN_BYTES {
			let threads = rayon::current_num_threads().max(1);
			if threads > 1 {
				let chunk_size = (count / threads).div_ceil(64).max(4) * 64;
				if count > chunk_size {
					let mut chunks = Vec::with_capacity(count.div_ceil(chunk_size));
					let mut remaining = cursor;
					let mut rem_count = count;
					while rem_count > chunk_size {
						let (left, right) = split(remaining, chunk_size, rem_count)?;
						chunks.push((left, chunk_size));
						remaining = right;
						rem_count -= chunk_size;
					}
					chunks.push((remaining, rem_count));

					let parts: BinResult<Vec<Vec<T>>> = chunks
						.into_par_iter()
						.map(|(c, n)| decode_chunk(c, n))
						.collect();
					let parts = parts?;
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
		T::WIRE_WIDTH,
		node_overhead,
	)?;
	if count == 0 {
		return Ok(0);
	}
	if let Some(width) = T::WIRE_WIDTH.as_fixed() {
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
		T::WIRE_WIDTH,
		0,
	)?;
	let mut items = Vec::with_capacity(bounded_capacity_for::<T::DeserTarget>(
		count,
		reader.remaining(),
	));
	for _ in 0..count {
		let before = reader.remaining();
		items.push(decode(reader)?);
		ensure_progress::<T>(before, reader.remaining())?;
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
		T::WIRE_WIDTH,
		0,
	)?;
	let value_offset = sequence_value_offset::<T>(bytes, offset, index)?;
	ensure_len_at(bytes, value_offset, 0)?;
	let slice = &bytes[value_offset..];
	let mut reader = BinReader::new(slice);
	let item = T::deserialize(&mut reader)?;
	ensure_progress::<T>(slice.len(), reader.remaining())?;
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
		T::WIRE_WIDTH,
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
pub trait BinaryArrayAlgorithm<T: BinSerialize, const N: usize> {
	const WIRE_WIDTH: WireWidth;

	fn serialize(values: &[T; N], buffer: &mut Vec<u8>);
	fn serialized_len(values: &[T; N]) -> usize;
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize>;
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]>;
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		Self::deserialize(reader)
	}

	fn encode_region(_values: &[T; N], _destination: &mut [u8]) -> BinResult<()>
	where
		T: FixedWidth,
	{
		unreachable!("encode_region called on non-fixed array algorithm")
	}

	fn decode_region(_bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		unreachable!("decode_region called on non-fixed array algorithm")
	}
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
pub fn to_bytes<T: BinSerialize + ?Sized>(value: &T) -> Vec<u8> {
	let mut bytes = match T::WIRE_WIDTH.as_fixed() {
		Some(width) => Vec::with_capacity(width),
		None => Vec::new(),
	};
	value.serialize(&mut bytes);
	bytes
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
	Ok((value, bytes.len() - reader.remaining()))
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

/// Projects element `index` from a serialized `Vec<T>`.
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
