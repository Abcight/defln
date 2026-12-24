use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use crate::error::{BinError, BinResult};
use crate::format::MAX_ZERO_WIDTH_ELEMENTS;

/// Default maximum decoder recursion depth permitted by [`BinReader`].
pub const DEFAULT_MAX_DEPTH: u32 = 128;

/// Default cumulative decode storage allowance (256 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;

/// Resource limits for one decode, shared by nested and parallel readers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeOptions {
	/// Enforce explicit resource limits.
	Configured {
		/// Maximum decoder recursion depth. Defaults to [`DEFAULT_MAX_DEPTH`].
		max_recursion_depth: u32,
		/// Cumulative storage charged by the decoder, in bytes. Defaults to
		/// [`DEFAULT_MAX_MEMORY_BYTES`].
		///
		/// Includes collection elements, container bookkeeping, owned payloads
		/// and temporary column buffers. Charges are not refunded. Excludes
		/// input, stack, allocator fragmentation and allocations outside the
		/// reader (such as skipped-field `Default` implementations).
		max_memory_bytes: usize,
		/// Cumulative element work limit for zero-wire-width collections and
		/// arrays. Defaults to [`MAX_ZERO_WIDTH_ELEMENTS`].
		max_zero_width_elements: usize,
	},
	/// Lift all resource limits (recursion depth, memory budget and zero-width
	/// work limit).
	///
	/// Only use when inputs are known to fit available heap and stack space.
	/// Wire validation and checked arithmetic still apply.
	Trusted,
}

impl Default for DecodeOptions {
	#[inline]
	fn default() -> Self {
		Self::DEFAULT
	}
}

impl DecodeOptions {
	/// Default limits for untrusted input.
	pub const DEFAULT: Self = Self::Configured {
		max_recursion_depth: DEFAULT_MAX_DEPTH,
		max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
		max_zero_width_elements: MAX_ZERO_WIDTH_ELEMENTS,
	};

	#[inline]
	const fn into_parts(self) -> (u32, usize, usize) {
		match self {
			Self::Configured {
				max_recursion_depth,
				max_memory_bytes,
				max_zero_width_elements,
			} => (
				max_recursion_depth,
				max_memory_bytes,
				max_zero_width_elements,
			),
			Self::Trusted => (u32::MAX, usize::MAX, usize::MAX),
		}
	}

	/// Returns options with `max_recursion_depth` replaced.
	///
	/// Calling this on [`Self::Trusted`] keeps the other limits unlimited.
	#[inline]
	pub const fn with_max_recursion_depth(self, max_recursion_depth: u32) -> Self {
		let (_, max_memory_bytes, max_zero_width_elements) = self.into_parts();
		Self::Configured {
			max_recursion_depth,
			max_memory_bytes,
			max_zero_width_elements,
		}
	}

	/// Returns options with `max_memory_bytes` replaced.
	///
	/// Calling this on [`Self::Trusted`] keeps the other limits unlimited.
	#[inline]
	pub const fn with_max_memory_bytes(self, max_memory_bytes: usize) -> Self {
		let (max_recursion_depth, _, max_zero_width_elements) = self.into_parts();
		Self::Configured {
			max_recursion_depth,
			max_memory_bytes,
			max_zero_width_elements,
		}
	}

	/// Returns options with `max_zero_width_elements` replaced.
	///
	/// Calling this on [`Self::Trusted`] keeps the other limits unlimited.
	#[inline]
	pub const fn with_max_zero_width_elements(
		self,
		max_zero_width_elements: usize,
	) -> Self {
		let (max_recursion_depth, max_memory_bytes, _) = self.into_parts();
		Self::Configured {
			max_recursion_depth,
			max_memory_bytes,
			max_zero_width_elements,
		}
	}
}

struct Counters {
	memory: AtomicUsize,
	zero_width: AtomicU32,
}

// Children borrow the root counters for the duration of a scoped decode.
// Relaxed ordering suffices because the counters only track quotas.
enum Budget<'a> {
	Local(Counters),
	Shared(&'a Counters),
	Unlimited,
}

impl Budget<'_> {
	#[inline(always)]
	fn counters(&self) -> Option<&Counters> {
		match self {
			Self::Local(c) => Some(c),
			Self::Shared(c) => Some(c),
			Self::Unlimited => None,
		}
	}
}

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

#[cold]
#[inline(never)]
fn zero_width_limit_exceeded() -> BinError {
	BinError::ZeroWidthLimitExceeded
}

/// A validated collection count and a conservative initial capacity hint.
/// The count alone does not reserve any decode budget.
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

	/// Suggested initial capacity. Use [`BinReader::alloc_vec`] or
	/// [`BinReader::charge_memory`] before allocating storage.
	#[inline(always)]
	pub const fn initial_capacity(self) -> usize {
		self.initial_capacity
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
/// states unrepresentable, along with recursion-depth and cumulative resource
/// budgets.
pub struct BinReader<'a> {
	rest: &'a [u8],
	remaining_depth: u32,
	budget: Budget<'a>,
}

#[inline]
fn array_bytes<T>(count: usize) -> BinResult<usize> {
	size_of::<T>()
		.checked_mul(count)
		.ok_or(BinError::MemoryLimitExceeded)
}

#[inline]
fn charge_memory_atomic(counter: &AtomicUsize, bytes: usize) -> BinResult<()> {
	if bytes == 0 {
		return Ok(());
	}
	counter
		.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
			n.checked_sub(bytes)
		})
		.map(|_| ())
		.map_err(|_| BinError::MemoryLimitExceeded)
}

impl<'a> BinReader<'a> {
	/// Creates a new reader over `bytes` with [`DecodeOptions::DEFAULT`].
	#[inline(always)]
	pub fn new(bytes: &'a [u8]) -> Self {
		Self::with_options(bytes, DecodeOptions::DEFAULT)
	}

	/// Creates a new reader over `bytes` with an explicit maximum recursion depth.
	#[inline(always)]
	pub fn with_max_depth(bytes: &'a [u8], max_depth: u32) -> Self {
		Self::with_options(
			bytes,
			DecodeOptions::DEFAULT.with_max_recursion_depth(max_depth),
		)
	}

	/// Starts a new budget. All reads from this reader share that budget.
	#[inline(always)]
	pub fn with_options(bytes: &'a [u8], options: DecodeOptions) -> Self {
		match options {
			DecodeOptions::Configured {
				max_recursion_depth,
				max_memory_bytes,
				max_zero_width_elements,
			} => {
				let zw = u32::try_from(max_zero_width_elements).unwrap_or(u32::MAX);
				let budget = if max_memory_bytes == usize::MAX && zw == u32::MAX {
					Budget::Unlimited
				} else {
					Budget::Local(Counters {
						memory: AtomicUsize::new(max_memory_bytes),
						zero_width: AtomicU32::new(zw),
					})
				};
				Self {
					rest: bytes,
					remaining_depth: max_recursion_depth,
					budget,
				}
			}
			DecodeOptions::Trusted => Self {
				rest: bytes,
				remaining_depth: u32::MAX,
				budget: Budget::Unlimited,
			},
		}
	}

	// An exclusive borrow of the root rules out live children.
	#[inline]
	pub(crate) fn charge_memory_mut(&mut self, bytes: usize) -> BinResult<()> {
		match &mut self.budget {
			Budget::Local(c) => {
				let remaining = c.memory.get_mut();
				*remaining = remaining
					.checked_sub(bytes)
					.ok_or(BinError::MemoryLimitExceeded)?;
				Ok(())
			}
			Budget::Shared(c) => charge_memory_atomic(&c.memory, bytes),
			Budget::Unlimited => Ok(()),
		}
	}

	/// Charge storage before allocating it in a custom deserializer.
	#[inline]
	pub fn charge_memory(&self, bytes: usize) -> BinResult<()> {
		let Some(c) = self.budget.counters() else {
			return Ok(());
		};
		charge_memory_atomic(&c.memory, bytes)
	}

	#[doc(hidden)]
	#[inline]
	pub fn charge_array<T>(&self, count: usize) -> BinResult<()> {
		if matches!(self.budget, Budget::Unlimited) {
			return size_of::<T>()
				.checked_mul(count)
				.map(|_| ())
				.ok_or(BinError::AllocationFailed);
		}
		self.charge_memory(array_bytes::<T>(count)?)
	}

	/// Charge and reserve storage for exactly `count` elements. The vector
	/// starts empty. Charge any subsequent growth separately.
	#[inline(always)]
	pub fn alloc_vec<T>(&self, count: usize) -> BinResult<Vec<T>> {
		self.charge_array::<T>(count)?;
		Self::reserve_vec(count)
	}

	/// Collect an exact number of rows, charging output storage once up front.
	#[doc(hidden)]
	#[inline(always)]
	pub fn collect_rows<T>(
		&mut self,
		count: usize,
		mut read: impl FnMut(usize, &mut Self) -> BinResult<T>,
	) -> BinResult<Vec<T>> {
		let mut out = self.alloc_vec_mut(count)?;
		for row in 0..count {
			let value = read(row, self)?;
			// The reservation guarantees this. The explicit test lets LLVM
			// eliminate Vec::grow_one from generated row loops.
			if out.len() == out.capacity() {
				return Err(BinError::LengthOverflow(count as u64));
			}
			out.push(value);
		}
		Ok(out)
	}

	// Avoid an atomic update when we hold the root exclusively.
	#[inline(always)]
	pub(crate) fn alloc_vec_mut<T>(&mut self, count: usize) -> BinResult<Vec<T>> {
		if !matches!(self.budget, Budget::Unlimited) {
			self.charge_memory_mut(array_bytes::<T>(count)?)?;
		}
		Self::reserve_vec(count)
	}

	#[inline(always)]
	pub(crate) fn reserve_vec<T>(count: usize) -> BinResult<Vec<T>> {
		let mut out = Vec::new();
		out.try_reserve_exact(count)
			.map_err(|_| BinError::AllocationFailed)?;
		Ok(out)
	}

	// Fast path for already-budgeted strings up to one page; fallible reserve above.
	#[inline(always)]
	pub(crate) fn copy_str(text: &str) -> BinResult<String> {
		if text.is_empty() {
			return Ok(String::new());
		}
		if text.len() <= 4096 {
			return Ok(text.to_owned());
		}
		let mut out = String::new();
		out.try_reserve_exact(text.len())
			.map_err(|_| BinError::AllocationFailed)?;
		out.push_str(text);
		Ok(out)
	}

	/// Charge zero-wire-width element work against the shared counter.
	#[doc(hidden)]
	#[inline]
	pub fn charge_zero_width(&self, len: usize) -> BinResult<()> {
		let Some(c) = self.budget.counters() else {
			return Ok(());
		};
		if len == 0 || c.zero_width.load(Ordering::Relaxed) == u32::MAX {
			return Ok(());
		}
		let amount = u32::try_from(len).map_err(|_| zero_width_limit_exceeded())?;
		c.zero_width
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
				n.checked_sub(amount)
			})
			.map(|_| ())
			.map_err(|_| zero_width_limit_exceeded())
	}

	#[doc(hidden)]
	#[inline]
	pub fn charge_zero_width_mut(&mut self, len: usize) -> BinResult<()> {
		match &mut self.budget {
			Budget::Local(c) => {
				let remaining = c.zero_width.get_mut();
				if len == 0 || *remaining == u32::MAX {
					return Ok(());
				}
				let amount =
					u32::try_from(len).map_err(|_| zero_width_limit_exceeded())?;
				*remaining = remaining
					.checked_sub(amount)
					.ok_or_else(zero_width_limit_exceeded)?;
				Ok(())
			}
			Budget::Shared(_) => self.charge_zero_width(len),
			Budget::Unlimited => Ok(()),
		}
	}

	/// Borrow the same storage and work budgets and inherit the current depth.
	#[doc(hidden)]
	#[inline(always)]
	pub fn child<'b>(&'b self, rest: &'b [u8]) -> BinReader<'b> {
		BinReader {
			rest,
			remaining_depth: self.remaining_depth,
			budget: self
				.budget
				.counters()
				.map_or(Budget::Unlimited, Budget::Shared),
		}
	}

	/// Snapshot current remaining limits for a read-only pre-scan pass (such as
	/// parallel struct field range discovery) so over-budget inputs are rejected
	/// upfront without double-charging the parent counters during decode.
	#[doc(hidden)]
	#[inline(always)]
	pub fn scan_child<'b>(&'b self, rest: &'b [u8]) -> BinReader<'b> {
		let budget = match self.budget.counters() {
			Some(c) => Budget::Local(Counters {
				memory: AtomicUsize::new(c.memory.load(Ordering::Relaxed)),
				zero_width: AtomicU32::new(c.zero_width.load(Ordering::Relaxed)),
			}),
			None => Budget::Unlimited,
		};
		BinReader {
			rest,
			remaining_depth: self.remaining_depth,
			budget,
		}
	}

	#[inline(always)]
	pub(crate) fn decode_region<T>(
		&self,
		region: &[u8],
		remaining_depth: u32,
		decode: impl FnOnce(&mut BinReader<'_>) -> BinResult<T>,
	) -> BinResult<T> {
		let mut child = self.child(region);
		child.remaining_depth = remaining_depth;
		let value = decode(&mut child)?;
		if !child.is_empty() {
			return Err(BinError::InvalidRegionLength {
				expected: region.len().saturating_sub(child.remaining()),
				actual: region.len(),
			});
		}
		Ok(value)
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
	pub fn remaining_depth(&self) -> u32 {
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
		self.rest
			.split_off_first()
			.copied()
			.ok_or_else(|| unexpected_eof(1, 0))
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
