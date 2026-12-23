use std::marker::PhantomData;

use crate::api::{
	BinarySequenceAlgorithm, ColumnCursor, ParColumnCursor, SequenceColumnExt,
	UnitEnumColumn, sealed,
};
use crate::direct::{
	DirectEncode, DirectLayout, OutputRegion, SliceWriter, append_reserved_vec,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	bounded_capacity_for, ensure_len_at, read_varint_u32,
	read_varint_u32_at_with_prefix_len, serialized_varint_u64_len, write_len,
	write_varint_u64,
};
use crate::reader::BinReader;

use super::ScanningSequenceAlgorithm;

/// Stable columnar sequence algorithm for unit-only derived enums.
///
/// Every element is encoded as its canonical QUIC varint discriminant tag
/// (`1` byte for tags `0..=63`, `2` bytes for `64..=16_383`, etc.). Because the
/// encoding depends only on each variant's discriminant tag—not on the enum's
/// total variant count—adding new variants preserves wire compatibility across
/// existing sequences.
pub struct UnitEnumSequenceAlgorithm;

impl sealed::Sealed for UnitEnumSequenceAlgorithm {}

#[cold]
#[inline(never)]
fn find_invalid_unit_enum_tag<T: UnitEnumColumn>(bytes: &[u8], count: usize) -> BinError {
	let mut reader = BinReader::new(bytes);
	for _ in 0..count {
		match read_varint_u32(&mut reader) {
			Ok(tag) => {
				if T::from_wire_tag(tag).is_none() {
					return BinError::InvalidEnumTag {
						type_name: std::any::type_name::<T>(),
						tag,
					};
				}
			}
			Err(err) => return err,
		}
	}
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag: T::MAX_TAG.saturating_add(1),
	}
}

#[inline]
fn invalid_unit_enum_tag<T: UnitEnumColumn>(tag: u32) -> BinError {
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag,
	}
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
		let tag = if self.all_1byte {
			let Some((&b, tail)) = self.tags.split_first() else {
				return Err(BinError::UnexpectedEof {
					needed: 1,
					remaining: 0,
				});
			};
			self.tags = tail;
			u32::from(b)
		} else {
			let mut reader = BinReader::new(self.tags);
			let t = read_varint_u32(&mut reader)?;
			self.tags = reader.rest();
			t
		};
		T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))
	}
}

impl<T: UnitEnumColumn> ParColumnCursor for UnitEnumCursor<'_, T> {
	type Cursor = Self;

	#[inline]
	fn split_at(self, mid: usize, _total: usize) -> BinResult<(Self, Self)> {
		let (left, right) = if self.all_1byte {
			let Some((l, r)) = self.tags.split_at_checked(mid) else {
				return Err(BinError::UnexpectedEof {
					needed: mid,
					remaining: self.tags.len(),
				});
			};
			(l, r)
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
impl<T> SequenceColumnExt<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	type Cursor<'a> = UnitEnumCursor<'a, T>;
	type ParCursor<'a> = UnitEnumCursor<'a, T>;
	type Direct = UnitEnumDirect<T>;
	type ArraySequenceAlgorithm<const N: usize> = ScanningSequenceAlgorithm;
	const IS_ZERO_WIRE_WIDTH: bool = false;

	#[inline]
	fn open_cursor<'a>(
		reader: &mut BinReader<'a>,
		count: usize,
	) -> BinResult<Self::Cursor<'a>> {
		if count == 0 {
			return Ok(UnitEnumCursor {
				tags: &[],
				all_1byte: true,
				_marker: PhantomData,
			});
		}
		let start_rest = reader.rest();
		if T::ALL_TAGS_1BYTE {
			let bytes = reader.read_exact(count)?;
			if T::DENSE_TAGS {
				let max_seen = bytes.iter().fold(0u8, |acc, &b| acc.max(b));
				if max_seen > T::MAX_TAG as u8 {
					return Err(find_invalid_unit_enum_tag::<T>(start_rest, count));
				}
			} else {
				for &b in bytes {
					if b >= 0x40 || T::from_wire_tag(u32::from(b)).is_none() {
						return Err(find_invalid_unit_enum_tag::<T>(start_rest, count));
					}
				}
			}
			return Ok(UnitEnumCursor {
				tags: bytes,
				all_1byte: true,
				_marker: PhantomData,
			});
		}
		for _ in 0..count {
			let tag = read_varint_u32(reader)?;
			if T::from_wire_tag(tag).is_none() {
				return Err(invalid_unit_enum_tag::<T>(tag));
			}
		}
		let consumed = start_rest.len() - reader.remaining();
		Ok(UnitEnumCursor {
			tags: &start_rest[..consumed],
			all_1byte: consumed == count,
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
		if count == 0 {
			return Ok(0);
		}
		if T::ALL_TAGS_1BYTE {
			ensure_len_at(bytes, offset, count)?;
			let slice = &bytes[offset..offset + count];
			if T::DENSE_TAGS {
				let max_seen = slice.iter().fold(0u8, |acc, &b| acc.max(b));
				if max_seen > T::MAX_TAG as u8 {
					return Err(find_invalid_unit_enum_tag::<T>(
						&bytes[offset..],
						count,
					));
				}
			} else {
				for &b in slice {
					if b >= 0x40 || T::from_wire_tag(u32::from(b)).is_none() {
						return Err(find_invalid_unit_enum_tag::<T>(
							&bytes[offset..],
							count,
						));
					}
				}
			}
			return Ok(count);
		}
		let mut cursor = offset;
		for _ in 0..count {
			let (tag, prefix_len) = read_varint_u32_at_with_prefix_len(bytes, cursor)?;
			if T::from_wire_tag(tag).is_none() {
				return Err(invalid_unit_enum_tag::<T>(tag));
			}
			cursor = cursor
				.checked_add(prefix_len)
				.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
		}
		Ok(cursor - offset)
	}

	fn deserialize_column(
		reader: &mut BinReader<'_>,
		count: usize,
	) -> BinResult<Vec<T>> {
		if count == 0 {
			return Ok(Vec::new());
		}
		let start_rest = reader.rest();
		if T::ALL_TAGS_1BYTE {
			let bytes = reader.read_exact(count)?;
			if T::DENSE_TAGS {
				let max_tag = T::MAX_TAG as u8;
				let max_seen = bytes.iter().fold(0u8, |acc, &b| acc.max(b));
				if max_seen > max_tag {
					return Err(find_invalid_unit_enum_tag::<T>(start_rest, count));
				}
				// Every byte is validated `<= max_tag`; clamping with `.min(max_tag)`
				// lets LLVM prove the `None` arm of `from_wire_tag` unreachable and
				// auto-vectorize `collect()` over the `TrustedLen` slice iterator.
				return Ok(bytes
					.iter()
					.map(|&b| match T::from_wire_tag(u32::from(b.min(max_tag))) {
						Some(val) => val,
						None => unreachable!(),
					})
					.collect());
			}
			for &b in bytes {
				if b >= 0x40 || T::from_wire_tag(u32::from(b)).is_none() {
					return Err(find_invalid_unit_enum_tag::<T>(start_rest, count));
				}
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
			let val =
				T::from_wire_tag(tag).ok_or_else(|| invalid_unit_enum_tag::<T>(tag))?;
			out.push(val);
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

impl<T> BinarySequenceAlgorithm<T> for UnitEnumSequenceAlgorithm
where
	T: UnitEnumColumn,
{
	#[inline]
	fn serialize(values: &[T], buffer: &mut Vec<u8>) {
		let total = Self::serialized_len(values);
		buffer.reserve(total);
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
