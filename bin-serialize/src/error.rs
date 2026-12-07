use std::error::Error;
use std::fmt;

/// Result alias returned by binary serialization and deserialization operations.
pub type BinResult<T> = Result<T, BinError>;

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
	/// Extra unconsumed bytes remained after [`crate::from_bytes`] or
	/// [`crate::from_bytes_par`].
	TrailingBytes(usize),
	/// Requested element index or range start was out of bounds.
	IndexOutOfBounds {
		/// Requested index.
		index: usize,
		/// Available length.
		len: usize,
	},
	/// A background deserialization promise was canceled or already consumed.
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

/// Error returned by [`crate::BinReflect::get_field`] and
/// [`crate::BinReflect::set_field`].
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
