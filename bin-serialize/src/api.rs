use crate::reader::BinReader;
use std::error::Error;
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, mpsc};

/// Result alias returned by binary serialization and deserialization operations.
pub type BinResult<T> = Result<T, BinError>;

pub const U8_SIZE: usize = std::mem::size_of::<u8>();
pub const U16_SIZE: usize = std::mem::size_of::<u16>();
pub const U32_SIZE: usize = std::mem::size_of::<u32>();
pub const U64_SIZE: usize = std::mem::size_of::<u64>();
pub const U128_SIZE: usize = std::mem::size_of::<u128>();
pub const I8_SIZE: usize = std::mem::size_of::<i8>();
pub const I16_SIZE: usize = std::mem::size_of::<i16>();
pub const I32_SIZE: usize = std::mem::size_of::<i32>();
pub const I64_SIZE: usize = std::mem::size_of::<i64>();
pub const I128_SIZE: usize = std::mem::size_of::<i128>();
pub const F32_SIZE: usize = std::mem::size_of::<f32>();
pub const F64_SIZE: usize = std::mem::size_of::<f64>();

/// Error returned when decoding or validating serialized binary data fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinError {
	/// Input ended before the required number of bytes could be read.
	UnexpectedEof {
		/// Number of bytes required.
		needed: usize,
		/// Number of bytes actually available.
		remaining: usize,
	},
	/// Byte slice length was not a multiple of the expected element size.
	InvalidByteLength {
		/// Target type name.
		type_name: &'static str,
		/// Observed byte length.
		len: usize,
		/// Expected element size in bytes.
		element_size: usize,
	},
	/// A fixed or exact region did not match its expected byte length.
	InvalidRegionLength {
		/// Expected region length in bytes.
		expected: usize,
		/// Actual region length in bytes.
		actual: usize,
	},
	/// Encountered a `bool` byte other than `0` or `1`.
	InvalidBool(u8),
	/// Encountered a `u32` that is not a valid Unicode scalar value.
	InvalidChar(u32),
	/// Encountered an unknown `u32` enum discriminant tag.
	InvalidEnumTag {
		/// Target enum type name.
		type_name: &'static str,
		/// Unrecognized tag value.
		tag: u32,
	},
	/// Encountered a value that violated type invariants (for example a `0` for
	/// a `NonZero*` integer or `subsec_nanos >= 1_000_000_000` for `Duration`).
	InvalidValue {
		/// Target type name.
		type_name: &'static str,
		/// Static explanation of why the value is invalid.
		detail: &'static str,
	},
	/// Encountered invalid UTF-8 bytes or a string length splitting a UTF-8 codepoint.
	InvalidUtf8,
	/// Encountered an overlong (non-canonical) QUIC varint length prefix.
	NonCanonicalLength(u64),
	/// A decoded length or offset arithmetic overflowed `usize`.
	LengthOverflow(u64),
	/// Extra unconsumed bytes remained after [`from_bytes`] or [`from_bytes_par`].
	TrailingBytes(usize),
	/// Requested element index or range start was out of bounds.
	IndexOutOfBounds {
		/// Requested index.
		index: usize,
		/// Available length.
		len: usize,
	},
	/// A background [`BinDeserializePromise`] was canceled or already consumed.
	PromiseCanceled,
}

impl fmt::Display for BinError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::UnexpectedEof { needed, remaining } => {
				write!(
					f,
					"unexpected end of binary data: needed {needed} bytes, had {remaining}"
				)
			}
			Self::InvalidByteLength {
				type_name,
				len,
				element_size,
			} => write!(
				f,
				"invalid byte length for {type_name}: {len} is not divisible by {element_size}"
			),
			Self::InvalidRegionLength { expected, actual } => write!(
				f,
				"invalid serialized region length: expected {expected} bytes, got {actual}"
			),
			Self::InvalidBool(value) => write!(f, "invalid bool byte {value}"),
			Self::InvalidChar(value) => {
				write!(f, "invalid char scalar value {value}")
			}
			Self::InvalidEnumTag { type_name, tag } => {
				write!(f, "invalid enum tag {tag} for {type_name}")
			}
			Self::InvalidValue { type_name, detail } => {
				write!(f, "invalid value for {type_name}: {detail}")
			}
			Self::InvalidUtf8 => write!(f, "invalid utf-8"),
			Self::NonCanonicalLength(value) => {
				write!(f, "non-canonical binary length {value}")
			}
			Self::LengthOverflow(len) => {
				write!(f, "binary length {len} overflows usize")
			}
			Self::TrailingBytes(count) => {
				write!(f, "{count} trailing bytes after deserialize")
			}
			Self::IndexOutOfBounds { index, len } => {
				write!(f, "binary index {index} is out of bounds for length {len}")
			}
			Self::PromiseCanceled => {
				write!(f, "deserialize promise was canceled")
			}
		}
	}
}

impl Error for BinError {}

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
			(Self::ValidateFirst, _) | (_, Self::ValidateFirst) => Self::ValidateFirst,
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
	const VALIDATED_REGION_MODE: ValidatedRegionMode = ValidatedRegionMode::Unsupported;

	/// Appends the serialized representation of `self` to `buffer`.
	fn serialize(&self, buffer: &mut Vec<u8>);

	/// Clears `buffer` and serializes `self` into it, reusing the existing
	/// allocation.
	#[inline]
	fn serialize_into(&self, buffer: &mut Vec<u8>) {
		buffer.clear();
		self.serialize(buffer);
	}

	/// Convenience wrapper around [`crate::to_bytes`].
	#[inline]
	fn to_bytes(&self) -> Vec<u8> {
		crate::to_bytes(self)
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
			crate::format::ensure_len_at(bytes, offset, width)?;
			return Ok(width);
		}
		crate::format::ensure_len_at(bytes, offset, 0)?;
		let mut reader = BinReader::new(&bytes[offset..]);
		let _ = Self::deserialize(&mut reader)?;
		Ok(reader.position())
	}

	/// Reads one value from `reader`, advancing its cursor.
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget>;

	/// Encodes `self` directly into an exact-sized `destination` slice.
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		crate::algorithms::encode_region_via_serialize(self, destination)
	}

	/// Decodes one value from an exact-sized `bytes` slice.
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		crate::algorithms::decode_region_via_deserialize::<Self>(bytes)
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

	/// Convenience wrapper around [`crate::from_bytes`].
	#[inline]
	fn from_bytes(bytes: &[u8]) -> BinResult<Self::DeserTarget>
	where
		Self: Sized,
	{
		crate::from_bytes::<Self>(bytes)
	}

	/// Convenience wrapper around [`crate::from_bytes_prefix`].
	#[inline]
	fn from_bytes_prefix(bytes: &[u8]) -> BinResult<(Self::DeserTarget, usize)>
	where
		Self: Sized,
	{
		crate::from_bytes_prefix::<Self>(bytes)
	}

	/// Convenience wrapper around [`crate::from_bytes_par`].
	#[inline]
	fn from_bytes_par(bytes: &[u8]) -> BinResult<Self::DeserTarget>
	where
		Self: Sized,
	{
		crate::from_bytes_par::<Self>(bytes)
	}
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
		crate::format::serialized_len_of_sequence::<T>(bytes, offset)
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
		crate::format::deserialize_sequence_element::<T>(bytes, offset, index)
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
	const VALIDATED_REGION_MODE: ValidatedRegionMode = ValidatedRegionMode::Unsupported;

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

/// Error returned by [`BinReflect::get_field`] and [`BinReflect::set_field`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinReflectError {
	/// Requested field or variant index does not exist.
	InvalidField { index: usize },
	/// Attempted to access an enum variant index that is not currently active.
	InactiveVariant { index: usize },
	/// Deserializing replacement field bytes failed.
	Deserialize(BinError),
}

impl From<BinError> for BinReflectError {
	fn from(error: BinError) -> Self {
		Self::Deserialize(error)
	}
}

impl fmt::Display for BinReflectError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidField { index } => {
				write!(f, "invalid reflected field index {index}")
			}
			Self::InactiveVariant { index } => {
				write!(f, "reflected enum variant {index} is not active")
			}
			Self::Deserialize(_) => {
				write!(f, "failed to deserialize reflected field")
			}
		}
	}
}

impl Error for BinReflectError {
	fn source(&self) -> Option<&(dyn Error + 'static)> {
		match self {
			Self::InvalidField { .. } | Self::InactiveVariant { .. } => None,
			Self::Deserialize(error) => Some(error),
		}
	}
}

/// Serializable error message with an ordered list of context strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinErrorReport {
	pub message: String,
	pub contexts: Vec<String>,
}

impl BinErrorReport {
	pub fn new(message: impl Into<String>) -> Self {
		Self {
			message: message.into(),
			contexts: Vec::new(),
		}
	}

	pub fn from_error(error: &(impl Error + ?Sized)) -> Self {
		let mut report = Self::new(error.to_string());
		let mut source = error.source();
		while let Some(error) = source {
			report.contexts.push(error.to_string());
			source = error.source();
		}
		report
	}

	pub fn context(mut self, context: impl Into<String>) -> Self {
		self.contexts.push(context.into());
		self
	}
}

impl fmt::Display for BinErrorReport {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.message)?;
		for context in &self.contexts {
			write!(f, ": {context}")?;
		}
		Ok(())
	}
}

impl<E> From<E> for BinErrorReport
where
	E: Error,
{
	fn from(error: E) -> Self {
		Self::from_error(&error)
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
pub struct BinDeserializePromise<T> {
	receiver: Option<mpsc::Receiver<BinResult<T>>>,
}

impl<T> std::fmt::Debug for BinDeserializePromise<T> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("BinDeserializePromise")
			.finish_non_exhaustive()
	}
}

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
