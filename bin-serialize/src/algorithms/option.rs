use std::ops::Range;

use crate::api::{
	BinSerialize, BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor,
	SequenceColumnExt, sealed,
};
use crate::direct::{DirectEncode, DirectLayout, OptionWriter, OutputRegion};
use crate::error::{BinError, BinResult};
use crate::format::{ensure_len_at, serialized_len_prefix, write_len};
use crate::reader::BinReader;

use super::ScanningSequenceAlgorithm;
use super::bools::{
	BitmapCursor, BitmapSetBitScanner, count_bitmap_ones, read_bit_at,
	write_bitmask_iter,
};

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
		let bitmap_len = count.div_ceil(8);
		let payload_len = if self.some_count > 0 {
			self.inner.measured_len(self.some_count)
		} else {
			0
		};
		bitmap_len + payload_len
	}

	#[inline]
	fn init_writer<'a>(&self, dst: OutputRegion<'a>, count: usize) -> Self::Writer<'a> {
		let bitmap_len = count.div_ceil(8);
		let (bitmap_dst, inner_dst) = dst.split(bitmap_len);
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

#[doc(hidden)]
pub struct OptionCursor<'a, C> {
	bitmap: BitmapCursor<'a>,
	inner: Option<C>,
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

#[doc(hidden)]
pub struct ParOptionCursor<'a, P> {
	bitmap: BitmapCursor<'a>,
	inner: Option<P>,
	some_total: usize,
}

impl<'a, P: ParColumnCursor> ParColumnCursor for ParOptionCursor<'a, P> {
	type Cursor = OptionCursor<'a, P::Cursor>;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let left_some = self.bitmap.count_ones_prefix(mid)?;
		let right_some = self.some_total.saturating_sub(left_some);
		let (left_bm, right_bm) = self.bitmap.split_bits(mid)?;
		let (left_inner, right_inner) = if left_some == 0 {
			(None, self.inner)
		} else if right_some == 0 {
			(self.inner, None)
		} else {
			let inner = self.inner.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (li, ri) = inner.split_at(left_some, self.some_total)?;
			(Some(li), Some(ri))
		};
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
		let inner = match self.inner {
			Some(p) => Some(p.into_cursor()?),
			None => None,
		};
		Ok(OptionCursor {
			bitmap: self.bitmap,
			inner,
		})
	}
}

#[allow(private_interfaces)]
impl<T> SequenceColumnExt<Option<T>> for ColumnarOptionAlgorithm
where
	T: BinSerialize,
{
	type Cursor<'a> =
		OptionCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>;
	type ParCursor<'a> =
		ParOptionCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>>;
	type Direct = OptionDirect<T>;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, some_count) = read_option_bitmap::<T>(reader, count)?;
		let inner = if some_count > 0 {
			Some(<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
				reader, some_count,
			)?)
		} else {
			None
		};
		Ok(OptionCursor {
			bitmap: BitmapCursor::new(bitmap),
			inner,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		let (bitmap, some_count) = read_option_bitmap::<T>(reader, count)?;
		let inner = if some_count > 0 {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor(
					reader, some_count,
				)?,
			)
		} else {
			None
		};
		Ok(ParOptionCursor {
			bitmap: BitmapCursor::new(bitmap),
			inner,
			some_total: some_count,
		})
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (bitmap, total) = read_option_bitmap::<T>(reader, count)?;
		let selected = count_bitmap_ones(bitmap, range.start)
			..count_bitmap_ones(bitmap, range.end);
		let inner = if total > 0 {
			Some(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader, total, selected,
				)?,
			)
		} else {
			None
		};
		Ok(OptionCursor {
			bitmap: BitmapCursor::new(bitmap).split_bits(range.start)?.1,
			inner,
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
		let bitmap = &bytes[offset..offset + bitmap_len];
		let some_count = count_bitmap_ones(bitmap, count);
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
		let payload_hint =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_size_hint(
				values.filter_map(Option::as_ref),
				some_count,
			);
		bitmap_len.saturating_add(payload_hint)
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
		if !read_bit_at(bitmap, index) {
			let payload_len = if some_count > 0 {
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
					bytes,
					payload_offset,
					some_count,
				)?
			} else {
				0
			};
			let total = bitmap_len
				.checked_add(payload_len)
				.ok_or(BinError::LengthOverflow(payload_len as u64))?;
			return Ok((None, total));
		}
		let some_rank = count_bitmap_ones(bitmap, index);
		let (elem, payload_len) =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_element_with_len(
				bytes,
				payload_offset,
				some_count,
				some_rank,
			)?;
		let total = bitmap_len
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))?;
		Ok((Some(elem), total))
	}
}

impl<T> BinarySequenceAlgorithm<Option<T>> for ColumnarOptionAlgorithm
where
	T: BinSerialize,
{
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
			crate::direct::append_reserved_vec(buffer, total, |region| {
				let mut writer = measure.init_writer(region, count);
				for chunk in values.chunks(64) {
					OptionDirect::<T>::write_tile(&mut writer, chunk.iter(), chunk.len());
				}
				crate::direct::Finish::finish(writer);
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
	// Validate and open the inner cursor before allocating `count` output slots so
	// truncated or malformed inner columns fail without premature allocation.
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
