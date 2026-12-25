use std::error::Error;
use std::fmt;

/// Result alias returned by binary deserialization and validation operations.
pub type BinResult<T> = Result<T, BinError>;

/// Error returned when decoding or validating serialized binary data fails.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinError {
	/// Input ended before the required number of bytes could be read.
	UnexpectedEof {
		/// Number of bytes required.
		needed: usize,
		/// Number of bytes actually available.
		remaining: usize,
	},
	/// A fixed-width region did not match its expected byte length.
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
	/// Encountered an unknown enum discriminant tag.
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
	/// Encountered invalid UTF-8 bytes or a string length splitting a UTF-8
	/// codepoint.
	InvalidUtf8,
	/// Encountered an overlong (non-canonical) varint length or tag prefix.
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
	/// Nested container or recursive deserialization exceeded the reader's
	/// maximum nesting depth.
	MaxDepthExceeded,
	/// A request exceeded the remaining decode memory budget.
	MemoryLimitExceeded,
	/// A zero-wire-width collection or array exceeded the remaining work limit.
	ZeroWidthLimitExceeded,
	/// The allocator could not reserve requested storage.
	AllocationFailed,
	/// A background deserialization task panicked or disconnected before completing.
	PromiseCanceled,
}

impl fmt::Display for BinError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::UnexpectedEof { needed, remaining } => {
				write!(
					formatter,
					"unexpected end of binary data: \
					 needed {needed} bytes, had {remaining}"
				)
			}
			Self::InvalidRegionLength { expected, actual } => write!(
				formatter,
				"invalid serialized region length: \
				 expected {expected} bytes, got {actual}"
			),
			Self::InvalidBool(value) => {
				write!(formatter, "invalid bool byte {value}")
			}
			Self::InvalidChar(value) => {
				write!(formatter, "invalid char scalar value {value}")
			}
			Self::InvalidEnumTag { type_name, tag } => {
				write!(formatter, "invalid enum tag {tag} for {type_name}")
			}
			Self::InvalidValue { type_name, detail } => {
				write!(formatter, "invalid value for {type_name}: {detail}")
			}
			Self::InvalidUtf8 => write!(formatter, "invalid utf-8"),
			Self::NonCanonicalLength(value) => {
				write!(formatter, "non-canonical binary length {value}")
			}
			Self::LengthOverflow(len) => {
				write!(formatter, "binary length {len} overflows usize")
			}
			Self::TrailingBytes(count) => {
				write!(formatter, "{count} trailing bytes after deserialize")
			}
			Self::IndexOutOfBounds { index, len } => {
				write!(
					formatter,
					"binary index {index} is out of bounds for length {len}"
				)
			}
			Self::MaxDepthExceeded => {
				write!(formatter, "maximum binary nesting depth exceeded")
			}
			Self::MemoryLimitExceeded => {
				formatter.write_str("decode memory budget exceeded")
			}
			Self::ZeroWidthLimitExceeded => {
				formatter.write_str("zero-width element limit exceeded")
			}
			Self::AllocationFailed => {
				formatter.write_str("could not reserve decode storage")
			}
			Self::PromiseCanceled => {
				write!(formatter, "deserialize promise was canceled")
			}
		}
	}
}

impl Error for BinError {}

/// Error returned by [`crate::BinReflect::get_field`] and
/// [`crate::BinReflect::set_field`].
#[non_exhaustive]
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
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidField { index } => {
				write!(formatter, "invalid reflected field index {index}")
			}
			Self::InactiveVariant { index } => {
				write!(formatter, "reflected enum variant {index} is not active")
			}
			Self::Deserialize(_) => {
				write!(formatter, "failed to deserialize reflected field")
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
