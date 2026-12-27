#[cfg(feature = "parallel")]
use std::ops::Range;
#[cfg(feature = "parallel")]
use std::sync::{Arc, mpsc};

use crate::__private::{SequenceColumnExt, check_region_len};
use crate::direct::{DirectEncode, serialize_direct};
use crate::error::{BinError, BinReflectError, BinResult};
use crate::format::{
	WireWidth, bounded_capacity_for, ensure_min_wire_bytes, read_len,
	reserve_with_hint, serialized_len_prefix, write_len,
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
	/// partitioning, and constant-time scalar skipping. Types implementing
	/// [`FixedWidth`] must set this to `WireWidth::fixed(n)`.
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
	///
	/// Fixed-width and zero-width types return their constant width in O(1).
	/// For variable-width types, the default implementation allocates a
	/// temporary `Vec<u8>` and runs [`Self::serialize`]; manual variable-width
	/// implementations should override this method to avoid allocating.
	#[inline]
	fn serialized_len(&self) -> usize {
		if let Some(width) = const { Self::WIRE_WIDTH.as_fixed() } {
			return width;
		}
		let mut buffer = Vec::new();
		self.serialize(&mut buffer);
		buffer.len()
	}

	/// Advances `reader` past one serialized value without materializing it.
	///
	/// Fixed-width and zero-width types inherit an O(1) default implementation
	/// evaluated at compile time. Manual variable-width implementations must
	/// override `skip`; leaving it unimplemented is a compile time error.
	#[inline]
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		let width = const {
			match Self::WIRE_WIDTH.as_fixed() {
				Some(width) => width,
				None => {
					panic!("variable-width BinSerialize types must implement `skip`")
				}
			}
		};
		reader.skip(width)
	}

	/// Reads one value from `reader`, advancing its cursor.
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget>;

	/// Deserializes `self` using parallel decoding for structs annotated with
	/// `#[bin_serialize(par)]`. Defaults to [`Self::deserialize`].
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Self::deserialize(reader)
	}

	decode_methods!(
		wire_len,
		wire_len_with,
		usize,
		"Measure the serialized byte length of one value at the start of `bytes`"
	);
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

#[inline(always)]
pub(crate) const fn fixed_width<T: FixedWidth + ?Sized>() -> usize {
	match T::WIRE_WIDTH.as_fixed() {
		Some(width) => width,
		None => panic!(
			"FixedWidth types must set BinSerialize::WIRE_WIDTH \
			 to WireWidth::fixed(...)"
		),
	}
}

/// Trait for types whose serialized wire representation has a compile-time
/// constant byte width (including zero-width types like `()`).
///
/// Implementations declare their exact byte width once via
/// [`BinSerialize::WIRE_WIDTH`]. Using a [`FixedWidth`] implementation whose
/// `WIRE_WIDTH` is [`WireWidth::Variable`] fails at compile time.
///
/// `#[bin_serialize(fixed)]` enforces `FixedWidth` on every active field at
/// type-check time and implements `FixedWidth` for the struct.
pub trait FixedWidth: BinSerialize {
	/// Encodes `self` directly into an exact-sized `destination` slice matching
	/// [`BinSerialize::WIRE_WIDTH`].
	///
	/// The bytes must match ordinary serialization. If an implementation returns
	/// an error for an exact-sized slot, bulk encoders retry with
	/// [`BinSerialize::serialize`]. That method must write exactly the declared
	/// fixed byte width.
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		encode_fixed_region(destination, const { fixed_width::<Self>() }, |buf| {
			self.serialize(buf)
		})
	}

	/// Decodes one value from an exact-sized `bytes` slice matching
	/// [`BinSerialize::WIRE_WIDTH`] using [`DecodeOptions::DEFAULT`].
	///
	/// Manual implementations should implement [`BinSerialize::deserialize`]
	/// rather than overriding this method with divergent behavior:
	/// [`Self::decode_region_with`] and sequence decoders invoke `deserialize`
	/// with the enclosing reader's [`DecodeOptions`].
	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		Self::decode_region_with(bytes, DecodeOptions::DEFAULT)
	}

	/// Decodes one value from an exact-sized `bytes` slice matching
	/// [`BinSerialize::WIRE_WIDTH`] using the supplied [`DecodeOptions`].
	#[inline]
	fn decode_region_with(
		bytes: &[u8],
		options: DecodeOptions,
	) -> BinResult<Self::DeserTarget> {
		check_region_len(bytes.len(), const { fixed_width::<Self>() })?;
		let reader = BinReader::with_options(bytes, options);
		reader.decode_region(bytes, reader.remaining_depth(), Self::deserialize)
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

	/// Reads a collection length prefix and checks the minimum payload size
	/// for the sequence layout of element type `T`.
	#[inline]
	pub fn read_collection_len<T: BinSerialize>(&mut self) -> BinResult<SafeCount> {
		let len = read_seq_count(self, T::WIRE_WIDTH)?;
		let needed = T::SequenceAlgorithm::min_column_bytes(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		crate::format::ensure_len_at(self.rest(), 0, needed)?;
		Ok(SafeCount::new(
			len,
			bounded_capacity_for::<T::DeserTarget>(
				len,
				T::WIRE_WIDTH,
				self.remaining(),
			),
		))
	}

	pub(crate) fn read_count<T>(&mut self, width: WireWidth) -> BinResult<SafeCount> {
		let len = read_seq_count(self, width)?;
		ensure_min_wire_bytes(self.rest(), len, width)?;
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

#[inline(always)]
pub(crate) fn decode_fixed_or_var<T>(
	width: WireWidth,
	reader: &mut BinReader<'_>,
	decode: impl FnOnce(&mut BinReader<'_>) -> BinResult<T>,
) -> BinResult<T> {
	if let Some(width) = width.as_fixed() {
		let region = reader.read_exact(width)?;
		reader.decode_region(region, reader.remaining_depth(), decode)
	} else {
		decode(reader)
	}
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
	let count = read_seq_count(&mut reader, width)?;
	skip_items(&mut reader, count, width, skip)
}

/// Charge zero-width work from the same layout used to decode elements.
///
/// ```compile_fail,E0308
/// use bin_serialize::{BinReader, __private::read_seq_count};
/// read_seq_count(&mut BinReader::new(&[2]), false).unwrap();
/// ```
#[inline]
pub fn read_seq_count(
	reader: &mut BinReader<'_>,
	width: WireWidth,
) -> BinResult<usize> {
	let count = read_len(reader)?;
	if width.is_zero() {
		reader.charge_zero_width_mut(count)?;
	}
	Ok(count)
}

#[inline]
pub(crate) fn serialize_sequence_with_hint<T, A>(values: &[T], buffer: &mut Vec<u8>)
where
	T: BinSerialize,
	A: SequenceColumnExt<T> + ?Sized,
{
	let count = values.len();
	reserve_with_hint(
		buffer,
		serialized_len_prefix(count),
		A::min_column_bytes(count).unwrap_or(usize::MAX),
		|| A::column_size_hint(values.iter(), count),
	);
	write_len(buffer, count);
	A::serialize_column(values.iter(), count, buffer);
}

#[inline]
pub(crate) fn serialize_sequence_default<T, A>(values: &[T], buffer: &mut Vec<u8>)
where
	T: BinSerialize,
	A: SequenceColumnExt<T> + ?Sized,
{
	if const { A::Direct::LAYOUT.supported() } {
		serialize_direct::<T, A::Direct, _>(
			values.iter(),
			values.len(),
			true,
			buffer,
		);
		return;
	}
	serialize_sequence_with_hint::<T, A>(values, buffer);
}

/// Selects the sequence layout for `Vec<T>`, `[T]`, `VecDeque<T>`, and `LinkedList<T>`.
///
/// Explicit callers must use the same algorithm for writing, reading,
/// skipping, and partial deserialization. Ordinary vector operations select
/// [`BinSerialize::SequenceAlgorithm`] automatically.
///
/// This trait is sealed. Manual [`BinSerialize`] implementations should pick
/// [`FixedSequenceAlgorithm`](crate::FixedSequenceAlgorithm) for [`FixedWidth`]
/// types or [`ScanningSequenceAlgorithm`](crate::ScanningSequenceAlgorithm) for
/// variable-width types, or use `#[derive(BinSerialize)]`.
pub trait BinarySequenceAlgorithm<T: BinSerialize>: SequenceColumnExt<T> {
	/// Appends a length-prefixed sequence of `values` to `buffer`.
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		serialize_sequence_default::<T, Self>(values, buffer);
	}

	/// Returns the exact serialized byte length of `values` including its length
	/// prefix.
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
		let count = read_seq_count(&mut reader, T::WIRE_WIDTH)?;
		Self::skip_column(&mut reader, count)
	}

	/// Deserializes a length-prefixed sequence from `reader`.
	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count(&mut reader, T::WIRE_WIDTH)?;
		Self::deserialize_column(&mut reader, count)
	}

	/// Deserializes a length-prefixed sequence from `reader`, using parallel
	/// decoding where supported.
	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count(&mut reader, T::WIRE_WIDTH)?;
		Self::deserialize_column_par(&mut reader, count)
	}

	/// Partially deserializes element `index` from a serialized sequence using
	/// [`DecodeOptions::DEFAULT`].
	#[inline]
	fn deserialize_element(bytes: &[u8], index: usize) -> BinResult<T::DeserTarget> {
		Self::deserialize_element_with(bytes, index, DecodeOptions::DEFAULT)
	}

	/// Partially deserializes element `index` from a serialized sequence using
	/// the supplied [`DecodeOptions`].
	#[inline]
	fn deserialize_element_with(
		bytes: &[u8],
		index: usize,
		options: DecodeOptions,
	) -> BinResult<T::DeserTarget> {
		let mut reader = BinReader::with_options(bytes, options);
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count(&mut reader, T::WIRE_WIDTH)?;
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		Self::deserialize_element_at(&mut reader, count, index)
	}
}

#[inline(always)]
pub(crate) fn skip_items(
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
	if const { matches!(T::WIRE_WIDTH, WireWidth::Fixed(_)) } {
		let mut items = reader.alloc_vec_mut::<T::DeserTarget>(count)?;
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
			reader.charge_computed_memory_mut(|| add.checked_mul(elem_size))?;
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
	/// Compile-time wire width classification of `[T; N]`.
	const WIRE_WIDTH: WireWidth;

	/// Appends the serialized representation of `values` to `buffer` without a
	/// length prefix.
	fn serialize(values: &[T; N], buffer: &mut Vec<u8>);
	/// Returns the exact serialized byte length of `values`.
	fn serialized_len(values: &[T; N]) -> usize;

	/// Advances `reader` past one serialized `[T; N]` while preserving reader
	/// recursion depth and shared budget.
	#[inline]
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		if let Some(width) = const { Self::WIRE_WIDTH.as_fixed() } {
			return reader.skip(width);
		}
		for _ in 0..N {
			T::skip(reader)?;
		}
		Ok(())
	}
	/// Reads one `[T; N]` from `reader`, advancing its cursor.
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]>;
	/// Reads one `[T; N]` from `reader`, using parallel element decoding where
	/// available. Defaults to [`Self::deserialize`].
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		Self::deserialize(reader)
	}

	/// Encodes `values` directly into an exact-sized `destination` slice
	/// matching [`Self::WIRE_WIDTH`].
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()>
	where
		T: FixedWidth,
	{
		let expected = Self::WIRE_WIDTH
			.as_fixed()
			.ok_or(BinError::LengthOverflow(N as u64))?;
		encode_fixed_region(destination, expected, |buf| Self::serialize(values, buf))
	}

	/// Decodes one `[T; N]` from an exact-sized `bytes` slice using
	/// [`DecodeOptions::DEFAULT`].
	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>
	where
		T: FixedWidth,
	{
		Self::decode_region_with(bytes, DecodeOptions::DEFAULT)
	}

	/// Decodes one `[T; N]` from an exact-sized `bytes` slice using the
	/// supplied [`DecodeOptions`].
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
		reader.decode_region(bytes, reader.remaining_depth(), Self::deserialize)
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
/// The derive uses the last variant's payload as the latest schema.
///
/// ```
/// use bin_serialize::BinVersioned;
/// #[derive(BinVersioned)]
/// enum History { V1(u8), V2(u16), V3(u32) }
/// assert_eq!(History::V1(7).latest(), 7u32);
/// ```
///
/// ```compile_fail,E0308
/// use bin_serialize::BinVersioned;
/// #[derive(BinVersioned)]
/// #[bin_versioned(latest = u8)]
/// enum History { V1(u8), V2(u16) }
/// ```
pub trait BinVersioned {
	/// Target latest schema type.
	type Latest;

	/// Migrates `self` into the latest schema version.
	fn latest(self) -> Self::Latest;
}

/// Serializes `value` into a newly allocated byte vector.
#[inline]
pub fn to_bytes<T: BinSerialize + ?Sized>(value: &T) -> Vec<u8> {
	let mut bytes = match const { T::WIRE_WIDTH.as_fixed() } {
		Some(width) => Vec::with_capacity(width),
		None => Vec::new(),
	};
	value.serialize(&mut bytes);
	bytes
}

/// Measures the serialized byte length of one `T` at the start of `bytes`
/// without materializing it where possible, using [`DecodeOptions::DEFAULT`].
///
/// Checks framing, including varint lengths and the padding of `Option` and
/// `Result` tag bitmaps. These tags determine how many payloads follow.
/// Skipped leaf payloads, including packed `bool` padding, `char`, `NonZero*`,
/// `Duration`, and UTF-8 bytes in `String`, are not validated. Use [`from_bytes`]
/// for full validation.
#[inline]
pub fn wire_len<T: BinSerialize + ?Sized>(bytes: &[u8]) -> BinResult<usize> {
	wire_len_with::<T>(bytes, DecodeOptions::DEFAULT)
}

/// Measures the serialized byte length of one `T` at the start of `bytes`
/// without materializing it where possible, using the supplied [`DecodeOptions`].
#[inline]
pub fn wire_len_with<T: BinSerialize + ?Sized>(
	bytes: &[u8],
	options: DecodeOptions,
) -> BinResult<usize> {
	let mut reader = BinReader::with_options(bytes, options);
	T::skip(&mut reader)?;
	Ok(bytes.len() - reader.remaining())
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

/// Partially deserializes element `index` from a serialized `Vec<T>` with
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

/// Partially deserializes element `index` from a serialized `Vec<T>` with the
/// supplied [`DecodeOptions`].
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
		bytes, index, options,
	)
}

/// Handle to a background deserialization task started by
/// [`spawn_deserialize_range`].
///
/// Dropping a `BinDeserializePromise` does not cancel the spawned Rayon task;
/// it continues running to completion and discards its result.
#[cfg(feature = "parallel")]
pub struct BinDeserializePromise<T> {
	receiver: mpsc::Receiver<BinResult<T>>,
}

#[cfg(feature = "parallel")]
impl<T> std::fmt::Debug for BinDeserializePromise<T> {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("BinDeserializePromise")
			.finish_non_exhaustive()
	}
}

#[cfg(feature = "parallel")]
impl<T> BinDeserializePromise<T> {
	/// Non-blocking check for the deserialized result.
	///
	/// Consumes the promise when the background task has finished, returning
	/// `Ok(result)`. Returns `Err(self)` while the task is still running so the
	/// caller can poll again or call [`Self::wait`].
	pub fn try_take(self) -> Result<BinResult<T>, Self> {
		match self.receiver.try_recv() {
			Ok(value) => Ok(value),
			Err(mpsc::TryRecvError::Empty) => Err(self),
			Err(mpsc::TryRecvError::Disconnected) => {
				Ok(Err(BinError::PromiseCanceled))
			}
		}
	}

	/// Blocks until the background task finishes and returns its result.
	pub fn wait(self) -> BinResult<T> {
		let receiver = self.receiver;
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
) -> BinDeserializePromise<T::DeserTarget>
where
	T: BinSerialize,
	T::DeserTarget: Send + 'static,
{
	spawn_deserialize_range_with::<T>(bytes, range, DecodeOptions::DEFAULT)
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
) -> BinDeserializePromise<T::DeserTarget>
where
	T: BinSerialize,
	T::DeserTarget: Send + 'static,
{
	let (sender, receiver) = mpsc::sync_channel(1);
	if range.start > range.end {
		let _ = sender.send(Err(BinError::IndexOutOfBounds {
			index: range.start,
			len: range.end,
		}));
		return BinDeserializePromise { receiver };
	}
	if range.end > bytes.len() {
		let (needed, remaining) = if range.start > bytes.len() {
			(range.end, bytes.len())
		} else {
			(range.end - range.start, bytes.len() - range.start)
		};
		let _ = sender.send(Err(BinError::UnexpectedEof { needed, remaining }));
		return BinDeserializePromise { receiver };
	}
	rayon::spawn(move || {
		let value = from_bytes_with::<T>(&bytes[range], options);
		let _ = sender.send(value);
	});
	BinDeserializePromise { receiver }
}
