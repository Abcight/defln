use std::ops::Range;

use crate::api::{
	BinSerialize, BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor,
	SequenceColumnExt, sealed,
};
use crate::direct::Fallback;
use crate::error::{BinError, BinResult};
use crate::format::{ensure_len_at, serialized_len_prefix, write_len};
use crate::reader::BinReader;

use super::ScanningSequenceAlgorithm;
use super::bools::{BitmapCursor, count_bitmap_ones, read_bit_at, write_bitmask_iter};

/// Columnar sequence algorithm for `Vec<Result<T, E>>` and `Result<T, E>` columns.
pub struct ColumnarResultAlgorithm;

impl sealed::Sealed for ColumnarResultAlgorithm {}

#[doc(hidden)]
pub struct ResultCursor<'a, OkC, ErrC> {
	bitmap: BitmapCursor<'a>,
	ok: Option<OkC>,
	err: Option<ErrC>,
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

#[doc(hidden)]
pub struct ParResultCursor<'a, OkP, ErrP> {
	bitmap: BitmapCursor<'a>,
	ok: Option<OkP>,
	err: Option<ErrP>,
	ok_total: usize,
	err_total: usize,
}

impl<'a, OkP: ParColumnCursor, ErrP: ParColumnCursor> ParColumnCursor
	for ParResultCursor<'a, OkP, ErrP>
{
	type Cursor = ResultCursor<'a, OkP::Cursor, ErrP::Cursor>;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let left_err = self.bitmap.count_ones_prefix(mid)?;
		let left_ok = mid.saturating_sub(left_err);
		let right_err = self.err_total.saturating_sub(left_err);
		let right_ok = self.ok_total.saturating_sub(left_ok);
		let (left_bm, right_bm) = self.bitmap.split_bits(mid)?;
		let (left_ok_c, right_ok_c) = if left_ok == 0 {
			(None, self.ok)
		} else if right_ok == 0 {
			(self.ok, None)
		} else {
			let ok = self.ok.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (l, r) = ok.split_at(left_ok, self.ok_total)?;
			(Some(l), Some(r))
		};
		let (left_err_c, right_err_c) = if left_err == 0 {
			(None, self.err)
		} else if right_err == 0 {
			(self.err, None)
		} else {
			let err = self.err.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (l, r) = err.split_at(left_err, self.err_total)?;
			(Some(l), Some(r))
		};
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
		let ok = match self.ok {
			Some(p) => Some(p.into_cursor()?),
			None => None,
		};
		let err = match self.err {
			Some(p) => Some(p.into_cursor()?),
			None => None,
		};
		Ok(ResultCursor {
			bitmap: self.bitmap,
			ok,
			err,
		})
	}
}

#[allow(private_interfaces)]
impl<T, E> SequenceColumnExt<Result<T, E>> for ColumnarResultAlgorithm
where
	T: BinSerialize,
	E: BinSerialize,
{
	type Cursor<'a> = ResultCursor<
		'a,
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>,
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::Cursor<'a>,
	>;
	type ParCursor<'a> = ParResultCursor<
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
		let bitmap = reader.read_exact(count.div_ceil(8))?;
		if count == 0 {
			return Ok(ResultCursor {
				bitmap: BitmapCursor::new(bitmap),
				ok: None,
				err: None,
			});
		}
		let err_count = count_bitmap_ones(bitmap, count);
		let ok_count = count - err_count;
		let ok = if ok_count > 0 {
			Some(<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
				reader, ok_count,
			)?)
		} else {
			None
		};
		let err = if err_count > 0 {
			Some(<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_cursor(
				reader, err_count,
			)?)
		} else {
			None
		};
		Ok(ResultCursor {
			bitmap: BitmapCursor::new(bitmap),
			ok,
			err,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let bitmap = reader.read_exact(count.div_ceil(8))?;
		if count == 0 {
			return Ok(ParResultCursor {
				bitmap: BitmapCursor::new(bitmap),
				ok: None,
				err: None,
				ok_total: 0,
				err_total: 0,
			});
		}
		let err_count = count_bitmap_ones(bitmap, count);
		let ok_count = count - err_count;
		let ok = if ok_count > 0 {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor(
					reader, ok_count,
				)?,
			)
		} else {
			None
		};
		let err = if err_count > 0 {
			Some(
				<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_par_cursor(
					reader, err_count,
				)?,
			)
		} else {
			None
		};
		Ok(ParResultCursor {
			bitmap: BitmapCursor::new(bitmap),
			ok,
			err,
			ok_total: ok_count,
			err_total: err_count,
		})
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let bitmap = reader.read_exact(count.div_ceil(8))?;
		let errors = count_bitmap_ones(bitmap, count);
		let err_range = count_bitmap_ones(bitmap, range.start)
			..count_bitmap_ones(bitmap, range.end);
		let ok_range = range.start - err_range.start..range.end - err_range.end;
		let ok = if count > errors {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader,
					count - errors,
					ok_range,
				)?,
			)
		} else {
			None
		};
		let err = if errors > 0 {
			Some(
				<E::SequenceAlgorithm as SequenceColumnExt<E>>::open_cursor_range(
					reader, errors, err_range,
				)?,
			)
		} else {
			None
		};
		Ok(ResultCursor {
			bitmap: BitmapCursor::new(bitmap).split_bits(range.start)?.1,
			ok,
			err,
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
		let bitmap = &bytes[offset..offset + bitmap_len];
		let err_count = count_bitmap_ones(bitmap, count);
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
		deserialize_result_column_with::<T, E>(reader, count, false)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
		deserialize_result_column_with::<T, E>(reader, count, true)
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
			let ok_rank = index - err_before;
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_element(
				bytes, ok_offset, ok_count, ok_rank,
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

impl<T, E> BinarySequenceAlgorithm<Result<T, E>> for ColumnarResultAlgorithm
where
	T: BinSerialize,
	E: BinSerialize,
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

fn deserialize_result_column_with<T: BinSerialize, E: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
) -> BinResult<Vec<Result<T::DeserTarget, E::DeserTarget>>> {
	let bitmap_len = count.div_ceil(8);
	let bitmap = reader.read_exact(bitmap_len)?;
	if count == 0 {
		return Ok(Vec::new());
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
	let oks = if ok_count == 0 {
		Vec::new()
	} else if use_par {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_par(
			reader, ok_count,
		)?
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column(
			reader, ok_count,
		)?
	};
	let errs = if err_count == 0 {
		Vec::new()
	} else if use_par {
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::deserialize_column_par(
			reader, err_count,
		)?
	} else {
		<E::SequenceAlgorithm as SequenceColumnExt<E>>::deserialize_column(
			reader, err_count,
		)?
	};
	let mut ok_iter = oks.into_iter();
	let mut err_iter = errs.into_iter();
	let mut out = Vec::with_capacity(count);
	for i in 0..count {
		if read_bit_at(bitmap, i) {
			out.push(Err(err_iter.next().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?));
		} else {
			out.push(Ok(ok_iter.next().ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?));
		}
	}
	Ok(out)
}
