use std::borrow::Borrow;
use std::collections::VecDeque;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinarySequenceAlgorithm, skip_items, skip_value_checked,
};
use crate::error::{BinError, BinResult};
use crate::format::WireWidth;
use crate::reader::BinReader;

pub use crate::algorithms::{
	ByteSequenceAlgorithm, ColumnarOptionAlgorithm, ColumnarResultAlgorithm,
	ColumnarSequenceAlgorithm, ColumnarVecAlgorithm, EnumTagIter,
	FixedRegionSequenceAlgorithm, PackedBoolArrayAlgorithm,
	PackedBoolSequenceAlgorithm, StringCollectionAlgorithm,
	UnitEnumSequenceAlgorithm, read_enum_tags_and_tally,
};
pub use crate::api::read_seq_count;
pub use crate::direct::{DirectEncode, Finish, write_reserved_with_len};
pub use crate::format::{
	ensure_len_at, read_varint_u32, serialized_len_prefix, serialized_varint_u64_len,
	write_len, write_varint_u64,
};

#[inline(always)]
pub fn collect_rows<T>(
	reader: &mut BinReader<'_>,
	count: usize,
	read: impl FnMut(usize, &mut BinReader<'_>) -> BinResult<T>,
) -> BinResult<Vec<T>> {
	reader.collect_rows(count, read)
}

/// Field discovery can skip values on a budget snapshot. Materialization
/// must use a child of the original reader to share cumulative charges.
///
/// ```compile_fail,E0599
/// use bin_serialize::{BinReader, __private::Scan};
/// let parent = BinReader::new(&[1, 65]);
/// Scan::new(&parent).read::<String>().unwrap();
/// ```
pub struct Scan<'a>(BinReader<'a>);

impl<'a> Scan<'a> {
	#[inline(always)]
	pub fn new(parent: &'a BinReader<'_>) -> Self {
		Self(parent.scan_child())
	}

	#[inline(always)]
	pub fn remaining(&self) -> usize {
		self.0.remaining()
	}

	#[inline(always)]
	pub fn skip<T: BinSerialize>(&mut self) -> BinResult<()> {
		T::skip(&mut self.0)
	}
}

#[inline(always)]
pub fn decode_region<T>(
	reader: &BinReader<'_>,
	region: &[u8],
	remaining_depth: u32,
	decode: impl FnOnce(&mut BinReader<'_>) -> BinResult<T>,
) -> BinResult<T> {
	reader.decode_region(region, remaining_depth, decode)
}

/// Internal fast-path fixed-region decoder for built-in fixed types and derived
/// `#[bin_serialize(fixed)]` structs. Keeps `FixedWidth` and
/// `BinaryArrayAlgorithm` free of `#[doc(hidden)]` methods while avoiding LLVM
/// SROA splitting `align == 1` types (such as `[bool; N]`) across
/// `Result<T, BinError>` when going through `BinReader::decode_region`.
pub trait FixedRegionDecode: crate::api::FixedWidth {
	fn decode_region_fast(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<Self::DeserTarget>;

	#[inline]
	fn decode_array_region_fast<const N: usize>(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<[Self::DeserTarget; N]>
	where
		Self: Sized,
	{
		crate::algorithms::decode_standard_array_region_fast::<Self, N>(
			bytes,
			budget,
			remaining_depth,
			par,
		)
	}
}

/// Zero-sized autoref dispatch tag letting derived `#[bin_serialize(fixed)]`
/// structs use [`FixedRegionDecode`] for fields that implement it and fall back
/// to `BinReader::decode_region` for downstream manual `FixedWidth` types
/// or generic parameters.
pub struct RegionDecoder<T: ?Sized>(std::marker::PhantomData<fn() -> T>);

impl<T: ?Sized> RegionDecoder<T> {
	pub const NEW: Self = Self(std::marker::PhantomData);
}

pub trait FastRegionDispatch<T: crate::api::FixedWidth> {
	fn decode_in(
		&self,
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<T::DeserTarget>;
}

impl<T: FixedRegionDecode> FastRegionDispatch<T> for &RegionDecoder<T> {
	#[inline(always)]
	fn decode_in(
		&self,
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<T::DeserTarget> {
		T::decode_region_fast(bytes, budget, remaining_depth, par)
	}
}

pub trait FallbackRegionDispatch<T: crate::api::FixedWidth> {
	fn decode_in(
		&self,
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<T::DeserTarget>;
}

impl<T: crate::api::FixedWidth> FallbackRegionDispatch<T> for RegionDecoder<T> {
	#[inline(always)]
	fn decode_in(
		&self,
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<T::DeserTarget> {
		if par {
			budget.decode_region(bytes, remaining_depth, T::deserialize_par)
		} else {
			budget.decode_region(bytes, remaining_depth, T::deserialize)
		}
	}
}

#[inline(always)]
pub fn decode_field_slice<T>(
	parent: &BinReader<'_>,
	slice: &[u8],
	decode: impl FnOnce(&mut BinReader<'_>) -> BinResult<T>,
) -> BinResult<T> {
	let mut reader = parent.child(slice);
	let value = decode(&mut reader)?;
	if !reader.is_empty() {
		return Err(BinError::TrailingBytes(reader.remaining()));
	}
	Ok(value)
}

#[inline]
pub fn begin_columnar_fallback<T: ColumnarSequence>(
	buffer: &mut Vec<u8>,
	count: usize,
	with_len: bool,
	hint: impl FnOnce() -> usize,
) {
	let prefix = if with_len {
		serialized_len_prefix(count)
	} else {
		0
	};
	let min_payload = T::min_column_bytes(count).unwrap_or(usize::MAX);
	crate::format::reserve_with_hint(buffer, prefix, min_payload, hint);
	if with_len {
		write_len(buffer, count);
	}
}

#[inline]
pub fn check_region_len(actual: usize, expected: usize) -> BinResult<()> {
	if actual != expected {
		return Err(BinError::InvalidRegionLength { expected, actual });
	}
	Ok(())
}

pub(crate) mod sealed {
	pub trait Sealed {}
}

/// Validated wire-slice cursor decoding one column element at a time.
///
/// Every `ColumnCursor` is validated at construction time (e.g., UTF-8 is
/// already validated for `StringCursor`), making reads from unvalidated state
/// unrepresentable.
pub trait ColumnCursor: Sized {
	type Item;

	/// Borrow the reader only while producing the item. Parallel chunks use
	/// their own child readers backed by the same counter.
	fn next_item(&mut self, budget: &mut BinReader<'_>) -> BinResult<Self::Item>;

	/// Read rows of a fresh column in order, starting at zero. The row loop
	/// supplies the position so bitmap columns can share its counter.
	/// Call exactly once per consecutive row. Do not mix with next_item
	/// or take_items on this cursor. An option column indexes its bitmap
	/// by row while consuming present payloads sequentially.
	#[inline(always)]
	fn next_row(
		&mut self,
		_row: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Self::Item> {
		self.next_item(budget)
	}

	/// Read a contiguous run, allowing bulk copies for byte and fixed-width columns.
	#[inline]
	fn take_items(
		&mut self,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Vec<Self::Item>> {
		collect_cursor(self, count, budget)
	}
}

#[inline]
pub(crate) fn collect_cursor<C: ColumnCursor>(
	cursor: &mut C,
	count: usize,
	budget: &mut BinReader<'_>,
) -> BinResult<Vec<C::Item>> {
	budget.collect_rows(count, |_, reader| cursor.next_item(reader))
}

/// Splittable column handle used for parallel row-chunk decoding and range
/// slicing. Cannot yield items until explicitly converted into a validated
/// [`ColumnCursor`] via [`Self::into_cursor`].
pub trait ParColumnCursor: Sized {
	type Cursor: ColumnCursor;

	fn split_at(self, mid: usize, budget: &BinReader<'_>) -> BinResult<(Self, Self)>;

	fn into_cursor(self) -> BinResult<Self::Cursor>;
}

pub struct VecDequeCursor<T>(pub VecDeque<T>);

impl<T> ColumnCursor for VecDequeCursor<T> {
	type Item = T;

	#[inline(always)]
	fn next_item(&mut self, _budget: &mut BinReader<'_>) -> BinResult<T> {
		self.0.pop_front().ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})
	}

	#[inline]
	fn take_items(
		&mut self,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Vec<T>> {
		if count > self.0.len() {
			return Err(BinError::UnexpectedEof {
				needed: count,
				remaining: self.0.len(),
			});
		}
		// Reuse a whole column, but do not leave the last small row holding
		// the backing allocation for all previously drained rows.
		if count == self.0.len() && count == self.0.capacity() {
			return Ok(std::mem::take(&mut self.0).into());
		}
		let mut out = budget.alloc_vec_mut(count)?;
		out.extend(self.0.drain(..count));
		Ok(out)
	}
}

impl<T> ParColumnCursor for VecDequeCursor<T> {
	type Cursor = Self;

	#[inline]
	fn split_at(
		mut self,
		mid: usize,
		budget: &BinReader<'_>,
	) -> BinResult<(Self, Self)> {
		// Materialize just the left chunk. The remaining rows stay in place.
		let left = self.take_items(mid, &mut budget.child(&[]))?;
		Ok((Self(left.into()), self))
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

/// Internal columnar, cursor, and direct-scatter extension of
/// [`BinarySequenceAlgorithm`] invoked by `#[derive(BinSerialize)]` generated
/// code.
///
/// Columnar representation is independent of scalar [`BinSerialize::WIRE_WIDTH`]:
/// for example `bool` has a 1-byte scalar width (`WireWidth::Fixed(1)`) but is
/// bit-packed in columns (`min_column_bytes(n) == n.div_ceil(8)`), while
/// `String` has `WireWidth::Variable` yet supports measured direct writes.
#[allow(private_bounds)]
pub trait SequenceColumnExt<T: BinSerialize>: sealed::Sealed {
	type Cursor<'a>: ColumnCursor<Item = T::DeserTarget>;
	type ParCursor<'a>: ParColumnCursor<Cursor = Self::Cursor<'a>>;
	type Direct: DirectEncode<T>;
	type ArraySequenceAlgorithm<const N: usize>: BinarySequenceAlgorithm<[T; N]>
	where
		T: Sized;
	/// Marks raw byte-slice bulk extension (`u8`), where standalone nested
	/// vectors (`Vec<Vec<u8>>`) prefer `extend_from_slice` over `VecDirect`.
	const HAS_BULK_SLICE_EXTEND: bool = false;
	/// `true` when [`Self::deserialize_column_par`] can spawn parallel column
	/// work beyond what [`Self::open_par_cursor`] already performs (currently
	/// `String` columns when `parallel` is enabled, and columnar containers
	/// wrapping them).
	const HAS_PARALLEL_COLUMN_DECODE: bool = false;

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

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if const { Self::Direct::LAYOUT.supported() } {
			crate::direct::serialize_direct::<T, Self::Direct, _>(
				values, count, false, buffer,
			);
			return;
		}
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
		skip_items(reader, count, T::WIRE_WIDTH, skip_value_checked::<T>)
	}

	#[inline]
	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		Self::open_cursor(reader, count)?.take_items(count, reader)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		Self::open_par_cursor(reader, count)?
			.into_cursor()?
			.take_items(count, reader)
	}

	/// Terminal partial deserialization. The caller checked the index and will
	/// discard the reader, so this operation need not consume the rest of the
	/// column.
	#[inline]
	fn deserialize_element_at(
		reader: &mut BinReader<'_>,
		count: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		Self::open_cursor_range(reader, count, index..index + 1)?.next_item(reader)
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
		cursor.take_items(len, reader)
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

pub trait ColumnarSequence: BinSerialize + Sized {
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

#[inline(always)]
pub fn assert_send<T: Send>() {}

#[cfg(feature = "parallel")]
pub(crate) const PARALLEL_MIN_WIRE_BYTES: usize = 128 * 1024;

#[inline]
pub fn parallel_column_eligible(wire_bytes: usize) -> bool {
	#[cfg(feature = "parallel")]
	{
		wire_bytes >= PARALLEL_MIN_WIRE_BYTES && rayon::current_num_threads() > 1
	}
	#[cfg(not(feature = "parallel"))]
	{
		let _ = wire_bytes;
		false
	}
}

#[inline]
pub fn parallel_chunk_size(count: usize, wire_bytes: usize) -> Option<usize> {
	#[cfg(feature = "parallel")]
	if count >= 512 && wire_bytes >= PARALLEL_MIN_WIRE_BYTES {
		let threads = rayon::current_num_threads();
		if threads > 1 {
			// Round to whole bitmap words, with at least four words per chunk.
			let chunk_size = (count / threads).div_ceil(64).max(4) * 64;
			if chunk_size < count {
				return Some(chunk_size);
			}
		}
	}
	#[cfg(not(feature = "parallel"))]
	let _ = (count, wire_bytes);
	None
}

#[inline]
pub fn decode_column_chunks_par<C, ChunkRow, OutRow, S, D, M>(
	reader: &mut BinReader<'_>,
	cursor: C,
	count: usize,
	chunk_size: usize,
	split: S,
	decode_chunk: D,
	mut map_row: M,
) -> BinResult<Vec<OutRow>>
where
	C: Send,
	ChunkRow: Send,
	S: Fn(C, usize, &BinReader<'_>) -> BinResult<(C, C)> + Sync,
	D: Fn(C, usize, &mut BinReader<'_>) -> BinResult<Vec<ChunkRow>> + Sync,
	M: FnMut(ChunkRow) -> OutRow,
{
	#[cfg(feature = "parallel")]
	{
		use rayon::prelude::*;

		let num_chunks = count.div_ceil(chunk_size);
		let mut chunks = reader.alloc_vec(num_chunks)?;
		reader.charge_array::<Vec<ChunkRow>>(num_chunks)?;
		let mut remaining = cursor;
		let mut rows = count;
		while rows > chunk_size {
			let (left, right) = split(remaining, chunk_size, reader)?;
			chunks.push((left, chunk_size));
			remaining = right;
			rows -= chunk_size;
		}
		chunks.push((remaining, rows));

		let parent = &*reader;
		let parts = chunks
			.into_par_iter()
			.map(|(chunk, len)| decode_chunk(chunk, len, &mut parent.child(&[])))
			.collect::<BinResult<Vec<_>>>()?;
		let mut out = reader.alloc_vec(count)?;
		for part in parts {
			out.extend(part.into_iter().map(&mut map_row));
		}
		Ok(out)
	}
	#[cfg(not(feature = "parallel"))]
	{
		let _ = (chunk_size, split);
		let rows = decode_chunk(cursor, count, reader)?;
		let mut out = reader.alloc_vec(count)?;
		out.extend(rows.into_iter().map(&mut map_row));
		Ok(out)
	}
}

/// Iteratively splits a parallel column cursor into row chunks and decodes them
/// in parallel when the `parallel` feature is enabled and the workload exceeds
/// the parallelism threshold; otherwise decodes sequentially in a single allocation.
#[inline]
pub fn decode_column_cursor_par<C, T, S, D>(
	reader: &mut BinReader<'_>,
	cursor: C,
	count: usize,
	wire_bytes: usize,
	split: S,
	decode_chunk: D,
) -> BinResult<Vec<T>>
where
	C: Send,
	T: Send,
	S: Fn(C, usize, &BinReader<'_>) -> BinResult<(C, C)> + Sync,
	D: Fn(C, usize, &mut BinReader<'_>) -> BinResult<Vec<T>> + Sync,
{
	if let Some(chunk_size) = parallel_chunk_size(count, wire_bytes) {
		return decode_column_chunks_par(
			reader,
			cursor,
			count,
			chunk_size,
			split,
			decode_chunk,
			|row| row,
		);
	}
	decode_chunk(cursor, count, reader)
}

pub mod par {
	#[cfg(feature = "parallel")]
	pub use rayon::scope;

	#[cfg(not(feature = "parallel"))]
	pub struct SequentialScope;

	#[cfg(not(feature = "parallel"))]
	impl SequentialScope {
		#[inline]
		pub fn spawn(&self, op: impl FnOnce(&Self)) {
			op(self);
		}
	}

	#[cfg(not(feature = "parallel"))]
	#[inline]
	pub fn scope<R>(op: impl FnOnce(&SequentialScope) -> R) -> R {
		op(&SequentialScope)
	}
}
