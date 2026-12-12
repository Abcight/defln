use crate::algorithms::{
	AdaptiveSequenceAlgorithm, ByteSequenceAlgorithm, ColumnarOptionAlgorithm,
	ColumnarResultAlgorithm, ColumnarSequenceAlgorithm, ColumnarVecAlgorithm,
	FixedSequenceAlgorithm, PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm,
	PrimitiveSequenceAlgorithm, ScanningSequenceAlgorithm, StandardArrayAlgorithm,
	StringCollectionAlgorithm, decode_owned_utf8, validate_utf8,
};
use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnInitGuard,
	ColumnarSequence, DirectColumnMeasure, F32_SIZE, F64_SIZE, I8_SIZE, I16_SIZE,
	I32_SIZE, I64_SIZE, I128_SIZE, U8_SIZE, U16_SIZE, U32_SIZE, U64_SIZE, U128_SIZE,
	ValidatedRegionMode, advance_by_value, serialized_len_of_sequence,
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
	fn serialize(&self, _buffer: &mut Vec<u8>) -> BinResult<()> {
		Ok(())
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(0)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, 0)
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
	fn serialize(&self, _buffer: &mut Vec<u8>) -> BinResult<()> {
		Ok(())
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(0)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, 0)?;
		Ok(PhantomData)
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
				fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
					buffer.extend_from_slice(&self.to_le_bytes());
					Ok(())
				}

				#[inline]
				fn serialized_len(&self) -> BinResult<usize> {
					Ok($size)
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
				fn decode_validated_region(bytes: &[u8]) -> BinResult<$ty> {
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

impl BinSerialize for u8 {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ByteSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(U8_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::Infallible;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.push(*self);
		Ok(())
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(U8_SIZE)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<u8> {
		ensure_region_len(bytes, U8_SIZE)?;
		Ok(bytes[0])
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		(*self as u64).serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(U64_SIZE)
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
		u64::decode_validated_region(bytes)
			.ok()
			.is_some_and(|value| usize::try_from(value).is_ok())
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> BinResult<usize> {
		let value = u64::decode_validated_region(bytes)?;
		usize::try_from(value).map_err(|_| BinError::LengthOverflow(value))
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		(*self as i64).serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(I64_SIZE)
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
		i64::decode_validated_region(bytes)
			.ok()
			.is_some_and(|value| isize::try_from(value).is_ok())
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> BinResult<isize> {
		let value = i64::decode_validated_region(bytes)?;
		isize::try_from(value).map_err(|_| BinError::InvalidValue {
			type_name: "isize",
			detail: "value out of range for isize",
		})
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
				fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
					self.get().serialize(buffer)
				}

				#[inline]
				fn serialized_len(&self) -> BinResult<usize> {
					Ok($size)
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
						&& <$inner as BinSerialize>::decode_validated_region(bytes)
							.is_ok_and(|value| value != 0)
				}

				#[inline]
				fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
					let value = <$inner as BinSerialize>::decode_validated_region(bytes)?;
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
	const FIXED_WIDTH: Option<usize> = Some(U8_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::ValidateFirst;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.push(u8::from(*self));
		Ok(())
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(U8_SIZE)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<bool> {
		ensure_region_len(bytes, U8_SIZE)?;
		match bytes[0] {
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
	const FIXED_WIDTH: Option<usize> = Some(U32_SIZE);
	const VALIDATED_REGION_MODE: ValidatedRegionMode =
		ValidatedRegionMode::ValidateFirst;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		(*self as u32).serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(U32_SIZE)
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
		u32::decode_validated_region(bytes)
			.ok()
			.is_some_and(|value| char::from_u32(value).is_some())
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> BinResult<char> {
		let value = u32::decode_validated_region(bytes)?;
		char::from_u32(value).ok_or(BinError::InvalidChar(value))
	}
}

impl BinSerialize for str {
	type DeserTarget = String;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		write_len(buffer, self.len())?;
		buffer.extend_from_slice(self.as_bytes());
		Ok(())
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		serialized_len_prefix(self.len())?
			.checked_add(self.len())
			.ok_or(BinError::LengthOverflow(self.len() as u64))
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.as_str().serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.as_ref().serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.as_ref().serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::serialize(self, buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::serialize(self, buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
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
	type SequenceAlgorithm = ColumnarVecAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.as_slice().serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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

	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		if let Some(width) = T::FIXED_WIDTH {
			let total = serialized_len_prefix(self.len())?
				.saturating_add(self.len().saturating_mul(width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len())?;
		for item in self {
			item.serialize(buffer)?;
		}
		Ok(())
	}

	fn serialized_len(&self) -> BinResult<usize> {
		let prefix = serialized_len_prefix(self.len())?;
		if let Some(width) = T::FIXED_WIDTH {
			let payload = self
				.len()
				.checked_mul(width)
				.ok_or(BinError::LengthOverflow(self.len() as u64))?;
			return prefix
				.checked_add(payload)
				.ok_or(BinError::LengthOverflow(payload as u64));
		}
		let mut total = prefix;
		for item in self {
			let len = item.serialized_len()?;
			total = total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
		Ok(total)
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

	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		if let Some(width) = T::FIXED_WIDTH {
			let total = serialized_len_prefix(self.len())?
				.saturating_add(self.len().saturating_mul(width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len())?;
		for item in self {
			item.serialize(buffer)?;
		}
		Ok(())
	}

	fn serialized_len(&self) -> BinResult<usize> {
		let prefix = serialized_len_prefix(self.len())?;
		if let Some(width) = T::FIXED_WIDTH {
			let payload = self
				.len()
				.checked_mul(width)
				.ok_or(BinError::LengthOverflow(self.len() as u64))?;
			return prefix
				.checked_add(payload)
				.ok_or(BinError::LengthOverflow(payload as u64));
		}
		let mut total = prefix;
		for item in self {
			let len = item.serialized_len()?;
			total = total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
		Ok(total)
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
	type SequenceAlgorithm = ColumnarOptionAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		match self {
			Some(value) => {
				buffer.push(1);
				value.serialize(buffer)
			}
			None => {
				buffer.push(0);
				Ok(())
			}
		}
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		let payload = match self {
			Some(value) => value.serialized_len()?,
			None => 0,
		};
		U8_SIZE
			.checked_add(payload)
			.ok_or(BinError::LengthOverflow(payload as u64))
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
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		match self {
			Ok(value) => {
				buffer.push(0);
				value.serialize(buffer)
			}
			Err(error) => {
				buffer.push(1);
				error.serialize(buffer)
			}
		}
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		let payload = match self {
			Ok(value) => value.serialized_len()?,
			Err(error) => error.serialized_len()?,
		};
		U8_SIZE
			.checked_add(payload)
			.ok_or(BinError::LengthOverflow(payload as u64))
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
			fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
				self.as_ref().serialize(buffer)
			}

			#[inline]
			fn serialized_len(&self) -> BinResult<usize> {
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
			fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
				self.as_ref().serialize(buffer)
			}

			#[inline]
			fn serialized_len(&self) -> BinResult<usize> {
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
			fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
				self.as_ref().serialize(buffer)
			}

			#[inline]
			fn serialized_len(&self) -> BinResult<usize> {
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

	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
			let entry_width = key_width.saturating_add(val_width);
			let total = serialized_len_prefix(self.len())?
				.saturating_add(self.len().saturating_mul(entry_width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len())?;
		for (key, value) in self {
			key.serialize(buffer)?;
			value.serialize(buffer)?;
		}
		Ok(())
	}

	fn serialized_len(&self) -> BinResult<usize> {
		let prefix = serialized_len_prefix(self.len())?;
		if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
			let entry_width = key_width
				.checked_add(val_width)
				.ok_or(BinError::LengthOverflow(val_width as u64))?;
			let payload = self
				.len()
				.checked_mul(entry_width)
				.ok_or(BinError::LengthOverflow(self.len() as u64))?;
			return prefix
				.checked_add(payload)
				.ok_or(BinError::LengthOverflow(payload as u64));
		}
		let mut total = prefix;
		for (key, value) in self {
			let key_len = key.serialized_len()?;
			let val_len = value.serialized_len()?;
			total = total
				.checked_add(key_len)
				.and_then(|n| n.checked_add(val_len))
				.ok_or(BinError::LengthOverflow(val_len as u64))?;
		}
		Ok(total)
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

	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
			let entry_width = key_width.saturating_add(val_width);
			let total = serialized_len_prefix(self.len())?
				.saturating_add(self.len().saturating_mul(entry_width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len())?;
		for (key, value) in self {
			key.serialize(buffer)?;
			value.serialize(buffer)?;
		}
		Ok(())
	}

	fn serialized_len(&self) -> BinResult<usize> {
		let prefix = serialized_len_prefix(self.len())?;
		if let (Some(key_width), Some(val_width)) = (K::FIXED_WIDTH, V::FIXED_WIDTH) {
			let entry_width = key_width
				.checked_add(val_width)
				.ok_or(BinError::LengthOverflow(val_width as u64))?;
			let payload = self
				.len()
				.checked_mul(entry_width)
				.ok_or(BinError::LengthOverflow(self.len() as u64))?;
			return prefix
				.checked_add(payload)
				.ok_or(BinError::LengthOverflow(payload as u64));
		}
		let mut total = prefix;
		for (key, value) in self {
			let key_len = key.serialized_len()?;
			let val_len = value.serialized_len()?;
			total = total
				.checked_add(key_len)
				.and_then(|n| n.checked_add(val_len))
				.ok_or(BinError::LengthOverflow(val_len as u64))?;
		}
		Ok(total)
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

	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		if let Some(width) = T::FIXED_WIDTH {
			let total = serialized_len_prefix(self.len())?
				.saturating_add(self.len().saturating_mul(width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len())?;
		for item in self {
			item.serialize(buffer)?;
		}
		Ok(())
	}

	fn serialized_len(&self) -> BinResult<usize> {
		let prefix = serialized_len_prefix(self.len())?;
		if let Some(width) = T::FIXED_WIDTH {
			let payload = self
				.len()
				.checked_mul(width)
				.ok_or(BinError::LengthOverflow(self.len() as u64))?;
			return prefix
				.checked_add(payload)
				.ok_or(BinError::LengthOverflow(payload as u64));
		}
		let mut total = prefix;
		for item in self {
			let len = item.serialized_len()?;
			total = total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
		Ok(total)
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

	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		if let Some(width) = T::FIXED_WIDTH {
			let total = serialized_len_prefix(self.len())?
				.saturating_add(self.len().saturating_mul(width));
			buffer.reserve(total);
		}
		write_len(buffer, self.len())?;
		for item in self {
			item.serialize(buffer)?;
		}
		Ok(())
	}

	fn serialized_len(&self) -> BinResult<usize> {
		let prefix = serialized_len_prefix(self.len())?;
		if let Some(width) = T::FIXED_WIDTH {
			let payload = self
				.len()
				.checked_mul(width)
				.ok_or(BinError::LengthOverflow(self.len() as u64))?;
			return prefix
				.checked_add(payload)
				.ok_or(BinError::LengthOverflow(payload as u64));
		}
		let mut total = prefix;
		for item in self {
			let len = item.serialized_len()?;
			total = total
				.checked_add(len)
				.ok_or(BinError::LengthOverflow(len as u64))?;
		}
		Ok(total)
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
	fn serialize(&self, _buffer: &mut Vec<u8>) -> BinResult<()> {
		Ok(())
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(0)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, 0)?;
		Ok(RangeFull)
	}
}

impl<T: BinSerialize> BinSerialize for Range<T> {
	type DeserTarget = Range<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.start.serialize(buffer)?;
		self.end.serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		let start = self.start.serialized_len()?;
		let end = self.end.serialized_len()?;
		start
			.checked_add(end)
			.ok_or(BinError::LengthOverflow(end as u64))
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.start().serialize(buffer)?;
		self.end().serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		let start = self.start().serialized_len()?;
		let end = self.end().serialized_len()?;
		start
			.checked_add(end)
			.ok_or(BinError::LengthOverflow(end as u64))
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.start.serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.end.serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		self.end.serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.reserve(DURATION_SIZE);
		self.as_secs().serialize(buffer)?;
		self.subsec_nanos().serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(DURATION_SIZE)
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
		let nanos = u32::decode_validated_region(&bytes[U64_SIZE..DURATION_SIZE])?;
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
				.is_ok_and(|nanos| nanos < 1_000_000_000)
	}

	#[inline]
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, DURATION_SIZE)?;
		let secs = u64::decode_validated_region(&bytes[..U64_SIZE])?;
		let nanos = u32::decode_validated_region(&bytes[U64_SIZE..DURATION_SIZE])?;
		duration_from_parts(secs, nanos)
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.extend_from_slice(&self.octets());
		Ok(())
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(4)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		let octets: [u8; 4] =
			bytes
				.try_into()
				.map_err(|_| BinError::InvalidRegionLength {
					expected: 4,
					actual: bytes.len(),
				})?;
		Ok(Ipv4Addr::from(octets))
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.extend_from_slice(&self.octets());
		Ok(())
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(16)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		let octets: [u8; 16] =
			bytes
				.try_into()
				.map_err(|_| BinError::InvalidRegionLength {
					expected: 16,
					actual: bytes.len(),
				})?;
		Ok(Ipv6Addr::from(octets))
	}
}

impl BinSerialize for IpAddr {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		match self {
			Self::V4(addr) => {
				buffer.push(0);
				addr.serialize(buffer)
			}
			Self::V6(addr) => {
				buffer.push(1);
				addr.serialize(buffer)
			}
		}
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(U8_SIZE
			+ match self {
				Self::V4(_) => 4,
				Self::V6(_) => 16,
			})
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.reserve(SOCKET_V4_SIZE);
		self.ip().serialize(buffer)?;
		self.port().serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(SOCKET_V4_SIZE)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, SOCKET_V4_SIZE)?;
		let ip = Ipv4Addr::decode_validated_region(&bytes[..4])?;
		let port = u16::decode_validated_region(&bytes[4..SOCKET_V4_SIZE])?;
		Ok(SocketAddrV4::new(ip, port))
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
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		buffer.reserve(SOCKET_V6_SIZE);
		self.ip().serialize(buffer)?;
		self.port().serialize(buffer)?;
		self.flowinfo().serialize(buffer)?;
		self.scope_id().serialize(buffer)
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(SOCKET_V6_SIZE)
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
	fn decode_validated_region(bytes: &[u8]) -> BinResult<Self::DeserTarget> {
		ensure_region_len(bytes, SOCKET_V6_SIZE)?;
		let ip = Ipv6Addr::decode_validated_region(&bytes[..16])?;
		let port = u16::decode_validated_region(&bytes[16..18])?;
		let flowinfo = u32::decode_validated_region(&bytes[18..22])?;
		let scope_id = u32::decode_validated_region(&bytes[22..26])?;
		Ok(SocketAddrV6::new(ip, port, flowinfo, scope_id))
	}
}

impl BinSerialize for SocketAddr {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
		match self {
			Self::V4(addr) => {
				buffer.push(0);
				addr.serialize(buffer)
			}
			Self::V6(addr) => {
				buffer.push(1);
				addr.serialize(buffer)
			}
		}
	}

	#[inline]
	fn serialized_len(&self) -> BinResult<usize> {
		Ok(U8_SIZE
			+ match self {
				Self::V4(_) => SOCKET_V4_SIZE,
				Self::V6(_) => SOCKET_V6_SIZE,
			})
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
	($arity:literal; $($idx:tt => $name:ident),+ $(,)?) => {
		impl<$($name),+> BinSerialize for ($($name,)+)
		where
			$($name: BinSerialize),+
		{
			type DeserTarget = ($($name::DeserTarget,)+);
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ColumnarSequenceAlgorithm;
			const FIXED_WIDTH: Option<usize> = None;

			#[inline]
			#[allow(non_snake_case)]
			fn serialize(&self, buffer: &mut Vec<u8>) -> BinResult<()> {
				let ($($name,)+) = self;
				$($name.serialize(buffer)?;)+
				Ok(())
			}

			#[inline]
			#[allow(non_snake_case)]
			fn serialized_len(&self) -> BinResult<usize> {
				let ($($name,)+) = self;
				let mut total = 0usize;
				$(
					let len = $name.serialized_len()?;
					total = total
						.checked_add(len)
						.ok_or(BinError::LengthOverflow(len as u64))?;
				)+
				Ok(total)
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

		impl<$($name),+> ColumnarSequence for ($($name,)+)
		where
			$($name: BinSerialize),+
		{
			#[inline]
			fn min_column_bytes(count: usize) -> Option<usize> {
				let mut total = 0usize;
				$(
					total = total.checked_add(
						<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::min_column_bytes(count)?,
					)?;
				)+
				Some(total)
			}

			fn column_size_hint_slice(values: &[Self]) -> usize {
				let count = values.len();
				let mut total = 0usize;
				$(
					total = total.saturating_add(
						<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_size_hint(
							values.iter().map(|item| &item.$idx),
							count,
						),
					);
				)+
				total
			}

			#[allow(non_snake_case)]
			fn serialize_slice_with_len(
				values: &[Self],
				buffer: &mut Vec<u8>,
			) -> BinResult<()> {
				let count = values.len();
				if count == 0 {
					return write_len(buffer, 0);
				}
				let all_direct = true $(&& <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::SUPPORTS_DIRECT_ENCODE)+;
				if all_direct {
					$(let mut $name = DirectColumnMeasure::default();)+
					let needs_measure = false $(|| <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::DIRECT_NEEDS_MEASURE)+;
					if needs_measure {
						for item in values {
							$(
								if <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::DIRECT_NEEDS_MEASURE {
									<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_measure_one(&item.$idx, &mut $name)?;
								}
							)+
						}
					}
					let mut total = 0usize;
					$(
						let len_col = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_measured_len(count, &$name)?;
						total = total
							.checked_add(len_col)
							.ok_or(BinError::LengthOverflow(len_col as u64))?;
					)+
					let prefix = serialized_len_prefix(count)?;
					let reserve_len = prefix
						.checked_add(total)
						.ok_or(BinError::LengthOverflow(total as u64))?;
					buffer.reserve(reserve_len);
					write_len(buffer, count)?;
					let start = buffer.len();
					let spare_all = buffer.spare_capacity_mut();
					let spare_len = spare_all.len();
					let mut spare = spare_all.get_mut(..total).ok_or(
						BinError::InvalidRegionLength {
							expected: total,
							actual: spare_len,
						},
					)?;
					$(
						let len_col = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_measured_len(count, &$name)?;
						let rem_len = spare.len();
						let (col_dst, rest) = spare.split_at_mut_checked(len_col).ok_or(
							BinError::InvalidRegionLength {
								expected: len_col,
								actual: rem_len,
							},
						)?;
						spare = rest;
						let mut $name = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_init_writer(col_dst, count, &$name)?;
					)+
					let _ = spare;
					for chunk in values.chunks(64) {
						let tile_len = chunk.len();
						$(
							<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_write_tile(
								&mut $name,
								chunk.iter().map(|item| &item.$idx),
								tile_len,
							)?;
						)+
					}
					$($name.finish()?;)+
					// SAFETY: Every disjoint column writer verified `pos == dst.len()`,
					// initializing all `total` bytes in `start..start + total`.
					unsafe { buffer.set_len(start + total); }
					return Ok(());
				}
				let prefix = serialized_len_prefix(count)?;
				let min_needed = prefix.saturating_add(
					Self::min_column_bytes(count).unwrap_or(usize::MAX),
				);
				if buffer.capacity() - buffer.len() < min_needed {
					buffer.reserve(prefix.saturating_add(Self::column_size_hint_slice(values)));
				}
				write_len(buffer, count)?;
				Self::serialize_column_slice(values, buffer)
			}

			#[allow(non_snake_case)]
			fn serialize_column_slice(
				values: &[Self],
				buffer: &mut Vec<u8>,
			) -> BinResult<()> {
				let count = values.len();
				let all_direct = true $(&& <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::SUPPORTS_DIRECT_ENCODE)+;
				if all_direct {
					$(let mut $name = DirectColumnMeasure::default();)+
					let needs_measure = false $(|| <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::DIRECT_NEEDS_MEASURE)+;
					if needs_measure {
						for item in values {
							$(
								if <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::DIRECT_NEEDS_MEASURE {
									<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_measure_one(&item.$idx, &mut $name)?;
								}
							)+
						}
					}
					let mut total = 0usize;
					$(
						let len_col = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_measured_len(count, &$name)?;
						total = total
							.checked_add(len_col)
							.ok_or(BinError::LengthOverflow(len_col as u64))?;
					)+
					buffer.reserve(total);
					let start = buffer.len();
					let spare_all = buffer.spare_capacity_mut();
					let spare_len = spare_all.len();
					let mut spare = spare_all.get_mut(..total).ok_or(
						BinError::InvalidRegionLength {
							expected: total,
							actual: spare_len,
						},
					)?;
					$(
						let len_col = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_measured_len(count, &$name)?;
						let rem_len = spare.len();
						let (col_dst, rest) = spare.split_at_mut_checked(len_col).ok_or(
							BinError::InvalidRegionLength {
								expected: len_col,
								actual: rem_len,
							},
						)?;
						spare = rest;
						let mut $name = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_init_writer(col_dst, count, &$name)?;
					)+
					let _ = spare;
					for chunk in values.chunks(64) {
						let tile_len = chunk.len();
						$(
							<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::direct_write_tile(
								&mut $name,
								chunk.iter().map(|item| &item.$idx),
								tile_len,
							)?;
						)+
					}
					$($name.finish()?;)+
					// SAFETY: Every disjoint column writer verified `pos == dst.len()`,
					// initializing all `total` bytes in `start..start + total`.
					unsafe { buffer.set_len(start + total); }
					return Ok(());
				}
				let mut fixed_hint = 0usize;
				$(
					if $name::FIXED_WIDTH.is_some() {
						fixed_hint = fixed_hint.saturating_add(
							<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_size_hint(
								values.iter().map(|item| &item.$idx),
								count,
							),
						);
					}
				)+
				if buffer.capacity() - buffer.len() < fixed_hint || buffer.capacity() == buffer.len() {
					let mut total_hint = fixed_hint;
					$(
						if $name::FIXED_WIDTH.is_none() {
							total_hint = total_hint.saturating_add(
								<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_size_hint(
									values.iter().map(|item| &item.$idx),
									count,
								),
							);
						}
					)+
					buffer.reserve(total_hint);
				}
				$(
					<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::serialize_column(
						values.iter().map(|item| &item.$idx),
						count,
						buffer,
					)?;
				)+
				Ok(())
			}

			fn serialize_column_refs(
				values: &[&Self],
				buffer: &mut Vec<u8>,
			) -> BinResult<()> {
				let count = values.len();
				let mut fixed_hint = 0usize;
				$(
					if $name::FIXED_WIDTH.is_some() {
						fixed_hint = fixed_hint.saturating_add(
							<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_size_hint(
								values.iter().map(|item| &item.$idx),
								count,
							),
						);
					}
				)+
				if buffer.capacity() - buffer.len() < fixed_hint || buffer.capacity() == buffer.len() {
					let mut total_hint = fixed_hint;
					$(
						if $name::FIXED_WIDTH.is_none() {
							total_hint = total_hint.saturating_add(
								<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_size_hint(
									values.iter().map(|item| &item.$idx),
									count,
								),
							);
						}
					)+
					buffer.reserve(total_hint);
				}
				$(
					<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::serialize_column(
						values.iter().map(|item| &item.$idx),
						count,
						buffer,
					)?;
				)+
				Ok(())
			}

			fn column_serialized_len_slice(values: &[Self]) -> BinResult<usize> {
				let count = values.len();
				let mut total = 0usize;
				$(
					let col_len = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_serialized_len(
						values.iter().map(|item| &item.$idx),
						count,
					)?;
					total = total
						.checked_add(col_len)
						.ok_or(BinError::LengthOverflow(col_len as u64))?;
				)+
				Ok(total)
			}

			fn column_serialized_len_refs(values: &[&Self]) -> BinResult<usize> {
				let count = values.len();
				let mut total = 0usize;
				$(
					let col_len = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_serialized_len(
						values.iter().map(|item| &item.$idx),
						count,
					)?;
					total = total
						.checked_add(col_len)
						.ok_or(BinError::LengthOverflow(col_len as u64))?;
				)+
				Ok(total)
			}

			fn column_serialized_len_at(
				bytes: &[u8],
				offset: usize,
				count: usize,
			) -> BinResult<usize> {
				let mut cursor = offset;
				$(
					let len = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_serialized_len_at(
						bytes, cursor, count,
					)?;
					cursor = cursor
						.checked_add(len)
						.ok_or(BinError::LengthOverflow(len as u64))?;
				)+
				Ok(cursor - offset)
			}

			#[allow(non_snake_case)]
			fn deserialize_column(
				reader: &mut BinReader<'_>,
				count: usize,
			) -> BinResult<Vec<Self::DeserTarget>> {
				let min_bytes = <Self as ColumnarSequence>::min_column_bytes(count)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				if min_bytes > reader.remaining() {
					return Err(BinError::UnexpectedEof {
						needed: min_bytes,
						remaining: reader.remaining(),
					});
				}
				let guard = ColumnInitGuard::<Self::DeserTarget, $arity, _>::new(
					count,
					|ptr, counts| {
						$(
							if std::mem::needs_drop::<$name::DeserTarget>() {
								let written = counts[$idx].load(std::sync::atomic::Ordering::Acquire);
								for i in 0..written {
									// SAFETY: Column `$idx` initialized elements `0..written` via `ptr::write`.
									unsafe {
										std::ptr::drop_in_place(std::ptr::addr_of_mut!((*ptr.add(i)).$idx));
									}
								}
							}
						)+
					},
				);
				let raw = guard.base_ptr();
				$(
					{
						let mut tracker = guard.tracker($idx);
						<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::decode_column_into(
							reader,
							count,
							|idx, val| {
								// SAFETY: `idx < count`, writing to disjoint tuple field `$idx`
								// of an uninitialized `Self::DeserTarget` slot.
								unsafe {
									std::ptr::addr_of_mut!((*raw.as_ptr().add(idx)).$idx)
										.write(val);
								}
								if std::mem::needs_drop::<$name::DeserTarget>() {
									tracker.mark_written(idx);
								}
							},
						)?;
					}
				)+
				// SAFETY: Every tuple field `0..$arity` has been written for all `0..count`.
				Ok(unsafe { guard.into_vec() })
			}

			#[allow(non_snake_case)]
			fn deserialize_column_par(
				reader: &mut BinReader<'_>,
				count: usize,
			) -> BinResult<Vec<Self::DeserTarget>> {
				let min_bytes = <Self as ColumnarSequence>::min_column_bytes(count)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				if min_bytes > reader.remaining() {
					return Err(BinError::UnexpectedEof {
						needed: min_bytes,
						remaining: reader.remaining(),
					});
				}
				let guard = ColumnInitGuard::<Self::DeserTarget, $arity, _>::new(
					count,
					|ptr, counts| {
						$(
							if std::mem::needs_drop::<$name::DeserTarget>() {
								let written = counts[$idx].load(std::sync::atomic::Ordering::Acquire);
								for i in 0..written {
									// SAFETY: Column `$idx` initialized elements `0..written` via `ptr::write`.
									unsafe {
										std::ptr::drop_in_place(std::ptr::addr_of_mut!((*ptr.add(i)).$idx));
									}
								}
							}
						)+
					},
				);
				let raw = guard.base_ptr();
				$(
					{
						let mut tracker = guard.tracker($idx);
						<$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::decode_column_par_into(
							reader,
							count,
							|idx, val| {
								// SAFETY: `idx < count`, writing to disjoint tuple field `$idx`
								// of an uninitialized `Self::DeserTarget` slot.
								unsafe {
									std::ptr::addr_of_mut!((*raw.as_ptr().add(idx)).$idx)
										.write(val);
								}
								if std::mem::needs_drop::<$name::DeserTarget>() {
									tracker.mark_written(idx);
								}
							},
						)?;
					}
				)+
				// SAFETY: Every tuple field `0..$arity` has been written for all `0..count`.
				Ok(unsafe { guard.into_vec() })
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
					let $name = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::deserialize_column_element(
						bytes, cursor, count, index,
					)?;
					let len = <$name::SequenceAlgorithm as BinarySequenceAlgorithm<$name>>::column_serialized_len_at(
						bytes, cursor, count,
					)?;
					cursor = cursor
						.checked_add(len)
						.ok_or(BinError::LengthOverflow(len as u64))?;
				)+
				let _ = cursor;
				Ok(($($name,)+))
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
