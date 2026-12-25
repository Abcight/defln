//! Tag- and bitmap-dispatched columnar algorithms (`Option`, `Result`, and unit enums).

use std::marker::PhantomData;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor,
	SequenceColumnExt, UnitEnumColumn, collect_cursor, sealed,
	split_par_cursor_range,
};
use crate::direct::{
	BitWriter, DirectEncode, DirectLayout, Fallback, OptionWriter, OutputRegion,
	SliceWriter, serialize_direct,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	ensure_len_at, read_varint_u32, serialized_len_prefix, serialized_varint_u64_len,
	write_len,
};
use crate::reader::BinReader;

use super::fixed::{
	BitmapCursor, count_bitmap_ones, read_bit_at, validate_bitmap_padding,
	write_bitmask_iter,
};
use super::{
	ScanningSequenceAlgorithm, open_inner_range, par_deque, split_optional_cursor,
	stream_column_par,
};

// A clear bit selects None or Ok, a set bit selects Some or Err.
// Only Result has a payload for clear bits, so Option uses () for that column.
#[inline]
fn read_tags<'a, Clear: BinSerialize, Set: BinSerialize>(
	reader: &mut BinReader<'a>,
	count: usize,
	type_name: &'static str,
) -> BinResult<(&'a [u8], usize, usize)> {
	let bitmap = reader.read_exact(count.div_ceil(8))?;
	validate_bitmap_padding(bitmap, count, type_name)?;
	let set = count_bitmap_ones(bitmap, count);
	let clear = count - set;
	let needed = Clear::SequenceAlgorithm::min_column_bytes(clear)
		.zip(Set::SequenceAlgorithm::min_column_bytes(set))
		.and_then(|(a, b)| a.checked_add(b))
		.ok_or(BinError::LengthOverflow(count as u64))?;
	ensure_len_at(reader.rest(), 0, needed)?;
	Ok((bitmap, clear, set))
}

#[inline(always)]
fn bitmap_ones_range(
	bitmap: &[u8],
	count: usize,
	total_ones: usize,
	range: Range<usize>,
) -> Range<usize> {
	let start = count_bitmap_ones(bitmap, range.start);
	let end = if range.end == count {
		total_ones
	} else if range.len() == 1 {
		start + usize::from(read_bit_at(bitmap, range.start))
	} else {
		count_bitmap_ones(bitmap, range.end)
	};
	start..end
}

// ---------------------------------------------------------------------------
// ColumnarOptionAlgorithm
// ---------------------------------------------------------------------------

/// Columnar sequence algorithm for `Vec<Option<T>>` and `Option<T>` columns.
pub struct ColumnarOptionAlgorithm;

impl sealed::Sealed for ColumnarOptionAlgorithm {}

#[doc(hidden)]
pub struct OptionDirect<T: BinSerialize> {
	some_count: usize,
	inner: <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct,
}

impl<T: BinSerialize> Default for OptionDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			some_count: 0,
			inner: Default::default(),
		}
	}
}

impl<T: BinSerialize> DirectEncode<Option<T>> for OptionDirect<T> {
	type Writer<'a> = OptionWriter<
		'a,
		<<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct as DirectEncode<T>>::Writer<'a>,
	>;
	const LAYOUT: DirectLayout =
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT.supported()
		{
			DirectLayout::Measured
		} else {
			DirectLayout::Fallback
		};

	#[inline(always)]
	fn measure(&mut self, value: &Option<T>) {
		self.some_count += usize::from(value.is_some());
		if let Some(inner) = value {
			self.inner.measure(inner);
		}
	}

	#[inline]
	fn measured_len(&self, count: usize) -> usize {
		let payload_len = if self.some_count > 0 {
			self.inner.measured_len(self.some_count)
		} else {
			0
		};
		count.div_ceil(8) + payload_len
	}

	#[inline]
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		count: usize,
	) -> Self::Writer<'a> {
		let (bitmap_dst, inner_dst) = dst.split(count.div_ceil(8));
		let inner = if self.some_count == 0 {
			Default::default()
		} else {
			self.inner.init_writer(inner_dst, self.some_count)
		};
		OptionWriter {
			bitmap: BitWriter::new(bitmap_dst),
			inner,
		}
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut Self::Writer<'_>,
		mut values: impl Iterator<Item = &'a Option<T>> + Clone,
		tile_len: usize,
	) where
		Option<T>: 'a,
	{
		type Inner<T> =
			<<T as BinSerialize>::SequenceAlgorithm as SequenceColumnExt<T>>::Direct;
		writer.bitmap.write_bits_with(tile_len, || {
			if let Some(Some(inner)) = values.next() {
				Inner::<T>::write_one(&mut writer.inner, inner);
				true
			} else {
				false
			}
		});
	}

	#[inline(always)]
	fn write_one(writer: &mut Self::Writer<'_>, value: &Option<T>) {
		type Inner<T> =
			<<T as BinSerialize>::SequenceAlgorithm as SequenceColumnExt<T>>::Direct;
		if let Some(inner) = value {
			writer.bitmap.write_bit(true);
			Inner::<T>::write_one(&mut writer.inner, inner);
		} else {
			writer.bitmap.write_bit(false);
		}
	}
}

/// Unified cursor for `Option<T>` columns (both validated and splittable).
#[doc(hidden)]
pub struct OptionCursor<'a, C> {
	bitmap: BitmapCursor<'a>,
	inner: Option<C>,
	some_total: usize,
}

impl<C: ColumnCursor> OptionCursor<'_, C> {
	#[inline(always)]
	fn read_value(
		&mut self,
		present: bool,
		budget: &mut BinReader<'_>,
	) -> BinResult<Option<C::Item>> {
		if present {
			let inner = self.inner.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Some(inner.next_item(budget)?))
		} else {
			Ok(None)
		}
	}
}

impl<C: ColumnCursor> ColumnCursor for OptionCursor<'_, C> {
	type Item = Option<C::Item>;

	#[inline(always)]
	fn next_item(&mut self, budget: &mut BinReader<'_>) -> BinResult<Self::Item> {
		let present = self.bitmap.next_bit()?;
		self.read_value(present, budget)
	}

	#[inline(always)]
	fn next_row(
		&mut self,
		row: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Self::Item> {
		self.read_value(self.bitmap.bit_at(row)?, budget)
	}

	#[inline]
	fn take_items(
		&mut self,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Vec<Self::Item>> {
		let Some(bitmap) = self.bitmap.take_aligned(count) else {
			return collect_cursor(self, count, budget);
		};
		let mut out = budget.alloc_vec_mut(count)?;
		out.resize_with(count, || None);
		let Some(inner) = self.inner.as_mut() else {
			return Ok(out);
		};
		// Visit only present rows. The last chunk may include unused padding bits.
		for (chunk, slots) in bitmap.chunks(8).zip(out.chunks_mut(64)) {
			let mut bytes = [0; 8];
			bytes[..chunk.len()].copy_from_slice(chunk);
			let mut word = u64::from_le_bytes(bytes);
			while word != 0 {
				let Some(slot) = slots.get_mut(word.trailing_zeros() as usize) else {
					break;
				};
				*slot = Some(inner.next_item(budget)?);
				word &= word - 1;
			}
		}
		Ok(out)
	}
}

impl<'a, P: ParColumnCursor> ParColumnCursor for OptionCursor<'a, P> {
	type Cursor = OptionCursor<'a, P::Cursor>;

	#[inline]
	fn split_at(self, mid: usize, budget: &BinReader<'_>) -> BinResult<(Self, Self)> {
		let (left_bm, right_bm) = self.bitmap.split_at(mid, budget)?;
		let left_some = left_bm.count_ones();
		let right_some = self.some_total - left_some;
		let (left_inner, right_inner) =
			split_optional_cursor(self.inner, left_some, right_some, budget)?;
		Ok((
			Self {
				bitmap: left_bm,
				inner: left_inner,
				some_total: left_some,
			},
			Self {
				bitmap: right_bm,
				inner: right_inner,
				some_total: right_some,
			},
		))
	}

	#[inline]
	fn into_cursor(self) -> BinResult<Self::Cursor> {
		Ok(OptionCursor {
			bitmap: self.bitmap,
			inner: self.inner.map(ParColumnCursor::into_cursor).transpose()?,
			some_total: self.some_total,
		})
	}
}

#[inline]
fn open_option_cursor<'a, T: BinSerialize, C>(
	reader: &mut BinReader<'a>,
	count: usize,
	open_inner: impl FnOnce(&mut BinReader<'a>, usize) -> BinResult<C>,
) -> BinResult<OptionCursor<'a, C>> {
	let (bitmap, _, some_count) =
		read_tags::<(), T>(reader, count, std::any::type_name::<Option<T>>())?;
	let inner = if some_count > 0 {
		let mut inner_reader = reader.enter_nested()?;
		Some(open_inner(&mut inner_reader, some_count)?)
	} else {
		None
	};
	Ok(OptionCursor {
		bitmap: BitmapCursor::new(bitmap, 0..count),
		inner,
		some_total: some_count,
	})
}

#[allow(private_interfaces)]
impl<T: BinSerialize> SequenceColumnExt<Option<T>> for ColumnarOptionAlgorithm {
	type Cursor<'a> =
		OptionCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>;
	type ParCursor<'a> = OptionCursor<
		'a,
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>,
	>;
	type Direct = OptionDirect<T>;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const HAS_PARALLEL_COLUMN_DECODE: bool =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::HAS_PARALLEL_COLUMN_DECODE;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		open_option_cursor::<T, _>(reader, count, T::SequenceAlgorithm::open_cursor)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		open_option_cursor::<T, _>(
			reader,
			count,
			T::SequenceAlgorithm::open_par_cursor,
		)
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, _, total) =
			read_tags::<(), T>(reader, count, std::any::type_name::<Option<T>>())?;
		let selected = if range.len() == 1 && !read_bit_at(bitmap, range.start) {
			0..0
		} else {
			bitmap_ones_range(bitmap, count, total, range.clone())
		};
		let some_total = selected.len();
		let inner = if total > 0 {
			let mut inner_reader = reader.enter_nested()?;
			open_inner_range::<T>(&mut inner_reader, total, selected)?
		} else {
			None
		};
		Ok(OptionCursor {
			bitmap: BitmapCursor::new(bitmap, range),
			inner,
			some_total,
		})
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Option<T::DeserTarget>>> {
		if const { !T::SequenceAlgorithm::HAS_PARALLEL_COLUMN_DECODE }
			|| !crate::api::can_parallelize_bytes(reader.remaining())
		{
			return stream_column_par::<Option<T>, Self>(reader, count);
		}
		open_option_cursor::<T, _>(reader, count, par_deque::<T>)?
			.take_items(count, reader)
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		if const { OptionDirect::<T>::LAYOUT.supported() } {
			serialize_direct::<Option<T>, OptionDirect<T>, _>(
				values, count, false, buffer,
			);
			return;
		}
		if count == 0 {
			return;
		}
		let bitmap_start = buffer.len();
		write_bitmask_iter(values.clone().map(Option::is_some), count, buffer);
		let some_count = count_bitmap_ones(&buffer[bitmap_start..], count);
		if some_count > 0 {
			T::SequenceAlgorithm::serialize_column(
				values.filter_map(Option::as_ref),
				some_count,
				buffer,
			);
		}
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let some_count = values.clone().filter(|opt| opt.is_some()).count();
		let payload_len = if some_count > 0 {
			T::SequenceAlgorithm::column_serialized_len(
				values.filter_map(Option::as_ref),
				some_count,
			)
		} else {
			0
		};
		count.div_ceil(8) + payload_len
	}

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		let (_, _, some_count) =
			read_tags::<(), T>(reader, count, std::any::type_name::<Option<T>>())?;
		if some_count > 0 {
			let mut inner_reader = reader.enter_nested()?;
			T::SequenceAlgorithm::skip_column(&mut inner_reader, some_count)?;
		}
		Ok(())
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count.div_ceil(8))
	}

	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		let bitmap_len = count.div_ceil(8);
		let some_count = values.clone().filter(|opt| opt.is_some()).count();
		if some_count == 0 {
			return bitmap_len;
		}
		bitmap_len.saturating_add(T::SequenceAlgorithm::column_size_hint(
			values.filter_map(Option::as_ref),
			some_count,
		))
	}
}

impl<T: BinSerialize> BinarySequenceAlgorithm<Option<T>> for ColumnarOptionAlgorithm {
	fn serialize(values: &[Option<T>], buffer: &mut Vec<u8>) {
		let count = values.len();
		// With no payload, the presence bitmap is the complete column.
		if const { T::WIRE_WIDTH.is_zero() } {
			buffer.reserve(serialized_len_prefix(count) + count.div_ceil(8));
			write_len(buffer, count);
			buffer.extend(super::fixed::packed_bits(values, Option::is_some));
			return;
		}
		if const { OptionDirect::<T>::LAYOUT.supported() } {
			serialize_direct::<Option<T>, OptionDirect<T>, _>(
				values.iter(),
				count,
				true,
				buffer,
			);
			return;
		}
		let prefix = serialized_len_prefix(count);
		let min_needed = prefix.saturating_add(count.div_ceil(8));
		if buffer.capacity() - buffer.len() < min_needed {
			let hint = <Self as SequenceColumnExt<Option<T>>>::column_size_hint(
				values.iter(),
				count,
			);
			buffer.reserve(prefix.saturating_add(hint));
		}
		write_len(buffer, count);
		<Self as SequenceColumnExt<Option<T>>>::serialize_column(
			values.iter(),
			count,
			buffer,
		);
	}
}

// ---------------------------------------------------------------------------
// ColumnarResultAlgorithm
// ---------------------------------------------------------------------------

/// Columnar sequence algorithm for `Vec<Result<T, E>>` and `Result<T, E>` columns.
pub struct ColumnarResultAlgorithm;

impl sealed::Sealed for ColumnarResultAlgorithm {}

/// Unified cursor for `Result<T, E>` columns (both validated and splittable).
#[doc(hidden)]
pub struct ResultCursor<'a, OkC, ErrC> {
	bitmap: BitmapCursor<'a>,
	ok: Option<OkC>,
	err: Option<ErrC>,
	ok_total: usize,
	err_total: usize,
}

impl<OkC: ColumnCursor, ErrC: ColumnCursor> ColumnCursor
	for ResultCursor<'_, OkC, ErrC>
{
	type Item = Result<OkC::Item, ErrC::Item>;

	#[inline(always)]
	fn next_item(
		&mut self,
		budget: &mut BinReader<'_>,
	) -> BinResult<Result<OkC::Item, ErrC::Item>> {
		if self.bitmap.next_bit()? {
			let err = self.err.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Err(err.next_item(budget)?))
		} else {
			let ok = self.ok.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Ok(ok.next_item(budget)?))
		}
	}
}

impl<'a, OkP: ParColumnCursor, ErrP: ParColumnCursor> ParColumnCursor
	for ResultCursor<'a, OkP, ErrP>
{
	type Cursor = ResultCursor<'a, OkP::Cursor, ErrP::Cursor>;

	#[inline]
	fn split_at(self, mid: usize, budget: &BinReader<'_>) -> BinResult<(Self, Self)> {
		let (left_bm, right_bm) = self.bitmap.split_at(mid, budget)?;
		let left_err = left_bm.count_ones();
		let left_ok = mid - left_err;
		let right_err = self.err_total - left_err;
		let right_ok = self.ok_total - left_ok;
		let (left_ok_c, right_ok_c) =
			split_optional_cursor(self.ok, left_ok, right_ok, budget)?;
		let (left_err_c, right_err_c) =
			split_optional_cursor(self.err, left_err, right_err, budget)?;
		Ok((
			Self {
				bitmap: left_bm,
				ok: left_ok_c,
				err: left_err_c,
				ok_total: left_ok,
				err_total: left_err,
			},
			Self {
				bitmap: right_bm,
				ok: right_ok_c,
				err: right_err_c,
				ok_total: right_ok,
				err_total: right_err,
			},
		))
	}

	#[inline]
	fn into_cursor(self) -> BinResult<Self::Cursor> {
		Ok(ResultCursor {
			bitmap: self.bitmap,
			ok: self.ok.map(ParColumnCursor::into_cursor).transpose()?,
			err: self.err.map(ParColumnCursor::into_cursor).transpose()?,
			ok_total: self.ok_total,
			err_total: self.err_total,
		})
	}
}

#[inline]
fn open_result_cursor<'a, T: BinSerialize, E: BinSerialize, OkC, ErrC>(
	reader: &mut BinReader<'a>,
	count: usize,
	open_ok: impl FnOnce(&mut BinReader<'a>, usize) -> BinResult<OkC>,
	open_err: impl FnOnce(&mut BinReader<'a>, usize) -> BinResult<ErrC>,
) -> BinResult<ResultCursor<'a, OkC, ErrC>> {
	let (bitmap, ok_count, err_count) =
		read_tags::<T, E>(reader, count, std::any::type_name::<Result<T, E>>())?;
	let (ok, err) = if ok_count > 0 || err_count > 0 {
		let mut inner_reader = reader.enter_nested()?;
		let ok = (ok_count > 0)
			.then(|| open_ok(&mut inner_reader, ok_count))
			.transpose()?;
		let err = (err_count > 0)
			.then(|| open_err(&mut inner_reader, err_count))
			.transpose()?;
		(ok, err)
	} else {
		(None, None)
	};
	Ok(ResultCursor {
		bitmap: BitmapCursor::new(bitmap, 0..count),
		ok,
		err,
		ok_total: ok_count,
		err_total: err_count,
	})
}

#[allow(private_interfaces)]
impl<T: BinSerialize, E: BinSerialize> SequenceColumnExt<Result<T, E>>
	for ColumnarResultAlgorithm
{
	type Cursor<'a> = ResultCursor<
		'a,
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>,
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::Cursor<'a>,
	>;
	type ParCursor<'a> = ResultCursor<
		'a,
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>,
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::ParCursor<'a>,
	>;
	type Direct = Fallback;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const HAS_PARALLEL_COLUMN_DECODE: bool =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::HAS_PARALLEL_COLUMN_DECODE
			|| <E::SequenceAlgorithm as SequenceColumnExt<E>>::HAS_PARALLEL_COLUMN_DECODE;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		open_result_cursor::<T, E, _, _>(
			reader,
			count,
			T::SequenceAlgorithm::open_cursor,
			E::SequenceAlgorithm::open_cursor,
		)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		open_result_cursor::<T, E, _, _>(
			reader,
			count,
			T::SequenceAlgorithm::open_par_cursor,
			E::SequenceAlgorithm::open_par_cursor,
		)
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, ok_count, err_count) =
			read_tags::<T, E>(reader, count, std::any::type_name::<Result<T, E>>())?;
		let err_range = bitmap_ones_range(bitmap, count, err_count, range.clone());
		let ok_range = range.start - err_range.start..range.end - err_range.end;
		let ok_total = ok_range.len();
		let err_total = err_range.len();
		let (ok, err) = if ok_count > 0 || err_count > 0 {
			let mut inner_reader = reader.enter_nested()?;
			let ok = open_inner_range::<T>(&mut inner_reader, ok_count, ok_range)?;
			let err = open_inner_range::<E>(&mut inner_reader, err_count, err_range)?;
			(ok, err)
		} else {
			(None, None)
		};
		Ok(ResultCursor {
			bitmap: BitmapCursor::new(bitmap, range),
			ok,
			err,
			ok_total,
			err_total,
		})
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
		if const {
			!T::SequenceAlgorithm::HAS_PARALLEL_COLUMN_DECODE
				&& !E::SequenceAlgorithm::HAS_PARALLEL_COLUMN_DECODE
		} || !crate::api::can_parallelize_bytes(reader.remaining())
		{
			return stream_column_par::<Result<T, E>, Self>(reader, count);
		}
		open_result_cursor::<T, E, _, _>(
			reader,
			count,
			par_deque::<T>,
			par_deque::<E>,
		)?
		.take_items(count, reader)
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Result<T, E>: 'a,
		I: Iterator<Item = &'a Result<T, E>> + Clone,
	{
		if count == 0 {
			return;
		}
		let bitmap_start = buffer.len();
		write_bitmask_iter(values.clone().map(Result::is_err), count, buffer);
		let err_count = count_bitmap_ones(&buffer[bitmap_start..], count);
		let ok_count = count - err_count;
		if ok_count > 0 {
			T::SequenceAlgorithm::serialize_column(
				values.clone().filter_map(|r| r.as_ref().ok()),
				ok_count,
				buffer,
			);
		}
		if err_count > 0 {
			E::SequenceAlgorithm::serialize_column(
				values.filter_map(|r| r.as_ref().err()),
				err_count,
				buffer,
			);
		}
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		Result<T, E>: 'a,
		I: Iterator<Item = &'a Result<T, E>> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let err_count = values.clone().filter(|r| r.is_err()).count();
		let ok_count = count - err_count;
		let ok_len = if ok_count > 0 {
			T::SequenceAlgorithm::column_serialized_len(
				values.clone().filter_map(|r| r.as_ref().ok()),
				ok_count,
			)
		} else {
			0
		};
		let err_len = if err_count > 0 {
			E::SequenceAlgorithm::column_serialized_len(
				values.filter_map(|r| r.as_ref().err()),
				err_count,
			)
		} else {
			0
		};
		count.div_ceil(8) + ok_len + err_len
	}

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		let (_, ok_count, err_count) =
			read_tags::<T, E>(reader, count, std::any::type_name::<Result<T, E>>())?;
		if ok_count > 0 || err_count > 0 {
			let mut inner_reader = reader.enter_nested()?;
			if ok_count > 0 {
				T::SequenceAlgorithm::skip_column(&mut inner_reader, ok_count)?;
			}
			if err_count > 0 {
				E::SequenceAlgorithm::skip_column(&mut inner_reader, err_count)?;
			}
		}
		Ok(())
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count.div_ceil(8))
	}
}

impl<T: BinSerialize, E: BinSerialize> BinarySequenceAlgorithm<Result<T, E>>
	for ColumnarResultAlgorithm
{
	fn serialize(values: &[Result<T, E>], buffer: &mut Vec<u8>) {
		buffer.reserve(
			serialized_len_prefix(values.len())
				.saturating_add(values.len().div_ceil(8)),
		);
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<Result<T, E>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}

// ---------------------------------------------------------------------------
// Shared runtime enum tag-column helpers & UnitEnumSequenceAlgorithm
// ---------------------------------------------------------------------------

#[inline(always)]
fn read_tag_from_slice(bytes: &mut &[u8], all_1byte: bool) -> BinResult<u32> {
	if all_1byte {
		let Some((&b, tail)) = bytes.split_first() else {
			return Err(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			});
		};
		*bytes = tail;
		Ok(u32::from(b))
	} else {
		let mut reader = BinReader::new(bytes);
		let tag = read_varint_u32(&mut reader)?;
		*bytes = reader.rest();
		Ok(tag)
	}
}

/// Iterator over a validated enum tag column (`1`-byte fast path or QUIC varints).
#[doc(hidden)]
pub struct EnumTagIter<'a, const ALL_1BYTE: bool> {
	bytes: &'a [u8],
	remaining: usize,
}

impl<'a, const ALL_1BYTE: bool> EnumTagIter<'a, ALL_1BYTE> {
	#[inline(always)]
	pub fn new(bytes: &'a [u8], count: usize) -> Self {
		Self {
			bytes,
			remaining: count,
		}
	}

	#[inline(always)]
	pub fn next_tag(&mut self) -> BinResult<Option<u32>> {
		if self.remaining == 0 {
			return Ok(None);
		}
		self.remaining -= 1;
		read_tag_from_slice(&mut self.bytes, ALL_1BYTE).map(Some)
	}
}

#[cold]
#[inline(never)]
fn diagnose_invalid_1byte_tag(
	slice: &[u8],
	count: usize,
	type_name: &'static str,
	map_tag: impl Fn(u32) -> Option<usize>,
) -> BinError {
	let mut reader = BinReader::new(slice);
	for _ in 0..count {
		match read_varint_u32(&mut reader) {
			Ok(tag) => {
				if map_tag(tag).is_none() {
					return BinError::InvalidEnumTag { type_name, tag };
				}
			}
			Err(err) => return err,
		}
	}
	BinError::InvalidEnumTag { type_name, tag: 0 }
}

/// Reads and validates `count` enum discriminant tags from `reader`, returning
/// the raw tag byte slice and per-variant counts.
#[doc(hidden)]
#[inline]
pub fn read_enum_tags_and_tally<'a, const V: usize, const ALL_1BYTE: bool>(
	reader: &mut BinReader<'a>,
	count: usize,
	type_name: &'static str,
	map_tag: impl Fn(u32) -> Option<usize>,
) -> BinResult<(&'a [u8], [usize; V])> {
	let bytes = reader.rest();
	ensure_len_at(bytes, 0, count)?;
	let mut counts = [0usize; V];
	if ALL_1BYTE {
		for &b in &bytes[..count] {
			if b >= 0x40 {
				return Err(diagnose_invalid_1byte_tag(
					bytes, count, type_name, map_tag,
				));
			}
			let Some(idx) = map_tag(u32::from(b)) else {
				return Err(BinError::InvalidEnumTag {
					type_name,
					tag: u32::from(b),
				});
			};
			counts[idx] += 1;
		}
		return Ok((reader.read_exact(count)?, counts));
	}
	let mut tags = BinReader::new(bytes);
	for _ in 0..count {
		let tag = read_varint_u32(&mut tags)?;
		let Some(idx) = map_tag(tag) else {
			return Err(BinError::InvalidEnumTag { type_name, tag });
		};
		counts[idx] += 1;
	}
	Ok((reader.read_exact(bytes.len() - tags.remaining())?, counts))
}

/// Stable columnar sequence algorithm for unit-only derived enums.
pub struct UnitEnumSequenceAlgorithm;

impl sealed::Sealed for UnitEnumSequenceAlgorithm {}

#[inline]
fn invalid_unit_enum_tag<T: UnitEnumColumn>(tag: u32) -> BinError {
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag,
	}
}

#[inline]
fn validate_unit_enum_tags<T: UnitEnumColumn>(
	slice: &[u8],
	count: usize,
) -> BinResult<usize> {
	if count == 0 {
		return Ok(0);
	}
	ensure_len_at(slice, 0, count)?;
	if T::ALL_TAGS_1BYTE {
		let bytes = &slice[..count];
		let invalid = if T::DENSE_TAGS {
			bytes.iter().fold(0u8, |acc, &b| acc.max(b)) > T::MAX_TAG as u8
		} else {
			bytes
				.iter()
				.any(|&b| b >= 0x40 || T::from_wire_tag(u32::from(b)).is_none())
		};
		if invalid {
			return Err(diagnose_invalid_1byte_tag(
				slice,
				count,
				std::any::type_name::<T>(),
				|tag| T::from_wire_tag(tag).map(|_| 0),
			));
		}
		return Ok(count);
	}
	let mut tags = BinReader::new(slice);
	for _ in 0..count {
		let tag = read_varint_u32(&mut tags)?;
		if T::from_wire_tag(tag).is_none() {
			return Err(invalid_unit_enum_tag::<T>(tag));
		}
	}
	Ok(slice.len() - tags.remaining())
}

#[doc(hidden)]
pub struct UnitEnumDirect<T: UnitEnumColumn> {
	extra_bytes: usize,
	_marker: PhantomData<fn() -> T>,
}

impl<T: UnitEnumColumn> Default for UnitEnumDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			extra_bytes: 0,
			_marker: PhantomData,
		}
	}
}

impl<T: UnitEnumColumn> DirectEncode<T> for UnitEnumDirect<T> {
	type Writer<'a> = SliceWriter<'a>;
	const LAYOUT: DirectLayout = if T::ALL_TAGS_1BYTE {
		DirectLayout::Fixed
	} else {
		DirectLayout::Measured
	};

	#[inline(always)]
	fn measure(&mut self, value: &T) {
		if !T::ALL_TAGS_1BYTE {
			let tag = value.to_wire_tag();
			if tag > 0x3f {
				self.extra_bytes += serialized_varint_u64_len(u64::from(tag)) - 1;
			}
		}
	}

	#[inline(always)]
	fn measured_len(&self, count: usize) -> usize {
		if T::ALL_TAGS_1BYTE {
			count
		} else {
			count + self.extra_bytes
		}
	}

	#[inline(always)]
	fn init_writer<'a>(
		&self,
		dst: OutputRegion<'a>,
		_count: usize,
	) -> SliceWriter<'a> {
		dst.into_writer()
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut SliceWriter<'_>,
		values: impl Iterator<Item = &'a T> + Clone,
		tile_len: usize,
	) where
		T: 'a,
	{
		if T::ALL_TAGS_1BYTE {
			let dst = writer.next_slice_mut(tile_len);
			for (slot, value) in dst.iter_mut().zip(values) {
				*slot = value.to_wire_tag() as u8;
			}
		} else {
			for v in values {
				writer.write_quic_len(v.to_wire_tag() as usize);
			}
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut SliceWriter<'_>, value: &T) {
		if T::ALL_TAGS_1BYTE {
			writer.write_u8(value.to_wire_tag() as u8);
		} else {
			writer.write_quic_len(value.to_wire_tag() as usize);
		}
	}
}

/// Validated unit-enum column cursor storing exact tag bytes.
#[doc(hidden)]
pub struct UnitEnumCursor<'a, T> {
	tags: &'a [u8],
	all_1byte: bool,
	_marker: PhantomData<fn() -> T>,
}

impl<T: UnitEnumColumn> ColumnCursor for UnitEnumCursor<'_, T> {
	type Item = T;

	#[inline(always)]
	fn next_item(&mut self, _budget: &mut BinReader<'_>) -> BinResult<T> {
		let tag = read_tag_from_slice(&mut self.tags, self.all_1byte)?;
		T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))
	}

	#[inline]
	fn take_items(
		&mut self,
		count: usize,
		budget: &mut BinReader<'_>,
	) -> BinResult<Vec<T>> {
		if self.all_1byte {
			let Some((bytes, tail)) = self.tags.split_at_checked(count) else {
				return Err(BinError::UnexpectedEof {
					needed: count,
					remaining: self.tags.len(),
				});
			};
			self.tags = tail;
			if T::ALL_TAGS_1BYTE && T::DENSE_TAGS {
				let mut out = budget.alloc_vec_mut(count)?;
				let max_tag = T::MAX_TAG as u8;
				// Every byte is validated `<= max_tag`; clamping lets LLVM prove
				// `None` unreachable and auto-vectorize `extend()`.
				out.extend(bytes.iter().map(|&b| {
					match T::from_wire_tag(u32::from(b.min(max_tag))) {
						Some(val) => val,
						None => unreachable!(),
					}
				}));
				return Ok(out);
			}
			return budget.collect_rows(count, |row, _| {
				let tag = u32::from(bytes[row]);
				T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))
			});
		}
		collect_cursor(self, count, budget)
	}
}

impl<T: UnitEnumColumn> ParColumnCursor for UnitEnumCursor<'_, T> {
	type Cursor = Self;

	#[inline]
	fn split_at(
		self,
		mid: usize,
		_budget: &BinReader<'_>,
	) -> BinResult<(Self, Self)> {
		let (left, right) = if self.all_1byte {
			self.tags
				.split_at_checked(mid)
				.ok_or(BinError::UnexpectedEof {
					needed: mid,
					remaining: self.tags.len(),
				})?
		} else {
			let mut reader = BinReader::new(self.tags);
			for _ in 0..mid {
				let _ = read_varint_u32(&mut reader)?;
			}
			let split_pos = self.tags.len() - reader.remaining();
			(&self.tags[..split_pos], &self.tags[split_pos..])
		};
		Ok((
			Self {
				tags: left,
				all_1byte: self.all_1byte,
				_marker: PhantomData,
			},
			Self {
				tags: right,
				all_1byte: self.all_1byte,
				_marker: PhantomData,
			},
		))
	}

	#[inline(always)]
	fn into_cursor(self) -> BinResult<Self> {
		Ok(self)
	}
}

#[allow(private_interfaces)]
impl<T: UnitEnumColumn> SequenceColumnExt<T> for UnitEnumSequenceAlgorithm {
	type Cursor<'a> = UnitEnumCursor<'a, T>;
	type ParCursor<'a> = UnitEnumCursor<'a, T>;
	type Direct = UnitEnumDirect<T>;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let len = validate_unit_enum_tags::<T>(reader.rest(), count)?;
		Ok(UnitEnumCursor {
			tags: reader.read_exact(len)?,
			all_1byte: T::ALL_TAGS_1BYTE || len == count,
			_marker: PhantomData,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		Self::open_cursor(reader, count)
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let cursor = Self::open_cursor(reader, count)?;
		split_par_cursor_range(cursor, reader, count, range)
	}

	#[inline]
	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		serialize_direct::<T, UnitEnumDirect<T>, _>(values, count, false, buffer);
	}

	#[inline]
	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if T::ALL_TAGS_1BYTE {
			count
		} else {
			values
				.map(|v| serialized_varint_u64_len(u64::from(v.to_wire_tag())))
				.sum()
		}
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count)
	}

	#[inline]
	fn column_size_hint<'a, I>(values: I, count: usize) -> usize
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		Self::column_serialized_len(values, count)
	}

	fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
		let len = validate_unit_enum_tags::<T>(reader.rest(), count)?;
		reader.skip(len)
	}
}

impl<T: UnitEnumColumn> BinarySequenceAlgorithm<T> for UnitEnumSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		serialize_direct::<T, UnitEnumDirect<T>, _>(
			values.iter(),
			values.len(),
			true,
			buffer,
		);
	}
}
