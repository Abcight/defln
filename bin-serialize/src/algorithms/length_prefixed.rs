//! Length-table helpers and columnar algorithms for `String` and `Vec<T>`.

use std::marker::PhantomData;
use std::ops::Range;

use crate::__private::{
	ColumnCursor, ParColumnCursor, SequenceColumnExt, collect_cursor,
	decode_column_chunks_par, parallel_chunk_size, sealed,
};
use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm,
	serialize_sequence_with_hint,
};
use crate::direct::{
	DirectEncode, DirectLayout, LengthWriter, Lengths, OutputRegion, SliceWriter,
	serialize_direct,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	MAX_1BYTE_VARINT, WireWidth, ensure_len_at, read_table_varint, read_varint_slice,
	serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

use super::{
	ScanningSequenceAlgorithm, deserialize_nested_par, open_inner_range, par_deque,
	split_optional_cursor, try_init_array,
};

// ---------------------------------------------------------------------------
// Shared QUIC length-table helpers
// ---------------------------------------------------------------------------

/// Scans `count` QUIC varint lengths from `reader`, returning
/// `(encoded_lengths, sum)`.
#[inline]
fn scan_lengths<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize)> {
	let (lengths, _, total, _) = scan_lengths_range(reader, count, 0..count)?;
	Ok((lengths, total))
}

/// Scans `count` QUIC varint lengths from `reader` in a single pass, returning
/// `(selected_lengths, all_1byte, total_items, item_range)` for `range`.
#[inline(always)]
fn scan_lengths_range<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
	range: Range<usize>,
) -> BinResult<(&'a [u8], bool, usize, Range<usize>)> {
	let bytes = reader.rest();
	ensure_len_at(bytes, 0, count)?;
	let candidate = &bytes[..count];
	// A vectorizable maximum proves each length fits in one byte. Bound
	// the sum separately because lengths describe data outside the table.
	if candidate.iter().copied().max().unwrap_or(0) <= MAX_1BYTE_VARINT
		&& count <= usize::MAX / (usize::from(MAX_1BYTE_VARINT) + 1)
	{
		let sum = |slice: &[u8]| -> usize {
			slice.iter().map(|&byte| usize::from(byte)).sum()
		};
		let start = sum(&candidate[..range.start]);
		let span = sum(&candidate[range.clone()]);
		let total = start + span + sum(&candidate[range.end..]);
		let encoded = reader.read_exact(count)?;
		return Ok((&encoded[range], true, total, start..start + span));
	}
	// The parser consumes a bounded suffix, so only the payload sum can overflow.
	let mut table = bytes;
	let mut total = 0usize;
	let mut scan = |item_count| {
		for _ in 0..item_count {
			let len: usize = read_varint_slice(&mut table)?;
			total = total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
		Ok::<_, BinError>((bytes.len() - table.len(), total))
	};
	let (start, first) = scan(range.start)?;
	let (end, last) = scan(range.len())?;
	let (consumed, total) = scan(count - range.end)?;
	let encoded = reader.read_exact(consumed)?;
	Ok((
		&encoded[start..end],
		end - start == range.len(),
		total,
		first..last,
	))
}

/// Splits an encoded QUIC length table at entry `mid`, returning
/// `(left, right, left_sum)`.
#[inline]
fn split_quic_lengths(
	lengths: &[u8],
	all_1byte: bool,
	mid: usize,
) -> BinResult<(&[u8], &[u8], usize)> {
	if all_1byte {
		let Some((left, right)) = lengths.split_at_checked(mid) else {
			return Err(BinError::UnexpectedEof {
				needed: mid,
				remaining: lengths.len(),
			});
		};
		let sum: usize = left.iter().map(|&byte| usize::from(byte)).sum();
		return Ok((left, right, sum));
	}
	// A prefix of the already validated length table cannot exceed its total.
	let mut rest = lengths;
	let mut sum = 0;
	for _ in 0..mid {
		sum += read_varint_slice::<usize>(&mut rest)?;
	}
	Ok((&lengths[..lengths.len() - rest.len()], rest, sum))
}

// ---------------------------------------------------------------------------
// StringCollectionAlgorithm
// ---------------------------------------------------------------------------

/// A columnar sequence and array algorithm for `String` collections.
///
/// - `Vec<String>` / `[String]`: `[count] [len_0 .. len_{count-1}] [utf8_bytes]`
/// - `[String; N]`: `[len_0 .. len_{N-1}] [utf8_bytes]`
pub struct StringCollectionAlgorithm;

impl sealed::Sealed for StringCollectionAlgorithm {}

/// Validated string column cursor — UTF-8 is validated on construction so
/// reading from unvalidated bytes is unrepresentable.
pub struct StringCursor<'a> {
	lengths: &'a [u8],
	all_1byte: bool,
	rest: &'a str,
}

impl ColumnCursor for StringCursor<'_> {
	type Item = String;

	#[inline(always)]
	fn next_item(&mut self, _budget: &mut BinReader<'_>) -> BinResult<String> {
		let len: usize = read_table_varint(&mut self.lengths, self.all_1byte)?;
		if len == 0 {
			return Ok(String::new());
		}
		let (slice, tail) = self
			.rest
			.split_at_checked(len)
			.ok_or(BinError::InvalidUtf8)?;
		self.rest = tail;
		BinReader::copy_str(slice)
	}
}

/// Unvalidated parallel string column handle — supports splitting across worker
/// threads and must be converted into [`StringCursor`] via
/// [`ParColumnCursor::into_cursor`] (which validates UTF-8) before any strings
/// can be read.
pub struct RawStringCursor<'a> {
	lengths: &'a [u8],
	all_1byte: bool,
	payload: &'a [u8],
}

impl<'a> ParColumnCursor for RawStringCursor<'a> {
	type Cursor = StringCursor<'a>;

	#[inline]
	fn split_at(
		self,
		mid: usize,
		_budget: &BinReader<'_>,
	) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, byte_off) =
			split_quic_lengths(self.lengths, self.all_1byte, mid)?;
		let Some((left_p, right_p)) = self.payload.split_at_checked(byte_off) else {
			return Err(BinError::UnexpectedEof {
				needed: byte_off,
				remaining: self.payload.len(),
			});
		};
		Ok((
			Self {
				lengths: left_lens,
				all_1byte: self.all_1byte,
				payload: left_p,
			},
			Self {
				lengths: right_lens,
				all_1byte: self.all_1byte,
				payload: right_p,
			},
		))
	}

	#[inline]
	fn into_cursor(self) -> BinResult<StringCursor<'a>> {
		Ok(StringCursor {
			lengths: self.lengths,
			all_1byte: self.all_1byte,
			rest: validate_utf8(self.payload)?,
		})
	}
}

impl DirectEncode<String> for Lengths {
	type Writer<'a> = LengthWriter<'a, SliceWriter<'a>>;
	const LAYOUT: DirectLayout = DirectLayout::Measured;

	#[inline(always)]
	fn measure(&mut self, value: &String) {
		self.add(value.len());
	}

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		self.prefix_bytes(count) + self.total
	}

	#[inline]
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
	) -> Self::Writer<'a> {
		self.split(dst, count, OutputRegion::into_writer)
	}

	#[inline(always)]
	fn write_tile<'a>(
		writer: &mut Self::Writer<'_>,
		values: impl Iterator<Item = &'a String> + Clone,
		_tile_len: usize,
	) where
		String: 'a,
	{
		if writer.all_1byte {
			for value in values {
				writer.lengths.write_u8(value.len() as u8);
				writer.data.write_short_bytes(value.as_bytes());
			}
		} else {
			for value in values {
				Self::write_one(writer, value);
			}
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut Self::Writer<'_>, value: &String) {
		let bytes = value.as_bytes();
		if writer.all_1byte || bytes.len() <= usize::from(MAX_1BYTE_VARINT) {
			writer.lengths.write_u8(bytes.len() as u8);
			writer.data.write_short_bytes(bytes);
		} else {
			writer.lengths.write_quic_len(bytes.len());
			writer.data.write_bytes(bytes);
		}
	}
}

#[allow(private_interfaces)]
impl SequenceColumnExt<String> for StringCollectionAlgorithm {
	type Cursor<'a> = StringCursor<'a>;
	type ParCursor<'a> = RawStringCursor<'a>;
	type Direct = Lengths;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const HAS_PARALLEL_COLUMN_DECODE: bool = cfg!(feature = "parallel");

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		Self::open_par_cursor(reader, count)?.into_cursor()
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let (lengths_bytes, payload_len) = scan_lengths(reader, count)?;
		let payload = reader.read_exact(payload_len)?;
		reader.charge_memory_mut(payload_len)?;
		Ok(RawStringCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: lengths_bytes,
			payload,
		})
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (selected_lens, all_1byte, payload_len, byte_range) =
			scan_lengths_range(reader, count, range)?;
		let payload = reader.read_exact(payload_len)?;
		reader.charge_memory_mut(byte_range.len())?;
		let rest = validate_utf8(&payload[byte_range])?;
		Ok(StringCursor {
			lengths: selected_lens,
			all_1byte,
			rest,
		})
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		Lengths::measure_iter(values.map(String::len)).measured_len(count)
	}

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		let (_, total_items) = scan_lengths(reader, count)?;
		reader.skip(total_items)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<String>> {
		let before = reader.remaining();
		let cursor = Self::open_par_cursor(reader, count)?;
		let wire_bytes = before - reader.remaining();
		if let Some(chunk_size) = parallel_chunk_size(count, wire_bytes) {
			return decode_column_chunks_par(
				reader,
				cursor,
				count,
				chunk_size,
				|cursor, mid, reader| cursor.split_at(mid, reader),
				|raw, chunk_len, reader| {
					raw.into_cursor()?.take_items(chunk_len, reader)
				},
				|row| row,
			);
		}
		cursor.into_cursor()?.take_items(count, reader)
	}

	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		String: 'a,
		I: Iterator<Item = &'a String> + Clone,
	{
		Self::column_serialized_len(values, count)
	}
}

impl BinarySequenceAlgorithm<String> for StringCollectionAlgorithm {}

impl<const N: usize> BinaryArrayAlgorithm<String, N> for StringCollectionAlgorithm {
	const WIRE_WIDTH: WireWidth = if N == 0 {
		WireWidth::Zero
	} else {
		WireWidth::Variable
	};

	fn serialize(values: &[String; N], buffer: &mut Vec<u8>) {
		Self::serialize_column(values.iter(), N, buffer);
	}

	fn serialized_len(values: &[String; N]) -> usize {
		Self::column_serialized_len(values.iter(), N)
	}

	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		<Self as SequenceColumnExt<String>>::skip_column(reader, N)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<[String; N]> {
		let mut cursor = Self::open_cursor(reader, N)?;
		try_init_array(|_| cursor.next_item(reader))
	}
}

#[inline]
pub(crate) fn validate_utf8(bytes: &[u8]) -> BinResult<&str> {
	#[cfg(feature = "simd-utf8")]
	if bytes.len() >= 32 {
		return simdutf8::basic::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8);
	}
	std::str::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)
}

// ---------------------------------------------------------------------------
// ColumnarVecAlgorithm
// ---------------------------------------------------------------------------

/// Length table and flattened element column shared by ordered sequences.
pub struct ColumnarVecAlgorithm;

impl sealed::Sealed for ColumnarVecAlgorithm {}

type SeqAlg<T> = <T as BinSerialize>::SequenceAlgorithm;
type DirectOf<T> = <SeqAlg<T> as SequenceColumnExt<T>>::Direct;

/// Expose storage in logical order and build a row from the shared column.
pub trait Sequence: BinSerialize<DeserTarget: Default> {
	type Element: BinSerialize;
	fn len(&self) -> usize;
	fn items(&self) -> impl Iterator<Item = &Self::Element> + Clone;
	fn serialize_flattened<'a>(
		rows: impl Iterator<Item = &'a Self> + Clone,
		total: usize,
		buffer: &mut Vec<u8>,
	) where
		Self: 'a,
	{
		SeqAlg::<Self::Element>::serialize_column(
			rows.flat_map(Self::items),
			total,
			buffer,
		);
	}

	#[inline(always)]
	fn write<D: DirectEncode<Self::Element>>(&self, writer: &mut D::Writer<'_>) {
		D::write_tile(writer, self.items(), self.len());
	}

	fn take(
		cursor: &mut impl ColumnCursor<
			Item = <Self::Element as BinSerialize>::DeserTarget,
		>,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Self::DeserTarget>;
}

pub struct VecDirect<T: BinSerialize> {
	lengths: Lengths,
	inner: DirectOf<T>,
}

impl<T: BinSerialize> Default for VecDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			lengths: Lengths::default(),
			inner: Default::default(),
		}
	}
}

impl<T: BinSerialize, S: Sequence<Element = T>> DirectEncode<S> for VecDirect<T> {
	type Writer<'a> = LengthWriter<'a, <DirectOf<T> as DirectEncode<T>>::Writer<'a>>;
	const LAYOUT: DirectLayout = if DirectOf::<T>::LAYOUT.supported() {
		DirectLayout::Measured
	} else {
		DirectLayout::Fallback
	};

	#[inline(always)]
	fn measure(&mut self, value: &S) {
		self.lengths.add(value.len());
		if const { DirectOf::<T>::LAYOUT.needs_measure() } {
			for item in value.items() {
				self.inner.measure(item);
			}
		}
	}

	#[inline]
	fn measured_len(&self, count: usize) -> usize {
		let payload_len = if self.lengths.total > 0 {
			self.inner.measured_len(self.lengths.total)
		} else {
			0
		};
		self.lengths.prefix_bytes(count) + payload_len
	}

	#[inline]
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
	) -> Self::Writer<'a> {
		self.lengths.split(dst, count, |data| {
			if self.lengths.total == 0 {
				Default::default()
			} else {
				self.inner.init_writer(data, self.lengths.total)
			}
		})
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut Self::Writer<'_>,
		values: impl Iterator<Item = &'a S> + Clone,
		_tile_len: usize,
	) where
		S: 'a,
	{
		for value in values {
			Self::write_one(writer, value);
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut Self::Writer<'_>, value: &S) {
		if writer.all_1byte {
			writer.lengths.write_u8(value.len() as u8);
		} else {
			writer.lengths.write_quic_len(value.len());
		}
		if value.len() != 0 {
			value.write::<DirectOf<T>>(&mut writer.data);
		}
	}
}

/// Unified cursor for nested sequences (both validated and splittable).
pub struct VecCursor<'a, C, S> {
	_sequence: PhantomData<fn() -> S>,
	lengths: &'a [u8],
	all_1byte: bool,
	inner: Option<C>,
	elem_total: usize,
}

impl<S: Sequence, C: ColumnCursor<Item = <S::Element as BinSerialize>::DeserTarget>>
	ColumnCursor for VecCursor<'_, C, S>
{
	type Item = S::DeserTarget;

	#[inline]
	fn next_item(&mut self, budget: &mut BinReader<'_>) -> BinResult<Self::Item> {
		let len: usize = read_table_varint(&mut self.lengths, self.all_1byte)?;
		if len == 0 {
			return Ok(Default::default());
		}
		let inner = self.inner.as_mut().ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		S::take(inner, len, budget)
	}

	#[inline]
	fn take_items(
		&mut self,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Vec<Self::Item>> {
		if self.elem_total == 0 {
			// A validated table summing to zero has one zero byte per row.
			self.lengths =
				self.lengths.get(count..).ok_or(BinError::UnexpectedEof {
					needed: count,
					remaining: self.lengths.len(),
				})?;
			let mut out = budget.alloc_vec_mut(count)?;
			out.resize_with(count, Default::default);
			return Ok(out);
		}
		collect_cursor(self, count, budget)
	}
}

impl<'a, S: Sequence, P: ParColumnCursor> ParColumnCursor for VecCursor<'a, P, S>
where
	P::Cursor: ColumnCursor<Item = <S::Element as BinSerialize>::DeserTarget>,
{
	type Cursor = VecCursor<'a, P::Cursor, S>;

	#[inline]
	fn split_at(self, mid: usize, budget: &BinReader<'_>) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, left_elems) =
			split_quic_lengths(self.lengths, self.all_1byte, mid)?;
		let right_elems = self.elem_total.saturating_sub(left_elems);
		let (left_inner, right_inner) =
			split_optional_cursor(self.inner, left_elems, right_elems, budget)?;
		Ok((
			Self {
				_sequence: PhantomData,
				lengths: left_lens,
				all_1byte: self.all_1byte,
				inner: left_inner,
				elem_total: left_elems,
			},
			Self {
				_sequence: PhantomData,
				lengths: right_lens,
				all_1byte: self.all_1byte,
				inner: right_inner,
				elem_total: right_elems,
			},
		))
	}

	#[inline]
	fn into_cursor(self) -> BinResult<Self::Cursor> {
		let inner = self.inner.map(ParColumnCursor::into_cursor).transpose()?;
		Ok(VecCursor {
			_sequence: PhantomData,
			lengths: self.lengths,
			all_1byte: self.all_1byte,
			inner,
			elem_total: self.elem_total,
		})
	}
}

#[inline]
fn ensure_vec_inner_zero_width<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	total_elems: usize,
) -> BinResult<()> {
	if const { T::WIRE_WIDTH.is_zero() } {
		reader.charge_zero_width_mut(total_elems)?;
	}
	Ok(())
}

#[inline]
fn open_vec_cursor<'a, S: Sequence, C>(
	reader: &mut BinReader<'a>,
	count: usize,
	open_inner: impl FnOnce(&mut BinReader<'a>, usize) -> BinResult<C>,
) -> BinResult<VecCursor<'a, C, S>> {
	let (lengths_bytes, total_elems) = scan_lengths(reader, count)?;
	let inner = if total_elems > 0 {
		ensure_vec_inner_zero_width::<S::Element>(reader, total_elems)?;
		let mut inner_reader = reader.enter_nested()?;
		Some(open_inner(&mut inner_reader, total_elems)?)
	} else {
		None
	};
	Ok(VecCursor {
		_sequence: PhantomData,
		all_1byte: lengths_bytes.len() == count,
		lengths: lengths_bytes,
		inner,
		elem_total: total_elems,
	})
}

#[allow(private_interfaces)]
impl<S: Sequence> SequenceColumnExt<S> for ColumnarVecAlgorithm {
	type Cursor<'a> = VecCursor<
		'a,
		<SeqAlg<S::Element> as SequenceColumnExt<S::Element>>::Cursor<'a>,
		S,
	>;
	type ParCursor<'a> = VecCursor<
		'a,
		<SeqAlg<S::Element> as SequenceColumnExt<S::Element>>::ParCursor<'a>,
		S,
	>;
	type Direct = VecDirect<S::Element>;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const HAS_PARALLEL_COLUMN_DECODE: bool =
		SeqAlg::<S::Element>::HAS_PARALLEL_COLUMN_DECODE;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		open_vec_cursor::<S, _>(reader, count, SeqAlg::<S::Element>::open_cursor)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		open_vec_cursor::<S, _>(reader, count, SeqAlg::<S::Element>::open_par_cursor)
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (lengths, all_1byte, total, item_range) =
			scan_lengths_range(reader, count, range)?;
		ensure_vec_inner_zero_width::<S::Element>(reader, total)?;
		let elem_total = item_range.len();
		let inner = if total > 0 {
			let mut inner_reader = reader.enter_nested()?;
			open_inner_range::<S::Element>(&mut inner_reader, total, item_range)?
		} else {
			None
		};
		Ok(VecCursor {
			_sequence: PhantomData,
			lengths,
			all_1byte,
			inner,
			elem_total,
		})
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<S::DeserTarget>> {
		deserialize_nested_par::<S, Self, _>(reader, count, |sub, elem_count| {
			open_vec_cursor::<S, _>(sub, elem_count, par_deque::<S::Element>)
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		S: 'a,
		I: Iterator<Item = &'a S> + Clone,
	{
		if const {
			<Self::Direct as DirectEncode<S>>::LAYOUT.supported()
				&& !SeqAlg::<S::Element>::HAS_BULK_SLICE_EXTEND
		} {
			serialize_direct::<S, Self::Direct, _>(values, count, false, buffer);
			return;
		}
		if count == 0 {
			return;
		}
		let start = buffer.len();
		buffer.resize(start + count, 0);
		if const { SeqAlg::<S::Element>::SCALAR_ROWS } {
			// Fill the table while appending the payload. If any length needs
			// more than one byte, move the payload once and rebuild the table.
			let mut extra = 0;
			let mut index = start;
			values.clone().for_each(|row| {
				let len = row.len();
				buffer[index] = len as u8;
				index += 1;
				if len > MAX_1BYTE_VARINT as usize {
					extra += serialized_len_prefix(len) - 1;
				}
				row.items().for_each(|item| item.serialize(buffer));
			});
			if extra > 0 {
				let end = buffer.len();
				buffer.resize(end + extra, 0);
				buffer.copy_within(index..end, index + extra);
				let mut offset = start;
				for row in values {
					crate::format::encode_varint_u64(row.len() as u64, |bytes| {
						buffer[offset..offset + bytes.len()].copy_from_slice(bytes);
						offset += bytes.len();
					});
				}
			}
			return;
		}
		let mut mask = 0usize;
		let mut total = 0usize;
		for (slot, row) in buffer[start..].iter_mut().zip(values.clone()) {
			let len = row.len();
			*slot = len as u8;
			mask |= len;
			total = total.wrapping_add(len);
		}
		// The sum is exact for short rows within this bound. Otherwise
		// recompute it while writing the full varints (including huge ZSTs).
		if mask > MAX_1BYTE_VARINT as usize
			|| count > usize::MAX / (usize::from(MAX_1BYTE_VARINT) + 1)
		{
			buffer.truncate(start);
			total = 0;
			for row in values.clone() {
				write_len(buffer, row.len());
				total = total.saturating_add(row.len());
			}
		}
		if total > 0 {
			S::serialize_flattened(values, total, buffer);
		}
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		S: 'a,
		I: Iterator<Item = &'a S> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let lengths = Lengths::measure_iter(values.clone().map(S::len));
		let payload_len = SeqAlg::<S::Element>::column_serialized_len(
			values.flat_map(S::items),
			lengths.total,
		);
		lengths.prefix_bytes(count) + payload_len
	}

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		let (_, total_items) = scan_lengths(reader, count)?;
		if total_items > 0 {
			ensure_vec_inner_zero_width::<S::Element>(reader, total_items)?;
			let mut inner_reader = reader.enter_nested()?;
			SeqAlg::<S::Element>::skip_column(&mut inner_reader, total_items)?;
		}
		Ok(())
	}

	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		S: 'a,
		I: Iterator<Item = &'a S> + Clone,
	{
		let lengths = Lengths::measure_iter(values.clone().map(S::len));
		let prefixes_len = lengths.prefix_bytes(count);
		if lengths.total == 0 {
			return prefixes_len;
		}
		prefixes_len.saturating_add(SeqAlg::<S::Element>::column_size_hint(
			values.flat_map(S::items),
			lengths.total,
		))
	}
}

impl<S: Sequence> BinarySequenceAlgorithm<S> for ColumnarVecAlgorithm {
	fn serialize(values: &[S], buffer: &mut Vec<u8>) {
		if const {
			<Self::Direct as DirectEncode<S>>::LAYOUT.supported()
				&& !SeqAlg::<S::Element>::HAS_BULK_SLICE_EXTEND
		} {
			serialize_direct::<S, Self::Direct, _>(
				values.iter(),
				values.len(),
				true,
				buffer,
			);
			return;
		}
		// An all-empty column consists solely of one zero length per row.
		// Skip size estimation and the second pass over the vectors.
		if values.first().is_some_and(|row| row.len() == 0)
			&& values.iter().fold(0, |mask, row| mask | row.len()) == 0
		{
			buffer.reserve(serialized_len_prefix(values.len()) + values.len());
			write_len(buffer, values.len());
			buffer.resize(buffer.len() + values.len(), 0);
			return;
		}
		serialize_sequence_with_hint::<S, Self>(values, buffer);
	}
}
