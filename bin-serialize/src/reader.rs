use std::ops::{Deref, DerefMut};

use crate::error::{BinError, BinResult};

/// Default maximum container/indirection nesting depth permitted by [`BinReader`].
pub const DEFAULT_MAX_DEPTH: u16 = 128;

#[cold]
#[inline(never)]
fn unexpected_eof(needed: usize, remaining: usize) -> BinError {
	BinError::UnexpectedEof { needed, remaining }
}

#[cold]
#[inline(never)]
fn max_depth_exceeded() -> BinError {
	BinError::MaxDepthExceeded
}

/// A collection element count validated at the decode boundary against
/// remaining input bytes, zero-width limits, and a bounded initial capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafeCount {
	len: usize,
	initial_capacity: usize,
}

impl SafeCount {
	#[inline(always)]
	pub(crate) const fn new(len: usize, initial_capacity: usize) -> Self {
		Self {
			len,
			initial_capacity,
		}
	}

	/// Validated element count to decode.
	#[inline(always)]
	pub const fn len(self) -> usize {
		self.len
	}

	/// Returns `true` when the decoded collection has zero elements.
	#[inline(always)]
	pub const fn is_empty(self) -> bool {
		self.len == 0
	}

	/// Safe initial pre-allocation capacity bounded against untrusted OOM amplification.
	#[inline(always)]
	pub const fn initial_capacity(self) -> usize {
		self.initial_capacity
	}

	/// Allocates a `Vec<T>` with [`Self::initial_capacity`].
	#[inline]
	pub fn alloc_vec<T>(self) -> Vec<T> {
		Vec::with_capacity(self.initial_capacity)
	}
}

/// RAII nesting-depth guard returned by [`BinReader::enter_nested`].
///
/// Restores the reader's remaining depth automatically on drop (including early `?` returns).
pub struct DepthGuard<'r, 'a> {
	reader: &'r mut BinReader<'a>,
}

impl<'a> Deref for DepthGuard<'_, 'a> {
	type Target = BinReader<'a>;

	#[inline(always)]
	fn deref(&self) -> &Self::Target {
		self.reader
	}
}

impl<'a> DerefMut for DepthGuard<'_, 'a> {
	#[inline(always)]
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.reader
	}
}

impl Drop for DepthGuard<'_, '_> {
	#[inline(always)]
	fn drop(&mut self) {
		self.reader.remaining_depth += 1;
	}
}

/// Cursor-based reader over an in-memory byte slice used during deserialization.
///
/// Stores only the unread suffix slice (`rest`), making out-of-bounds cursor
/// states unrepresentable, along with a remaining recursion-depth budget.
pub struct BinReader<'a> {
	rest: &'a [u8],
	remaining_depth: u16,
}

impl<'a> BinReader<'a> {
	/// Creates a new reader over `bytes` with [`DEFAULT_MAX_DEPTH`].
	#[inline(always)]
	pub fn new(bytes: &'a [u8]) -> Self {
		Self {
			rest: bytes,
			remaining_depth: DEFAULT_MAX_DEPTH,
		}
	}

	/// Creates a new reader over `bytes` with an explicit maximum nesting depth.
	#[inline(always)]
	pub fn with_max_depth(bytes: &'a [u8], max_depth: u16) -> Self {
		Self {
			rest: bytes,
			remaining_depth: max_depth,
		}
	}

	/// Returns the number of unread bytes remaining.
	#[inline(always)]
	pub fn remaining(&self) -> usize {
		self.rest.len()
	}

	/// Returns the unread byte slice starting at the current cursor.
	#[inline(always)]
	pub fn rest(&self) -> &'a [u8] {
		self.rest
	}

	/// Returns `true` when all bytes have been consumed.
	#[inline(always)]
	pub fn is_empty(&self) -> bool {
		self.rest.is_empty()
	}

	/// Returns the remaining recursion depth budget.
	#[inline(always)]
	pub fn remaining_depth(&self) -> u16 {
		self.remaining_depth
	}

	/// Enters a nested decoding scope, decrementing the remaining depth budget
	/// and returning an RAII guard that restores it on drop.
	#[inline(always)]
	pub fn enter_nested(&mut self) -> BinResult<DepthGuard<'_, 'a>> {
		if self.remaining_depth == 0 {
			return Err(max_depth_exceeded());
		}
		self.remaining_depth -= 1;
		Ok(DepthGuard { reader: self })
	}

	#[inline(always)]
	pub(crate) fn read_u8(&mut self) -> BinResult<u8> {
		let Some((&first, tail)) = self.rest.split_first() else {
			return Err(unexpected_eof(1, 0));
		};
		self.rest = tail;
		Ok(first)
	}

	#[inline(always)]
	pub(crate) fn read_array<const N: usize>(&mut self) -> BinResult<[u8; N]> {
		let Some((chunk, tail)) = self.rest.split_first_chunk::<N>() else {
			return Err(unexpected_eof(N, self.rest.len()));
		};
		self.rest = tail;
		Ok(*chunk)
	}

	/// Reads and advances by exactly `len` bytes, returning
	/// [`BinError::UnexpectedEof`] without advancing if fewer bytes remain.
	#[inline(always)]
	pub fn read_exact(&mut self, len: usize) -> BinResult<&'a [u8]> {
		let Some((head, tail)) = self.rest.split_at_checked(len) else {
			return Err(unexpected_eof(len, self.rest.len()));
		};
		self.rest = tail;
		Ok(head)
	}

	/// Advances the reader by `len` bytes without returning the skipped slice.
	#[inline(always)]
	pub fn skip(&mut self, len: usize) -> BinResult<()> {
		self.read_exact(len)?;
		Ok(())
	}
}
