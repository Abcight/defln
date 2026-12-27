use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::error::{BinError, BinResult};
use crate::format::MAX_ZERO_WIDTH_ELEMENTS;

/// Default maximum number of nested [`BinReader::enter_nested`] scopes.
pub const DEFAULT_MAX_DEPTH: u32 = 128;

/// Default cumulative decode storage allowance (256 MiB).
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;

/// Resource limits for one decode, shared by nested and parallel readers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeOptions {
	/// Enforce explicit resource limits.
	Configured {
		/// Maximum number of nested [`BinReader::enter_nested`] scopes.
		/// Defaults to [`DEFAULT_MAX_DEPTH`].
		max_recursion_depth: u32,
		/// Cumulative storage charged by the decoder, in bytes. Defaults to
		/// [`DEFAULT_MAX_MEMORY_BYTES`].
		///
		/// Includes collection elements, container bookkeeping, owned payloads
		/// and temporary column buffers. Container charges use a cost model
		/// independent of the allocator. Padding, table capacity and node
		/// occupancy can make actual heap usage higher or lower than the
		/// charged amount. Charges are cumulative and never refunded. Excludes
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

/// A monotonically decreasing resource quota where `usize::MAX` means unlimited.
struct LimitCounter(AtomicUsize);

impl LimitCounter {
	#[inline(always)]
	fn new(limit: usize) -> Self {
		Self(AtomicUsize::new(limit))
	}

	#[inline(always)]
	fn is_unlimited(&self) -> bool {
		self.0.load(Ordering::Relaxed) == usize::MAX
	}

	#[inline(always)]
	fn snapshot(&self) -> Self {
		Self(AtomicUsize::new(self.0.load(Ordering::Relaxed)))
	}

	#[inline]
	fn charge(&self, amount: usize, quota: Quota) -> BinResult<()> {
		if amount == 0 {
			return Ok(());
		}
		let mut current = self.0.load(Ordering::Relaxed);
		if current == usize::MAX {
			return Ok(());
		}
		loop {
			let Some(next) = current.checked_sub(amount) else {
				return Err(quota.error());
			};
			match self.0.compare_exchange_weak(
				current,
				next,
				Ordering::Relaxed,
				Ordering::Relaxed,
			) {
				Ok(_) => return Ok(()),
				Err(observed) => current = observed,
			}
		}
	}

	#[inline]
	fn charge_mut(&mut self, amount: usize, quota: Quota) -> BinResult<()> {
		let remaining = self.0.get_mut();
		if *remaining != usize::MAX {
			*remaining =
				remaining.checked_sub(amount).ok_or_else(|| quota.error())?;
		}
		Ok(())
	}
}

#[derive(Clone, Copy)]
enum Quota {
	Memory,
	ZeroWidth,
}

impl Quota {
	#[inline(always)]
	const fn error(self) -> BinError {
		match self {
			Self::Memory => BinError::MemoryLimitExceeded,
			Self::ZeroWidth => BinError::ZeroWidthLimitExceeded,
		}
	}
}

struct Counters {
	memory: LimitCounter,
	zero_width: LimitCounter,
}

impl Counters {
	#[inline(always)]
	fn new(memory: usize, zero_width: usize) -> Self {
		Self {
			memory: LimitCounter::new(memory),
			zero_width: LimitCounter::new(zero_width),
		}
	}

	#[inline(always)]
	fn get(&self, quota: Quota) -> &LimitCounter {
		match quota {
			Quota::Memory => &self.memory,
			Quota::ZeroWidth => &self.zero_width,
		}
	}

	#[inline(always)]
	fn get_mut(&mut self, quota: Quota) -> &mut LimitCounter {
		match quota {
			Quota::Memory => &mut self.memory,
			Quota::ZeroWidth => &mut self.zero_width,
		}
	}

	#[inline(always)]
	fn snapshot(&self) -> Self {
		Self {
			memory: self.memory.snapshot(),
			zero_width: self.zero_width.snapshot(),
		}
	}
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
			Self::Local(counters) => Some(counters),
			Self::Shared(counters) => Some(counters),
			Self::Unlimited => None,
		}
	}

	#[inline(always)]
	fn charge(&self, quota: Quota, amount: usize) -> BinResult<()> {
		match self.counters() {
			Some(counters) => counters.get(quota).charge(amount, quota),
			None => Ok(()),
		}
	}

	#[inline(always)]
	fn charge_mut(&mut self, quota: Quota, amount: usize) -> BinResult<()> {
		match self {
			Self::Local(counters) => {
				counters.get_mut(quota).charge_mut(amount, quota)
			}
			Self::Shared(counters) => counters.get(quota).charge(amount, quota),
			Self::Unlimited => Ok(()),
		}
	}
}

#[cold]
#[inline(never)]
pub(crate) fn unexpected_eof(needed: usize, remaining: usize) -> BinError {
	BinError::UnexpectedEof { needed, remaining }
}

#[cold]
#[inline(never)]
fn max_depth_exceeded() -> BinError {
	BinError::MaxDepthExceeded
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
/// Restores the reader's remaining depth automatically on drop (including early
/// `?` returns).
///
/// ```compile_fail,unused_must_use
/// #![deny(unused_must_use)]
/// use bin_serialize::BinReader;
/// let mut reader = BinReader::with_max_depth(&[0], 1);
/// reader.enter_nested().unwrap();
/// reader.read::<Vec<u8>>().unwrap();
/// ```
#[must_use = "decode through the guard to retain the nested depth"]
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
///
/// Unless a method explicitly documents atomic bounds checking (such as
/// [`Self::read_exact`]), a failed decode leaves the cursor at an unspecified
/// advanced position (it is not rolled back).
pub struct BinReader<'a> {
	rest: &'a [u8],
	remaining_depth: u32,
	budget: Budget<'a>,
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
		let (remaining_depth, memory, zero_width) = options.into_parts();
		let budget = if memory == usize::MAX && zero_width == usize::MAX {
			Budget::Unlimited
		} else {
			Budget::Local(Counters::new(memory, zero_width))
		};
		Self {
			rest: bytes,
			remaining_depth,
			budget,
		}
	}

	#[inline(always)]
	pub(crate) fn is_memory_unlimited(&self) -> bool {
		self.budget
			.counters()
			.is_none_or(|counters| counters.get(Quota::Memory).is_unlimited())
	}

	// An exclusive borrow of the root rules out live children.
	#[inline]
	pub(crate) fn charge_memory_mut(&mut self, bytes: usize) -> BinResult<()> {
		self.budget.charge_mut(Quota::Memory, bytes)
	}

	#[inline(always)]
	pub(crate) fn charge_computed_memory(
		&self,
		bytes: impl FnOnce() -> Option<usize>,
	) -> BinResult<()> {
		if self.is_memory_unlimited() {
			return bytes().map(|_| ()).ok_or(BinError::AllocationFailed);
		}
		self.charge_memory(bytes().ok_or(BinError::MemoryLimitExceeded)?)
	}

	#[inline(always)]
	pub(crate) fn charge_computed_memory_mut(
		&mut self,
		bytes: impl FnOnce() -> Option<usize>,
	) -> BinResult<()> {
		if self.is_memory_unlimited() {
			return bytes().map(|_| ()).ok_or(BinError::AllocationFailed);
		}
		self.charge_memory_mut(bytes().ok_or(BinError::MemoryLimitExceeded)?)
	}

	/// Charge storage before allocating it in a custom deserializer.
	#[inline]
	pub fn charge_memory(&self, bytes: usize) -> BinResult<()> {
		self.budget.charge(Quota::Memory, bytes)
	}

	#[inline]
	pub(crate) fn charge_array<T>(&self, count: usize) -> BinResult<()> {
		self.charge_computed_memory(|| size_of::<T>().checked_mul(count))
	}

	/// Charge and reserve storage for exactly `count` elements. The vector
	/// starts empty. Charge any subsequent growth separately.
	#[inline(always)]
	pub fn alloc_vec<T>(&self, count: usize) -> BinResult<Vec<T>> {
		self.charge_array::<T>(count)?;
		Self::reserve_vec(count)
	}

	/// Collect an exact number of rows, charging output storage once up front.
	#[inline(always)]
	pub(crate) fn collect_rows<T>(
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
		self.charge_computed_memory_mut(|| size_of::<T>().checked_mul(count))?;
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

	#[inline]
	pub(crate) fn charge_zero_width(&self, len: usize) -> BinResult<()> {
		self.budget.charge(Quota::ZeroWidth, len)
	}

	#[inline]
	pub(crate) fn charge_zero_width_mut(&mut self, len: usize) -> BinResult<()> {
		self.budget.charge_mut(Quota::ZeroWidth, len)
	}

	/// Borrow the same storage and work budgets and inherit the current depth.
	#[inline(always)]
	pub(crate) fn child<'b>(&'b self, rest: &'b [u8]) -> BinReader<'b> {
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
	#[inline(always)]
	pub(crate) fn scan_child(&self) -> BinReader<'_> {
		let budget = self
			.budget
			.counters()
			.map_or(Budget::Unlimited, |counters| {
				Budget::Local(counters.snapshot())
			});
		BinReader {
			rest: self.rest,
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

	#[inline(always)]
	pub(crate) fn rest_mut(&mut self) -> &mut &'a [u8] {
		&mut self.rest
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
