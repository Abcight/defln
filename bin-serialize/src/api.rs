use crate::reader::BinReader;
use std::error::Error;
use std::fmt;
use std::ops::Range;
use std::sync::{Arc, mpsc};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinError {
	UnexpectedEof {
		needed: usize,
		remaining: usize,
	},
	InvalidByteLength {
		type_name: &'static str,
		len: usize,
		element_size: usize,
	},
	InvalidRegionLength {
		expected: usize,
		actual: usize,
	},
	InvalidBool(u8),
	InvalidChar(u32),
	InvalidEnumTag {
		type_name: &'static str,
		tag: u32,
	},
	InvalidUtf8,
	NonCanonicalLength(u64),
	LengthOverflow(u64),
	TrailingBytes(usize),
	IndexOutOfBounds {
		index: usize,
		len: usize,
	},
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

pub trait BinSerialize {
	type DeserTarget;
	type ArrayAlgorithm<const N: usize>: BinaryArrayAlgorithm<Self, N>
	where
		Self: Sized;
	type SequenceAlgorithm: BinarySequenceAlgorithm<Self>
	where
		Self: Sized;

	/// `Some(width)` when every serialized value occupies exactly that many
	/// bytes; `None` for variable-width layouts.
	const FIXED_WIDTH: Option<usize>;

	fn serialize(&self, buffer: &mut Vec<u8>);

	fn serialize_into(&self, buffer: &mut Vec<u8>) {
		buffer.clear();
		self.serialize(buffer);
	}

	fn serialized_len(&self) -> usize {
		let mut buffer = Vec::new();
		self.serialize(&mut buffer);
		buffer.len()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		crate::format::ensure_len_at(bytes, offset, 0)?;
		let mut reader = BinReader::new(&bytes[offset..]);
		let _ = Self::deserialize(&mut reader)?;
		Ok(reader.position())
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget>;

	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		crate::algorithms::encode_region_via_serialize(self, destination)
	}

	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		crate::algorithms::decode_region_via_deserialize::<Self>(bytes)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Self::deserialize(reader)
	}

	fn from_bytes(bytes: &[u8]) -> BinResult<Self::DeserTarget>
	where
		Self: Sized,
	{
		crate::from_bytes::<Self>(bytes)
	}

	fn from_bytes_par(bytes: &[u8]) -> BinResult<Self::DeserTarget>
	where
		Self: Sized,
	{
		crate::from_bytes_par::<Self>(bytes)
	}
}

/// Selects how a `Vec<T>` is encoded and decoded.
///
/// The selection belongs to `T`, so a generic `Vec<T>` implementation can use
/// a fixed-width path without overlapping Rust trait implementations.
pub trait BinarySequenceAlgorithm<T: BinSerialize> {
	fn serialize(values: &[T], buffer: &mut Vec<u8>);

	fn serialized_len(values: &[T]) -> usize;

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		crate::format::serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Vec<T::DeserTarget>>;

	fn deserialize_element(
		bytes: &[u8],
		offset: usize,
		index: usize,
	) -> BinResult<T::DeserTarget> {
		crate::format::deserialize_sequence_element::<T>(bytes, offset, index)
	}
}

/// The general sequence algorithm for variable-width values.
pub trait BinaryArrayAlgorithm<T: BinSerialize, const N: usize> {
	const FIXED_WIDTH: Option<usize>;

	fn serialize(values: &[T; N], buffer: &mut Vec<u8>);
	fn serialized_len(values: &[T; N]) -> usize;
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize>;
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[T::DeserTarget; N]>;
	fn encode_region(values: &[T; N], destination: &mut [u8]) -> BinResult<()>;
	fn decode_region(bytes: &[u8]) -> BinResult<[T::DeserTarget; N]>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinReflectError {
	InvalidField { index: usize },
	InactiveVariant { index: usize },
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
			Self::Deserialize(error) => write!(f, "{error}"),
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

pub trait BinReflect {
	fn field_count() -> usize
	where
		Self: Sized;

	fn field_name(index: usize) -> Option<&'static str>
	where
		Self: Sized;

	fn field_type_name(index: usize) -> Option<&'static str>
	where
		Self: Sized;

	/// Index of the active enum variant, or `None` for non-enum values.
	fn active_variant(&self) -> Option<usize> {
		None
	}

	fn get_field(
		&self,
		index: usize,
		buffer: &mut Vec<u8>,
	) -> Result<(), BinReflectError>;
	fn set_field(&mut self, index: usize, data: &[u8])
	-> Result<(), BinReflectError>;
}

pub trait BinFormat: BinSerialize + BinReflect {}

impl<T> BinFormat for T where T: BinSerialize + BinReflect {}

pub trait BinVersioned {
	type Latest;

	fn latest(self) -> Self::Latest;
}

pub fn to_bytes<T: BinSerialize + ?Sized>(value: &T) -> Vec<u8> {
	let mut bytes = Vec::new();
	value.serialize_into(&mut bytes);
	bytes
}

pub fn from_bytes<T: BinSerialize>(bytes: &[u8]) -> BinResult<T::DeserTarget> {
	let mut reader = BinReader::new(bytes);
	let value = T::deserialize(&mut reader)?;
	if !reader.is_empty() {
		return Err(BinError::TrailingBytes(reader.remaining()));
	}
	Ok(value)
}

pub fn from_bytes_par<T: BinSerialize>(bytes: &[u8]) -> BinResult<T::DeserTarget> {
	let mut reader = BinReader::new(bytes);
	let value = T::deserialize_par(&mut reader)?;
	if !reader.is_empty() {
		return Err(BinError::TrailingBytes(reader.remaining()));
	}
	Ok(value)
}

/// Deserialize element `index` from a complete serialized `Vec<T>` without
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
