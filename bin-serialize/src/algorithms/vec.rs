use std::marker::PhantomData;
use std::ops::Range;

use crate::api::{
	BinSerialize, BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor,
	SequenceColumnExt, sealed,
};
use crate::direct::{
	DirectEncode, DirectLayout, LengthWriter, Lengths, OutputRegion, SliceWriter,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	check_zero_width_collection_len, ensure_len_at, read_len, serialized_len_prefix,
	write_len,
};
use crate::reader::BinReader;

use super::ScanningSequenceAlgorithm;
use super::lengths::{
	scan_lengths, scan_lengths_at, split_quic_lengths, sum_quic_lengths,
	write_quic_lengths,
};

/// Columnar sequence algorithm for `Vec<Vec<T>>` and `Vec<T>` columns.
pub struct ColumnarVecAlgorithm;

impl sealed::Sealed for ColumnarVecAlgorithm {}

#[doc(hidden)]
pub struct VecDirect<T: BinSerialize> {
	lengths: Lengths,
	_marker: PhantomData<fn() -> T>,
}

impl<T: BinSerialize> Default for VecDirect<T> {
	#[inline(always)]
	fn default() -> Self {
		Self {
			lengths: Lengths::default(),
			_marker: PhantomData,
		}
	}
}

impl<T: BinSerialize> DirectEncode<Vec<T>> for VecDirect<T> {
	type Writer<'a> = LengthWriter<'a, SliceWriter<'a>>;
	const LAYOUT: DirectLayout =
		if <T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::LAYOUT.is_fixed() {
			DirectLayout::Lengths
		} else {
			DirectLayout::Fallback
		};

	#[inline(always)]
	fn measure(&mut self, value: &Vec<T>) {
		self.lengths.add(value.len());
	}

	#[inline]
	fn measured_len(&self, count: usize) -> usize {
		let inner_direct =
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::Direct::default();
		let payload_len = if self.lengths.total > 0 {
			inner_direct.measured_len(self.lengths.total)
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
	) -> LengthWriter<'a, SliceWriter<'a>> {
		self.lengths.split(dst, count, OutputRegion::into_writer)
	}

	#[inline]
	fn write_tile<'a>(
		writer: &mut LengthWriter<'_, SliceWriter<'_>>,
		values: impl Iterator<Item = &'a Vec<T>> + Clone,
		_tile_len: usize,
	) where
		Vec<T>: 'a,
	{
		if writer.all_1byte {
			for value in values {
				writer.lengths.write_u8(value.len() as u8);
				if !value.is_empty() {
					<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_slice(
						&mut writer.data,
						value.as_slice(),
					);
				}
			}
		} else {
			for value in values {
				writer.lengths.write_quic_len(value.len());
				if !value.is_empty() {
					<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_slice(
						&mut writer.data,
						value.as_slice(),
					);
				}
			}
		}
	}

	#[inline(always)]
	fn write_one(writer: &mut LengthWriter<'_, SliceWriter<'_>>, value: &Vec<T>) {
		if writer.all_1byte {
			writer.lengths.write_u8(value.len() as u8);
		} else {
			writer.lengths.write_quic_len(value.len());
		}
		if !value.is_empty() {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::direct_write_slice(
				&mut writer.data,
				value.as_slice(),
			);
		}
	}
}

#[doc(hidden)]
pub struct VecCursor<'a, C> {
	lengths: BinReader<'a>,
	all_1byte: bool,
	inner: Option<Box<C>>,
}

impl<C: ColumnCursor> ColumnCursor for VecCursor<'_, C> {
	type Item = Vec<C::Item>;

	#[inline]
	fn next_item(&mut self) -> BinResult<Vec<C::Item>> {
		let len = if self.all_1byte {
			usize::from(self.lengths.read_u8()?)
		} else {
			read_len(&mut self.lengths)?
		};
		if len == 0 {
			return Ok(Vec::new());
		}
		let inner = self.inner.as_mut().ok_or(BinError::UnexpectedEof {
			needed: 1,
			remaining: 0,
		})?;
		let mut out = Vec::with_capacity(len);
		for _ in 0..len {
			let item = inner.next_item()?;
			// Safe-Rust hint: proves `out.len() < out.capacity()` so LLVM elides `Vec::grow_one`.
			if out.len() == out.capacity() {
				return Err(BinError::LengthOverflow(len as u64));
			}
			out.push(item);
		}
		Ok(out)
	}
}

#[doc(hidden)]
pub struct ParVecCursor<'a, P> {
	lengths: &'a [u8],
	all_1byte: bool,
	inner: Option<Box<P>>,
	elem_total: usize,
}

impl<'a, P: ParColumnCursor> ParColumnCursor for ParVecCursor<'a, P> {
	type Cursor = VecCursor<'a, P::Cursor>;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let (left_lens, right_lens, left_elems) =
			split_quic_lengths(self.lengths, self.all_1byte, mid)?;
		let right_elems = self.elem_total.saturating_sub(left_elems);
		let (left_inner, right_inner) = if left_elems == 0 {
			(None, self.inner)
		} else if right_elems == 0 {
			(self.inner, None)
		} else {
			let inner = self.inner.ok_or(BinError::UnexpectedEof {
				needed: 1,
				remaining: 0,
			})?;
			let (li, ri) = (*inner).split_at(left_elems, self.elem_total)?;
			(Some(Box::new(li)), Some(Box::new(ri)))
		};
		Ok((
			Self {
				lengths: left_lens,
				all_1byte: self.all_1byte,
				inner: left_inner,
				elem_total: left_elems,
			},
			Self {
				lengths: right_lens,
				all_1byte: self.all_1byte,
				inner: right_inner,
				elem_total: right_elems,
			},
		))
	}

	#[inline]
	fn into_cursor(self) -> BinResult<Self::Cursor> {
		let inner = match self.inner {
			Some(p) => Some(Box::new((*p).into_cursor()?)),
			None => None,
		};
		Ok(VecCursor {
			lengths: BinReader::new(self.lengths),
			all_1byte: self.all_1byte,
			inner,
		})
	}
}

#[inline]
fn ensure_vec_inner_zero_width<T: BinSerialize>(total_elems: usize) -> BinResult<()> {
	if <T::SequenceAlgorithm as SequenceColumnExt<T>>::IS_ZERO_WIRE_WIDTH {
		check_zero_width_collection_len::<T::DeserTarget>(total_elems)?;
	}
	Ok(())
}

#[allow(private_interfaces)]
impl<T> SequenceColumnExt<Vec<T>> for ColumnarVecAlgorithm
where
	T: BinSerialize,
{
	type Cursor<'a> =
		VecCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::Cursor<'a>>;
	type ParCursor<'a> =
		ParVecCursor<'a, <T::SequenceAlgorithm as SequenceColumnExt<T>>::ParCursor<'a>>;
	type Direct = VecDirect<T>;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		if count == 0 {
			return Ok(VecCursor {
				lengths: BinReader::new(&[]),
				all_1byte: true,
				inner: None,
			});
		}
		let (lengths_bytes, total_elems) = scan_lengths(reader, count)?;
		let inner = if total_elems > 0 {
			ensure_vec_inner_zero_width::<T>(total_elems)?;
			Some(Box::new(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor(
					reader,
					total_elems,
				)?,
			))
		} else {
			None
		};
		Ok(VecCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: BinReader::new(lengths_bytes),
			inner,
		})
	}

	#[inline]
	fn open_par_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::ParCursor<'a>> {
		if count == 0 {
			return Ok(ParVecCursor {
				lengths: &[],
				all_1byte: true,
				inner: None,
				elem_total: 0,
			});
		}
		let (lengths_bytes, total_elems) = scan_lengths(reader, count)?;
		let inner = if total_elems > 0 {
			ensure_vec_inner_zero_width::<T>(total_elems)?;
			Some(Box::new(
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_par_cursor(
					reader,
					total_elems,
				)?,
			))
		} else {
			None
		};
		Ok(ParVecCursor {
			all_1byte: lengths_bytes.len() == count,
			lengths: lengths_bytes,
			inner,
			elem_total: total_elems,
		})
	}

	fn open_cursor_range<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
		range: Range<usize>,
	) -> BinResult<Self::Cursor<'a>> {
		let (encoded, total) = scan_lengths(reader, count)?;
		ensure_vec_inner_zero_width::<T>(total)?;
		let all_1byte = encoded.len() == count;
		let (_, rest, start) = split_quic_lengths(encoded, all_1byte, range.start)?;
		let (lengths, _, elem_total) = split_quic_lengths(rest, all_1byte, range.len())?;
		let inner = if total > 0 {
			let selected = start..start + elem_total;
			let cursor =
				<T::SequenceAlgorithm as SequenceColumnExt<T>>::open_cursor_range(
					reader, total, selected,
				)?;
			Some(Box::new(cursor))
		} else {
			None
		};
		Ok(VecCursor {
			lengths: BinReader::new(lengths),
			all_1byte,
			inner,
		})
	}

	fn serialize_column<'a, I>(values: I, count: usize, buffer: &mut Vec<u8>)
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if count == 0 {
			return;
		}
		let total_elems =
			write_quic_lengths(values.clone().map(Vec::len), count, buffer);
		if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::serialize_flattened_slices(
				values.map(Vec::as_slice),
				total_elems,
				buffer,
			);
		}
	}

	fn serialize_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
		buffer: &mut Vec<u8>,
	) where
		Vec<T>: 'a,
		I: Iterator<Item = &'a [Vec<T>]> + Clone,
	{
		if total_elems == 0 {
			return;
		}
		let inner_total = write_quic_lengths(
			slices.clone().flat_map(|s| s.iter().map(Vec::len)),
			total_elems,
			buffer,
		);
		if inner_total > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::serialize_flattened_slices(
				slices.flat_map(|slice| slice.iter().map(Vec::as_slice)),
				inner_total,
				buffer,
			);
		}
	}

	fn column_serialized_len<'a, I>(values: I, count: usize) -> usize
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		if count == 0 {
			return 0;
		}
		let (prefixes_len, total_elems) =
			sum_quic_lengths(values.clone().map(Vec::len));
		let payload_len = if total_elems > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_flattened_slices(
				values.map(Vec::as_slice),
				total_elems,
			)
		} else {
			0
		};
		prefixes_len + payload_len
	}

	fn column_serialized_len_flattened_slices<'a, I>(
		slices: I,
		total_elems: usize,
	) -> usize
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a [Vec<T>]> + Clone,
	{
		if total_elems == 0 {
			return 0;
		}
		let (prefixes_len, inner_total) =
			sum_quic_lengths(slices.clone().flat_map(|s| s.iter().map(Vec::len)));
		let payload_len = if inner_total > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_flattened_slices(
				slices.flat_map(|slice| slice.iter().map(Vec::as_slice)),
				inner_total,
			)
		} else {
			0
		};
		prefixes_len + payload_len
	}

	fn column_serialized_len_at(
		bytes: &[u8],
		offset: usize,
		count: usize,
	) -> BinResult<usize> {
		if count == 0 {
			ensure_len_at(bytes, offset, 0)?;
			return Ok(0);
		}
		let layout = scan_lengths_at(bytes, offset, count, None)?;
		ensure_vec_inner_zero_width::<T>(layout.total_items)?;
		let payload_len = if layout.total_items > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
				bytes,
				layout.payload_offset,
				layout.total_items,
			)?
		} else {
			0
		};
		layout
			.payload_offset
			.checked_add(payload_len)
			.and_then(|end| end.checked_sub(offset))
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		deserialize_vec_column_with::<T>(reader, count, false)
	}

	fn deserialize_column_par(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<Vec<T::DeserTarget>>> {
		deserialize_vec_column_with::<T>(reader, count, true)
	}

	#[inline]
	fn min_column_bytes(count: usize) -> Option<usize> {
		Some(count)
	}

	fn column_size_hint<'a, I>(values: I, _count: usize) -> usize
	where
		Vec<T>: 'a,
		I: Iterator<Item = &'a Vec<T>> + Clone,
	{
		let mut prefixes_len = 0usize;
		let mut total_elems = 0usize;
		for v in values.clone() {
			prefixes_len = prefixes_len.saturating_add(serialized_len_prefix(v.len()));
			total_elems = total_elems.saturating_add(v.len());
		}
		if total_elems == 0 {
			return prefixes_len;
		}
		let payload_hint = match T::WIRE_WIDTH.as_fixed() {
			Some(width) => total_elems.saturating_mul(width),
			None => <T::SequenceAlgorithm as SequenceColumnExt<T>>::column_size_hint(
				values.flat_map(|v| v.iter()),
				total_elems,
			),
		};
		prefixes_len.saturating_add(payload_hint)
	}

	fn deserialize_column_element(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<Vec<T::DeserTarget>> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let layout = scan_lengths_at(bytes, offset, count, Some(index))?;
		let (elem_start, elem_len) =
			layout
				.element
				.ok_or(BinError::IndexOutOfBounds { index, len: count })?;
		ensure_vec_inner_zero_width::<T>(layout.total_items)?;
		if elem_len == 0 {
			return Ok(Vec::new());
		}
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_range(
			bytes,
			layout.payload_offset,
			layout.total_items,
			elem_start,
			elem_len,
		)
	}

	fn deserialize_column_element_with_len(
		bytes: &[u8],
		offset: usize,
		count: usize,
		index: usize,
	) -> BinResult<(Vec<T::DeserTarget>, usize)> {
		if index >= count {
			return Err(BinError::IndexOutOfBounds { index, len: count });
		}
		let layout = scan_lengths_at(bytes, offset, count, Some(index))?;
		let (elem_start, elem_len) =
			layout
				.element
				.ok_or(BinError::IndexOutOfBounds { index, len: count })?;
		ensure_vec_inner_zero_width::<T>(layout.total_items)?;
		let elem = if elem_len == 0 {
			Vec::new()
		} else {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_column_range(
				bytes,
				layout.payload_offset,
				layout.total_items,
				elem_start,
				elem_len,
			)?
		};
		let payload_len = if layout.total_items > 0 {
			<T::SequenceAlgorithm as SequenceColumnExt<T>>::column_serialized_len_at(
				bytes,
				layout.payload_offset,
				layout.total_items,
			)?
		} else {
			0
		};
		let col_len = layout
			.payload_offset
			.checked_add(payload_len)
			.and_then(|end| end.checked_sub(offset))
			.ok_or(BinError::LengthOverflow(payload_len as u64))?;
		Ok((elem, col_len))
	}
}

fn deserialize_vec_column_with<T: BinSerialize>(
	reader: &mut BinReader<'_>,
	count: usize,
	use_par: bool,
) -> BinResult<Vec<Vec<T::DeserTarget>>> {
	if count == 0 {
		return Ok(Vec::new());
	}
	let (lengths_bytes, total_elems) = scan_lengths(reader, count)?;
	if total_elems == 0 {
		return Ok((0..count).map(|_| Vec::new()).collect());
	}
	ensure_vec_inner_zero_width::<T>(total_elems)?;
	if use_par {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_flattened_slices_par(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
	} else {
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::deserialize_flattened_slices(
			reader,
			lengths_bytes,
			count,
			total_elems,
		)
	}
}

impl<T> BinarySequenceAlgorithm<Vec<T>> for ColumnarVecAlgorithm
where
	T: BinSerialize,
{
	fn serialize(values: &[Vec<T>], buffer: &mut Vec<u8>) {
		let prefix = serialized_len_prefix(values.len());
		let min_needed = prefix.saturating_add(values.len());
		if buffer.capacity() - buffer.len() < min_needed {
			let hint = <Self as SequenceColumnExt<Vec<T>>>::column_size_hint(
				values.iter(),
				values.len(),
			);
			buffer.reserve(prefix.saturating_add(hint));
		}
		write_len(buffer, values.len());
		<Self as SequenceColumnExt<Vec<T>>>::serialize_column(
			values.iter(),
			values.len(),
			buffer,
		);
	}
}
