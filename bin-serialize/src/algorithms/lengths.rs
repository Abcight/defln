//! Shared QUIC varint length-table encoding, scanning, and range-splitting
//! helpers used by both `StringCollectionAlgorithm` and `ColumnarVecAlgorithm`.

use crate::error::{BinError, BinResult};
use crate::format::{
	ensure_len_at, read_len, read_len_at_with_prefix_len, serialized_len_prefix,
	write_len,
};
use crate::reader::BinReader;

#[derive(Clone, Copy)]
pub(crate) enum LengthClass {
	All1Byte,
	All2Byte,
	Mixed,
}

#[derive(Clone, Copy)]
pub(crate) struct LengthTableMetrics {
	pub(crate) prefixes_len: usize,
	pub(crate) total_items: usize,
	pub(crate) class: LengthClass,
}

impl LengthTableMetrics {
	#[inline(always)]
	pub(crate) fn total_len(self) -> usize {
		self.prefixes_len + self.total_items
	}
}

pub(crate) struct LengthTableLayout {
	pub(crate) payload_offset: usize,
	pub(crate) total_items: usize,
	pub(crate) element: Option<(usize, usize)>,
}

/// Measures a sequence of `count` item lengths to classify whether their QUIC
/// prefixes are uniformly 1 byte, uniformly 2 bytes, or mixed.
pub(crate) fn measure_lengths<I>(lens: I, count: usize) -> LengthTableMetrics
where
	I: Iterator<Item = usize> + Clone,
{
	let (mut total_items, mut len_or, mut len_min) = (0usize, 0usize, usize::MAX);
	for len in lens.clone() {
		len_or |= len;
		len_min = len_min.min(len);
		total_items += len;
	}
	if len_or <= 0x3f {
		return LengthTableMetrics {
			prefixes_len: count,
			total_items,
			class: LengthClass::All1Byte,
		};
	}
	if len_min >= 0x40 && len_or <= 0x3fff {
		return LengthTableMetrics {
			prefixes_len: count * 2,
			total_items,
			class: LengthClass::All2Byte,
		};
	}
	let prefixes_len = lens.map(serialized_len_prefix).sum();
	LengthTableMetrics {
		prefixes_len,
		total_items,
		class: LengthClass::Mixed,
	}
}

pub(crate) fn write_quic_lengths<I>(
	lens: I,
	count: usize,
	buffer: &mut Vec<u8>,
) -> usize
where
	I: Iterator<Item = usize> + Clone,
{
	let metrics = measure_lengths(lens.clone(), count);
	match metrics.class {
		LengthClass::All1Byte => {
			buffer.reserve(count);
			buffer.extend(lens.map(|len| len as u8));
		}
		LengthClass::All2Byte => {
			buffer.reserve(count * 2);
			buffer.extend(
				lens.flat_map(|len| ((len as u16) | (0b01 << 14)).to_be_bytes()),
			);
		}
		LengthClass::Mixed => {
			buffer.reserve(metrics.prefixes_len);
			for len in lens {
				write_len(buffer, len);
			}
		}
	}
	metrics.total_items
}

pub(crate) fn sum_quic_lengths(lens: impl Iterator<Item = usize>) -> (usize, usize) {
	let (mut prefixes_len, mut total_items) = (0usize, 0usize);
	for len in lens {
		prefixes_len += serialized_len_prefix(len);
		total_items += len;
	}
	(prefixes_len, total_items)
}

/// Scans `count` QUIC varint lengths from `reader`, returning `(encoded_lengths, sum)`.
pub(crate) fn scan_lengths<'a>(
	reader: &mut BinReader<'a>,
	count: usize,
) -> BinResult<(&'a [u8], usize)> {
	let start_rest = reader.rest();
	let Some(candidate) = start_rest.get(..count) else {
		return Err(BinError::UnexpectedEof {
			needed: count,
			remaining: start_rest.len(),
		});
	};
	if count <= usize::MAX / 64 && candidate.iter().all(|&byte| byte < 0x40) {
		let total: usize = candidate.iter().map(|&byte| usize::from(byte)).sum();
		reader.skip(count)?;
		return Ok((candidate, total));
	}
	let mut total = 0usize;
	for _ in 0..count {
		let len = read_len(reader)?;
		total = total
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	let lengths_len = start_rest.len() - reader.remaining();
	Ok((&start_rest[..lengths_len], total))
}

/// Scans `count` QUIC varint lengths starting at `offset`, optionally recording
/// the `(prefix_sum, elem_len)` for `target_index`.
pub(crate) fn scan_lengths_at(
	bytes: &[u8],
	offset: usize,
	count: usize,
	target_index: Option<usize>,
) -> BinResult<LengthTableLayout> {
	ensure_len_at(bytes, offset, count)?;
	let candidate = &bytes[offset..offset + count];
	if count <= usize::MAX / 64 && candidate.iter().all(|&byte| byte < 0x40) {
		let total_items: usize =
			candidate.iter().map(|&byte| usize::from(byte)).sum();
		let element = target_index.map(|idx| {
			let start: usize = candidate[..idx]
				.iter()
				.map(|&byte| usize::from(byte))
				.sum();
			(start, usize::from(candidate[idx]))
		});
		return Ok(LengthTableLayout {
			payload_offset: offset + count,
			total_items,
			element,
		});
	}
	let mut cursor = offset;
	let mut total_items = 0usize;
	let mut element = None;
	for current in 0..count {
		let (len, prefix_len) = read_len_at_with_prefix_len(bytes, cursor)?;
		if target_index == Some(current) {
			element = Some((total_items, len));
		}
		total_items = total_items
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
		cursor = cursor
			.checked_add(prefix_len)
			.ok_or(BinError::LengthOverflow(prefix_len as u64))?;
	}
	Ok(LengthTableLayout {
		payload_offset: cursor,
		total_items,
		element,
	})
}

/// Splits an encoded QUIC length table at entry `mid`, returning `(left, right, left_sum)`.
#[inline]
pub(crate) fn split_quic_lengths(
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
		let sum: usize = left.iter().map(|&b| usize::from(b)).sum();
		return Ok((left, right, sum));
	}
	let mut reader = BinReader::new(lengths);
	let mut sum = 0usize;
	for _ in 0..mid {
		let len = read_len(&mut reader)?;
		sum = sum
			.checked_add(len)
			.ok_or(BinError::LengthOverflow(len as u64))?;
	}
	let split_pos = lengths.len() - reader.remaining();
	Ok((&lengths[..split_pos], &lengths[split_pos..], sum))
}
