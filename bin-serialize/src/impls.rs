use crate::algorithms::{
	AdaptiveSequenceAlgorithm, ByteSequenceAlgorithm, FixedSequenceAlgorithm,
	PackedBoolArrayAlgorithm, PrimitiveSequenceAlgorithm, ScanningSequenceAlgorithm,
	StandardArrayAlgorithm, StringCollectionAlgorithm, decode_owned_utf8,
	validate_utf8,
};
use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, F32_SIZE, F64_SIZE,
	I8_SIZE, I16_SIZE, I32_SIZE, I64_SIZE, I128_SIZE, U8_SIZE, U16_SIZE, U32_SIZE,
	U64_SIZE, U128_SIZE, ValidatedRegionMode, advance_by_value,
	serialized_len_of_sequence,
};
use crate::error::{BinError, BinResult};
use crate::format::{
	bounded_capacity_for, ensure_collection_len, ensure_len_at, length_overflow,
	read_len, read_len_at_with_prefix_len, read_u8_at, serialized_len_of_bytes,
	serialized_len_prefix, write_len,
};
use crate::reader::BinReader;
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

impl BinSerialize for () {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(0);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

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
		Ok(())
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, 0)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, 0)?;
		Ok(())
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, 0)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		assert_eq!(bytes.len(), 0, "validated unit region length");
	}
}

impl<T: ?Sized> BinSerialize for PhantomData<T> {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(0);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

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
		Ok(PhantomData)
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, 0)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, 0)?;
		Ok(PhantomData)
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, 0)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		assert_eq!(bytes.len(), 0, "validated PhantomData region length");
		PhantomData
	}
}

macro_rules! impl_fixed_number {
	($($ty:ty => $size:ident),* $(,)?) => {
		$(
			impl BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = PrimitiveSequenceAlgorithm;
				const FIXED_WIDTH: Option<usize> = Some($size);
				const VALIDATED_REGION_MODE: ValidatedRegionMode =
					ValidatedRegionMode::Infallible;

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

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					ensure_region_len(destination, $size)?;
					destination.copy_from_slice(&self.to_le_bytes());
					Ok(())
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<$ty> {
					ensure_region_len(bytes, $size)?;
					let mut array = [0u8; $size];
					array.copy_from_slice(bytes);
					Ok(Self::from_le_bytes(array))
				}

				#[inline]
				fn validate_region(bytes: &[u8]) -> BinResult<()> {
					ensure_region_len(bytes, $size)
				}

				#[inline]
				fn decode_validated_region(bytes: &[u8]) -> $ty {
					let array: [u8; $size] = bytes
						.try_into()
						.expect("validated fixed number region length");
					Self::from_le_bytes(array)
				}
			}
		)*
	};
}

impl BinSerialize for u8 {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ByteSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(U8_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.push(*self);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		U8_SIZE
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		ensure_len_at(bytes, offset, U8_SIZE)?;
		Ok(U8_SIZE)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		reader.read_u8()
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, U8_SIZE)?;
		destination[0] = *self;
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<u8> {
		ensure_region_len(bytes, U8_SIZE)?;
		Ok(bytes[0])
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, U8_SIZE)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> u8 {
		assert_eq!(bytes.len(), U8_SIZE, "validated u8 region length");
		bytes[0]
	}
}

impl_fixed_number!(
	u16 => U16_SIZE,
	u32 => U32_SIZE,
	u64 => U64_SIZE,
	u128 => U128_SIZE,
	i8 => I8_SIZE,
	i16 => I16_SIZE,
	i32 => I32_SIZE,
	i64 => I64_SIZE,
	i128 => I128_SIZE,
	f32 => F32_SIZE,
	f64 => F64_SIZE,
);

impl BinSerialize for usize {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(U64_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		if std::mem::size_of::<usize>() >= U64_SIZE {
			ValidatedRegionMode::Infallible
		} else {
			ValidatedRegionMode::ValidateFirst
		};

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		(*self as u64).serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		U64_SIZE
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<u64 as BinSerialize>::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let value = u64::deserialize(reader)?;
		usize::try_from(value).map_err(|_| BinError::LengthOverflow(value))
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		(*self as u64).encode_region(destination)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<usize> {
		let value = u64::decode_region(bytes)?;
		usize::try_from(value).map_err(|_| BinError::LengthOverflow(value))
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		let value = u64::decode_region(bytes)?;
		usize::try_from(value)
			.map(|_| ())
			.map_err(|_| BinError::LengthOverflow(value))
	}

	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		bytes.len() == U64_SIZE
			&& usize::try_from(u64::decode_validated_region(bytes)).is_ok()
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> usize {
		let value = u64::decode_validated_region(bytes);
		usize::try_from(value).expect("validated usize region")
	}
}

impl BinSerialize for isize {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(I64_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		if std::mem::size_of::<isize>() >= I64_SIZE {
			ValidatedRegionMode::Infallible
		} else {
			ValidatedRegionMode::ValidateFirst
		};

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		(*self as i64).serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		I64_SIZE
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<i64 as BinSerialize>::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let value = i64::deserialize(reader)?;
		isize::try_from(value).map_err(|_| BinError::InvalidValue {
			type_name: "isize",
			detail: "value out of range for isize",
		})
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		(*self as i64).encode_region(destination)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<isize> {
		let value = i64::decode_region(bytes)?;
		isize::try_from(value).map_err(|_| BinError::InvalidValue {
			type_name: "isize",
			detail: "value out of range for isize",
		})
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		let value = i64::decode_region(bytes)?;
		isize::try_from(value)
			.map(|_| ())
			.map_err(|_| BinError::InvalidValue {
				type_name: "isize",
				detail: "value out of range for isize",
			})
	}

	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		bytes.len() == I64_SIZE
			&& isize::try_from(i64::decode_validated_region(bytes)).is_ok()
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> isize {
		let value = i64::decode_validated_region(bytes);
		isize::try_from(value).expect("validated isize region")
	}
}

macro_rules! impl_nonzero {
	($($nz:ident => ($inner:ty, $size:ident)),* $(,)?) => {
		$(
			impl BinSerialize for $nz {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = FixedSequenceAlgorithm;
				const FIXED_WIDTH: Option<usize> = Some($size);
				const VALIDATED_REGION_MODE: ValidatedRegionMode =
					ValidatedRegionMode::ValidateFirst;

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

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					self.get().encode_region(destination)
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
					let value = <$inner as BinSerialize>::decode_region(bytes)?;
					Self::new(value).ok_or(BinError::InvalidValue {
						type_name: stringify!($nz),
						detail: "value must be non-zero",
					})
				}

				#[inline]
				fn validate_region(bytes: &[u8]) -> BinResult<()> {
					let value = <$inner as BinSerialize>::decode_region(bytes)?;
					if value == 0 {
						return Err(BinError::InvalidValue {
							type_name: stringify!($nz),
							detail: "value must be non-zero",
						});
					}
					Ok(())
				}

				#[inline]
				fn is_valid_region(bytes: &[u8]) -> bool {
					bytes.len() == $size
						&& <$inner as BinSerialize>::is_valid_region(bytes)
						&& <$inner as BinSerialize>::decode_validated_region(bytes) != 0
				}

				#[inline]
				fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
					let value = <$inner as BinSerialize>::decode_validated_region(bytes);
					Self::new(value).expect("validated NonZero region must be non-zero")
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
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(U8_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::ValidateFirst;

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

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, U8_SIZE)?;
		match bytes[0] {
			0 | 1 => Ok(()),
			value => Err(BinError::InvalidBool(value)),
		}
	}

	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		bytes.len() == U8_SIZE && bytes[0] <= 1
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> bool {
		assert_eq!(bytes.len(), U8_SIZE, "validated bool region length");
		bytes[0] != 0
	}
}

impl BinSerialize for char {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(U32_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::ValidateFirst;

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

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		(*self as u32).encode_region(destination)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<char> {
		let value = u32::decode_region(bytes)?;
		char::from_u32(value).ok_or(BinError::InvalidChar(value))
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		let value = u32::decode_region(bytes)?;
		if char::from_u32(value).is_none() {
			return Err(BinError::InvalidChar(value));
		}
		Ok(())
	}

	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		bytes.len() == U32_SIZE
			&& char::from_u32(u32::decode_validated_region(bytes)).is_some()
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> char {
		let value = u32::decode_validated_region(bytes);
		char::from_u32(value)
			.expect("validated char region must be valid Unicode scalar")
	}
}

impl BinSerialize for str {
	type DeserTarget = String;
	const FIXED_WIDTH: Option<usize> = None;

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
	const FIXED_WIDTH: Option<usize> = None;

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
	const FIXED_WIDTH: Option<usize> = None;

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
	const FIXED_WIDTH: Option<usize> = None;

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
	const FIXED_WIDTH: Option<usize> = None;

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
	type SequenceAlgorithm = AdaptiveSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> =
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH;
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::VALIDATED_REGION_MODE;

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

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::validate_region(bytes)
	}

	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::is_valid_region(bytes)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::decode_validated_region(
			bytes,
		)
	}
}

impl<T> BinSerialize for Vec<T>
where
	T: BinSerialize,
{
	type DeserTarget = Vec<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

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

impl<T> BinSerialize for VecDeque<T>
where
	T: BinSerialize,
{
	type DeserTarget = VecDeque<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		if let Some(width) = T::FIXED_WIDTH {
			let total = serialized_len_prefix(self.len())
				.saturating_add(self.len().saturating_mul(width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len());
		for item in self {
			item.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		if let Some(width) = T::FIXED_WIDTH {
			return serialized_len_prefix(self.len())
				+ self
					.len()
					.checked_mul(width)
					.expect("sequence size overflows usize");
		}
		serialized_len_prefix(self.len())
			+ self.iter().map(BinSerialize::serialized_len).sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			0,
		)?;
		let mut items = VecDeque::with_capacity(
			bounded_capacity_for::<T::DeserTarget>(len, reader.remaining()),
		);
		for _ in 0..len {
			items.push_back(T::deserialize(reader)?);
		}
		Ok(items)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			0,
		)?;
		let mut items = VecDeque::with_capacity(
			bounded_capacity_for::<T::DeserTarget>(len, reader.remaining()),
		);
		for _ in 0..len {
			items.push_back(T::deserialize_par(reader)?);
		}
		Ok(items)
	}
}

impl<T> BinSerialize for LinkedList<T>
where
	T: BinSerialize,
{
	type DeserTarget = LinkedList<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		if let Some(width) = T::FIXED_WIDTH {
			let total = serialized_len_prefix(self.len())
				.saturating_add(self.len().saturating_mul(width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len());
		for item in self {
			item.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		if let Some(width) = T::FIXED_WIDTH {
			return serialized_len_prefix(self.len())
				+ self
					.len()
					.checked_mul(width)
					.expect("sequence size overflows usize");
		}
		serialized_len_prefix(self.len())
			+ self.iter().map(BinSerialize::serialized_len).sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			2 * std::mem::size_of::<usize>(),
		)?;
		let mut items = LinkedList::new();
		for _ in 0..len {
			items.push_back(T::deserialize(reader)?);
		}
		Ok(items)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			2 * std::mem::size_of::<usize>(),
		)?;
		let mut items = LinkedList::new();
		for _ in 0..len {
			items.push_back(T::deserialize_par(reader)?);
		}
		Ok(items)
	}
}

impl<T> BinSerialize for Option<T>
where
	T: BinSerialize,
{
	type DeserTarget = Option<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		match self {
			Some(value) => {
				buffer.push(1);
				value.serialize(buffer);
			}
			None => buffer.push(0),
		}
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		U8_SIZE
			+ self
				.as_ref()
				.map(BinSerialize::serialized_len)
				.unwrap_or_default()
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
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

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
		U8_SIZE
			+ match self {
				Ok(value) => value.serialized_len(),
				Err(error) => error.serialized_len(),
			}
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

macro_rules! impl_smart_pointer {
	($ptr:ident) => {
		impl<T> BinSerialize for $ptr<T>
		where
			T: BinSerialize,
		{
			type DeserTarget = $ptr<T::DeserTarget>;
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ScanningSequenceAlgorithm;
			const FIXED_WIDTH: Option<usize> = None;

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
				Ok($ptr::new(T::deserialize(reader)?))
			}

			#[inline]
			fn deserialize_par(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				Ok($ptr::new(T::deserialize_par(reader)?))
			}
		}

		impl<T> BinSerialize for $ptr<[T]>
		where
			T: BinSerialize,
		{
			type DeserTarget = $ptr<[T::DeserTarget]>;
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ScanningSequenceAlgorithm;
			const FIXED_WIDTH: Option<usize> = None;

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
			const FIXED_WIDTH: Option<usize> = None;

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
const fn pair_fixed_width<K: BinSerialize, V: BinSerialize>() -> Option<usize> {
	match (K::FIXED_WIDTH, V::FIXED_WIDTH) {
		(Some(key_width), Some(val_width)) => key_width.checked_add(val_width),
		_ => None,
	}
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
	ensure_collection_len::<(K::DeserTarget, V::DeserTarget)>(
		len,
		bytes.len() - cursor,
		pair_fixed_width::<K, V>(),
		0,
	)?;
	if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
		let entry_width = key_width
			.checked_add(val_width)
			.ok_or_else(|| length_overflow(val_width as u64))?;
		let payload_len = len
			.checked_mul(entry_width)
			.ok_or_else(|| length_overflow(len as u64))?;
		ensure_len_at(bytes, cursor, payload_len)?;
		return prefix_len
			.checked_add(payload_len)
			.ok_or_else(|| length_overflow(payload_len as u64));
	}
	for _ in 0..len {
		let before = cursor;
		cursor = advance_by_value::<K>(bytes, cursor)?;
		cursor = advance_by_value::<V>(bytes, cursor)?;
		if cursor == before {
			break;
		}
	}
	Ok(cursor - offset)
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
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
			let entry_width = key_width.saturating_add(val_width);
			let total = serialized_len_prefix(self.len())
				.saturating_add(self.len().saturating_mul(entry_width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len());
		for (key, value) in self {
			key.serialize(buffer);
			value.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
			let entry_width = key_width
				.checked_add(val_width)
				.expect("map entry size overflows usize");
			return serialized_len_prefix(self.len())
				+ self
					.len()
					.checked_mul(entry_width)
					.expect("map size overflows usize");
		}
		serialized_len_prefix(self.len())
			+ self
				.iter()
				.map(|(key, value)| key.serialized_len() + value.serialized_len())
				.sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_pairs::<K, V>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<(K::DeserTarget, V::DeserTarget)>(
			len,
			reader.remaining(),
			pair_fixed_width::<K, V>(),
			0,
		)?;
		let cap = bounded_capacity_for::<(K::DeserTarget, V::DeserTarget)>(
			len,
			reader.remaining(),
		);
		let mut items = HashMap::with_capacity_and_hasher(cap, S::default());
		for _ in 0..len {
			let key = K::deserialize(reader)?;
			let value = V::deserialize(reader)?;
			items.insert(key, value);
		}
		Ok(items)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<(K::DeserTarget, V::DeserTarget)>(
			len,
			reader.remaining(),
			pair_fixed_width::<K, V>(),
			0,
		)?;
		let cap = bounded_capacity_for::<(K::DeserTarget, V::DeserTarget)>(
			len,
			reader.remaining(),
		);
		let mut items = HashMap::with_capacity_and_hasher(cap, S::default());
		for _ in 0..len {
			let key = K::deserialize_par(reader)?;
			let value = V::deserialize_par(reader)?;
			items.insert(key, value);
		}
		Ok(items)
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
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
			let entry_width = key_width.saturating_add(val_width);
			let total = serialized_len_prefix(self.len())
				.saturating_add(self.len().saturating_mul(entry_width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len());
		for (key, value) in self {
			key.serialize(buffer);
			value.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
			let entry_width = key_width
				.checked_add(val_width)
				.expect("map entry size overflows usize");
			return serialized_len_prefix(self.len())
				+ self
					.len()
					.checked_mul(entry_width)
					.expect("map size overflows usize");
		}
		serialized_len_prefix(self.len())
			+ self
				.iter()
				.map(|(key, value)| key.serialized_len() + value.serialized_len())
				.sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_pairs::<K, V>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<(K::DeserTarget, V::DeserTarget)>(
			len,
			reader.remaining(),
			pair_fixed_width::<K, V>(),
			0,
		)?;
		let mut items = BTreeMap::new();
		for _ in 0..len {
			let key = K::deserialize(reader)?;
			let value = V::deserialize(reader)?;
			items.insert(key, value);
		}
		Ok(items)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<(K::DeserTarget, V::DeserTarget)>(
			len,
			reader.remaining(),
			pair_fixed_width::<K, V>(),
			0,
		)?;
		let mut items = BTreeMap::new();
		for _ in 0..len {
			let key = K::deserialize_par(reader)?;
			let value = V::deserialize_par(reader)?;
			items.insert(key, value);
		}
		Ok(items)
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
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		if let Some(width) = T::FIXED_WIDTH {
			let total = serialized_len_prefix(self.len())
				.saturating_add(self.len().saturating_mul(width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len());
		for item in self {
			item.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		if let Some(width) = T::FIXED_WIDTH {
			return serialized_len_prefix(self.len())
				+ self
					.len()
					.checked_mul(width)
					.expect("sequence size overflows usize");
		}
		serialized_len_prefix(self.len())
			+ self.iter().map(BinSerialize::serialized_len).sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			0,
		)?;
		let cap = bounded_capacity_for::<T::DeserTarget>(len, reader.remaining());
		let mut items = HashSet::with_capacity_and_hasher(cap, S::default());
		for _ in 0..len {
			items.insert(T::deserialize(reader)?);
		}
		Ok(items)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			0,
		)?;
		let cap = bounded_capacity_for::<T::DeserTarget>(len, reader.remaining());
		let mut items = HashSet::with_capacity_and_hasher(cap, S::default());
		for _ in 0..len {
			items.insert(T::deserialize_par(reader)?);
		}
		Ok(items)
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
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		if let Some(width) = T::FIXED_WIDTH {
			let total = serialized_len_prefix(self.len())
				.saturating_add(self.len().saturating_mul(width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len());
		for item in self {
			item.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		if let Some(width) = T::FIXED_WIDTH {
			return serialized_len_prefix(self.len())
				+ self
					.len()
					.checked_mul(width)
					.expect("sequence size overflows usize");
		}
		serialized_len_prefix(self.len())
			+ self.iter().map(BinSerialize::serialized_len).sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			0,
		)?;
		let mut items = BTreeSet::new();
		for _ in 0..len {
			items.insert(T::deserialize(reader)?);
		}
		Ok(items)
	}

	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		ensure_collection_len::<T::DeserTarget>(
			len,
			reader.remaining(),
			T::FIXED_WIDTH,
			0,
		)?;
		let mut items = BTreeSet::new();
		for _ in 0..len {
			items.insert(T::deserialize_par(reader)?);
		}
		Ok(items)
	}
}

impl BinSerialize for RangeFull {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(0);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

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
		Ok(RangeFull)
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, 0)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, 0)?;
		Ok(RangeFull)
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, 0)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		assert_eq!(bytes.len(), 0, "validated RangeFull region length");
		RangeFull
	}
}

impl<T: BinSerialize> BinSerialize for Range<T> {
	type DeserTarget = Range<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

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
	const FIXED_WIDTH: Option<usize> = None;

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

impl<T: BinSerialize> BinSerialize for RangeFrom<T> {
	type DeserTarget = RangeFrom<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.start.serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.start.serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		T::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(RangeFrom {
			start: T::deserialize(reader)?,
		})
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(RangeFrom {
			start: T::deserialize_par(reader)?,
		})
	}
}

impl<T: BinSerialize> BinSerialize for RangeTo<T> {
	type DeserTarget = RangeTo<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.end.serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.end.serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		T::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(RangeTo {
			end: T::deserialize(reader)?,
		})
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(RangeTo {
			end: T::deserialize_par(reader)?,
		})
	}
}

impl<T: BinSerialize> BinSerialize for RangeToInclusive<T> {
	type DeserTarget = RangeToInclusive<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.end.serialize(buffer);
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		self.end.serialized_len()
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		T::serialized_len_at(bytes, offset)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(RangeToInclusive {
			end: T::deserialize(reader)?,
		})
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(RangeToInclusive {
			end: T::deserialize_par(reader)?,
		})
	}
}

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
	const FIXED_WIDTH: Option<usize> = Some(DURATION_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::ValidateFirst;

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

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, DURATION_SIZE)?;
		let nanos = u32::decode_validated_region(&bytes[U64_SIZE..DURATION_SIZE]);
		if nanos >= 1_000_000_000 {
			return Err(BinError::InvalidValue {
				type_name: "Duration",
				detail: "subsec_nanos must be < 1_000_000_000",
			});
		}
		Ok(())
	}

	#[inline]
	fn is_valid_region(bytes: &[u8]) -> bool {
		bytes.len() == DURATION_SIZE
			&& u32::decode_validated_region(&bytes[U64_SIZE..DURATION_SIZE])
				< 1_000_000_000
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		assert_eq!(
			bytes.len(),
			DURATION_SIZE,
			"validated Duration region length"
		);
		let secs = u64::decode_validated_region(&bytes[..U64_SIZE]);
		let nanos = u32::decode_validated_region(&bytes[U64_SIZE..DURATION_SIZE]);
		Duration::new(secs, nanos)
	}
}

impl BinSerialize for Ipv4Addr {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(4);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.extend_from_slice(&self.octets());
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		4
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		ensure_len_at(bytes, offset, 4)?;
		Ok(4)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Ipv4Addr::from(reader.read_array::<4>()?))
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, 4)?;
		destination.copy_from_slice(&self.octets());
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, 4)?;
		let mut octets = [0u8; 4];
		octets.copy_from_slice(bytes);
		Ok(Ipv4Addr::from(octets))
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, 4)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		let octets: [u8; 4] =
			bytes.try_into().expect("validated Ipv4Addr region length");
		Ipv4Addr::from(octets)
	}
}

impl BinSerialize for Ipv6Addr {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(16);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		buffer.extend_from_slice(&self.octets());
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		16
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		ensure_len_at(bytes, offset, 16)?;
		Ok(16)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Ipv6Addr::from(reader.read_array::<16>()?))
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		ensure_region_len(destination, 16)?;
		destination.copy_from_slice(&self.octets());
		Ok(())
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, 16)?;
		let mut octets = [0u8; 16];
		octets.copy_from_slice(bytes);
		Ok(Ipv6Addr::from(octets))
	}

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, 16)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		let octets: [u8; 16] =
			bytes.try_into().expect("validated Ipv6Addr region length");
		Ipv6Addr::from(octets)
	}
}

impl BinSerialize for IpAddr {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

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
		U8_SIZE
			+ match self {
				Self::V4(_) => 4,
				Self::V6(_) => 16,
			}
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let tag = read_u8_at(bytes, offset)?;
		let total = match tag {
			0 => U8_SIZE + 4,
			1 => U8_SIZE + 16,
			value => {
				return Err(BinError::InvalidEnumTag {
					type_name: "IpAddr",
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
			0 => Ok(Self::V4(Ipv4Addr::deserialize(reader)?)),
			1 => Ok(Self::V6(Ipv6Addr::deserialize(reader)?)),
			value => Err(BinError::InvalidEnumTag {
				type_name: "IpAddr",
				tag: u32::from(value),
			}),
		}
	}
}

const SOCKET_V4_SIZE: usize = 4 + U16_SIZE;
const SOCKET_V6_SIZE: usize = 16 + U16_SIZE + U32_SIZE + U32_SIZE;

impl BinSerialize for SocketAddrV4 {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(SOCKET_V4_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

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

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, SOCKET_V4_SIZE)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		assert_eq!(
			bytes.len(),
			SOCKET_V4_SIZE,
			"validated SocketAddrV4 region length"
		);
		let ip = Ipv4Addr::decode_validated_region(&bytes[..4]);
		let port = u16::decode_validated_region(&bytes[4..SOCKET_V4_SIZE]);
		SocketAddrV4::new(ip, port)
	}
}

impl BinSerialize for SocketAddrV6 {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(SOCKET_V6_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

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

	#[inline]
	fn validate_region(bytes: &[u8]) -> BinResult<()> {
		ensure_region_len(bytes, SOCKET_V6_SIZE)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> Self::DeserTarget {
		assert_eq!(
			bytes.len(),
			SOCKET_V6_SIZE,
			"validated SocketAddrV6 region length"
		);
		let ip = Ipv6Addr::decode_validated_region(&bytes[..16]);
		let port = u16::decode_validated_region(&bytes[16..18]);
		let flowinfo = u32::decode_validated_region(&bytes[18..22]);
		let scope_id = u32::decode_validated_region(&bytes[22..26]);
		SocketAddrV6::new(ip, port, flowinfo, scope_id)
	}
}

impl BinSerialize for SocketAddr {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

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
		U8_SIZE
			+ match self {
				Self::V4(_) => SOCKET_V4_SIZE,
				Self::V6(_) => SOCKET_V6_SIZE,
			}
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let tag = read_u8_at(bytes, offset)?;
		let total = match tag {
			0 => U8_SIZE + SOCKET_V4_SIZE,
			1 => U8_SIZE + SOCKET_V6_SIZE,
			value => {
				return Err(BinError::InvalidEnumTag {
					type_name: "SocketAddr",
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
			0 => Ok(Self::V4(SocketAddrV4::deserialize(reader)?)),
			1 => Ok(Self::V6(SocketAddrV6::deserialize(reader)?)),
			value => Err(BinError::InvalidEnumTag {
				type_name: "SocketAddr",
				tag: u32::from(value),
			}),
		}
	}
}

macro_rules! impl_tuple {
	($($name:ident),+ $(,)?) => {
		impl<$($name),+> BinSerialize for ($($name,)+)
		where
			$($name: BinSerialize),+
		{
			type DeserTarget = ($($name::DeserTarget,)+);
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ScanningSequenceAlgorithm;
			const FIXED_WIDTH: Option<usize> = None;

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
				0 $(+ $name.serialized_len())+
			}

			#[inline]
			fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
				let mut cursor = offset;
				$(
					cursor = advance_by_value::<$name>(bytes, cursor)?;
				)+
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
	};
}

impl_tuple!(A);
impl_tuple!(A, B);
impl_tuple!(A, B, C);
impl_tuple!(A, B, C, D);
impl_tuple!(A, B, C, D, E);
impl_tuple!(A, B, C, D, E, F);
impl_tuple!(A, B, C, D, E, F, G);
impl_tuple!(A, B, C, D, E, F, G, H);
impl_tuple!(A, B, C, D, E, F, G, H, I);
impl_tuple!(A, B, C, D, E, F, G, H, I, J);
impl_tuple!(A, B, C, D, E, F, G, H, I, J, K);
impl_tuple!(A, B, C, D, E, F, G, H, I, J, K, L);
