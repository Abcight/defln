use crate::{BinError, BinResult, BinSerialize};

#[cold]
#[inline(never)]
fn unexpected_eof(needed: usize, remaining: usize) -> BinError {
	BinError::UnexpectedEof { needed, remaining }
}

/// Cursor-based reader over an in-memory byte slice used during deserialization.
pub struct BinReader<'a> {
	bytes: &'a [u8],
	cursor: usize,
}

impl<'a> BinReader<'a> {
	/// Creates a new reader positioned at byte offset `0`.
	#[inline]
	pub fn new(bytes: &'a [u8]) -> Self {
		Self { bytes, cursor: 0 }
	}

	/// Returns the number of unread bytes remaining in the underlying slice.
	#[inline]
	pub fn remaining(&self) -> usize {
		self.bytes.len().saturating_sub(self.cursor)
	}

	/// Returns the complete underlying byte slice from offset `0`.
	#[inline]
	pub fn bytes(&self) -> &'a [u8] {
		self.bytes
	}

	/// Returns the current byte offset from the start of [`Self::bytes`].
	#[inline]
	pub fn position(&self) -> usize {
		self.cursor
	}

	/// Returns `true` when all bytes have been consumed.
	#[inline]
	pub fn is_empty(&self) -> bool {
		self.cursor == self.bytes.len()
	}

	#[inline]
	pub(crate) fn read_u8(&mut self) -> BinResult<u8> {
		let cursor = self.cursor;
		if cursor < self.bytes.len() {
			self.cursor = cursor + 1;
			Ok(self.bytes[cursor])
		} else {
			Err(unexpected_eof(1, 0))
		}
	}

	#[inline]
	pub(crate) fn read_array<const N: usize>(&mut self) -> BinResult<[u8; N]> {
		let remaining = self.bytes.len() - self.cursor;
		if remaining < N {
			return Err(unexpected_eof(N, remaining));
		}
		let start = self.cursor;
		self.cursor = start + N;
		let mut array = [0u8; N];
		array.copy_from_slice(&self.bytes[start..start + N]);
		Ok(array)
	}

	/// Reads and advances by exactly `len` bytes, returning
	/// [`BinError::UnexpectedEof`] without advancing if fewer bytes remain.
	#[inline]
	pub fn read_exact(&mut self, len: usize) -> BinResult<&'a [u8]> {
		let remaining = self.bytes.len() - self.cursor;
		if remaining < len {
			return Err(unexpected_eof(len, remaining));
		}
		let start = self.cursor;
		self.cursor = start + len;
		Ok(&self.bytes[start..start + len])
	}

	/// Advances the cursor by `len` bytes without returning the skipped slice.
	#[inline]
	pub fn skip(&mut self, len: usize) -> BinResult<()> {
		self.read_exact(len)?;
		Ok(())
	}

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
