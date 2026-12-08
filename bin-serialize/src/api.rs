use crate::error::{BinError, BinReflectError, BinResult};
use crate::format::{
	ensure_collection_len, ensure_len_at, read_len_at_with_prefix_len,
};
use crate::reader::BinReader;
#[cfg(feature = "parallel")]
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

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidatedRegionMode {
	Unsupported,
	Infallible,
	ValidateFirst,
}

impl ValidatedRegionMode {
	pub const fn combine(self, other: Self) -> Self {
		match (self, other) {
			(Self::Unsupported, _) | (_, Self::Unsupported) => Self::Unsupported,
			(Self::ValidateFirst, _) | (_, Self::ValidateFirst) => {
				Self::ValidateFirst
			}
			(Self::Infallible, Self::Infallible) => Self::Infallible,
		}
	}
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

	/// `Some(width)` when every serialized value occupies exactly that many
	/// bytes; `None` for variable-width layouts.
	const FIXED_WIDTH: Option<usize>;

	#[doc(hidden)]
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Unsupported;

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
		if let Some(width) = Self::FIXED_WIDTH {
			return width;
		}
		let mut buffer = Vec::new();
		self.serialize(&mut buffer);
		buffer.len()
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

	#[doc(hidden)]
	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		Self::decode_region(bytes).map(|_| ())
	}

	#[doc(hidden)]
	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		Self::validate_region(bytes).is_ok()
	}

	#[doc(hidden)]
	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		Self::decode_region(bytes)
			.expect("decode_validated_region called without prior validate_region")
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

pub fn encode_region_via_serialize<T: BinSerialize + ?Sized>(
	value: &T,
	destination: &mut [u8],
) -> BinResult<()> {
	let mut bytes = Vec::with_capacity(destination.len());
	value.serialize(&mut bytes);
	if bytes.len() != destination.len() {
		return Err(BinError::InvalidRegionLength {
			expected: bytes.len(),
			actual: destination.len(),
		});
	}
	destination.copy_from_slice(&bytes);
	Ok(())
}

pub fn decode_region_via_deserialize<T: BinSerialize + ?Sized>(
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
pub(crate) fn advance_by_value<T: BinSerialize + ?Sized>(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let len = T::serialized_len_at(bytes, offset)?;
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
			let next = advance_by_value::<T>(bytes, offset)?;
			if next == offset {
				break;
			}
			offset = next;
		}
		Ok(offset)
	}
}

pub(crate) fn serialized_len_of_sequence<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let (len, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
	let values_offset = offset
		.checked_add(prefix_len)
		.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	ensure_len_at(bytes, values_offset, 0)?;
	ensure_collection_len::<T::DeserTarget>(
		len,
		bytes.len() - values_offset,
		T::FIXED_WIDTH,
		0,
	)?;
	if len == 0 {
		return Ok(prefix_len);
	}
	let last_offset = sequence_value_offset::<T>(bytes, values_offset, len - 1)?;
	let end = advance_by_value::<T>(bytes, last_offset)?;
	Ok(end - offset)
}

pub(crate) fn deserialize_sequence_element<T: BinSerialize>(
	bytes: &[u8],
	offset: usize,
	index: usize,
) -> BinResult<T::DeserTarget> {
	let (len, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
	if index >= len {
		return Err(BinError::IndexOutOfBounds { index, len });
	}
	let values_offset = offset
		.checked_add(prefix_len)
		.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	ensure_len_at(bytes, values_offset, 0)?;
	ensure_collection_len::<T::DeserTarget>(
		len,
		bytes.len() - values_offset,
		T::FIXED_WIDTH,
		0,
	)?;
	let value_offset = sequence_value_offset::<T>(bytes, values_offset, index)?;
	ensure_len_at(bytes, value_offset, 0)?;
	let mut reader = BinReader::new(&bytes[value_offset..]);
	T::deserialize(&mut reader)
}

/// Selects how a `Vec<T>` or `[T]` is encoded and decoded.
///
/// The selection belongs to `T`, so a generic `Vec<T>` implementation can use
/// specialized paths (such as [`FixedSequenceAlgorithm`](crate::FixedSequenceAlgorithm),
/// [`ByteSequenceAlgorithm`](crate::ByteSequenceAlgorithm), or
/// [`StringCollectionAlgorithm`](crate::StringCollectionAlgorithm)) without
/// overlapping Rust trait implementations.
pub trait BinarySequenceAlgorithm<T: BinSerialize> {
	fn serialize(values: &[T], buffer: &mut Vec<u8>);

	fn serialized_len(values: &[T]) -> usize;

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>>;

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>> {
		Self::deserialize(reader)
	}

	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		deserialize_sequence_element::<T>(bytes, offset, index)
	}
}

/// Selects how a fixed-length array `[T; N]` is encoded and decoded.
///
/// The selection belongs to `T`, allowing specialized layouts such as
/// [`PackedBoolArrayAlgorithm`](crate::PackedBoolArrayAlgorithm) for `[bool; N]`
/// and [`StringCollectionAlgorithm`](crate::StringCollectionAlgorithm) for
/// `[String; N]` without overlapping Rust trait implementations.
pub trait BinaryArrayAlgorithm<T: BinSerialize, const N: usize> {
	const FIXED_WIDTH: Option<usize>;

	#[doc(hidden)]
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Unsupported;

	fn serialize(values: &[T; N], buffer: &mut Vec<u8>);
	fn serialized_len(values: &[T; N]) -> usize;
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize>;
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]>;
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]> {
		Self::deserialize(reader)
	}
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()>;
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>;

	#[doc(hidden)]
	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		Self::decode_region(bytes).map(|_| ())
	}

	#[doc(hidden)]
	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		Self::validate_region(bytes).is_ok()
	}

	#[doc(hidden)]
	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> [T::DeserTarget; N] {
		Self::decode_region(bytes)
			.expect("decode_validated_region called without prior validate_region")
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
	let mut bytes = match T::FIXED_WIDTH {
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

/// Deserializes element `index` from a complete serialized `Vec<T>` without
/// deserializing earlier elements.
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
	pub fn wait(self) -> BinResult<T> {
		let Some(receiver) = self.receiver else {
			return Err(BinError::PromiseCanceled);
		};
		match receiver.recv() {
			Ok(value) => value,
			Err(_) => Err(BinError::PromiseCanceled),
		}
	}
}

/// Spawns deserialization of `&bytes[range]` onto the global Rayon thread pool.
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
