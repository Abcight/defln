use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
use std::hash::{BuildHasher, Hash};
use std::marker::PhantomData;
use std::mem::size_of;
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
	ColumnarSequence, FixedWidth, ParColumnCursor, SequenceColumnExt,
	advance_by_value, ensure_progress, serialized_len_of_sequence,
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

// ---------------------------------------------------------------------------
// Zero-width and fixed-width primitives
// ---------------------------------------------------------------------------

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
				fn deserialize(_reader: &mut BinReader<'_>) -> BinResult<Self> {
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
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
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
	($($ty:ty => $seq:ident),* $(,)?) => {
		$(
			impl BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = $seq;
				const WIRE_WIDTH: WireWidth = WireWidth::fixed(size_of::<$ty>());

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					buffer.extend_from_slice(&self.to_le_bytes());
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
					Ok(Self::from_le_bytes(reader.read_array::<{ size_of::<$ty>() }>()?))
				}
			}

			impl FixedWidth for $ty {
				const WIDTH: usize = size_of::<$ty>();

				#[inline(always)]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					ensure_region_len(destination, Self::WIDTH)?;
					destination.copy_from_slice(&self.to_le_bytes());
					Ok(())
				}

				#[inline(always)]
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
					let array: [u8; size_of::<$ty>()] = bytes.try_into().map_err(|_| {
						BinError::InvalidRegionLength {
							expected: Self::WIDTH,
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
	u8 => ByteSequenceAlgorithm,
	u16 => FixedSequenceAlgorithm,
	u32 => FixedSequenceAlgorithm,
	u64 => FixedSequenceAlgorithm,
	u128 => FixedSequenceAlgorithm,
	i8 => FixedSequenceAlgorithm,
	i16 => FixedSequenceAlgorithm,
	i32 => FixedSequenceAlgorithm,
	i64 => FixedSequenceAlgorithm,
	i128 => FixedSequenceAlgorithm,
	f32 => FixedSequenceAlgorithm,
	f64 => FixedSequenceAlgorithm,
);

/// Implements `BinSerialize` and `FixedWidth` for a type converted to/from an
/// underlying fixed-width wire type `$wire`.
macro_rules! impl_fixed_via {
	($(
		$ty:ty => ($wire:ty, $arr:ident, $seq:ident, |$s:ident| $to_wire:expr, |$v:ident| $from_wire:expr)
	),* $(,)?) => {
		$(
			impl BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = $arr;
				type SequenceAlgorithm = $seq;
				const WIRE_WIDTH: WireWidth = <$wire as BinSerialize>::WIRE_WIDTH;

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					let $s = self;
					($to_wire).serialize(buffer);
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
					let $v = <$wire as BinSerialize>::deserialize(reader)?;
					$from_wire
				}
			}

			impl FixedWidth for $ty {
				const WIDTH: usize = <$wire as FixedWidth>::WIDTH;

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					let $s = self;
					($to_wire).encode_region(destination)
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
					let $v = <$wire as FixedWidth>::decode_region(bytes)?;
					$from_wire
				}
			}
		)*
	};
}

impl_fixed_via!(
	usize => (u64, StandardArrayAlgorithm, FixedSequenceAlgorithm,
		|s| *s as u64,
		|v| usize::try_from(v).map_err(|_| BinError::LengthOverflow(v))),
	isize => (i64, StandardArrayAlgorithm, FixedSequenceAlgorithm,
		|s| *s as i64,
		|v| isize::try_from(v).map_err(|_| BinError::InvalidValue {
			type_name: "isize",
			detail: "value out of range for isize",
		})),
	bool => (u8, PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm,
		|s| u8::from(*s),
		|v| match v {
			0 => Ok(false),
			1 => Ok(true),
			other => Err(BinError::InvalidBool(other)),
		}),
	char => (u32, StandardArrayAlgorithm, FixedSequenceAlgorithm,
		|s| *s as u32,
		|v| char::from_u32(v).ok_or(BinError::InvalidChar(v))),
);

macro_rules! impl_nonzero {
	($($nz:ident => $inner:ty),* $(,)?) => {
		impl_fixed_via!($(
			$nz => ($inner, StandardArrayAlgorithm, FixedSequenceAlgorithm,
				|s| s.get(),
				|v| $nz::new(v).ok_or(BinError::InvalidValue {
					type_name: stringify!($nz),
					detail: "value must be non-zero",
				}))
		),*);
	};
}

impl_nonzero!(
	NonZeroU8 => u8,
	NonZeroU16 => u16,
	NonZeroU32 => u32,
	NonZeroU64 => u64,
	NonZeroU128 => u128,
	NonZeroUsize => usize,
	NonZeroI8 => i8,
	NonZeroI16 => i16,
	NonZeroI32 => i32,
	NonZeroI64 => i64,
	NonZeroI128 => i128,
	NonZeroIsize => isize,
);

// ---------------------------------------------------------------------------
// Strings, slices, arrays, Vec
// ---------------------------------------------------------------------------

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
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<String> {
		let len = read_len(reader)?;
		decode_owned_utf8(reader.read_exact(len)?)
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
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		<str as BinSerialize>::deserialize(reader)
	}
}

impl BinSerialize for Cow<'_, str> {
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

impl<T> BinSerialize for Cow<'_, [T]>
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

impl<T: BinSerialize> BinSerialize for [T] {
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

impl<T: BinSerialize, const N: usize> BinSerialize for [T; N] {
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

impl<T: FixedWidth, const N: usize> FixedWidth for [T; N] {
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

impl<T: BinSerialize> BinSerialize for Vec<T> {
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

// ---------------------------------------------------------------------------
// Option, Result, smart pointers
// ---------------------------------------------------------------------------

impl<T: BinSerialize> BinSerialize for Option<T> {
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
			None => buffer.push(0),
		}
	}

	#[inline]
	fn serialized_len(&self) -> usize {
		1 + match self {
			Some(value) => value.serialized_len(),
			None => 0,
		}
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		match read_u8_at(bytes, offset)? {
			0 => Ok(1),
			1 => {
				let value_offset = offset
					.checked_add(1)
					.ok_or(BinError::LengthOverflow(1))?;
				let value_len = T::serialized_len_at(bytes, value_offset)?;
				1usize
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

impl<T: BinSerialize, E: BinSerialize> BinSerialize for Result<T, E> {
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
		1 + match self {
			Ok(value) => value.serialized_len(),
			Err(error) => error.serialized_len(),
		}
	}

	#[inline]
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let tag = read_u8_at(bytes, offset)?;
		let payload_offset = offset
			.checked_add(1)
			.ok_or(BinError::LengthOverflow(1))?;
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
		1usize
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
		impl<T: BinSerialize> BinSerialize for $ptr<T> {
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

		impl<T: BinSerialize> BinSerialize for $ptr<[T]> {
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
			fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
				let len = read_len(reader)?;
				Ok($ptr::from(validate_utf8(reader.read_exact(len)?)?))
			}
		}
	};
}

impl_smart_pointer!(Box);
impl_smart_pointer!(Arc);
impl_smart_pointer!(Rc);

// ---------------------------------------------------------------------------
// Standard library collections (VecDeque, LinkedList, HashSet/BTreeSet, Maps)
// ---------------------------------------------------------------------------

fn serialize_iter_seq<'a, T: BinSerialize + 'a>(
	iter: impl ExactSizeIterator<Item = &'a T>,
	buffer: &mut Vec<u8>,
) {
	let len = iter.len();
	if let Some(width) = T::WIRE_WIDTH.as_fixed() {
		buffer.reserve(
			serialized_len_prefix(len).saturating_add(len.saturating_mul(width)),
		);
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
	prefix + iter.map(BinSerialize::serialized_len).sum::<usize>()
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

macro_rules! impl_seq_collection {
	(
		impl[$($gen:tt)*] $ty:ty => $target:ty
		where [$($bound:tt)*]
		overhead = $overhead:expr,
		make = $make:expr,
		push = $push:expr
	) => {
		impl<$($gen)*> BinSerialize for $ty
		where
			$($bound)*
		{
			type DeserTarget = $target;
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
				serialized_len_of_sequence::<T>(bytes, offset, $overhead)
			}

			fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				deserialize_seq_into::<T, _>(reader, $overhead, false, $make, $push)
			}

			fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				deserialize_seq_into::<T, _>(reader, $overhead, true, $make, $push)
			}
		}
	};
}

impl_seq_collection!(
	impl[T] VecDeque<T> => VecDeque<T::DeserTarget>
	where [T: BinSerialize]
	overhead = 0,
	make = VecDeque::with_capacity,
	push = VecDeque::push_back
);

impl_seq_collection!(
	impl[T] LinkedList<T> => LinkedList<T::DeserTarget>
	where [T: BinSerialize]
	overhead = 2 * size_of::<usize>(),
	make = |_| LinkedList::new(),
	push = LinkedList::push_back
);

impl_seq_collection!(
	impl[T, S] HashSet<T, S> => HashSet<T::DeserTarget, S>
	where [T: BinSerialize + Eq + Hash, T::DeserTarget: Eq + Hash, S: BuildHasher + Default]
	overhead = 0,
	make = |cap| HashSet::with_capacity_and_hasher(cap, S::default()),
	push = |s: &mut HashSet<_, _>, v| { s.insert(v); }
);

impl_seq_collection!(
	impl[T] BTreeSet<T> => BTreeSet<T::DeserTarget>
	where [T: BinSerialize + Ord, T::DeserTarget: Ord]
	overhead = 0,
	make = |_| BTreeSet::new(),
	push = |s: &mut BTreeSet<_>, v| { s.insert(v); }
);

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
		buffer.reserve(
			serialized_len_prefix(len).saturating_add(len.saturating_mul(entry_width)),
		);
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
	prefix
		+ iter
			.map(|(k, v)| k.serialized_len() + v.serialized_len())
			.sum::<usize>()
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

macro_rules! impl_map_collection {
	(
		impl[$($gen:tt)*] $ty:ty => $target:ty
		where [$($bound:tt)*]
		make = $make:expr,
		insert = $insert:expr
	) => {
		impl<$($gen)*> BinSerialize for $ty
		where
			$($bound)*
		{
			type DeserTarget = $target;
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
				deserialize_map_into::<K, V, _>(reader, false, $make, $insert)
			}

			fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				deserialize_map_into::<K, V, _>(reader, true, $make, $insert)
			}
		}
	};
}

impl_map_collection!(
	impl[K, V, S] HashMap<K, V, S> => HashMap<K::DeserTarget, V::DeserTarget, S>
	where [K: BinSerialize + Eq + Hash, V: BinSerialize, K::DeserTarget: Eq + Hash, S: BuildHasher + Default]
	make = |cap| HashMap::with_capacity_and_hasher(cap, S::default()),
	insert = |m: &mut HashMap<_, _, _>, k, v| { m.insert(k, v); }
);

impl_map_collection!(
	impl[K, V] BTreeMap<K, V> => BTreeMap<K::DeserTarget, V::DeserTarget>
	where [K: BinSerialize + Ord, V: BinSerialize, K::DeserTarget: Ord]
	make = |_| BTreeMap::new(),
	insert = |m: &mut BTreeMap<_, _>, k, v| { m.insert(k, v); }
);

// ---------------------------------------------------------------------------
// Ranges, Duration, and networking types
// ---------------------------------------------------------------------------

macro_rules! impl_double_bound_range {
	($($ty:ident => (|$s:ident| ($start:expr, $end:expr), |$a:ident, $b:ident| $ctor:expr)),* $(,)?) => {
		$(
			impl<T: BinSerialize> BinSerialize for $ty<T> {
				type DeserTarget = $ty<T::DeserTarget>;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = ScanningSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = zero_width_of::<T>();

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					let $s = self;
					($start).serialize(buffer);
					($end).serialize(buffer);
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					let $s = self;
					($start).serialized_len() + ($end).serialized_len()
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					let cursor = advance_by_value::<T>(bytes, offset)?;
					Ok(advance_by_value::<T>(bytes, cursor)? - offset)
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					let $a = T::deserialize(reader)?;
					let $b = T::deserialize(reader)?;
					Ok($ctor)
				}

				#[inline]
				fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					let $a = T::deserialize_par(reader)?;
					let $b = T::deserialize_par(reader)?;
					Ok($ctor)
				}
			}
		)*
	};
}

impl_double_bound_range!(
	Range => (|s| (&s.start, &s.end), |start, end| Range { start, end }),
	RangeInclusive => (|s| (s.start(), s.end()), |start, end| RangeInclusive::new(start, end)),
);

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

/// Implements `BinSerialize` + `FixedWidth` for a fixed-width composite struct
/// whose wire layout is a sequence of `FixedWidth` fields.
macro_rules! impl_fixed_composite {
	(
		$ty:ty, width = $width:expr;
		fields = [$(($f:ident: $fty:ty, $start:expr, $end:expr, |$s:ident| $get:expr)),+ $(,)?];
		build = |$($arg:ident),+| $build:expr
	) => {
		impl BinSerialize for $ty {
			type DeserTarget = Self;
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = FixedSequenceAlgorithm;
			const WIRE_WIDTH: WireWidth = WireWidth::fixed($width);

			#[inline]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				buffer.reserve($width);
				$({ let $s = self; ($get).serialize(buffer); })+
			}

			#[inline]
			fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
				$(let $f = <$fty as BinSerialize>::deserialize(reader)?;)+
				let ($($arg,)+) = ($($f,)+);
				$build
			}
		}

		impl FixedWidth for $ty {
			const WIDTH: usize = $width;

			#[inline]
			fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
				ensure_region_len(destination, $width)?;
				$({
					let $s = self;
					($get).encode_region(&mut destination[$start..$end])?;
				})+
				Ok(())
			}

			#[inline]
			fn decode_region(bytes: &[u8]) -> BinResult<Self> {
				ensure_region_len(bytes, $width)?;
				$(let $f = <$fty as FixedWidth>::decode_region(&bytes[$start..$end])?;)+
				let ($($arg,)+) = ($($f,)+);
				$build
			}
		}
	};
}

impl_fixed_composite!(
	Duration, width = 12;
	fields = [
		(secs: u64, 0, 8, |s| s.as_secs()),
		(nanos: u32, 8, 12, |s| s.subsec_nanos()),
	];
	build = |secs, nanos| {
		if nanos >= 1_000_000_000 {
			return Err(BinError::InvalidValue {
				type_name: "Duration",
				detail: "subsec_nanos must be < 1_000_000_000",
			});
		}
		Ok(Duration::new(secs, nanos))
	}
);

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
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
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
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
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

impl_fixed_composite!(
	SocketAddrV4, width = 6;
	fields = [
		(ip: Ipv4Addr, 0, 4, |s| *s.ip()),
		(port: u16, 4, 6, |s| s.port()),
	];
	build = |ip, port| Ok(SocketAddrV4::new(ip, port))
);

impl_fixed_composite!(
	SocketAddrV6, width = 26;
	fields = [
		(ip: Ipv6Addr, 0, 16, |s| *s.ip()),
		(port: u16, 16, 18, |s| s.port()),
		(flowinfo: u32, 18, 22, |s| s.flowinfo()),
		(scope_id: u32, 22, 26, |s| s.scope_id()),
	];
	build = |ip, port, flowinfo, scope_id| {
		Ok(SocketAddrV6::new(ip, port, flowinfo, scope_id))
	}
);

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
					1 + match self { Self::V4(_) => $v4_len, Self::V6(_) => $v6_len }
				}

				#[inline]
				fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
					let total = match read_u8_at(bytes, offset)? {
						0 => 1 + $v4_len,
						1 => 1 + $v6_len,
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
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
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

impl_v4_v6_enum!(
	IpAddr => (Ipv4Addr, 4, Ipv6Addr, 16),
	SocketAddr => (SocketAddrV4, 6, SocketAddrV6, 26),
);

// ---------------------------------------------------------------------------
// Tuples (1..=12) with columnar sequence support
// ---------------------------------------------------------------------------

macro_rules! impl_tuple {
	($($idx:tt => $name:ident),+ $(,)?) => {
		impl<$($name: BinSerialize),+> BinSerialize for ($($name,)+) {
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

		impl<$($name: BinSerialize),+> ColumnarSequence for ($($name,)+) {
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

			#[allow(non_snake_case)]
			fn serialize_column_items<S: Borrow<Self>>(
				values: &[S],
				with_len: bool,
				buffer: &mut Vec<u8>,
			) {
				let count = values.len();
				if count == 0 {
					if with_len {
						write_len(buffer, 0);
					}
					return;
				}
				if const {
					true $(&& <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct::LAYOUT.supported())+
				} {
					$(let mut $name = <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct::default();)+
					if const {
						false $(|| <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct::LAYOUT.needs_measure())+
					} {
						for item in values {
							let item = item.borrow();
							$(
								if <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct::LAYOUT.needs_measure() {
									$name.measure(&item.$idx);
								}
							)+
						}
					}
					let total = 0usize $(+ $name.measured_len(count))+;
					if with_len {
						buffer.reserve(serialized_len_prefix(count) + total);
						write_len(buffer, count);
					}
					append_reserved_vec(buffer, total, |mut region| {
						$(
							let len_col = $name.measured_len(count);
							let mut $name = $name.init_writer(region.take_prefix(len_col), count);
						)+
						for chunk in values.chunks(64) {
							let tile_len = chunk.len();
							$(
								<<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::Direct as DirectEncode<$name>>::write_tile(
									&mut $name,
									chunk.iter().map(|item| &item.borrow().$idx),
									tile_len,
								);
							)+
						}
						$($name.finish();)+
					});
					return;
				}
				let prefix = if with_len { serialized_len_prefix(count) } else { 0 };
				let min_needed = prefix.saturating_add(
					<Self as ColumnarSequence>::min_column_bytes(count).unwrap_or(usize::MAX),
				);
				if buffer.capacity() - buffer.len() < min_needed {
					let hint = 0usize $(.saturating_add(
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_size_hint(
							values.iter().map(|item| &item.borrow().$idx),
							count,
						)
					))+;
					buffer.reserve(prefix.saturating_add(hint));
				}
				if with_len {
					write_len(buffer, count);
				}
				$(
					<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::serialize_column(
						values.iter().map(|item| &item.borrow().$idx),
						count,
						buffer,
					);
				)+
			}

			fn column_serialized_len_items<S: Borrow<Self>>(values: &[S]) -> usize {
				let count = values.len();
				0usize $(+ <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_serialized_len(
					values.iter().map(|item| &item.borrow().$idx),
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
				Self::deserialize_column_range(reader, count, 0..count)
			}

			#[allow(non_snake_case)]
			fn deserialize_column_range(
				reader: &mut BinReader<'_>,
				count: usize,
				range: Range<usize>,
			) -> BinResult<Vec<Self::DeserTarget>> {
				let min_bytes = <Self as ColumnarSequence>::min_column_bytes(count)
					.ok_or(BinError::LengthOverflow(count as u64))?;
				if min_bytes > reader.remaining() {
					return Err(BinError::UnexpectedEof {
						needed: min_bytes,
						remaining: reader.remaining(),
					});
				}
				$(
					let mut $name = if range.len() == count {
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_cursor(reader, count)?
					} else {
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_cursor_range(
							reader, count, range.clone(),
						)?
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
				$(
					let mut $name = <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_par_cursor(
						reader, count,
					)?.into_cursor()?;
				)+
				let mut out = Vec::with_capacity(count);
				for _ in 0..count {
					let item = ($($name.next_item()?,)+);
					if out.len() == out.capacity() {
						return Err(BinError::LengthOverflow(count as u64));
					}
					out.push(item);
				}
				Ok(out)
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
	};
}

impl_tuple!(0 => A);
impl_tuple!(0 => A, 1 => B);
impl_tuple!(0 => A, 1 => B, 2 => C);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D, 4 => E);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H, 8 => I);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H, 8 => I, 9 => J);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H, 8 => I, 9 => J, 10 => K);
impl_tuple!(0 => A, 1 => B, 2 => C, 3 => D, 4 => E, 5 => F, 6 => G, 7 => H, 8 => I, 9 => J, 10 => K, 11 => L);
