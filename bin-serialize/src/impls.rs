use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::num::{
	NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize,
	NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128, NonZeroUsize,
};
use std::ops::{
	Range, RangeFrom, RangeFull, RangeInclusive, RangeTo, RangeToInclusive,
};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::algorithms::{
	ByteSequenceAlgorithm, ColumnarOptionAlgorithm, ColumnarResultAlgorithm,
	ColumnarSequenceAlgorithm, ColumnarVecAlgorithm, FixedSequenceAlgorithm,
	PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm,
	ScanningSequenceAlgorithm, StandardArrayAlgorithm, StringCollectionAlgorithm,
	decode_owned_utf8, validate_utf8,
};
use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor,
	ColumnarSequence, F32_SIZE, F64_SIZE, FixedWidth, I8_SIZE, I16_SIZE, I32_SIZE,
	I64_SIZE, I128_SIZE, ParColumnCursor, SequenceColumnExt, U8_SIZE, U16_SIZE,
	U32_SIZE, U64_SIZE, U128_SIZE, advance_by_value, ensure_progress,
	serialized_len_of_sequence,
};
use crate::direct::{DirectEncode, Finish, append_reserved_vec};
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, bounded_capacity_for, ensure_collection_len, ensure_len_at,
	length_overflow, read_len, read_len_at_with_prefix_len, read_u8_at,
	serialized_len_of_bytes, serialized_len_prefix, write_len,
};
use crate::reader::BinReader;

#[inline]
fn ensure_region_len(bytes: &[u8], expected: usize) -> BinResult<()> {
	if bytes.len() != expected {
		return Err(BinError::InvalidRegionLength {
			expected,
			actual: bytes.len(),
		});
	}
	Ok(())
}

macro_rules! impl_zero_width {
	($([$($gen:tt)*] $ty:ty => $val:expr),* $(,)?) => {
		$(
			impl<$($gen)*> BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = FixedSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = WireWidth::Zero;

				#[inline]
				fn serialize(&self, _buffer: &mut Vec<u8>) {}

				#[inline]
				fn serialized_len(&self) -> usize {
					0
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					ensure_len_at(bytes, offset, 0)?;
					Ok(0)
				}

				#[inline]
				fn deserialize(_reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					Ok($val)
				}
			}

			impl<$($gen)*> FixedWidth for $ty {
				const WIDTH: usize = 0;

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					ensure_region_len(destination, 0)
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
					ensure_region_len(bytes, 0)?;
					Ok($val)
				}
			}
		)*
	};
}

impl_zero_width!(
	[] () => (),
	[T: ?Sized] PhantomData<T> => PhantomData,
	[] RangeFull => RangeFull,
);

macro_rules! impl_fixed_number {
	($($ty:ty => ($size:ident, $seq:ident)),* $(,)?) => {
		$(
			impl BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = $seq;
				const WIRE_WIDTH: WireWidth = WireWidth::fixed($size);

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					buffer.extend_from_slice(&self.to_le_bytes());
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					$size
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					ensure_len_at(bytes, offset, $size)?;
					Ok($size)
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					Ok(Self::from_le_bytes(reader.read_array::<$size>()?))
				}
			}

			impl FixedWidth for $ty {
				const WIDTH: usize = $size;

				#[inline(always)]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					ensure_region_len(destination, $size)?;
					destination.copy_from_slice(&self.to_le_bytes());
					Ok(())
				}

				#[inline(always)]
				fn decode_region(bytes: &[u8]) -> BinResult<$ty> {
					let array: [u8; $size] = bytes.try_into().map_err(|_| {
						BinError::InvalidRegionLength {
							expected: $size,
							actual: bytes.len(),
						}
					})?;
					Ok(Self::from_le_bytes(array))
				}
			}
		)*
	};
}

impl_fixed_number!(
	u8 => (U8_SIZE, ByteSequenceAlgorithm),
	u16 => (U16_SIZE, FixedSequenceAlgorithm),
	u32 => (U32_SIZE, FixedSequenceAlgorithm),
	u64 => (U64_SIZE, FixedSequenceAlgorithm),
	u128 => (U128_SIZE, FixedSequenceAlgorithm),
	i8 => (I8_SIZE, FixedSequenceAlgorithm),
	i16 => (I16_SIZE, FixedSequenceAlgorithm),
	i32 => (I32_SIZE, FixedSequenceAlgorithm),
	i64 => (I64_SIZE, FixedSequenceAlgorithm),
	i128 => (I128_SIZE, FixedSequenceAlgorithm),
	f32 => (F32_SIZE, FixedSequenceAlgorithm),
	f64 => (F64_SIZE, FixedSequenceAlgorithm),
);

macro_rules! impl_pointer_int {
	($($ty:ty => ($wire:ty, $size:ident, |$v:ident| $err:expr)),* $(,)?) => {
		$(
			impl BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = FixedSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = WireWidth::fixed($size);

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					(*self as $wire).serialize(buffer);
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					$size
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					<$wire as BinSerialize>::serialized_len_at(bytes, offset)
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					let $v = <$wire>::deserialize(reader)?;
					Self::try_from($v).map_err(|_| $err)
				}
			}

			impl FixedWidth for $ty {
				const WIDTH: usize = $size;

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					(*self as $wire).encode_region(destination)
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
					let $v = <$wire>::decode_region(bytes)?;
					Self::try_from($v).map_err(|_| $err)
				}
			}
		)*
	};
}

impl_pointer_int!(
	usize => (u64, U64_SIZE, |v| BinError::LengthOverflow(v)),
	isize => (i64, I64_SIZE, |_v| BinError::InvalidValue {
		type_name: "isize",
		detail: "value out of range for isize",
	}),
);

macro_rules! impl_nonzero {
	($($nz:ident => ($inner:ty, $size:ident)),* $(,)?) => {
		$(
			impl BinSerialize for $nz {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = FixedSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = WireWidth::fixed($size);

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					self.get().serialize(buffer);
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					$size
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					ensure_len_at(bytes, offset, $size)?;
					Ok($size)
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					let value = <$inner as BinSerialize>::deserialize(reader)?;
					Self::new(value).ok_or(BinError::InvalidValue {
						type_name: stringify!($nz),
						detail: "value must be non-zero",
					})
				}
			}

			impl FixedWidth for $nz {
				const WIDTH: usize = $size;

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					self.get().encode_region(destination)
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
					let value = <$inner as FixedWidth>::decode_region(bytes)?;
					Self::new(value).ok_or(BinError::InvalidValue {
						type_name: stringify!($nz),
						detail: "value must be non-zero",
					})
				}
			}
		)*
	};
}

impl_nonzero!(
	NonZeroU8 => (u8, U8_SIZE),
	NonZeroU16 => (u16, U16_SIZE),
	NonZeroU32 => (u32, U32_SIZE),
	NonZeroU64 => (u64, U64_SIZE),
	NonZeroU128 => (u128, U128_SIZE),
	NonZeroUsize => (usize, U64_SIZE),
	NonZeroI8 => (i8, I8_SIZE),
	NonZeroI16 => (i16, I16_SIZE),
	NonZeroI32 => (i32, I32_SIZE),
	NonZeroI64 => (i64, I64_SIZE),
	NonZeroI128 => (i128, I128_SIZE),
	NonZeroIsize => (isize, I64_SIZE),
);

impl BinSerialize for bool {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = PackedBoolArrayAlgorithm;
	type SequenceAlgorithm = PackedBoolSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(U8_SIZE);

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.push(u8::from(*self));
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		U8_SIZE
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<u8 as BinSerialize>::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			0 => Ok(false),
			1 => Ok(true),
			value => Err(BinError::InvalidBool(value)),
		}
	}
}

impl FixedWidth for bool {
	const WIDTH: usize = U8_SIZE;

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		u8::from(*self).encode_region(destination)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<bool> {
		match u8::decode_region(bytes)? {
			0 => Ok(false),
			1 => Ok(true),
			value => Err(BinError::InvalidBool(value)),
		}
	}
}

impl BinSerialize for char {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(U32_SIZE);

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		(*self as u32).serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		U32_SIZE
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<u32 as BinSerialize>::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let value = u32::deserialize(reader)?;
		char::from_u32(value).ok_or(BinError::InvalidChar(value))
	}
}

impl FixedWidth for char {
	const WIDTH: usize = U32_SIZE;

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		(*self as u32).encode_region(destination)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<char> {
		let value = u32::decode_region(bytes)?;
		char::from_u32(value).ok_or(BinError::InvalidChar(value))
	}
}

impl BinSerialize for str {
	type DeserTarget = String;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		write_len(buffer, self.len());
		buffer.extend_from_slice(self.as_bytes());
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		serialized_len_prefix(self.len()) + self.len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_bytes(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		let bytes = reader.read_exact(len)?;
		decode_owned_utf8(bytes)
	}
}

impl BinSerialize for String {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StringCollectionAlgorithm;
	type SequenceAlgorithm = StringCollectionAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.as_str().serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.as_str().serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<str as BinSerialize>::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		<str as BinSerialize>::deserialize(reader)
	}
}

impl<'a> BinSerialize for Cow<'a, str> {
	type DeserTarget = Cow<'static, str>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.as_ref().serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.as_ref().serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<str as BinSerialize>::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Cow::Owned(<str as BinSerialize>::deserialize(reader)?))
	}
}

impl<'a, T> BinSerialize for Cow<'a, [T]>
where
	T: BinSerialize + Clone,
	T::DeserTarget: Clone + 'static,
{
	type DeserTarget = Cow<'static, [T::DeserTarget]>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.as_ref().serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.as_ref().serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<[T] as BinSerialize>::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Cow::Owned(<[T] as BinSerialize>::deserialize(reader)?))
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Cow::Owned(<[T] as BinSerialize>::deserialize_par(reader)?))
	}
}

impl<T> BinSerialize for [T]
where
	T: BinSerialize,
{
	type DeserTarget = Vec<T::DeserTarget>;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialize(self, buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialized_len(self)
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialized_len_at(
			bytes, offset,
		)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize(reader)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize_par(reader)
	}
}

impl<T, const N: usize> BinSerialize for [T; N]
where
	T: BinSerialize,
{
	type DeserTarget = [T::DeserTarget; N];
	type ArrayAlgorithm<const M: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm =
		<T::SequenceAlgorithm as SequenceColumnExt<T>>::ArraySequenceAlgorithm<N>;
	const WIRE_WIDTH: WireWidth =
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::serialize(self, buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::serialized_len(self)
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::serialized_len_at(
			bytes, offset,
		)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::deserialize(reader)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::deserialize_par(reader)
	}
}

impl<T, const N: usize> FixedWidth for [T; N]
where
	T: FixedWidth,
{
	const WIDTH: usize = match <T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH.as_fixed() {
		Some(width) => width,
		None => panic!("fixed array byte width overflows usize"),
	};

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::encode_region(
			self,
			destination,
		)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::decode_region(bytes)
	}
}

impl<T> BinSerialize for Vec<T>
where
	T: BinSerialize,
{
	type DeserTarget = Vec<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ColumnarVecAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.as_slice().serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.as_slice().serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<[T] as BinSerialize>::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize(reader)
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::deserialize_par(reader)
	}
}

fn serialize_iter_seq<'a, T: BinSerialize + 'a>(
	iter: impl ExactSizeIterator<Item = &'a T>,
	buffer: &mut Vec<u8>,
) {
	let len = iter.len();
	if let Some(width) = T::WIRE_WIDTH.as_fixed() {
		let total =
			serialized_len_prefix(len).saturating_add(len.saturating_mul(width));
		buffer.reserve(total);
	}
	write_len(buffer, len);
	for item in iter {
		item.serialize(buffer);
	}
}

fn serialized_len_iter_seq<'a, T: BinSerialize + 'a>(
	iter: impl ExactSizeIterator<Item = &'a T>,
) -> usize {
	let len = iter.len();
	let prefix = serialized_len_prefix(len);
	if let Some(width) = T::WIRE_WIDTH.as_fixed() {
		return prefix + len * width;
	}
	let mut total = prefix;
	for item in iter {
		total += item.serialized_len();
	}
	total
}

#[inline]
fn deserialize_seq_into<T: BinSerialize, C>(
	reader: &mut BinReader<'_>,
	node_overhead: usize,
	use_par: bool,
	make: impl FnOnce(usize) -> C,
	mut push: impl FnMut(&mut C, T::DeserTarget),
) -> BinResult<C> {
	let mut reader = reader.enter_nested()?;
	let count = reader.read_collection_len_with::<T>(node_overhead)?;
	let mut items = make(count.initial_capacity());
	for _ in 0..count.len() {
		let before = reader.remaining();
		let value = if use_par {
			T::deserialize_par(&mut reader)?
		} else {
			T::deserialize(&mut reader)?
		};
		ensure_progress::<T>(before, reader.remaining())?;
		push(&mut items, value);
	}
	Ok(items)
}

impl<T: BinSerialize> BinSerialize for VecDeque<T> {
	type DeserTarget = VecDeque<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		serialize_iter_seq(self.iter(), buffer);
	}

	fn serialized_len(&self) -> usize {
		serialized_len_iter_seq(self.iter())
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset, 0)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_seq_into::<T, _>(
			reader,
			0,
			false,
			VecDeque::with_capacity,
			VecDeque::push_back,
		)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_seq_into::<T, _>(
			reader,
			0,
			true,
			VecDeque::with_capacity,
			VecDeque::push_back,
		)
	}
}

impl<T: BinSerialize> BinSerialize for LinkedList<T> {
	type DeserTarget = LinkedList<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		serialize_iter_seq(self.iter(), buffer);
	}

	fn serialized_len(&self) -> usize {
		serialized_len_iter_seq(self.iter())
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(
			bytes,
			offset,
			2 * std::mem::size_of::<usize>(),
		)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_seq_into::<T, _>(
			reader,
			2 * std::mem::size_of::<usize>(),
			false,
			|_| LinkedList::new(),
			LinkedList::push_back,
		)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_seq_into::<T, _>(
			reader,
			2 * std::mem::size_of::<usize>(),
			true,
			|_| LinkedList::new(),
			LinkedList::push_back,
		)
	}
}

impl<T> BinSerialize for Option<T>
where
	T: BinSerialize,
{
	type DeserTarget = Option<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ColumnarOptionAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		match self {
			Some(value) => {
				buffer.push(1);
				value.serialize(buffer);
			}
			None => {
				buffer.push(0);
			}
		}
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		let payload = match self {
			Some(value) => value.serialized_len(),
			None => 0,
		};
		U8_SIZE + payload
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let flag = read_u8_at(bytes, offset)?;
		match flag {
			0 => Ok(U8_SIZE),
			1 => {
				let value_offset = offset
					.checked_add(U8_SIZE)
					.ok_or(BinError::LengthOverflow(U8_SIZE as u64))?;
				let value_len = T::serialized_len_at(bytes, value_offset)?;
				U8_SIZE
					.checked_add(value_len)
					.ok_or(BinError::LengthOverflow(value_len as u64))
			}
			value => Err(BinError::InvalidBool(value)),
		}
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			0 => Ok(None),
			1 => Ok(Some(T::deserialize(reader)?)),
			value => Err(BinError::InvalidBool(value)),
		}
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			0 => Ok(None),
			1 => Ok(Some(T::deserialize_par(reader)?)),
			value => Err(BinError::InvalidBool(value)),
		}
	}
}

impl<T, E> BinSerialize for Result<T, E>
where
	T: BinSerialize,
	E: BinSerialize,
{
	type DeserTarget = Result<T::DeserTarget, E::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ColumnarResultAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		match self {
			Ok(value) => {
				buffer.push(0);
				value.serialize(buffer);
			}
			Err(error) => {
				buffer.push(1);
				error.serialize(buffer);
			}
		}
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		let payload = match self {
			Ok(value) => value.serialized_len(),
			Err(error) => error.serialized_len(),
		};
		U8_SIZE + payload
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let tag = read_u8_at(bytes, offset)?;
		let payload_offset = offset
			.checked_add(U8_SIZE)
			.ok_or(BinError::LengthOverflow(U8_SIZE as u64))?;
		let payload_len = match tag {
			0 => T::serialized_len_at(bytes, payload_offset)?,
			1 => E::serialized_len_at(bytes, payload_offset)?,
			value => {
				return Err(BinError::InvalidEnumTag {
					type_name: "core::result::Result",
					tag: u32::from(value),
				});
			}
		};
		U8_SIZE
			.checked_add(payload_len)
			.ok_or(BinError::LengthOverflow(payload_len as u64))
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			0 => Ok(Ok(T::deserialize(reader)?)),
			1 => Ok(Err(E::deserialize(reader)?)),
			value => Err(BinError::InvalidEnumTag {
				type_name: "core::result::Result",
				tag: u32::from(value),
			}),
		}
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			0 => Ok(Ok(T::deserialize_par(reader)?)),
			1 => Ok(Err(E::deserialize_par(reader)?)),
			value => Err(BinError::InvalidEnumTag {
				type_name: "core::result::Result",
				tag: u32::from(value),
			}),
		}
	}
}

// Preserve the variable-field ordering of nonempty wrappers.
const fn zero_width_of<T: BinSerialize>() -> WireWidth {
	match T::WIRE_WIDTH {
		WireWidth::Zero => WireWidth::Zero,
		_ => WireWidth::Variable,
	}
}

macro_rules! impl_smart_pointer {
	($ptr:ident) => {
		impl<T> BinSerialize for $ptr<T>
		where
			T: BinSerialize,
		{
			type DeserTarget = $ptr<T::DeserTarget>;
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ScanningSequenceAlgorithm;
			const WIRE_WIDTH: WireWidth = zero_width_of::<T>();

			#[inline]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				self.as_ref().serialize(buffer);
			}

			#[inline]
			fn serialized_len(&self) -> usize {
				self.as_ref().serialized_len()
			}

			#[inline]
			fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
				T::serialized_len_at(bytes, offset)
			}

			#[inline]
			fn deserialize(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let mut reader = reader.enter_nested()?;
				Ok($ptr::new(T::deserialize(&mut reader)?))
			}

			#[inline]
			fn deserialize_par(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let mut reader = reader.enter_nested()?;
				Ok($ptr::new(T::deserialize_par(&mut reader)?))
			}
		}

		impl<T> BinSerialize for $ptr<[T]>
		where
			T: BinSerialize,
		{
			type DeserTarget = $ptr<[T::DeserTarget]>;
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ScanningSequenceAlgorithm;
			const WIRE_WIDTH: WireWidth = WireWidth::Variable;

			#[inline]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				self.as_ref().serialize(buffer);
			}

			#[inline]
			fn serialized_len(&self) -> usize {
				self.as_ref().serialized_len()
			}

			#[inline]
			fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
				<[T] as BinSerialize>::serialized_len_at(bytes, offset)
			}

			#[inline]
			fn deserialize(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				Ok($ptr::from(<[T] as BinSerialize>::deserialize(reader)?))
			}

			#[inline]
			fn deserialize_par(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				Ok($ptr::from(<[T] as BinSerialize>::deserialize_par(reader)?))
			}
		}

		impl BinSerialize for $ptr<str> {
			type DeserTarget = $ptr<str>;
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ScanningSequenceAlgorithm;
			const WIRE_WIDTH: WireWidth = WireWidth::Variable;

			#[inline]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				self.as_ref().serialize(buffer);
			}

			#[inline]
			fn serialized_len(&self) -> usize {
				self.as_ref().serialized_len()
			}

			#[inline]
			fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
				<str as BinSerialize>::serialized_len_at(bytes, offset)
			}

			#[inline]
			fn deserialize(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let len = read_len(reader)?;
				let bytes = reader.read_exact(len)?;
				let text = validate_utf8(bytes)?;
				Ok($ptr::from(text))
			}
		}
	};
}

impl_smart_pointer!(Box);
impl_smart_pointer!(Arc);
impl_smart_pointer!(Rc);

#[inline]
const fn pair_wire_width<K: BinSerialize, V: BinSerialize>() -> WireWidth {
	K::WIRE_WIDTH.checked_add(V::WIRE_WIDTH)
}

fn serialized_len_of_pairs<K: BinSerialize, V: BinSerialize>(
	bytes: &[u8],
	offset: usize,
) -> BinResult<usize> {
	let (len, prefix_len) = read_len_at_with_prefix_len(bytes, offset)?;
	let mut cursor = offset
		.checked_add(prefix_len)
		.ok_or_else(|| length_overflow(prefix_len as u64))?;
	ensure_len_at(bytes, cursor, 0)?;
	let pair_width = const { pair_wire_width::<K, V>() };
	ensure_collection_len::<(K::DeserTarget, V::DeserTarget)>(
		len,
		bytes.len() - cursor,
		pair_width,
		0,
	)?;
	if let Some(entry_width) = pair_width.as_fixed() {
		let payload_len = len
			.checked_mul(entry_width)
			.ok_or_else(|| length_overflow(len as u64))?;
		ensure_len_at(bytes, cursor, payload_len)?;
		return prefix_len
			.checked_add(payload_len)
			.ok_or_else(|| length_overflow(payload_len as u64));
	}
	for _ in 0..len {
		cursor = advance_by_value::<K>(bytes, cursor)?;
		cursor = advance_by_value::<V>(bytes, cursor)?;
	}
	Ok(cursor - offset)
}

fn serialize_iter_map<'a, K: BinSerialize + 'a, V: BinSerialize + 'a>(
	iter: impl ExactSizeIterator<Item = (&'a K, &'a V)>,
	buffer: &mut Vec<u8>,
) {
	let len = iter.len();
	if let Some(entry_width) = const { pair_wire_width::<K, V>() }.as_fixed() {
		let total = serialized_len_prefix(len)
			.saturating_add(len.saturating_mul(entry_width));
		buffer.reserve(total);
	}
	write_len(buffer, len);
	for (key, value) in iter {
		key.serialize(buffer);
		value.serialize(buffer);
	}
}

fn serialized_len_iter_map<'a, K: BinSerialize + 'a, V: BinSerialize + 'a>(
	iter: impl ExactSizeIterator<Item = (&'a K, &'a V)>,
) -> usize {
	let len = iter.len();
	let prefix = serialized_len_prefix(len);
	if let Some(entry_width) = const { pair_wire_width::<K, V>() }.as_fixed() {
		return prefix + len * entry_width;
	}
	let mut total = prefix;
	for (key, value) in iter {
		total += key.serialized_len() + value.serialized_len();
	}
	total
}

#[inline]
fn deserialize_map_into<K: BinSerialize, V: BinSerialize, M>(
	reader: &mut BinReader<'_>,
	use_par: bool,
	make: impl FnOnce(usize) -> M,
	mut insert: impl FnMut(&mut M, K::DeserTarget, V::DeserTarget),
) -> BinResult<M> {
	let mut reader = reader.enter_nested()?;
	let len = read_len(&mut reader)?;
	let pair_width = const { pair_wire_width::<K, V>() };
	ensure_collection_len::<(K::DeserTarget, V::DeserTarget)>(
		len,
		reader.remaining(),
		pair_width,
		0,
	)?;
	let cap = bounded_capacity_for::<(K::DeserTarget, V::DeserTarget)>(
		len,
		reader.remaining(),
	);
	let mut items = make(cap);
	for _ in 0..len {
		let before = reader.remaining();
		let key = if use_par {
			K::deserialize_par(&mut reader)?
		} else {
			K::deserialize(&mut reader)?
		};
		ensure_progress::<K>(before, reader.remaining())?;
		let before = reader.remaining();
		let value = if use_par {
			V::deserialize_par(&mut reader)?
		} else {
			V::deserialize(&mut reader)?
		};
		ensure_progress::<V>(before, reader.remaining())?;
		insert(&mut items, key, value);
	}
	Ok(items)
}

impl<K, V, S> BinSerialize for HashMap<K, V, S>
where
	K: BinSerialize + Eq + Hash,
	V: BinSerialize,
	K::DeserTarget: Eq + Hash,
	S: BuildHasher + Default,
{
	type DeserTarget = HashMap<K::DeserTarget, V::DeserTarget, S>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		serialize_iter_map(self.iter(), buffer);
	}

	fn serialized_len(&self) -> usize {
		serialized_len_iter_map(self.iter())
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_pairs::<K, V>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_map_into::<K, V, _>(
			reader,
			false,
			|cap| HashMap::with_capacity_and_hasher(cap, S::default()),
			|m, k, v| {
				m.insert(k, v);
			},
		)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_map_into::<K, V, _>(
			reader,
			true,
			|cap| HashMap::with_capacity_and_hasher(cap, S::default()),
			|m, k, v| {
				m.insert(k, v);
			},
		)
	}
}

impl<K, V> BinSerialize for BTreeMap<K, V>
where
	K: BinSerialize + Ord,
	V: BinSerialize,
	K::DeserTarget: Ord,
{
	type DeserTarget = BTreeMap<K::DeserTarget, V::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		serialize_iter_map(self.iter(), buffer);
	}

	fn serialized_len(&self) -> usize {
		serialized_len_iter_map(self.iter())
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_pairs::<K, V>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_map_into::<K, V, _>(
			reader,
			false,
			|_| BTreeMap::new(),
			|m, k, v| {
				m.insert(k, v);
			},
		)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_map_into::<K, V, _>(
			reader,
			true,
			|_| BTreeMap::new(),
			|m, k, v| {
				m.insert(k, v);
			},
		)
	}
}

impl<T, S> BinSerialize for HashSet<T, S>
where
	T: BinSerialize + Eq + Hash,
	T::DeserTarget: Eq + Hash,
	S: BuildHasher + Default,
{
	type DeserTarget = HashSet<T::DeserTarget, S>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		serialize_iter_seq(self.iter(), buffer);
	}

	fn serialized_len(&self) -> usize {
		serialized_len_iter_seq(self.iter())
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset, 0)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_seq_into::<T, _>(
			reader,
			0,
			false,
			|cap| HashSet::with_capacity_and_hasher(cap, S::default()),
			|s, v| {
				s.insert(v);
			},
		)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_seq_into::<T, _>(
			reader,
			0,
			true,
			|cap| HashSet::with_capacity_and_hasher(cap, S::default()),
			|s, v| {
				s.insert(v);
			},
		)
	}
}

impl<T> BinSerialize for BTreeSet<T>
where
	T: BinSerialize + Ord,
	T::DeserTarget: Ord,
{
	type DeserTarget = BTreeSet<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		serialize_iter_seq(self.iter(), buffer);
	}

	fn serialized_len(&self) -> usize {
		serialized_len_iter_seq(self.iter())
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset, 0)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_seq_into::<T, _>(
			reader,
			0,
			false,
			|_| BTreeSet::new(),
			|s, v| {
				s.insert(v);
			},
		)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		deserialize_seq_into::<T, _>(
			reader,
			0,
			true,
			|_| BTreeSet::new(),
			|s, v| {
				s.insert(v);
			},
		)
	}
}

impl<T: BinSerialize> BinSerialize for Range<T> {
	type DeserTarget = Range<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = zero_width_of::<T>();

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.start.serialize(buffer);
		self.end.serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.start.serialized_len() + self.end.serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let cursor = advance_by_value::<T>(bytes, offset)?;
		let end = advance_by_value::<T>(bytes, cursor)?;
		Ok(end - offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Range {
			start: T::deserialize(reader)?,
			end: T::deserialize(reader)?,
		})
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Range {
			start: T::deserialize_par(reader)?,
			end: T::deserialize_par(reader)?,
		})
	}
}

impl<T: BinSerialize> BinSerialize for RangeInclusive<T> {
	type DeserTarget = RangeInclusive<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = zero_width_of::<T>();

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.start().serialize(buffer);
		self.end().serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.start().serialized_len() + self.end().serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let cursor = advance_by_value::<T>(bytes, offset)?;
		let end = advance_by_value::<T>(bytes, cursor)?;
		Ok(end - offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let start = T::deserialize(reader)?;
		let end = T::deserialize(reader)?;
		Ok(RangeInclusive::new(start, end))
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let start = T::deserialize_par(reader)?;
		let end = T::deserialize_par(reader)?;
		Ok(RangeInclusive::new(start, end))
	}
}

macro_rules! impl_single_bound_range {
	($($ty:ident { $field:ident }),* $(,)?) => {
		$(
			impl<T: BinSerialize> BinSerialize for $ty<T> {
				type DeserTarget = $ty<T::DeserTarget>;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = ScanningSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = zero_width_of::<T>();

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					self.$field.serialize(buffer);
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					self.$field.serialized_len()
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					T::serialized_len_at(bytes, offset)
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					Ok($ty { $field: T::deserialize(reader)? })
				}

				#[inline]
				fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					Ok($ty { $field: T::deserialize_par(reader)? })
				}
			}
		)*
	};
}

impl_single_bound_range!(
	RangeFrom { start },
	RangeTo { end },
	RangeToInclusive { end },
);

const DURATION_SIZE: usize = U64_SIZE + U32_SIZE;

#[inline]
fn duration_from_parts(secs: u64, nanos: u32) -> BinResult<Duration> {
	if nanos >= 1_000_000_000 {
		return Err(BinError::InvalidValue {
			type_name: "Duration",
			detail: "subsec_nanos must be < 1_000_000_000",
		});
	}
	Ok(Duration::new(secs, nanos))
}

impl BinSerialize for Duration {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(DURATION_SIZE);

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.reserve(DURATION_SIZE);
		self.as_secs().serialize(buffer);
		self.subsec_nanos().serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		DURATION_SIZE
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		ensure_len_at(bytes, offset, DURATION_SIZE)?;
		Ok(DURATION_SIZE)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let secs = u64::deserialize(reader)?;
		let nanos = u32::deserialize(reader)?;
		duration_from_parts(secs, nanos)
	}
}

impl FixedWidth for Duration {
	const WIDTH: usize = DURATION_SIZE;

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, DURATION_SIZE)?;
		self.as_secs().encode_region(&mut destination[..U64_SIZE])?;
		self.subsec_nanos()
			.encode_region(&mut destination[U64_SIZE..DURATION_SIZE])?;
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, DURATION_SIZE)?;
		let secs = u64::decode_region(&bytes[..U64_SIZE])?;
		let nanos = u32::decode_region(&bytes[U64_SIZE..DURATION_SIZE])?;
		duration_from_parts(secs, nanos)
	}
}

macro_rules! impl_ip_octets {
	($($ty:ident => $n:literal),* $(,)?) => {
		$(
			impl BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = FixedSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = WireWidth::fixed($n);

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					buffer.extend_from_slice(&self.octets());
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					$n
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					ensure_len_at(bytes, offset, $n)?;
					Ok($n)
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					Ok($ty::from(reader.read_array::<$n>()?))
				}
			}

			impl FixedWidth for $ty {
				const WIDTH: usize = $n;

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					ensure_region_len(destination, $n)?;
					destination.copy_from_slice(&self.octets());
					Ok(())
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
					let octets: [u8; $n] =
						bytes
							.try_into()
							.map_err(|_| BinError::InvalidRegionLength {
								expected: $n,
								actual: bytes.len(),
							})?;
					Ok($ty::from(octets))
				}
			}
		)*
	};
}

impl_ip_octets!(Ipv4Addr => 4, Ipv6Addr => 16);

macro_rules! impl_v4_v6_enum {
	($($ty:ident => ($v4:ty, $v4_len:expr, $v6:ty, $v6_len:expr)),* $(,)?) => {
		$(
			impl BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = ScanningSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = WireWidth::Variable;

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					match self {
						Self::V4(addr) => {
							buffer.push(0);
							addr.serialize(buffer);
						}
						Self::V6(addr) => {
							buffer.push(1);
							addr.serialize(buffer);
						}
					}
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					U8_SIZE + match self { Self::V4(_) => $v4_len, Self::V6(_) => $v6_len }
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					let total = match read_u8_at(bytes, offset)? {
						0 => U8_SIZE + $v4_len,
						1 => U8_SIZE + $v6_len,
						value => {
							return Err(BinError::InvalidEnumTag {
								type_name: stringify!($ty),
								tag: u32::from(value),
							});
						}
					};
					ensure_len_at(bytes, offset, total)?;
					Ok(total)
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					match reader.read_u8()? {
						0 => Ok(Self::V4(<$v4>::deserialize(reader)?)),
						1 => Ok(Self::V6(<$v6>::deserialize(reader)?)),
						value => Err(BinError::InvalidEnumTag {
							type_name: stringify!($ty),
							tag: u32::from(value),
						}),
					}
				}
			}
		)*
	};
}

const SOCKET_V4_SIZE: usize = 4 + U16_SIZE;
const SOCKET_V6_SIZE: usize = 16 + U16_SIZE + U32_SIZE + U32_SIZE;

impl_v4_v6_enum!(
	IpAddr => (Ipv4Addr, 4, Ipv6Addr, 16),
	SocketAddr => (SocketAddrV4, SOCKET_V4_SIZE, SocketAddrV6, SOCKET_V6_SIZE),
);

impl BinSerialize for SocketAddrV4 {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(SOCKET_V4_SIZE);

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.reserve(SOCKET_V4_SIZE);
		self.ip().serialize(buffer);
		self.port().serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		SOCKET_V4_SIZE
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		ensure_len_at(bytes, offset, SOCKET_V4_SIZE)?;
		Ok(SOCKET_V4_SIZE)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let ip = Ipv4Addr::deserialize(reader)?;
		let port = u16::deserialize(reader)?;
		Ok(SocketAddrV4::new(ip, port))
	}
}

impl FixedWidth for SocketAddrV4 {
	const WIDTH: usize = SOCKET_V4_SIZE;

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, SOCKET_V4_SIZE)?;
		self.ip().encode_region(&mut destination[..4])?;
		self.port()
			.encode_region(&mut destination[4..SOCKET_V4_SIZE])?;
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, SOCKET_V4_SIZE)?;
		let ip = Ipv4Addr::decode_region(&bytes[..4])?;
		let port = u16::decode_region(&bytes[4..SOCKET_V4_SIZE])?;
		Ok(SocketAddrV4::new(ip, port))
	}
}

impl BinSerialize for SocketAddrV6 {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(SOCKET_V6_SIZE);

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.reserve(SOCKET_V6_SIZE);
		self.ip().serialize(buffer);
		self.port().serialize(buffer);
		self.flowinfo().serialize(buffer);
		self.scope_id().serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		SOCKET_V6_SIZE
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		ensure_len_at(bytes, offset, SOCKET_V6_SIZE)?;
		Ok(SOCKET_V6_SIZE)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let ip = Ipv6Addr::deserialize(reader)?;
		let port = u16::deserialize(reader)?;
		let flowinfo = u32::deserialize(reader)?;
		let scope_id = u32::deserialize(reader)?;
		Ok(SocketAddrV6::new(ip, port, flowinfo, scope_id))
	}
}

impl FixedWidth for SocketAddrV6 {
	const WIDTH: usize = SOCKET_V6_SIZE;

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, SOCKET_V6_SIZE)?;
		self.ip().encode_region(&mut destination[..16])?;
		self.port().encode_region(&mut destination[16..18])?;
		self.flowinfo().encode_region(&mut destination[18..22])?;
		self.scope_id().encode_region(&mut destination[22..26])?;
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, SOCKET_V6_SIZE)?;
		let ip = Ipv6Addr::decode_region(&bytes[..16])?;
		let port = u16::decode_region(&bytes[16..18])?;
		let flowinfo = u32::decode_region(&bytes[18..22])?;
		let scope_id = u32::decode_region(&bytes[22..26])?;
		Ok(SocketAddrV6::new(ip, port, flowinfo, scope_id))
	}
}

trait TupleColumnarExt: ColumnarSequence {
	fn serialize_column_impl(values: &[Self], buffer: &mut Vec<u8>, with_len: bool);

	fn deserialize_column_impl(
		reader: &mut BinReader<'_>,
		count: usize,
		range: Range<usize>,
		use_par: bool,
	) -> BinResult<Vec<Self::DeserTarget>>;
}

macro_rules! impl_tuple {
	($arity:literal; $($idx:tt => $name:ident),+ $(,)?) => {
		impl<$($name),+> BinSerialize for ($($name,)+)
		where
			$($name: BinSerialize),+
		{
			type DeserTarget = ($($name::DeserTarget,)+);
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ColumnarSequenceAlgorithm;
			const WIRE_WIDTH: WireWidth = if true $(&& $name::WIRE_WIDTH.is_zero())+ {
				WireWidth::Zero
			} else {
				WireWidth::Variable
			};

			#[inline]
			#[allow(non_snake_case)]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				let ($($name,)+) = self;
				$($name.serialize(buffer);)+
			}

			#[inline]
			#[allow(non_snake_case)]
			fn serialized_len(&self) -> usize {
				let ($($name,)+) = self;
				0usize $(+ $name.serialized_len())+
			}

			#[inline]
			fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
				let mut cursor = offset;
				$(cursor = advance_by_value::<$name>(bytes, cursor)?;)+
				Ok(cursor - offset)
			}

			#[inline]
			fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				Ok(($($name::deserialize(reader)?,)+))
			}

			#[inline]
			fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				Ok(($($name::deserialize_par(reader)?,)+))
			}
		}

		impl<$($name),+> ColumnarSequence for ($($name,)+)
		where
			$($name: BinSerialize),+
		{
			const HAS_ZERO_WIRE_WIDTH: bool =
				true $(&& <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::IS_ZERO_WIRE_WIDTH)+;

			#[inline]
			fn min_column_bytes(count: usize) -> Option<usize> {
				let mut total = 0usize;
				$(
					total = total.checked_add(
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::min_column_bytes(count)?,
					)?;
				)+
				Some(total)
			}

			fn column_size_hint_slice(values: &[Self]) -> usize {
				let count = values.len();
				let mut total = 0usize;
				$(
					total = total.saturating_add(
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_size_hint(
							values.iter().map(|item| &item.$idx),
							count,
						),
					);
				)+
				total
			}

			#[allow(non_snake_case)]
			fn serialize_slice_with_len(values: &[Self], buffer: &mut Vec<u8>) {
				if values.is_empty() {
					write_len(buffer, 0);
					return;
				}
				Self::serialize_column_impl(values, buffer, true);
			}

			#[allow(non_snake_case)]
			fn serialize_column_slice(values: &[Self], buffer: &mut Vec<u8>) {
				Self::serialize_column_impl(values, buffer, false);
			}

			fn serialize_column_refs(values: &[&Self], buffer: &mut Vec<u8>) {
				let count = values.len();
				let mut fixed_hint = 0usize;
				$(
					if $name::WIRE_WIDTH.is_fixed() {
						fixed_hint = fixed_hint.saturating_add(
							<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_size_hint(
								values.iter().map(|item| &item.$idx),
								count,
							),
						);
					}
				)+
				if buffer.capacity() - buffer.len() < fixed_hint || buffer.capacity() == buffer.len() {
					let mut total_hint = fixed_hint;
					$(
						if !$name::WIRE_WIDTH.is_fixed() {
							total_hint = total_hint.saturating_add(
								<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_size_hint(
									values.iter().map(|item| &item.$idx),
									count,
								),
							);
						}
					)+
					buffer.reserve(total_hint);
				}
				$(
					<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::serialize_column(
						values.iter().map(|item| &item.$idx),
						count,
						buffer,
					);
				)+
			}

			fn column_serialized_len_slice(values: &[Self]) -> usize {
				let count = values.len();
				0usize $(+ <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_serialized_len(
					values.iter().map(|item| &item.$idx),
					count,
				))+
			}

			fn column_serialized_len_refs(values: &[&Self]) -> usize {
				let count = values.len();
				0usize $(+ <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_serialized_len(
					values.iter().map(|item| &item.$idx),
					count,
				))+
			}

			fn column_serialized_len_at(
				bytes: &[u8],
				offset: usize,
				count: usize,
			) -> BinResult<usize> {
				let mut cursor = offset;
				$(
					let len = <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_serialized_len_at(
						bytes, cursor, count,
					)?;
					cursor = cursor
						.checked_add(len)
						.ok_or(BinError::LengthOverflow(len as u64))?;
				)+
				Ok(cursor - offset)
			}

			fn deserialize_column(
				reader: &mut BinReader<'_>,
				count: usize,
			) -> BinResult<Vec<Self::DeserTarget>> {
				Self::deserialize_column_impl(reader, count, 0..count, false)
			}

			fn deserialize_column_range(
				reader: &mut BinReader<'_>,
				count: usize,
				range: Range<usize>,
			) -> BinResult<Vec<Self::DeserTarget>> {
				Self::deserialize_column_impl(reader, count, range, false)
			}

			fn deserialize_column_par(
				reader: &mut BinReader<'_>,
				count: usize,
			) -> BinResult<Vec<Self::DeserTarget>> {
				Self::deserialize_column_impl(reader, count, 0..count, true)
			}

			#[allow(non_snake_case)]
			fn deserialize_column_element(
				bytes: &[u8],
				offset: usize,
				count: usize,
				index: usize,
			) -> BinResult<Self::DeserTarget> {
				let mut cursor = offset;
				$(
					let ($name, len) = <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::deserialize_column_element_with_len(
						bytes, cursor, count, index,
					)?;
					cursor = cursor
						.checked_add(len)
						.ok_or(BinError::LengthOverflow(len as u64))?;
				)+
				let _ = cursor;
				Ok(($($name,)+))
			}
		}

		impl<$($name),+> TupleColumnarExt for ($($name,)+)
		where
			$($name: BinSerialize),+
		{
			#[allow(non_snake_case)]
			fn serialize_column_impl(values: &[Self], buffer: &mut Vec<u8>, with_len: bool) {
				let count = values.len();
				if const {
					true $(&& <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct::LAYOUT.supported())+
				} {
					$(let mut $name = <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct::default();)+
					if const {
						false $(|| <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct::LAYOUT.needs_measure())+
					} {
						for item in values {
							$(
								if <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct::LAYOUT.needs_measure() {
									$name.measure(&item.$idx);
								}
							)+
						}
					}
					let total = 0usize $(+ $name.measured_len(count))+;
					if with_len {
						let prefix = serialized_len_prefix(count);
						buffer.reserve(prefix + total);
						write_len(buffer, count);
					}
					append_reserved_vec(buffer, total, |mut region| {
						$(
							let len_col = $name.measured_len(count);
							let col_dst = region.take_prefix(len_col);
							let mut $name = $name.init_writer(col_dst, count);
						)+
						for chunk in values.chunks(64) {
							let tile_len = chunk.len();
							$(
								<<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct as DirectEncode<$name>>::write_tile(
									&mut $name,
									chunk.iter().map(|item| &item.$idx),
									tile_len,
								);
							)+
						}
						$($name.finish();)+
					});
					return;
				}
				if with_len {
					let prefix = serialized_len_prefix(count);
					let min_needed = prefix.saturating_add(
						<Self as ColumnarSequence>::min_column_bytes(count).unwrap_or(usize::MAX),
					);
					if buffer.capacity() - buffer.len() < min_needed {
						buffer.reserve(prefix.saturating_add(<Self as ColumnarSequence>::column_size_hint_slice(values)));
					}
					write_len(buffer, count);
				} else {
					let mut fixed_hint = 0usize;
					$(
						if $name::WIRE_WIDTH.is_fixed() {
							fixed_hint = fixed_hint.saturating_add(
								<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_size_hint(
									values.iter().map(|item| &item.$idx),
									count,
								),
							);
						}
					)+
					if buffer.capacity() - buffer.len() < fixed_hint || buffer.capacity() == buffer.len() {
						buffer.reserve(<Self as ColumnarSequence>::column_size_hint_slice(values));
					}
				}
				$(
					<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::serialize_column(
						values.iter().map(|item| &item.$idx),
						count,
						buffer,
					);
				)+
			}

			#[allow(non_snake_case)]
			fn deserialize_column_impl(
				reader: &mut BinReader<'_>,
				count: usize,
				range: Range<usize>,
				use_par: bool,
			) -> BinResult<Vec<<Self as BinSerialize>::DeserTarget>> {
				let min_bytes = <Self as ColumnarSequence>::min_column_bytes(count)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				if min_bytes > reader.remaining() {
					return Err(BinError::UnexpectedEof {
						needed: min_bytes,
						remaining: reader.remaining(),
					});
				}
				$(
					let mut $name = if range.len() != count {
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_cursor_range(
							reader, count, range.clone(),
						)?
					} else if use_par {
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_par_cursor(reader, count)?
							.into_cursor()?
					} else {
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_cursor(reader, count)?
					};
				)+
				let mut out = Vec::with_capacity(range.len());
				for _ in range {
					let item = ($($name.next_item()?,)+);
					// Safe-Rust hint: proves `out.len() < out.capacity()` so LLVM elides `Vec::grow_one`.
					if out.len() == out.capacity() {
						return Err(BinError::LengthOverflow(count as u64));
					}
					out.push(item);
				}
				Ok(out)
			}
		}
	};
}

impl_tuple!(1; 0 => A);
impl_tuple!(2; 0 => A, 1 => B);
impl_tuple!(3; 0 => A, 1 => B, 2 => C);
impl_tuple!(4; 0 => A, 1 => B, 2 => C, 3 => D);
impl_tuple!(5; 0 => A, 1 => B, 2 => C, 3 => D, 4 => E);
impl_tuple!(6; 0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F);
impl_tuple!(7; 0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G);
impl_tuple!(8; 0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H);
impl_tuple!(9; 0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H, 8 => I);
impl_tuple!(10; 0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H, 8 => I, 9 => J);
impl_tuple!(11; 0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H, 8 => I, 9 => J, 10 => K);
impl_tuple!(12; 0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H, 8 => I, 9 => J, 10 => K, 11 => L);
