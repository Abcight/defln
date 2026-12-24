use std::borrow::Borrow;
use std::collections::VecDeque;
use std::ops::Range;
#[cfg(feature = "parallel")]
use std::sync::{Arc, mpsc};

use crate::direct::DirectEncode;
use crate::error::{BinError, BinReflectError, BinResult};
use crate::format::{
	WireWidth, bounded_capacity_for, ensure_collection_len, ensure_len_at, read_len,
	serialized_len_prefix, write_len,
};
use crate::reader::{BinReader, SafeCount};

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
	#[inline]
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
	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		len_at_via_skip(bytes, offset, Self::skip)
	}

	/// Advances `reader` past one serialized value without materializing it
	/// where possible, enforcing the reader's nesting depth budget.
	#[inline]
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
			return reader.skip(width);
		}
		let _ = Self::deserialize(reader)?;
		Ok(())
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
	///
	/// The bytes must match ordinary serialization. If an implementation returns
	/// an error for an exact-sized slot, bulk encoders retry with
	/// [`BinSerialize::serialize`]. That method must write exactly `Self::WIDTH` bytes.
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		encode_fixed_region(destination, Self::WIDTH, |buf| self.serialize(buf))
	}

	/// Decodes one value from an exact-sized `bytes` slice of length
	/// `Self::WIDTH`.
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		decode_fixed_region(bytes, Self::WIDTH, Self::deserialize)
	}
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
pub(crate) fn len_at_via_skip(
	bytes: &[u8],
	offset: usize,
	skip: impl FnOnce(&mut BinReader<'_>) -> BinResult<()>,
) -> BinResult<usize> {
	let slice = bytes.get(offset..).unwrap_or(&[]);
	let mut reader = BinReader::new(slice);
	let before = reader.remaining();
	skip(&mut reader)?;
	if offset > bytes.len() {
		return Err(BinError::UnexpectedEof {
			needed: 0,
			remaining: 0,
		});
	}
	Ok(before - reader.remaining())
}

#[inline]
fn encode_fixed_region(
	destination: &mut [u8],
	expected: usize,
	serialize: impl FnOnce(&mut Vec<u8>),
) -> BinResult<()> {
	if destination.len() != expected {
		return Err(BinError::InvalidRegionLength {
			expected,
			actual: destination.len(),
		});
	}
	let mut buffer = Vec::with_capacity(expected);
	serialize(&mut buffer);
	if buffer.len() != expected {
		return Err(BinError::InvalidRegionLength {
			expected,
			actual: buffer.len(),
		});
	}
	destination.copy_from_slice(&buffer);
	Ok(())
}

#[inline]
fn decode_fixed_region<T>(
	bytes: &[u8],
	expected: usize,
	deserialize: impl FnOnce(&mut BinReader<'_>) -> BinResult<T>,
) -> BinResult<T> {
	if bytes.len() != expected {
		return Err(BinError::InvalidRegionLength {
			expected,
			actual: bytes.len(),
		});
	}
	let mut reader = BinReader::new(bytes);
	let value = deserialize(&mut reader)?;
	if !reader.is_empty() {
		return Err(BinError::InvalidRegionLength {
			expected: expected - reader.remaining(),
			actual: expected,
		});
	}
	Ok(value)
}

#[inline]
pub(crate) fn skip_value_checked<T: BinSerialize + ?Sized>(
	reader: &mut BinReader<'_>,
) -> BinResult<()> {
	let before = reader.remaining();
	T::skip(reader)?;
	ensure_progress::<T>(before, reader.remaining())
}

pub(crate) fn skip_sequence<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	node_overhead: usize,
) -> BinResult<()> {
	let mut reader = reader.enter_nested()?;
	let count = reader.read_collection_len_with::<T>(node_overhead)?;
	skip_column_scanning::<T>(&mut reader, count.len())
}

pub(crate) mod sealed {
	pub trait Sealed {}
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

	/// Read a contiguous run, allowing bulk copies for byte and fixed-width columns.
	#[inline]
	fn take_items(&mut self, count: usize) -> BinResult<Vec<Self::Item>> {
		collect_cursor(self, count)
	}
}

#[inline]
pub(crate) fn collect_cursor<C: ColumnCursor>(
	cursor: &mut C,
	count: usize,
) -> BinResult<Vec<C::Item>> {
	if const { std::mem::size_of::<C::Item>() > 1024 } {
		let mut out =
			Vec::with_capacity(bounded_capacity_for::<C::Item>(count, count));
		for _ in 0..count {
			out.push(cursor.next_item()?);
		}
		return Ok(out);
	}
	let mut out = Vec::with_capacity(count);
	for _ in 0..count {
		let item = cursor.next_item()?;
		// Prove spare capacity to LLVM so it can elide Vec::grow_one.
		if out.len() == out.capacity() {
			return Err(BinError::LengthOverflow(count as u64));
		}
		out.push(item);
	}
	Ok(out)
}

#[inline]
pub(crate) fn split_par_cursor_range<P: ParColumnCursor>(
	mut par: P,
	count: usize,
	range: Range<usize>,
) -> BinResult<P::Cursor> {
	if range.start > 0 {
		par = par.split_at(range.start)?.1;
	}
	if range.end < count {
		par = par.split_at(range.len())?.0;
	}
	par.into_cursor()
}

/// Splittable column handle used for parallel row-chunk decoding and range
/// slicing. Cannot yield items until explicitly converted into a validated
/// [`ColumnCursor`] via [`Self::into_cursor`].
#[doc(hidden)]
pub trait ParColumnCursor: Sized {
	type Cursor: ColumnCursor;

	fn split_at(self, mid: usize) -> BinResult<(Self, Self)>;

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

	#[inline]
	fn take_items(&mut self, count: usize) -> BinResult<Vec<T>> {
		if count > self.0.len() {
			return Err(BinError::UnexpectedEof {
				needed: count,
				remaining: self.0.len(),
			});
		}
		Ok(self.0.drain(..count).collect())
	}
}

impl<T> ParColumnCursor for VecDequeCursor<T> {
	type Cursor = Self;

	#[inline]
	fn split_at(mut self, mid: usize) -> BinResult<(Self, Self)> {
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
	type ArraySequenceAlgorithm<const N: usize>: BinarySequenceAlgorithm<[T; N]>
	where
		T: Sized;
	const IS_ZERO_WIRE_WIDTH: bool = false;
	const HAS_BULK_SLICE_EXTEND: bool = false;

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
	) -> BinResult<Self::Cursor<'a>>;

	fn serialize_column<'a, I>(values: I, _count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		for value in values {
			value.serialize(buffer);
		}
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
		Self::serialize_column(
			slices.flat_map(|slice| slice.iter()),
			total_elems,
			buffer,
		);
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

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		skip_column_scanning::<T>(reader, count)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		Self::open_cursor(reader, count)?.take_items(count)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		Self::open_par_cursor(reader, count)?
			.into_cursor()?
			.take_items(count)
	}

	/// Terminal projection. The caller checked the index and will discard the
	/// reader, so this operation need not consume the rest of the column.
	#[inline]
	fn project_element(
		reader: &mut BinReader<'_>,
		count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		Self::open_cursor_range(reader, count, index..index + 1)?.next_item()
	}

	fn read_column_range(
		reader: &mut BinReader<'_>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Vec<T::DeserTarget>> {
		if range.is_empty() {
			Self::skip_column(reader, count)?;
			return Ok(Vec::new());
		}
		let len = range.len();
		let mut cursor = Self::open_cursor_range(reader, count, range)?;
		cursor.take_items(len)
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
		Self::min_column_bytes(count).unwrap_or(usize::MAX)
	}
}

#[inline]
fn read_seq_count<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	is_zero_width: bool,
) -> BinResult<usize> {
	let count = read_len(reader)?;
	if is_zero_width {
		ensure_collection_len::<T::DeserTarget>(count, 0, WireWidth::Zero, 0)?;
	}
	Ok(count)
}

/// Selects how a `Vec<T>` or `[T]` is encoded and decoded.
#[allow(private_bounds)]
pub trait BinarySequenceAlgorithm<T: BinSerialize>: SequenceColumnExt<T> {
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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count::<T>(&mut reader, Self::IS_ZERO_WIRE_WIDTH)?;
		Self::skip_column(&mut reader, count)
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		len_at_via_skip(bytes, offset, Self::skip)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count::<T>(&mut reader, Self::IS_ZERO_WIRE_WIDTH)?;
		Self::deserialize_column(&mut reader, count)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count::<T>(&mut reader, Self::IS_ZERO_WIRE_WIDTH)?;
		Self::deserialize_column_par(&mut reader, count)
	}

	#[inline]
	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		ensure_len_at(bytes, offset, 0)?;
		let mut reader = BinReader::new(&bytes[offset..]);
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count::<T>(&mut reader, Self::IS_ZERO_WIRE_WIDTH)?;
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		Self::project_element(&mut reader, count, index)
	}
}

#[doc(hidden)]
pub trait ColumnarSequence: BinSerialize + Sized {
	const HAS_ZERO_WIRE_WIDTH: bool = false;

	#[inline]
	fn min_column_bytes(_count: usize) -> Option<usize> {
		Some(0)
	}

	fn serialize_column_items<S: Borrow<Self>>(
		values: &[S],
		with_len: bool,
		buffer: &mut Vec<u8>,
	);

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		Self: 'a,
		I: Iterator<Item = &'a Self> + Clone;

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()>;

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Self::DeserTarget>> {
		Self::deserialize_column_range(reader, count, 0..count)
	}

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
	) -> BinResult<Vec<Self::DeserTarget>>;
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
	S: Fn(C, usize) -> BinResult<(C, C)> + Sync,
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
						let (left, right) = split(remaining, chunk_size)?;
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

fn skip_column_scanning<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
) -> BinResult<()> {
	if count == 0 {
		return Ok(());
	}
	if let Some(width) = T::WIRE_WIDTH.as_fixed() {
		let total = count
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		return reader.skip(total);
	}
	for _ in 0..count {
		skip_value_checked::<T>(reader)?;
	}
	Ok(())
}

pub(crate) fn deserialize_column_scanning_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	mut decode: impl FnMut(&mut BinReader<'_>) -> BinResult<T::DeserTarget>,
) -> BinResult<Vec<T::DeserTarget>> {
	if let WireWidth::Fixed(_) = T::WIRE_WIDTH {
		ensure_collection_len::<T::DeserTarget>(
			count,
			reader.remaining(),
			T::WIRE_WIDTH,
			0,
		)?;
	}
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

/// Selects how a fixed-length array `[T; N]` is encoded and decoded.
pub trait BinaryArrayAlgorithm<T: BinSerialize, const N: usize> {
	const WIRE_WIDTH: WireWidth;

	fn serialize(values: &[T; N], buffer: &mut Vec<u8>);
	fn serialized_len(values: &[T; N]) -> usize;
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize>;
	#[inline]
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
			return reader.skip(width);
		}
		let len = Self::serialized_len_at(reader.rest(), 0)?;
		reader.skip(len)
	}
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]>;
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		Self::deserialize(reader)
	}

	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()>
	where
		T: FixedWidth,
	{
		let expected = Self::WIRE_WIDTH
			.as_fixed()
			.ok_or(BinError::LengthOverflow(N as u64))?;
		encode_fixed_region(destination, expected, |buf| Self::serialize(values, buf))
	}

	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		let expected = Self::WIRE_WIDTH
			.as_fixed()
			.ok_or(BinError::LengthOverflow(N as u64))?;
		decode_fixed_region(bytes, expected, Self::deserialize)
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
///
/// This is a partial read. For elements stored back-to-back by
/// [`ScanningSequenceAlgorithm`](crate::ScanningSequenceAlgorithm), the reader
/// stops after the requested value. Other layouts may require the entire
/// column. Use [`from_bytes`] to validate the complete vector.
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
