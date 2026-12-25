use std::borrow::Borrow;
use std::collections::VecDeque;
use std::ops::Range;
#[cfg(feature = "parallel")]
use std::sync::{Arc, mpsc};

use crate::direct::DirectEncode;
use crate::error::{BinError, BinReflectError, BinResult};
use crate::format::{
	WireWidth, bounded_capacity_for, ensure_collection_len, ensure_len_at,
	ensure_min_wire_bytes, read_len, serialized_len_prefix, write_len,
};
use crate::reader::{BinReader, DecodeOptions, SafeCount};

// Keep the method forms in sync with the free functions.
macro_rules! decode_methods {
	($default:ident, $with:ident, $output:ty, $action:literal) => {
		#[doc = concat!($action, " with [`DecodeOptions::DEFAULT`].")]
		#[inline]
		fn $default(bytes: &[u8]) -> BinResult<$output>
		where
			Self: Sized,
		{
			$default::<Self>(bytes)
		}

		#[doc = concat!($action, " with the supplied [`DecodeOptions`].")]
		#[inline]
		fn $with(bytes: &[u8], options: DecodeOptions) -> BinResult<$output>
		where
			Self: Sized,
		{
			$with::<Self>(bytes, options)
		}
	};
}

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

	/// Compile-time classification of this type's scalar wire width:
	/// [`WireWidth::Zero`], [`WireWidth::Fixed`], or [`WireWidth::Variable`].
	///
	/// This is the single source of truth for zero-width budgeting, fixed-field
	/// partitioning, constant-time scalar skipping, and [`fixed_width`]. Types
	/// implementing [`FixedWidth`] must set this to `WireWidth::fixed(n)`.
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
	/// `bytes` without fully materializing it where possible, using
	/// [`DecodeOptions::DEFAULT`].
	///
	/// Validates structural framing (varint lengths, tags, and bit-packed tag
	/// padding) while skipping leaf payloads (`bool`, `char`, `NonZero*`,
	/// `Duration`, UTF-8 bytes in `String`) without validating leaf value
	/// invariants.
	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		Self::serialized_len_at_with(bytes, offset, DecodeOptions::DEFAULT)
	}

	/// Returns the serialized byte length of the value starting at `offset` in
	/// `bytes` using the supplied [`DecodeOptions`].
	///
	/// The default implementation delegates to [`Self::skip`]; manual
	/// implementations must treat `skip` as canonical and avoid delegating
	/// `skip` back to `serialized_len_at*`.
	#[inline]
	fn serialized_len_at_with(
		bytes: &[u8],
		offset: usize,
		options: DecodeOptions,
	) -> BinResult<usize> {
		len_at_via_skip_with(bytes, offset, options, Self::skip)
	}

	/// Advances `reader` past one serialized value without materializing it
	/// where possible.
	///
	/// This is the canonical traversal operation used by
	/// [`Self::serialized_len_at`] and [`Self::serialized_len_at_with`].
	/// Implementations must advance `reader` while preserving its recursion
	/// depth and shared budget, and must not delegate back to
	/// `serialized_len_at*`. Enforces decoder recursion depth where skipping
	/// recurses into nested structure; fixed-width regions and leaf payloads
	/// (`bool`, `char`, `NonZero*`, `Duration`, UTF-8 bytes in `String`) are
	/// skipped structurally without validating leaf value invariants, while
	/// structural tags (`Option`, `Result`, enums, varints, bit-packed tag
	/// padding) are validated. Manual variable-width types placed inside
	/// `#[bin_serialize(par)]` structs should implement a non-allocating `skip`
	/// so parallel field-range pre-scans do not materialize transient values.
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

	decode_methods!(
		from_bytes,
		from_bytes_with,
		Self::DeserTarget,
		"Decode a complete value"
	);
	decode_methods!(
		from_bytes_prefix,
		from_bytes_prefix_with,
		(Self::DeserTarget, usize),
		"Decode a prefix and return the byte count"
	);
	decode_methods!(
		from_bytes_par,
		from_bytes_par_with,
		Self::DeserTarget,
		"Decode a complete value in parallel where available"
	);
}

/// Returns the exact serialized byte width of a [`FixedWidth`] type.
///
/// Derived from [`BinSerialize::WIRE_WIDTH`] so there is a single source of
/// truth. Evaluating this in a `const` context fails at compile time if a
/// `FixedWidth` implementation sets `WIRE_WIDTH` to [`WireWidth::Variable`]:
///
/// ```compile_fail
/// use bin_serialize::{
///     BinReader, BinResult, BinSerialize, FixedWidth, ScanningSequenceAlgorithm,
///     StandardArrayAlgorithm, WireWidth, fixed_width,
/// };
///
/// struct Bad;
/// impl BinSerialize for Bad {
///     type DeserTarget = Self;
///     type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
///     type SequenceAlgorithm = ScanningSequenceAlgorithm;
///     const WIRE_WIDTH: WireWidth = WireWidth::Variable;
///     fn serialize(&self, _: &mut Vec<u8>) {}
///     fn deserialize(_: &mut BinReader<'_>) -> BinResult<Self> { Ok(Self) }
/// }
/// impl FixedWidth for Bad {}
///
/// const _: usize = fixed_width::<Bad>();
/// ```
#[inline(always)]
pub const fn fixed_width<T: FixedWidth + ?Sized>() -> usize {
	match T::WIRE_WIDTH.as_fixed() {
		Some(width) => width,
		None => panic!(
			"FixedWidth types must set BinSerialize::WIRE_WIDTH to WireWidth::fixed(...)"
		),
	}
}

/// Trait for types whose serialized wire representation has a compile-time
/// constant byte width (including zero-width types like `()`).
///
/// Implementations declare their exact byte width once via
/// [`BinSerialize::WIRE_WIDTH`] (accessed as `usize` via [`fixed_width`]).
/// `#[bin_serialize(fixed)]` enforces `FixedWidth` on every active field at
/// type-check time and implements `FixedWidth` for the struct.
pub trait FixedWidth: BinSerialize {
	/// Encodes `self` directly into an exact-sized `destination` slice of
	/// length `fixed_width::<Self>()`.
	///
	/// The bytes must match ordinary serialization. If an implementation returns
	/// an error for an exact-sized slot, bulk encoders retry with
	/// [`BinSerialize::serialize`]. That method must write exactly
	/// `fixed_width::<Self>()` bytes.
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		encode_fixed_region(destination, const { fixed_width::<Self>() }, |buf| {
			self.serialize(buf)
		})
	}

	/// Decodes one value from an exact-sized `bytes` slice of length
	/// `fixed_width::<Self>()` using [`DecodeOptions::DEFAULT`].
	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		Self::decode_region_with(bytes, DecodeOptions::DEFAULT)
	}

	/// Decodes one value from an exact-sized `bytes` slice of length
	/// `fixed_width::<Self>()` using the supplied [`DecodeOptions`].
	#[inline]
	fn decode_region_with(
		bytes: &[u8],
		options: DecodeOptions,
	) -> BinResult<Self::DeserTarget> {
		check_region_len(bytes.len(), const { fixed_width::<Self>() })?;
		let reader = BinReader::with_options(bytes, options);
		Self::decode_region_in(bytes, &reader, reader.remaining_depth(), false)
	}

	/// Decode an already delimited slot with the enclosing reader's limits.
	/// Derived fixed structs forward this context to each field by offset.
	#[doc(hidden)]
	#[inline(always)]
	fn decode_region_in(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<Self::DeserTarget> {
		if par {
			budget.decode_region(bytes, remaining_depth, Self::deserialize_par)
		} else {
			budget.decode_region(bytes, remaining_depth, Self::deserialize)
		}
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
		self.read_count::<T::DeserTarget>(T::WIRE_WIDTH)
	}

	pub(crate) fn read_count<T>(&mut self, width: WireWidth) -> BinResult<SafeCount> {
		let len = read_len(self)?;
		ensure_collection_len(self, len, width)?;
		Ok(SafeCount::new(
			len,
			bounded_capacity_for::<T>(len, width, self.remaining()),
		))
	}

	// Scanned values must consume input unless they declare zero wire width.
	#[inline(always)]
	pub(crate) fn read_element<T: BinSerialize>(
		&mut self,
		par: bool,
	) -> BinResult<T::DeserTarget> {
		let before = self.remaining();
		let value = if par {
			T::deserialize_par(self)?
		} else {
			T::deserialize(self)?
		};
		ensure_progress::<T>(before, self.remaining())?;
		Ok(value)
	}
}

#[inline(always)]
fn ensure_progress<T: BinSerialize + ?Sized>(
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
pub(crate) fn len_at_via_skip_with(
	bytes: &[u8],
	offset: usize,
	options: DecodeOptions,
	skip: impl FnOnce(&mut BinReader<'_>) -> BinResult<()>,
) -> BinResult<usize> {
	let slice = bytes.get(offset..).unwrap_or(&[]);
	let mut reader = BinReader::with_options(slice, options);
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

#[inline(always)]
pub(crate) fn decode_fixed_or_var<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	decode: impl FnOnce(&mut BinReader<'_>) -> BinResult<T::DeserTarget>,
) -> BinResult<T::DeserTarget> {
	if let Some(width) = T::WIRE_WIDTH.as_fixed() {
		let region = reader.read_exact(width)?;
		reader.decode_region(region, reader.remaining_depth(), decode)
	} else {
		decode(reader)
	}
}

#[doc(hidden)]
#[inline]
pub fn check_region_len(actual: usize, expected: usize) -> BinResult<()> {
	if actual != expected {
		return Err(BinError::InvalidRegionLength { expected, actual });
	}
	Ok(())
}

#[inline]
fn encode_fixed_region(
	destination: &mut [u8],
	expected: usize,
	serialize: impl FnOnce(&mut Vec<u8>),
) -> BinResult<()> {
	check_region_len(destination.len(), expected)?;
	let mut buffer = Vec::with_capacity(expected);
	serialize(&mut buffer);
	check_region_len(buffer.len(), expected)?;
	destination.copy_from_slice(&buffer);
	Ok(())
}

#[inline]
pub(crate) fn skip_value_checked<T: BinSerialize + ?Sized>(
	reader: &mut BinReader<'_>,
) -> BinResult<()> {
	let before = reader.remaining();
	T::skip(reader)?;
	ensure_progress::<T>(before, reader.remaining())
}

#[inline(always)]
pub(crate) fn skip_collection(
	reader: &mut BinReader<'_>,
	width: WireWidth,
	skip: impl Fn(&mut BinReader<'_>) -> BinResult<()>,
) -> BinResult<()> {
	let mut reader = reader.enter_nested()?;
	let count = read_seq_count(&mut reader, width.is_zero())?;
	skip_items(&mut reader, count, width, skip)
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

	/// Borrow the reader only while producing the item. Parallel chunks use
	/// their own child readers backed by the same counter.
	fn next_item(&mut self, budget: &mut BinReader<'_>) -> BinResult<Self::Item>;

	/// Read rows of a fresh column in order, starting at zero. The row loop
	/// supplies the position so bitmap columns can share its counter.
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

#[inline]
pub(crate) fn split_par_cursor_range<P: ParColumnCursor>(
	mut par: P,
	budget: &BinReader<'_>,
	count: usize,
	range: Range<usize>,
) -> BinResult<P::Cursor> {
	if range.start > 0 {
		par = par.split_at(range.start, budget)?.1;
	}
	if range.end < count {
		par = par.split_at(range.len(), budget)?.0;
	}
	par.into_cursor()
}

/// Splittable column handle used for parallel row-chunk decoding and range
/// slicing. Cannot yield items until explicitly converted into a validated
/// [`ColumnCursor`] via [`Self::into_cursor`].
#[doc(hidden)]
pub trait ParColumnCursor: Sized {
	type Cursor: ColumnCursor;

	fn split_at(self, mid: usize, budget: &BinReader<'_>) -> BinResult<(Self, Self)>;

	fn into_cursor(self) -> BinResult<Self::Cursor>;
}

#[doc(hidden)]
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

/// Sealed extension trait providing columnar and direct-scatter operations
/// invoked by `#[derive(BinSerialize)]` generated code.
#[doc(hidden)]
/// Internal columnar, cursor, and direct-scatter extension of
/// [`BinarySequenceAlgorithm`].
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

	/// Terminal projection. The caller checked the index and will discard the
	/// reader, so this operation need not consume the rest of the column.
	#[inline]
	fn project_element(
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

#[inline]
fn read_seq_count(
	reader: &mut BinReader<'_>,
	is_zero_width: bool,
) -> BinResult<usize> {
	let count = read_len(reader)?;
	if is_zero_width {
		reader.charge_zero_width_mut(count)?;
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

	/// Canonical sequence skip advancing `reader` past one length-prefixed
	/// sequence while preserving reader budget and recursion depth.
	#[inline]
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count(&mut reader, const { T::WIRE_WIDTH.is_zero() })?;
		Self::skip_column(&mut reader, count)
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		Self::serialized_len_at_with(bytes, offset, DecodeOptions::DEFAULT)
	}

	/// Delegates to [`Self::skip`]; overrides of `skip` must not call back here.
	#[inline]
	fn serialized_len_at_with(
		bytes: &[u8],
		offset: usize,
		options: DecodeOptions,
	) -> BinResult<usize> {
		len_at_via_skip_with(bytes, offset, options, Self::skip)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count(&mut reader, const { T::WIRE_WIDTH.is_zero() })?;
		Self::deserialize_column(&mut reader, count)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count(&mut reader, const { T::WIRE_WIDTH.is_zero() })?;
		Self::deserialize_column_par(&mut reader, count)
	}

	#[inline]
	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		Self::deserialize_element_with(bytes, offset, index, DecodeOptions::DEFAULT)
	}

	#[inline]
	fn deserialize_element_with(
		bytes: &[u8],
		offset: usize,
		index: usize,
		options: DecodeOptions,
	) -> BinResult<T::DeserTarget> {
		ensure_len_at(bytes, offset, 0)?;
		let mut reader = BinReader::with_options(&bytes[offset..], options);
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count(&mut reader, const { T::WIRE_WIDTH.is_zero() })?;
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		Self::project_element(&mut reader, count, index)
	}
}

#[doc(hidden)]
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

pub(crate) const PARALLEL_MIN_WIRE_BYTES: usize = 128 * 1024;

#[inline(always)]
pub(crate) fn can_parallelize_bytes(remaining_wire_bytes: usize) -> bool {
	#[cfg(feature = "parallel")]
	{
		remaining_wire_bytes >= PARALLEL_MIN_WIRE_BYTES
			&& rayon::current_num_threads() > 1
	}
	#[cfg(not(feature = "parallel"))]
	{
		let _ = remaining_wire_bytes;
		false
	}
}

#[cfg(feature = "parallel")]
#[inline]
fn parallel_chunk_size(count: usize, wire_bytes: usize) -> Option<usize> {
	if count < 512 || wire_bytes < PARALLEL_MIN_WIRE_BYTES {
		return None;
	}
	let threads = rayon::current_num_threads();
	if threads <= 1 {
		return None;
	}
	// Round to whole bitmap words, with at least four words per chunk.
	let rows = (count / threads).div_ceil(64).max(4) * 64;
	(rows < count).then_some(rows)
}

/// Iteratively splits a parallel column cursor into row chunks and decodes them
/// in parallel when the `parallel` feature is enabled and the workload exceeds
/// the parallelism threshold; otherwise decodes sequentially in a single allocation.
#[doc(hidden)]
#[inline]
pub fn decode_column_cursor_par<C, T, S, D>(
	reader: &BinReader<'_>,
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
	if let Some(chunk_size) = parallel_chunk_size(count, wire_bytes) {
		use rayon::prelude::*;

		let num_chunks = count.div_ceil(chunk_size);
		let mut chunks = reader.alloc_vec(num_chunks)?;
		reader.charge_array::<Vec<T>>(num_chunks)?;
		let mut remaining = cursor;
		let mut rows = count;
		while rows > chunk_size {
			let (left, right) = split(remaining, chunk_size)?;
			chunks.push((left, chunk_size));
			remaining = right;
			rows -= chunk_size;
		}
		chunks.push((remaining, rows));

		let parts = chunks
			.into_par_iter()
			.map(|(chunk, len)| decode_chunk(chunk, len))
			.collect::<BinResult<Vec<_>>>()?;
		let mut out = reader.alloc_vec(count)?;
		for part in parts {
			out.extend(part);
		}
		return Ok(out);
	}
	#[cfg(not(feature = "parallel"))]
	let _ = (reader, wire_bytes, split);
	decode_chunk(cursor, count)
}

#[inline(always)]
fn skip_items(
	reader: &mut BinReader<'_>,
	count: usize,
	width: WireWidth,
	skip: impl Fn(&mut BinReader<'_>) -> BinResult<()>,
) -> BinResult<()> {
	if let Some(width) = width.as_fixed() {
		let total = count
			.checked_mul(width)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		return reader.skip(total);
	}
	for _ in 0..count {
		skip(reader)?;
	}
	Ok(())
}

pub(crate) fn deserialize_column_scanning<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	par: bool,
) -> BinResult<Vec<T::DeserTarget>> {
	ensure_min_wire_bytes(reader.rest(), count, T::WIRE_WIDTH)?;
	if count == 0 {
		return Ok(Vec::new());
	}
	let elem_size = size_of::<T::DeserTarget>();
	if elem_size == 0 {
		let mut items = Vec::new();
		for _ in 0..count {
			items.push(reader.read_element::<T>(par)?);
		}
		return Ok(items);
	}
	let initial_cap = bounded_capacity_for::<T::DeserTarget>(
		count,
		T::WIRE_WIDTH,
		reader.remaining(),
	)
	.max(1);
	let mut items = reader.alloc_vec_mut::<T::DeserTarget>(initial_cap)?;
	let mut reserved = initial_cap;
	for _ in 0..count {
		if items.len() == reserved {
			let next = reserved.saturating_mul(2).min(count);
			let add = next - reserved;
			let extra_bytes = add
				.checked_mul(elem_size)
				.ok_or(BinError::MemoryLimitExceeded)?;
			reader.charge_memory_mut(extra_bytes)?;
			items
				.try_reserve_exact(add)
				.map_err(|_| BinError::AllocationFailed)?;
			reserved = next;
		}
		items.push(reader.read_element::<T>(par)?);
	}
	Ok(items)
}

/// Selects how a fixed-length array `[T; N]` is encoded and decoded.
pub trait BinaryArrayAlgorithm<T: BinSerialize, const N: usize> {
	const WIRE_WIDTH: WireWidth;

	fn serialize(values: &[T; N], buffer: &mut Vec<u8>);
	fn serialized_len(values: &[T; N]) -> usize;

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		Self::serialized_len_at_with(bytes, offset, DecodeOptions::DEFAULT)
	}

	/// Returns the serialized byte length of `[T; N]` at `offset` using the
	/// supplied [`DecodeOptions`].
	///
	/// The default implementation delegates to [`Self::skip`]; manual
	/// implementations must treat `skip` as canonical and avoid delegating
	/// `skip` back to `serialized_len_at*`.
	#[inline]
	fn serialized_len_at_with(
		bytes: &[u8],
		offset: usize,
		options: DecodeOptions,
	) -> BinResult<usize> {
		len_at_via_skip_with(bytes, offset, options, Self::skip)
	}

	/// Advances `reader` past one serialized `[T; N]` while preserving reader
	/// recursion depth and shared budget.
	///
	/// This is the canonical traversal operation used by
	/// [`Self::serialized_len_at`] and [`Self::serialized_len_at_with`].
	#[inline]
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
			return reader.skip(width);
		}
		for _ in 0..N {
			T::skip(reader)?;
		}
		Ok(())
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

	#[doc(hidden)]
	#[inline]
	fn decode_region_in(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		if par {
			budget.decode_region(bytes, remaining_depth, Self::deserialize_par)
		} else {
			budget.decode_region(bytes, remaining_depth, Self::deserialize)
		}
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		Self::decode_region_with(bytes, DecodeOptions::DEFAULT)
	}

	#[inline]
	fn decode_region_with(
		bytes: &[u8],
		options: DecodeOptions,
	) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		let expected = Self::WIRE_WIDTH
			.as_fixed()
			.ok_or(BinError::LengthOverflow(N as u64))?;
		check_region_len(bytes.len(), expected)?;
		let reader = BinReader::with_options(bytes, options);
		Self::decode_region_in(bytes, &reader, reader.remaining_depth(), false)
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

	/// Stringified Rust type name of the struct field at `index`, or the
	/// qualified variant path (`module::Enum::Variant`) for enums.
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

	/// Deserializes `data` using [`DecodeOptions::DEFAULT`] and replaces the
	/// field or enum variant at `index`.
	#[inline]
	fn set_field(
		&mut self,
		index: usize,
		data: &[u8],
	) -> Result<(), BinReflectError> {
		self.set_field_with(index, data, DecodeOptions::DEFAULT)
	}

	/// Deserializes `data` using `options` and replaces the field or enum
	/// variant at `index`.
	fn set_field_with(
		&mut self,
		index: usize,
		data: &[u8],
		options: DecodeOptions,
	) -> Result<(), BinReflectError>;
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

/// Decode a complete value with [`DecodeOptions::DEFAULT`].
#[inline]
pub fn from_bytes<T: BinSerialize>(bytes: &[u8]) -> BinResult<T::DeserTarget> {
	from_bytes_with::<T>(bytes, DecodeOptions::DEFAULT)
}

/// Decode a complete value with the supplied [`DecodeOptions`].
#[inline]
pub fn from_bytes_with<T: BinSerialize>(
	bytes: &[u8],
	options: DecodeOptions,
) -> BinResult<T::DeserTarget> {
	decode_complete(bytes, options, T::deserialize)
}

/// Decode a prefix and return the number of bytes consumed with
/// [`DecodeOptions::DEFAULT`].
#[inline]
pub fn from_bytes_prefix<T: BinSerialize>(
	bytes: &[u8],
) -> BinResult<(T::DeserTarget, usize)> {
	from_bytes_prefix_with::<T>(bytes, DecodeOptions::DEFAULT)
}

/// Decode a prefix and return the number of bytes consumed with the supplied
/// [`DecodeOptions`].
#[inline]
pub fn from_bytes_prefix_with<T: BinSerialize>(
	bytes: &[u8],
	options: DecodeOptions,
) -> BinResult<(T::DeserTarget, usize)> {
	let mut reader = BinReader::with_options(bytes, options);
	let value = T::deserialize(&mut reader)?;
	Ok((value, bytes.len() - reader.remaining()))
}

/// Decodes a complete value with [`DecodeOptions::DEFAULT`],
/// using parallel deserialization where available.
#[inline]
pub fn from_bytes_par<T: BinSerialize>(bytes: &[u8]) -> BinResult<T::DeserTarget> {
	from_bytes_par_with::<T>(bytes, DecodeOptions::DEFAULT)
}

/// Decodes a complete value with the supplied [`DecodeOptions`],
/// using parallel deserialization where available.
#[inline]
pub fn from_bytes_par_with<T: BinSerialize>(
	bytes: &[u8],
	options: DecodeOptions,
) -> BinResult<T::DeserTarget> {
	decode_complete(bytes, options, T::deserialize_par)
}

#[inline]
fn decode_complete<T>(
	bytes: &[u8],
	options: DecodeOptions,
	decode: impl FnOnce(&mut BinReader<'_>) -> BinResult<T>,
) -> BinResult<T> {
	let mut reader = BinReader::with_options(bytes, options);
	let value = decode(&mut reader)?;
	if !reader.is_empty() {
		return Err(BinError::TrailingBytes(reader.remaining()));
	}
	Ok(value)
}

/// Projects element `index` from a serialized `Vec<T>` with
/// [`DecodeOptions::DEFAULT`].
///
/// This is a partial read. For elements stored back-to-back by
/// [`ScanningSequenceAlgorithm`](crate::ScanningSequenceAlgorithm), the reader
/// stops after the requested value. Other layouts may require the entire
/// column. Use [`from_bytes`] to validate the complete vector.
#[inline]
pub fn deserialize_vec_element<T>(
	bytes: &[u8],
	index: usize,
) -> BinResult<T::DeserTarget>
where
	T: BinSerialize,
{
	deserialize_vec_element_with::<T>(bytes, index, DecodeOptions::DEFAULT)
}

/// Projects element `index` from a serialized `Vec<T>` with the supplied
/// [`DecodeOptions`].
#[inline]
pub fn deserialize_vec_element_with<T>(
	bytes: &[u8],
	index: usize,
	options: DecodeOptions,
) -> BinResult<T::DeserTarget>
where
	T: BinSerialize,
{
	<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize_element_with(
		bytes, 0, index, options,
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
	/// Returns `None` both while the background task is still pending and after
	/// the result has already been taken.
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
/// (or the global pool when called outside Rayon) using
/// [`DecodeOptions::DEFAULT`].
///
/// Each spawned range decodes sequentially via [`from_bytes_with`] so decoding
/// many ranges concurrently does not oversubscribe the Rayon pool.
#[cfg(feature = "parallel")]
pub fn spawn_deserialize_range<T>(
	bytes: Arc<[u8]>,
	range: Range<usize>,
) -> BinDeserializePromise<T>
where
	T: BinSerialize<DeserTarget = T> + Send + 'static,
{
	spawn_deserialize_range_with(bytes, range, DecodeOptions::DEFAULT)
}

/// Spawns deserialization of `&bytes[range]` onto the current Rayon thread pool
/// (or the global pool when called outside Rayon) using the supplied
/// [`DecodeOptions`].
///
/// Each spawned range decodes sequentially via [`from_bytes_with`] so decoding
/// many ranges concurrently does not oversubscribe the Rayon pool.
#[cfg(feature = "parallel")]
pub fn spawn_deserialize_range_with<T>(
	bytes: Arc<[u8]>,
	range: Range<usize>,
	options: DecodeOptions,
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
		let value = from_bytes_with::<T>(&bytes[range], options);
		let _ = sender.send(value);
	});
	BinDeserializePromise {
		receiver: Some(receiver),
	}
}
