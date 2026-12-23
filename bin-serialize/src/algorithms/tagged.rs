//! Tag- and bitmap-dispatched columnar algorithms (`Option`, `Result`, and unit enums).

use std::marker::PhantomData;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor,
	SequenceColumnExt, UnitEnumColumn, collect_cursor, sealed,
};
use crate::direct::{
	DirectEncode, DirectLayout, Fallback, Finish, OptionWriter, OutputRegion,
	SliceWriter, append_reserved_vec,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	bounded_capacity_for, ensure_len_at, read_varint_u32,
	read_varint_u32_at_with_prefix_len, serialized_len_prefix,
	serialized_varint_u64_len, write_len, write_varint_u64,
};
use crate::reader::BinReader;

use super::ScanningSequenceAlgorithm;
use super::fixed::{
	BitmapCursor, BitmapSetBitScanner, count_bitmap_ones, read_bit_at,
	write_bitmask_iter,
};

#[inline]
fn split_optional_cursor<P: ParColumnCursor>(
	cursor: Option<P>,
	left_count: usize,
	right_count: usize,
	total: usize,
) -> BinResult<(Option<P>, Option<P>)> {
	if left_count == 0 {
		Ok((None, cursor))
	} else if right_count == 0 {
		Ok((cursor, None))
	} else {
		let c = cursor.ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		let (l, r) = c.split_at(left_count, total)?;
		Ok((Some(l), Some(r)))
	}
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
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT.byte_aligned() {
			DirectLayout::Optional
		} else {
			DirectLayout::Fallback
		};

	#[inline(always)]
	fn measure(&mut self, value: &Option<T>) {
		type Inner<T> = <<T as BinSerialize>::SequenceAlgorithm as SequenceColumnExt<T>>::Direct;
		if Inner::<T>::LAYOUT.needs_measure() {
			if let Some(inner) = value {
				self.some_count += 1;
				self.inner.measure(inner);
			}
		} else {
			self.some_count += usize::from(value.is_some());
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
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, count: usize) -> Self::Writer<'a> {
		let (bitmap_dst, inner_dst) = dst.split(count.div_ceil(8));
		let inner = if self.some_count == 0 {
			Default::default()
		} else {
			self.inner.init_writer(inner_dst, self.some_count)
		};
		OptionWriter {
			bitmap: bitmap_dst.into_writer(),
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
		type Inner<T> = <<T as BinSerialize>::SequenceAlgorithm as SequenceColumnExt<T>>::Direct;
		let mut pack_byte = |bits: usize| -> u8 {
			let mut byte = 0u8;
			for bit in 0..bits {
				if let Some(Some(inner)) = values.next() {
					byte |= 1u8 << bit;
					Inner::<T>::write_one(&mut writer.inner, inner);
				}
			}
			byte
		};
		if tile_len == 64 {
			let mut mask_bytes = [0u8; 8];
			for slot in &mut mask_bytes {
				*slot = pack_byte(8);
			}
			writer.bitmap.write_fixed(mask_bytes);
		} else {
			for _ in 0..(tile_len / 8) {
				writer.bitmap.write_u8(pack_byte(8));
			}
			let rem = tile_len % 8;
			if rem > 0 {
				writer.bitmap.write_u8(pack_byte(rem));
			}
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

impl<C: ColumnCursor> ColumnCursor for OptionCursor<'_, C> {
	type Item = Option<C::Item>;

	#[inline(always)]
	fn next_item(&mut self) -> BinResult<Option<C::Item>> {
		if self.bitmap.next_bit()? {
			let inner = self.inner.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Some(inner.next_item()?))
		} else {
			Ok(None)
		}
	}
}

impl<'a, P: ParColumnCursor> ParColumnCursor for OptionCursor<'a, P> {
	type Cursor = OptionCursor<'a, P::Cursor>;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let left_some = self.bitmap.count_ones_prefix(mid)?;
		let right_some = self.some_total.saturating_sub(left_some);
		let (left_bm, right_bm) = self.bitmap.split_bits(mid)?;
		let (left_inner, right_inner) =
			split_optional_cursor(self.inner, left_some, right_some, self.some_total)?;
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
	let (bitmap, some_count) = read_option_bitmap::<T>(reader, count)?;
	let inner = (some_count > 0)
		.then(|| open_inner(reader, some_count))
		.transpose()?;
	Ok(OptionCursor {
		bitmap: BitmapCursor::new(bitmap),
		inner,
		some_total: some_count,
	})
}

#[allow(private_interfaces)]
impl<T: BinSerialize> SequenceColumnExt<Option<T>> for ColumnarOptionAlgorithm {
	type Cursor<'a> =
		OptionCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>;
	type ParCursor<'a> =
		OptionCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>>;
	type Direct = OptionDirect<T>;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		open_option_cursor::<T, _>(
			reader,
			count,
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor,
		)
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		open_option_cursor::<T, _>(
			reader,
			count,
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor,
		)
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, total) = read_option_bitmap::<T>(reader, count)?;
		let selected = count_bitmap_ones(bitmap, range.start)
			..count_bitmap_ones(bitmap, range.end);
		let some_total = selected.len();
		let inner = (total > 0)
			.then(|| {
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader, total, selected,
				)
			})
			.transpose()?;
		Ok(OptionCursor {
			bitmap: BitmapCursor::new(bitmap).split_bits(range.start)?.1,
			inner,
			some_total,
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Option<T>: 'a,
		I: Iterator<Item = &'a Option<T>> + Clone,
	{
		if count == 0 {
			return;
		}
		let bitmap_start = buffer.len();
		write_bitmask_iter(values.clone().map(Option::is_some), count, buffer);
		let some_count = count_bitmap_ones(&buffer[bitmap_start..], count);
		if some_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::serialize_column(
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
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len(
				values.filter_map(Option::as_ref),
				some_count,
			)
		} else {
			0
		};
		count.div_ceil(8) + payload_len
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		if count == 0 {
			return Ok(0);
		}
		let some_count = count_bitmap_ones(&bytes[offset..offset + bitmap_len], count);
		let payload_offset = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		let payload_len = if some_count > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
				bytes,
				payload_offset,
				some_count,
			)?
		} else {
			0
		};
		bitmap_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Option<T::DeserTarget>>> {
		deserialize_option_column_with::<T>(reader, count, false)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Option<T::DeserTarget>>> {
		deserialize_option_column_with::<T>(reader, count, true)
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
		bitmap_len.saturating_add(
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_size_hint(
				values.filter_map(Option::as_ref),
				some_count,
			),
		)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Option<T::DeserTarget>> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		let bitmap = &bytes[offset..offset + bitmap_len];
		if !read_bit_at(bitmap, index) {
			return Ok(None);
		}
		let some_rank = count_bitmap_ones(bitmap, index);
		let some_count = count_bitmap_ones(bitmap, count);
		let payload_offset = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_element(
			bytes,
			payload_offset,
			some_count,
			some_rank,
		)
		.map(Some)
	}

	fn deserialize_column_element_with_len(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<(Option<T::DeserTarget>, usize)> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		let bitmap = &bytes[offset..offset + bitmap_len];
		let some_count = count_bitmap_ones(bitmap, count);
		let payload_offset = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		let (elem, payload_len) = if !read_bit_at(bitmap, index) {
			let len = if some_count > 0 {
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
					bytes,
					payload_offset,
					some_count,
				)?
			} else {
				0
			};
			(None, len)
		} else {
			let some_rank = count_bitmap_ones(bitmap, index);
			let (v, len) = <T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_element_with_len(
				bytes,
				payload_offset,
				some_count,
				some_rank,
			)?;
			(Some(v), len)
		};
		let total = bitmap_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))?;
		Ok((elem, total))
	}
}

impl<T: BinSerialize> BinarySequenceAlgorithm<Option<T>> for ColumnarOptionAlgorithm {
	fn serialize(values: &[Option<T>], buffer: &mut Vec<u8>) {
		let count = values.len();
		if count == 0 {
			write_len(buffer, 0);
			return;
		}
		if const { OptionDirect::<T>::LAYOUT.supported() } {
			let mut measure = OptionDirect::<T>::default();
			for item in values {
				measure.measure(item);
			}
			let total = measure.measured_len(count);
			buffer.reserve(serialized_len_prefix(count) + total);
			write_len(buffer, count);
			append_reserved_vec(buffer, total, |region| {
				let mut writer = measure.init_writer(region, count);
				for chunk in values.chunks(64) {
					OptionDirect::<T>::write_tile(&mut writer, chunk.iter(), chunk.len());
				}
				writer.finish();
			});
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

fn read_option_bitmap<'a, T: BinSerialize>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize)> {
	let bitmap = reader.read_exact(count.div_ceil(8))?;
	if count == 0 {
		return Ok((bitmap, 0));
	}
	let some_count = count_bitmap_ones(bitmap, count);
	if some_count > 0
		&& let Some(min_bytes) =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::min_column_bytes(
				some_count,
			) && min_bytes > reader.remaining()
	{
		return Err(BinError::UnexpectedEof {
			needed: min_bytes,
			remaining: reader.remaining(),
		});
	}
	Ok((bitmap, some_count))
}

fn deserialize_option_column_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
) -> BinResult<Vec<Option<T::DeserTarget>>> {
	let (bitmap, some_count) = read_option_bitmap::<T>(reader, count)?;
	if count == 0 {
		return Ok(Vec::new());
	}
	if some_count == 0 {
		let mut out = Vec::with_capacity(count);
		out.resize_with(count, || None);
		return Ok(out);
	}
	// Open and validate the inner cursor before allocating `count` slots.
	let mut inner = if use_par {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor(
			reader, some_count,
		)?
		.into_cursor()?
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
			reader, some_count,
		)?
	};
	let mut out: Vec<Option<T::DeserTarget>> = Vec::with_capacity(count);
	out.resize_with(count, || None);
	let mut scanner = BitmapSetBitScanner::new(bitmap, count);
	let out_slice = out.as_mut_slice();
	for _ in 0..some_count {
		let val = inner.next_item()?;
		let Some(row) = scanner.next_set_bit() else {
			return Err(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			});
		};
		let Some(slot) = out_slice.get_mut(row) else {
			return Err(BinError::IndexOutOfBounds {
				index: row,
				len: count,
			});
		};
		*slot = Some(val);
	}
	Ok(out)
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
	fn next_item(&mut self) -> BinResult<Result<OkC::Item, ErrC::Item>> {
		if self.bitmap.next_bit()? {
			let err = self.err.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Err(err.next_item()?))
		} else {
			let ok = self.ok.as_mut().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			Ok(Ok(ok.next_item()?))
		}
	}
}

impl<'a, OkP: ParColumnCursor, ErrP: ParColumnCursor> ParColumnCursor
	for ResultCursor<'a, OkP, ErrP>
{
	type Cursor = ResultCursor<'a, OkP::Cursor, ErrP::Cursor>;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let left_err = self.bitmap.count_ones_prefix(mid)?;
		let left_ok = mid.saturating_sub(left_err);
		let right_err = self.err_total.saturating_sub(left_err);
		let right_ok = self.ok_total.saturating_sub(left_ok);
		let (left_bm, right_bm) = self.bitmap.split_bits(mid)?;
		let (left_ok_c, right_ok_c) =
			split_optional_cursor(self.ok, left_ok, right_ok, self.ok_total)?;
		let (left_err_c, right_err_c) =
			split_optional_cursor(self.err, left_err, right_err, self.err_total)?;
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

fn read_result_bitmap<'a, T: BinSerialize, E: BinSerialize>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize, usize)> {
	let bitmap = reader.read_exact(count.div_ceil(8))?;
	if count == 0 {
		return Ok((bitmap, 0, 0));
	}
	let err_count = count_bitmap_ones(bitmap, count);
	let ok_count = count - err_count;
	let min_ok = if ok_count > 0 {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::min_column_bytes(ok_count)
			.ok_or(BinError::LengthOverflow(ok_count as u64))?
	} else {
		0
	};
	let min_err = if err_count > 0 {
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::min_column_bytes(err_count)
			.ok_or(BinError::LengthOverflow(err_count as u64))?
	} else {
		0
	};
	let min_payload = min_ok
		.checked_add(min_err)
		.ok_or(BinError::LengthOverflow(min_err as u64))?;
	if min_payload > reader.remaining() {
		return Err(BinError::UnexpectedEof {
			needed: min_payload,
			remaining: reader.remaining(),
		});
	}
	Ok((bitmap, ok_count, err_count))
}

#[inline]
fn open_result_cursor<'a, T: BinSerialize, E: BinSerialize, OkC, ErrC>(
	reader: &mut BinReader<'a>,
	count: usize,
	open_ok: impl FnOnce(&mut BinReader<'a>, usize) -> BinResult<OkC>,
	open_err: impl FnOnce(&mut BinReader<'a>, usize) -> BinResult<ErrC>,
) -> BinResult<ResultCursor<'a, OkC, ErrC>> {
	let (bitmap, ok_count, err_count) = read_result_bitmap::<T, E>(reader, count)?;
	let ok = (ok_count > 0)
		.then(|| open_ok(reader, ok_count))
		.transpose()?;
	let err = (err_count > 0)
		.then(|| open_err(reader, err_count))
		.transpose()?;
	Ok(ResultCursor {
		bitmap: BitmapCursor::new(bitmap),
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

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		open_result_cursor::<T, E, _, _>(
			reader,
			count,
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor,
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_cursor,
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
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor,
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_par_cursor,
		)
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, ok_count, err_count) = read_result_bitmap::<T, E>(reader, count)?;
		let err_range = count_bitmap_ones(bitmap, range.start)
			..count_bitmap_ones(bitmap, range.end);
		let ok_range = range.start - err_range.start..range.end - err_range.end;
		let ok_total = ok_range.len();
		let err_total = err_range.len();
		let ok = (ok_count > 0)
			.then(|| {
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader, ok_count, ok_range,
				)
			})
			.transpose()?;
		let err = (err_count > 0)
			.then(|| {
				<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_cursor_range(
					reader, err_count, err_range,
				)
			})
			.transpose()?;
		Ok(ResultCursor {
			bitmap: BitmapCursor::new(bitmap).split_bits(range.start)?.1,
			ok,
			err,
			ok_total,
			err_total,
		})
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
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::serialize_column(
				values.clone().filter_map(|r| r.as_ref().ok()),
				ok_count,
				buffer,
			);
		}
		if err_count > 0 {
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::serialize_column(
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
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len(
				values.clone().filter_map(|r| r.as_ref().ok()),
				ok_count,
			)
		} else {
			0
		};
		let err_len = if err_count > 0 {
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::column_serialized_len(
				values.filter_map(|r| r.as_ref().err()),
				err_count,
			)
		} else {
			0
		};
		count.div_ceil(8) + ok_len + err_len
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		if count == 0 {
			return Ok(0);
		}
		let err_count = count_bitmap_ones(&bytes[offset..offset + bitmap_len], count);
		let ok_count = count - err_count;
		let mut cursor = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		if ok_count > 0 {
			let ok_len =
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
					bytes, cursor, ok_count,
				)?;
			cursor = cursor
				.checked_add(ok_len)
				.ok_or(BinError::LengthOverflow(ok_len as u64))?;
		}
		if err_count > 0 {
			let err_len =
				<E::SequenceAlgorithm as SequenceColumnExt<E>>::column_serialized_len_at(
					bytes, cursor, err_count,
				)?;
			cursor = cursor
				.checked_add(err_len)
				.ok_or(BinError::LengthOverflow(err_len as u64))?;
		}
		Ok(cursor - offset)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
		let mut cursor =
			<Self as SequenceColumnExt<Result<T, E>>>::open_cursor(reader, count)?;
		collect_cursor(&mut cursor, count)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
		let mut cursor =
			<Self as SequenceColumnExt<Result<T, E>>>::open_par_cursor(reader, count)?
				.into_cursor()?;
		collect_cursor(&mut cursor, count)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count.div_ceil(8))
	}

	#[inline]
	fn column_size_hint<'a, I>(_values: I, count: usize) -> usize
	where
		Result<T, E>: 'a,
		I: Iterator<Item = &'a Result<T, E>> + Clone,
	{
		count.div_ceil(8)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Result<T::DeserTarget, E::DeserTarget>> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let bitmap_len = count.div_ceil(8);
		ensure_len_at(bytes, offset, bitmap_len)?;
		let bitmap = &bytes[offset..offset + bitmap_len];
		let is_err = read_bit_at(bitmap, index);
		let err_count = count_bitmap_ones(bitmap, count);
		let ok_count = count - err_count;
		let err_before = count_bitmap_ones(bitmap, index);
		let ok_offset = offset
			.checked_add(bitmap_len)
			.ok_or(BinError::LengthOverflow(bitmap_len as u64))?;
		if !is_err {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_element(
				bytes,
				ok_offset,
				ok_count,
				index - err_before,
			)
			.map(Ok)
		} else {
			let ok_len = if ok_count > 0 {
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
					bytes, ok_offset, ok_count,
				)?
			} else {
				0
			};
			let err_offset = ok_offset
				.checked_add(ok_len)
				.ok_or(BinError::LengthOverflow(ok_len as u64))?;
			<E::SequenceAlgorithm as SequenceColumnExt<E>>::deserialize_column_element(
				bytes, err_offset, err_count, err_before,
			)
			.map(Err)
		}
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
	let start_rest = reader.rest();
	let mut counts = [0usize; V];
	if ALL_1BYTE {
		let bytes = reader.read_exact(count)?;
		for &b in bytes {
			if b >= 0x40 {
				return Err(diagnose_invalid_1byte_tag(
					start_rest, count, type_name, map_tag,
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
		return Ok((bytes, counts));
	}
	for _ in 0..count {
		let tag = read_varint_u32(reader)?;
		let Some(idx) = map_tag(tag) else {
			return Err(BinError::InvalidEnumTag { type_name, tag });
		};
		counts[idx] += 1;
	}
	let consumed = start_rest.len() - reader.remaining();
	Ok((&start_rest[..consumed], counts))
}

/// Scans `count` enum discriminant tags at `offset`, returning
/// `(end_cursor, variant_counts, target_variant_idx, target_rank)`.
#[doc(hidden)]
#[inline]
pub fn scan_enum_tags_at<const V: usize, const ALL_1BYTE: bool>(
	bytes: &[u8],
	offset: usize,
	count: usize,
	target_index: Option<usize>,
	type_name: &'static str,
	map_tag: impl Fn(u32) -> Option<usize>,
) -> BinResult<(usize, [usize; V], usize, usize)> {
	ensure_len_at(bytes, offset, count)?;
	let mut counts = [0usize; V];
	let mut target_vidx = 0usize;
	let mut target_rank = 0usize;
	if ALL_1BYTE {
		let slice = &bytes[offset..offset + count];
		for (i, &b) in slice.iter().enumerate() {
			if b >= 0x40 {
				return Err(diagnose_invalid_1byte_tag(
					&bytes[offset..],
					count,
					type_name,
					map_tag,
				));
			}
			let Some(idx) = map_tag(u32::from(b)) else {
				return Err(BinError::InvalidEnumTag {
					type_name,
					tag: u32::from(b),
				});
			};
			if target_index == Some(i) {
				target_vidx = idx;
				target_rank = counts[idx];
			}
			counts[idx] += 1;
		}
		let cursor = offset
			.checked_add(count)
			.ok_or(BinError::LengthOverflow(count as u64))?;
		return Ok((cursor, counts, target_vidx, target_rank));
	}
	let mut cursor = offset;
	for i in 0..count {
		let (tag, plen) = read_varint_u32_at_with_prefix_len(bytes, cursor)?;
		let Some(idx) = map_tag(tag) else {
			return Err(BinError::InvalidEnumTag { type_name, tag });
		};
		if target_index == Some(i) {
			target_vidx = idx;
			target_rank = counts[idx];
		}
		counts[idx] += 1;
		cursor = cursor
			.checked_add(plen)
			.ok_or(BinError::LengthOverflow(plen as u64))?;
	}
	Ok((cursor, counts, target_vidx, target_rank))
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
	if T::ALL_TAGS_1BYTE {
		ensure_len_at(slice, 0, count)?;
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
	let mut cursor = 0usize;
	for _ in 0..count {
		let (tag, plen) = read_varint_u32_at_with_prefix_len(slice, cursor)?;
		if T::from_wire_tag(tag).is_none() {
			return Err(invalid_unit_enum_tag::<T>(tag));
		}
		cursor = cursor
			.checked_add(plen)
			.ok_or(BinError::LengthOverflow(plen as u64))?;
	}
	Ok(cursor)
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
		DirectLayout::Lengths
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
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, _count: usize) -> SliceWriter<'a> {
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
			writer.write_arrays_iter(tile_len, values, |v| [v.to_wire_tag() as u8]);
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
	fn next_item(&mut self) -> BinResult<T> {
		let tag = read_tag_from_slice(&mut self.tags, self.all_1byte)?;
		T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))
	}
}

impl<T: UnitEnumColumn> ParColumnCursor for UnitEnumCursor<'_, T> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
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

	#[inline]
	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		T: 'a,
		I: Iterator<Item = &'a T> + Clone,
	{
		if count == 0 {
			return;
		}
		if T::ALL_TAGS_1BYTE {
			append_reserved_vec(buffer, count, |region| {
				let mut w = region.into_writer();
				w.write_arrays_iter(count, values, |v| [v.to_wire_tag() as u8]);
				w.finish();
			});
		} else {
			buffer.reserve(count);
			for v in values {
				write_varint_u64(buffer, u64::from(v.to_wire_tag()));
			}
		}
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

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		ensure_len_at(bytes, offset, 0)?;
		validate_unit_enum_tags::<T>(&bytes[offset..], count)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T>> {
		if count == 0 {
			return Ok(Vec::new());
		}
		if T::ALL_TAGS_1BYTE {
			validate_unit_enum_tags::<T>(reader.rest(), count)?;
			let bytes = reader.read_exact(count)?;
			if T::DENSE_TAGS {
				let max_tag = T::MAX_TAG as u8;
				// Every byte is validated `<= max_tag`; clamping lets LLVM prove
				// `None` unreachable and auto-vectorize `collect()`.
				return Ok(bytes
					.iter()
					.map(|&b| match T::from_wire_tag(u32::from(b.min(max_tag))) {
						Some(val) => val,
						None => unreachable!(),
					})
					.collect());
			}
			let mut out = Vec::with_capacity(count);
			for &b in bytes {
				let Some(val) = T::from_wire_tag(u32::from(b)) else {
					return Err(invalid_unit_enum_tag::<T>(u32::from(b)));
				};
				out.push(val);
			}
			return Ok(out);
		}
		let mut out = Vec::with_capacity(bounded_capacity_for::<T>(
			count,
			reader.remaining(),
		));
		for _ in 0..count {
			let tag = read_varint_u32(reader)?;
			out.push(
				T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))?,
			);
		}
		Ok(out)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<T> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		if T::ALL_TAGS_1BYTE {
			ensure_len_at(bytes, offset, count)?;
			let b = bytes[offset + index];
			if b >= 0x40 {
				let (tag, _) =
					read_varint_u32_at_with_prefix_len(bytes, offset + index)?;
				return Err(invalid_unit_enum_tag::<T>(tag));
			}
			return T::from_wire_tag(u32::from(b))
				.ok_or_else(|| invalid_unit_enum_tag::<T>(u32::from(b)));
		}
		let mut cursor = offset;
		for _ in 0..index {
			let (_, prefix_len) = read_varint_u32_at_with_prefix_len(bytes, cursor)?;
			cursor = cursor
				.checked_add(prefix_len)
				.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		}
		let (tag, _) = read_varint_u32_at_with_prefix_len(bytes, cursor)?;
		T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))
	}

	fn deserialize_column_element_with_len(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<(T, usize)> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		if T::ALL_TAGS_1BYTE {
			let elem = <Self as SequenceColumnExt<T>>::deserialize_column_element(
				bytes, offset, count, index,
			)?;
			return Ok((elem, count));
		}
		let mut cursor = offset;
		let mut elem = None;
		for i in 0..count {
			let (tag, prefix_len) = read_varint_u32_at_with_prefix_len(bytes, cursor)?;
			let val =
				T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))?;
			if i == index {
				elem = Some(val);
			}
			cursor = cursor
				.checked_add(prefix_len)
				.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		}
		let elem = elem.ok_or(BinError::IndexOutOfBounds { index, len: count })?;
		Ok((elem, cursor - offset))
	}

	#[inline]
	fn direct_write_slice(writer: &mut SliceWriter<'_>, values: &[T]) {
		if T::ALL_TAGS_1BYTE {
			writer.write_arrays_iter(values.len(), values.iter(), |v| {
				[v.to_wire_tag() as u8]
			});
		} else {
			for v in values {
				writer.write_quic_len(v.to_wire_tag() as usize);
			}
		}
	}
}

impl<T: UnitEnumColumn> BinarySequenceAlgorithm<T> for UnitEnumSequenceAlgorithm {
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		buffer.reserve(Self::serialized_len(values));
		write_len(buffer, values.len());
		if !values.is_empty() {
			<Self as SequenceColumnExt<T>>::serialize_column(
				values.iter(),
				values.len(),
				buffer,
			);
		}
	}
}
