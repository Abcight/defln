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

use crate::__private::{
	ColumnCursor, ColumnarSequence, FixedRegionDecode, ParColumnCursor,
	SequenceColumnExt, begin_columnar_fallback, check_region_len,
};
use crate::algorithms::{
	ByteSequenceAlgorithm, ColumnarOptionAlgorithm, ColumnarResultAlgorithm,
	ColumnarSequenceAlgorithm, ColumnarVecAlgorithm, FixedRegionSequenceAlgorithm,
	PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm, ScanningSequenceAlgorithm,
	StandardArrayAlgorithm, StringCollectionAlgorithm, validate_utf8,
};
use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, FixedWidth,
	decode_fixed_or_var, deserialize_column_scanning, fixed_width, read_seq_count,
	skip_collection, skip_value_checked,
};
use crate::direct::{DirectEncode, Finish, write_reserved_with_len};
use crate::error::{BinError, BinResult};
use crate::format::{WireWidth, read_len, serialized_len_prefix, write_len};
use crate::reader::{BinReader, DecodeOptions};

// ---------------------------------------------------------------------------
// Zero-width and fixed-width primitives
// ---------------------------------------------------------------------------

macro_rules! impl_zero_width {
	($([$($gen:tt)*] $ty:ty => $val:expr),* $(,)?) => {
		$(
			impl<$($gen)*> BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = FixedRegionSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = WireWidth::Zero;

				#[inline]
				fn serialize(&self, _buffer: &mut Vec<u8>) {}

				#[inline]
				fn deserialize(_reader: &mut BinReader<'_>) -> BinResult<Self> {
					Ok($val)
				}
			}

			impl<$($gen)*> FixedWidth for $ty {
				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					check_region_len(destination.len(), 0)
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
					check_region_len(bytes.len(), 0)?;
					Ok($val)
				}
			}

			impl<$($gen)*> FixedRegionDecode for $ty {
				#[inline]
				fn decode_region_fast(
					bytes: &[u8],
					_budget: &BinReader<'_>,
					_remaining_depth: u32,
					_par: bool,
				) -> BinResult<Self> {
					Self::decode_region(bytes)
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
					let bytes = reader.read_array::<{ size_of::<$ty>() }>()?;
					Ok(Self::from_le_bytes(bytes))
				}
			}

			impl FixedWidth for $ty {
				#[inline(always)]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					check_region_len(destination.len(), size_of::<$ty>())?;
					destination.copy_from_slice(&self.to_le_bytes());
					Ok(())
				}

				#[inline(always)]
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
					let array: [u8; size_of::<$ty>()] = bytes.try_into().map_err(|_| {
						BinError::InvalidRegionLength {
							expected: size_of::<$ty>(),
							actual: bytes.len(),
						}
					})?;
					Ok(Self::from_le_bytes(array))
				}
			}

			impl FixedRegionDecode for $ty {
				// Numeric slots neither allocate nor consume a nesting level.
				#[inline(always)]
				fn decode_region_fast(
					bytes: &[u8],
					_budget: &BinReader<'_>,
					_remaining_depth: u32,
					_par: bool,
				) -> BinResult<Self> {
					Self::decode_region(bytes)
				}
			}
		)*
	};
}

impl_fixed_number!(
	u8 => ByteSequenceAlgorithm,
	u16 => FixedRegionSequenceAlgorithm,
	u32 => FixedRegionSequenceAlgorithm,
	u64 => FixedRegionSequenceAlgorithm,
	u128 => FixedRegionSequenceAlgorithm,
	i8 => FixedRegionSequenceAlgorithm,
	i16 => FixedRegionSequenceAlgorithm,
	i32 => FixedRegionSequenceAlgorithm,
	i64 => FixedRegionSequenceAlgorithm,
	i128 => FixedRegionSequenceAlgorithm,
	f32 => FixedRegionSequenceAlgorithm,
	f64 => FixedRegionSequenceAlgorithm,
);

macro_rules! impl_fixed_via_array_fast {
	(StandardArrayAlgorithm) => {};
	(PackedBoolArrayAlgorithm) => {
		#[inline(always)]
		fn decode_array_region_fast<const N: usize>(
			bytes: &[u8],
			_budget: &BinReader<'_>,
			_remaining_depth: u32,
			_par: bool,
		) -> BinResult<[Self::DeserTarget; N]> {
			<PackedBoolArrayAlgorithm as BinaryArrayAlgorithm<Self, N>>::decode_region(
				bytes,
			)
		}
	};
}

/// Implements `BinSerialize` and `FixedWidth` for a type converted to/from an
/// underlying fixed-width wire type `$wire`.
macro_rules! impl_fixed_via {
	($(
		$ty:ty => (
			$wire:ty,
			$arr:ident,
			$seq:ident,
			|$s:ident| $to_wire:expr,
			|$v:ident| $from_wire:expr $(,)?
		)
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
					<$wire as BinSerialize>::serialize(&$to_wire, buffer);
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
					let $v = <$wire as BinSerialize>::deserialize(reader)?;
					$from_wire
				}
			}

			impl FixedWidth for $ty {
				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					let $s = self;
					<$wire as FixedWidth>::encode_region(&$to_wire, destination)
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
					let $v = <$wire as FixedWidth>::decode_region(bytes)?;
					$from_wire
				}
			}

			impl FixedRegionDecode for $ty {
				#[inline]
				fn decode_region_fast(
					bytes: &[u8],
					_budget: &BinReader<'_>,
					_remaining_depth: u32,
					_par: bool,
				) -> BinResult<Self> {
					Self::decode_region(bytes)
				}

				impl_fixed_via_array_fast!($arr);
			}
		)*
	};
}

impl_fixed_via!(
	usize => (u64, StandardArrayAlgorithm, FixedRegionSequenceAlgorithm,
		|value| *value as u64,
		|wire| usize::try_from(wire).map_err(|_| BinError::LengthOverflow(wire))),
	isize => (i64, StandardArrayAlgorithm, FixedRegionSequenceAlgorithm,
		|value| *value as i64,
		|wire| isize::try_from(wire).map_err(|_| BinError::InvalidValue {
			type_name: std::any::type_name::<Self>(),
			detail: "value out of range for isize",
		})),
	bool => (u8, PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm,
		|value| u8::from(*value),
		|wire| match wire {
			0 => Ok(false),
			1 => Ok(true),
			other => Err(BinError::InvalidBool(other)),
		}),
	char => (u32, StandardArrayAlgorithm, FixedRegionSequenceAlgorithm,
		|value| *value as u32,
		|wire| char::from_u32(wire).ok_or(BinError::InvalidChar(wire))),
);

macro_rules! impl_nonzero {
	($($nz:ident => $inner:ty),* $(,)?) => {
		impl_fixed_via!($(
			$nz => ($inner, StandardArrayAlgorithm, FixedRegionSequenceAlgorithm,
				|value| value.get(),
				|wire| $nz::new(wire).ok_or(BinError::InvalidValue {
					type_name: std::any::type_name::<Self>(),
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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		let len = read_len(reader)?;
		reader.skip(len)
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<String> {
		let len = read_len(reader)?;
		if len == 0 {
			return Ok(String::new());
		}
		let bytes = reader.read_exact(len)?;
		reader.charge_memory_mut(len)?;
		let text = validate_utf8(bytes)?;
		BinReader::copy_str(text)
	}
}

/// Implements `BinSerialize` for an owned/wrapper type whose wire format
/// delegates to an inner borrowed representation (such as `str` or `[T]`).
macro_rules! impl_delegate_bin_serialize {
	(
		impl[$($gen:tt)*] $ty:ty => ($target:ty, $inner:ty, $arr:ident, $seq:ident)
		where [$($bound:tt)*]
		as_inner = |$s:ident| $as_inner:expr,
		wrap = |$v:ident $(, $context:ident)?| $wrap:expr
	) => {
		impl<$($gen)*> BinSerialize for $ty
		where
			$($bound)*
		{
			type DeserTarget = $target;
			type ArrayAlgorithm<const N: usize> = $arr;
			type SequenceAlgorithm = $seq;
			const WIRE_WIDTH: WireWidth = WireWidth::Variable;

			#[inline]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				let $s = self;
				<$inner as BinSerialize>::serialize($as_inner, buffer);
			}

			#[inline]
			fn serialized_len(&self) -> usize {
				let $s = self;
				<$inner as BinSerialize>::serialized_len($as_inner)
			}

			#[inline]
			fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
				<$inner as BinSerialize>::skip(reader)
			}

			#[inline]
			fn deserialize(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let $v = <$inner as BinSerialize>::deserialize(reader)?;
				$(let $context = &*reader;)?
				Ok($wrap)
			}

			#[inline]
			fn deserialize_par(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let $v = <$inner as BinSerialize>::deserialize_par(reader)?;
				$(let $context = &*reader;)?
				Ok($wrap)
			}
		}
	};
}

impl_delegate_bin_serialize!(
	impl[] String => (
		Self,
		str,
		StringCollectionAlgorithm,
		StringCollectionAlgorithm
	)
	where []
	as_inner = |value| value.as_str(),
	wrap = |inner| inner
);

impl_delegate_bin_serialize!(
	impl['a] Cow<'a, str> => (
		Cow<'static, str>,
		str,
		StandardArrayAlgorithm,
		ScanningSequenceAlgorithm
	)
	where []
	as_inner = |value| value.as_ref(),
	wrap = |inner| Cow::Owned(inner)
);

impl_delegate_bin_serialize!(
	impl['a, T] Cow<'a, [T]> => (
		Cow<'static, [T::DeserTarget]>,
		[T],
		StandardArrayAlgorithm,
		ScanningSequenceAlgorithm
	)
	where [T: BinSerialize + Clone, T::DeserTarget: Clone + 'static]
	as_inner = |value| value.as_ref(),
	wrap = |inner| Cow::Owned(inner)
);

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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		<T::SequenceAlgorithm as BinarySequenceAlgorithm<T>>::skip(reader)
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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::skip(reader)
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
	fn decode_region_with(
		bytes: &[u8],
		options: DecodeOptions,
	) -> BinResult<Self::DeserTarget> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::decode_region_with(
			bytes, options,
		)
	}
}

impl<T: FixedRegionDecode, const N: usize> FixedRegionDecode for [T; N] {
	#[inline(always)]
	fn decode_region_fast(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<Self::DeserTarget> {
		T::decode_array_region_fast::<N>(bytes, budget, remaining_depth, par)
	}
}

impl_delegate_bin_serialize!(
	impl[T] Vec<T> => (
		Vec<T::DeserTarget>,
		[T],
		StandardArrayAlgorithm,
		ColumnarVecAlgorithm
	)
	where [T: BinSerialize]
	as_inner = |value| value.as_slice(),
	wrap = |inner| inner
);

// ---------------------------------------------------------------------------
// Option, Result, smart pointers
// ---------------------------------------------------------------------------

#[inline]
fn invalid_tag<T>(tag: u8) -> BinError {
	BinError::InvalidEnumTag {
		type_name: std::any::type_name::<T>(),
		tag: u32::from(tag),
	}
}

const NONE_TAG: u8 = 0;
const SOME_TAG: u8 = 1;

impl<T: BinSerialize> BinSerialize for Option<T> {
	type DeserTarget = Option<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ColumnarOptionAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		match self {
			Some(value) => {
				buffer.push(SOME_TAG);
				value.serialize(buffer);
			}
			None => buffer.push(NONE_TAG),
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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		match reader.read_u8()? {
			NONE_TAG => Ok(()),
			SOME_TAG => T::skip(reader),
			value => Err(invalid_tag::<Self>(value)),
		}
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			NONE_TAG => Ok(None),
			SOME_TAG => Ok(Some(T::deserialize(reader)?)),
			value => Err(invalid_tag::<Self>(value)),
		}
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			NONE_TAG => Ok(None),
			SOME_TAG => Ok(Some(T::deserialize_par(reader)?)),
			value => Err(invalid_tag::<Self>(value)),
		}
	}
}

const OK_TAG: u8 = 0;
const ERR_TAG: u8 = 1;

impl<T: BinSerialize, E: BinSerialize> BinSerialize for Result<T, E> {
	type DeserTarget = Result<T::DeserTarget, E::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ColumnarResultAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::Variable;

	#[inline]
	fn serialize(&self, buffer: &mut Vec<u8>) {
		match self {
			Ok(value) => {
				buffer.push(OK_TAG);
				value.serialize(buffer);
			}
			Err(error) => {
				buffer.push(ERR_TAG);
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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		match reader.read_u8()? {
			OK_TAG => T::skip(reader),
			ERR_TAG => E::skip(reader),
			value => Err(invalid_tag::<Self>(value)),
		}
	}

	#[inline]
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			OK_TAG => Ok(Ok(T::deserialize(reader)?)),
			ERR_TAG => Ok(Err(E::deserialize(reader)?)),
			value => Err(invalid_tag::<Self>(value)),
		}
	}

	#[inline]
	fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		match reader.read_u8()? {
			OK_TAG => Ok(Ok(T::deserialize_par(reader)?)),
			ERR_TAG => Ok(Err(E::deserialize_par(reader)?)),
			value => Err(invalid_tag::<Self>(value)),
		}
	}
}

macro_rules! impl_smart_pointer {
	($ptr:ident, $overhead:expr) => {
		impl<T: BinSerialize> BinSerialize for $ptr<T> {
			type DeserTarget = $ptr<T::DeserTarget>;
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ScanningSequenceAlgorithm;
			// Preserve the variable-field ordering of nonempty wrappers.
			const WIRE_WIDTH: WireWidth = match T::WIRE_WIDTH {
				WireWidth::Zero => WireWidth::Zero,
				_ => WireWidth::Variable,
			};

			#[inline]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				self.as_ref().serialize(buffer);
			}

			#[inline]
			fn serialized_len(&self) -> usize {
				self.as_ref().serialized_len()
			}

			#[inline]
			fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
				let mut reader = reader.enter_nested()?;
				T::skip(&mut reader)
			}

			#[inline]
			fn deserialize(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let mut reader = reader.enter_nested()?;
				reader.charge_memory_mut(size_of::<T::DeserTarget>() + $overhead)?;
				Ok($ptr::new(T::deserialize(&mut reader)?))
			}

			#[inline]
			fn deserialize_par(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let mut reader = reader.enter_nested()?;
				reader.charge_memory_mut(size_of::<T::DeserTarget>() + $overhead)?;
				Ok($ptr::new(T::deserialize_par(&mut reader)?))
			}
		}

		impl_delegate_bin_serialize!(
			impl[T] $ptr<[T]> => (
				$ptr<[T::DeserTarget]>,
				[T],
				StandardArrayAlgorithm,
				ScanningSequenceAlgorithm
			)
			where [T: BinSerialize]
			as_inner = |value| value.as_ref(),
			wrap = |items, context| {
				if $overhead != 0 {
					context.charge_array::<T::DeserTarget>(items.len())?;
					context.charge_memory($overhead)?;
				}
				$ptr::from(items)
			}
		);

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
			fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
				<str as BinSerialize>::skip(reader)
			}

			#[inline]
			fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
				let len = read_len(reader)?;
				let bytes = reader.read_exact(len)?;
				reader.charge_memory_mut(
					len.checked_add($overhead)
						.ok_or(BinError::MemoryLimitExceeded)?,
				)?;
				let text = validate_utf8(bytes)?;
				Ok($ptr::from(text))
			}
		}
	};
}

impl_smart_pointer!(Box, 0);
impl_smart_pointer!(Arc, 2 * size_of::<usize>());
impl_smart_pointer!(Rc, 2 * size_of::<usize>());

// ---------------------------------------------------------------------------
// Standard library collections (VecDeque, LinkedList, HashSet/BTreeSet, Maps)
// ---------------------------------------------------------------------------

#[inline]
fn serialize_iter<I: ExactSizeIterator>(
	iter: I,
	width: WireWidth,
	buffer: &mut Vec<u8>,
	mut write_item: impl FnMut(I::Item, &mut Vec<u8>),
) {
	let len = iter.len();
	if let Some(width) = width.as_fixed() {
		buffer.reserve(
			serialized_len_prefix(len).saturating_add(len.saturating_mul(width)),
		);
	}
	write_len(buffer, len);
	for item in iter {
		write_item(item, buffer);
	}
}

#[inline]
fn serialized_len_iter<I: ExactSizeIterator>(
	iter: I,
	width: WireWidth,
	item_len: impl FnMut(I::Item) -> usize,
) -> usize {
	let len = iter.len();
	let prefix = serialized_len_prefix(len);
	if let Some(width) = width.as_fixed() {
		return prefix + len * width;
	}
	prefix + iter.map(item_len).sum::<usize>()
}

#[inline]
fn hash_table_bytes<E>(len: usize) -> Option<usize> {
	if len == 0 {
		return Some(0);
	}
	// Hashbrown uses ~7/8 max load factor rounded up to a power of two,
	// with 1 control byte per bucket plus element storage.
	let buckets = if len <= 3 {
		4
	} else {
		len.checked_mul(8)
			.and_then(|scaled| scaled.checked_div(7))
			.and_then(usize::checked_next_power_of_two)?
	};
	let stride = size_of::<E>().checked_add(1)?;
	buckets.checked_mul(stride)
}

#[inline]
fn btree_bytes<E>(len: usize) -> Option<usize> {
	if len == 0 {
		return Some(0);
	}
	// Rust std BTree uses B = 6 (11 entries per node, 2-word header, plus
	// 12 child pointers per internal node).
	const CAP: usize = 11;
	let leaf_node = CAP
		.checked_mul(size_of::<E>())
		.and_then(|bytes| bytes.checked_add(2 * size_of::<usize>()))?;
	let nodes = len.div_ceil(CAP);
	let leaf_bytes = nodes.checked_mul(leaf_node)?;
	let internal_nodes = if nodes > 1 { nodes.div_ceil(6) } else { 0 };
	let internal_extra = internal_nodes.checked_mul(12 * size_of::<usize>())?;
	leaf_bytes.checked_add(internal_extra)
}

#[inline]
fn linked_list_bytes<T>(len: usize) -> Option<usize> {
	let stride = size_of::<T>().checked_add(2 * size_of::<usize>())?;
	len.checked_mul(stride)
}

#[inline(always)]
fn deserialize_collection<T, C>(
	reader: &mut BinReader<'_>,
	width: WireWidth,
	bytes_for: impl FnOnce(usize) -> Option<usize>,
	mut items: C,
	mut try_reserve: impl FnMut(&mut C, usize) -> BinResult<()>,
	read: impl Fn(&mut BinReader<'_>) -> BinResult<T>,
	mut insert: impl FnMut(&mut C, T),
) -> BinResult<C> {
	let mut reader = reader.enter_nested()?;
	let count = reader.read_count::<T>(width)?;
	let len = count.len();
	if len == 0 {
		return Ok(items);
	}
	reader.charge_computed_memory_mut(|| bytes_for(len))?;
	let mut reserved = count.initial_capacity().max(1);
	try_reserve(&mut items, reserved)?;
	for index in 0..len {
		if index == reserved {
			let next = reserved.saturating_mul(2).min(len);
			try_reserve(&mut items, next - reserved)?;
			reserved = next;
		}
		insert(&mut items, read(&mut reader)?);
	}
	Ok(items)
}

macro_rules! impl_std_collection {
	(
		impl[$($gen:tt)*] $ty:ty => $target:ty
		where [$($bound:tt)*]
		serialize = |$s_ser:ident, $buf:ident| $ser:expr,
		serialized_len = |$s_len:ident| $slen:expr,
		skip = |$r_skip:ident| $skip:expr,
		deserialize = |$reader:ident, $par:ident| $deser:expr
	) => {
		impl<$($gen)*> BinSerialize for $ty
		where
			$($bound)*
		{
			type DeserTarget = $target;
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ScanningSequenceAlgorithm;
			const WIRE_WIDTH: WireWidth = WireWidth::Variable;

			fn serialize(&self, $buf: &mut Vec<u8>) {
				let $s_ser = self;
				$ser
			}

			fn serialized_len(&self) -> usize {
				let $s_len = self;
				$slen
			}

			fn skip($r_skip: &mut BinReader<'_>) -> BinResult<()> {
				$skip
			}

			fn deserialize(
				$reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let $par = false;
				$deser
			}

			fn deserialize_par(
				$reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				let $par = true;
				$deser
			}
		}
	};
}

macro_rules! impl_seq_collection {
	(
		impl[$($gen:tt)*] $ty:ty => $target:ty
		where [$($bound:tt)*]
		deserialize = |$reader:ident, $par:ident| $deser:expr
	) => {
		impl_std_collection!(
			impl[$($gen)*] $ty => $target
			where [$($bound)*]
			serialize = |collection, buf| {
				serialize_iter(collection.iter(), T::WIRE_WIDTH, buf, T::serialize)
			},
			serialized_len = |collection| {
				serialized_len_iter(
					collection.iter(),
					T::WIRE_WIDTH,
					T::serialized_len,
				)
			},
			skip = |reader| {
				skip_collection(reader, T::WIRE_WIDTH, skip_value_checked::<T>)
			},
			deserialize = |$reader, $par| $deser
		);
	};
}

impl_seq_collection!(
	impl[T] VecDeque<T> => VecDeque<T::DeserTarget>
	where [T: BinSerialize]
	deserialize = |reader, par| {
		let mut reader = reader.enter_nested()?;
		let count = read_seq_count(&mut reader, T::WIRE_WIDTH)?;
		deserialize_column_scanning::<T>(&mut reader, count, par).map(VecDeque::from)
	}
);

impl_seq_collection!(
	impl[T] LinkedList<T> => LinkedList<T::DeserTarget>
	where [T: BinSerialize]
	deserialize = |reader, par| deserialize_collection(
		reader,
		T::WIRE_WIDTH,
		linked_list_bytes::<T::DeserTarget>,
		LinkedList::new(),
		|_, _| Ok(()),
		|sub| sub.read_element::<T>(par),
		LinkedList::push_back,
	)
);

impl_seq_collection!(
	impl[T, S] HashSet<T, S> => HashSet<T::DeserTarget, S>
	where [
		T: BinSerialize + Eq + Hash,
		T::DeserTarget: Eq + Hash,
		S: BuildHasher + Default
	]
	deserialize = |reader, par| deserialize_collection(
		reader,
		T::WIRE_WIDTH,
		hash_table_bytes::<T::DeserTarget>,
		HashSet::with_hasher(S::default()),
		|set, add| set.try_reserve(add).map_err(|_| BinError::AllocationFailed),
		|sub| sub.read_element::<T>(par),
		|set, value| { set.insert(value); },
	)
);

impl_seq_collection!(
	impl[T] BTreeSet<T> => BTreeSet<T::DeserTarget>
	where [T: BinSerialize + Ord, T::DeserTarget: Ord]
	deserialize = |reader, par| deserialize_collection(
		reader,
		T::WIRE_WIDTH,
		btree_bytes::<T::DeserTarget>,
		BTreeSet::new(),
		|_, _| Ok(()),
		|sub| sub.read_element::<T>(par),
		|set, value| { set.insert(value); },
	)
);

#[inline]
const fn pair_wire_width<K: BinSerialize, V: BinSerialize>() -> WireWidth {
	K::WIRE_WIDTH.checked_add(V::WIRE_WIDTH)
}

macro_rules! impl_map_collection {
	(
		impl[$($gen:tt)*] $ty:ty => $target:ty
		where [$($bound:tt)*]
		deserialize = |$reader:ident, $par:ident| $deser:expr
	) => {
		impl_std_collection!(
			impl[$($gen)*] $ty => $target
			where [$($bound)*]
			serialize = |map, buf| serialize_iter(
				map.iter(),
				const { pair_wire_width::<K, V>() },
				buf,
				|(key, value), out| {
					key.serialize(out);
					value.serialize(out);
				},
			),
			serialized_len = |map| serialized_len_iter(
				map.iter(),
				const { pair_wire_width::<K, V>() },
				|(key, value)| key.serialized_len() + value.serialized_len(),
			),
			skip = |reader| skip_collection(
				reader,
				const { pair_wire_width::<K, V>() },
				|sub| {
					skip_value_checked::<K>(sub)?;
					skip_value_checked::<V>(sub)
				},
			),
			deserialize = |$reader, $par| $deser
		);
	};
}

impl_map_collection!(
	impl[K, V, S] HashMap<K, V, S> => HashMap<K::DeserTarget, V::DeserTarget, S>
	where [
		K: BinSerialize + Eq + Hash,
		V: BinSerialize,
		K::DeserTarget: Eq + Hash,
		S: BuildHasher + Default
	]
	deserialize = |reader, par| deserialize_collection(
		reader,
		const { pair_wire_width::<K, V>() },
		hash_table_bytes::<(K::DeserTarget, V::DeserTarget)>,
		HashMap::with_hasher(S::default()),
		|map, add| map.try_reserve(add).map_err(|_| BinError::AllocationFailed),
		|sub| Ok((sub.read_element::<K>(par)?, sub.read_element::<V>(par)?)),
		|map, (key, value)| { map.insert(key, value); },
	)
);

impl_map_collection!(
	impl[K, V] BTreeMap<K, V> => BTreeMap<K::DeserTarget, V::DeserTarget>
	where [K: BinSerialize + Ord, V: BinSerialize, K::DeserTarget: Ord]
	deserialize = |reader, par| deserialize_collection(
		reader,
		const { pair_wire_width::<K, V>() },
		btree_bytes::<(K::DeserTarget, V::DeserTarget)>,
		BTreeMap::new(),
		|_, _| Ok(()),
		|sub| Ok((sub.read_element::<K>(par)?, sub.read_element::<V>(par)?)),
		|map, (key, value)| { map.insert(key, value); },
	)
);

// ---------------------------------------------------------------------------
// Ranges, Duration, and networking types
// ---------------------------------------------------------------------------

macro_rules! impl_double_bound_range {
	($(
		$ty:ident => (
			|$s:ident| ($start:expr, $end:expr),
			|$a:ident, $b:ident| $ctor:expr $(,)?
		)
	),* $(,)?) => {
		$(
			impl<T: BinSerialize> BinSerialize for $ty<T> {
				type DeserTarget = $ty<T::DeserTarget>;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = ColumnarSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = <(T, T) as BinSerialize>::WIRE_WIDTH;

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					let $s = self;
					($start).serialize(buffer);
					($end).serialize(buffer);
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					if let Some(width) = const { Self::WIRE_WIDTH.as_fixed() } {
						return width;
					}
					let $s = self;
					($start).serialized_len() + ($end).serialized_len()
				}

				#[inline]
				fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
					<(T, T) as BinSerialize>::skip(reader)
				}

				#[inline]
				fn deserialize(
					reader: &mut BinReader<'_>,
				) -> BinResult<Self::DeserTarget> {
					let ($a, $b) = <(T, T) as BinSerialize>::deserialize(reader)?;
					Ok($ctor)
				}

				#[inline]
				fn deserialize_par(
					reader: &mut BinReader<'_>,
				) -> BinResult<Self::DeserTarget> {
					let ($a, $b) =
						<(T, T) as BinSerialize>::deserialize_par(reader)?;
					Ok($ctor)
				}
			}

			impl<T: FixedWidth> FixedWidth for $ty<T> {
				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					let width = const { fixed_width::<Self>() };
					let half = const { fixed_width::<T>() };
					check_region_len(destination.len(), width)?;
					let $s = self;
					($start).encode_region(&mut destination[..half])?;
					($end).encode_region(&mut destination[half..])
				}
			}

			impl<T: FixedRegionDecode> FixedRegionDecode for $ty<T> {
				#[inline]
				fn decode_region_fast(
					bytes: &[u8],
					budget: &BinReader<'_>,
					remaining_depth: u32,
					par: bool,
				) -> BinResult<Self::DeserTarget> {
					let ($a, $b) = <(T, T) as FixedRegionDecode>::decode_region_fast(
						bytes,
						budget,
						remaining_depth,
						par,
					)?;
					Ok($ctor)
				}
			}

			impl<T: BinSerialize> ColumnarSequence for $ty<T> {
				#[inline]
				fn min_column_bytes(count: usize) -> Option<usize> {
					let col =
						<SeqAlg<T> as SequenceColumnExt<T>>::min_column_bytes(count)?;
					col.checked_add(col)
				}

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
					if const { DirectOf::<T>::LAYOUT.supported() } {
						let mut col_start = DirectOf::<T>::default();
						let mut col_end = DirectOf::<T>::default();
						if const { DirectOf::<T>::LAYOUT.needs_measure() } {
							for item in values {
								let $s = item.borrow();
								let (start, end) = ($start, $end);
								col_start.measure(start);
								col_end.measure(end);
							}
						}
						let len_start = col_start.measured_len(count);
						let len_end = col_end.measured_len(count);
						write_reserved_with_len(
							buffer,
							count,
							with_len,
							len_start + len_end,
							|mut region| {
								let start_dst = region.take_prefix(len_start);
								let mut start_w =
									col_start.init_writer(start_dst, count);
								let end_dst = region.take_prefix(len_end);
								let mut end_w =
									col_end.init_writer(end_dst, count);
								for chunk in values.chunks(64) {
									let tile_len = chunk.len();
									<DirectOf<T> as DirectEncode<T>>::write_tile(
										&mut start_w,
										chunk.iter().map(|item| {
											let $s = item.borrow();
											$start
										}),
										tile_len,
									);
									<DirectOf<T> as DirectEncode<T>>::write_tile(
										&mut end_w,
										chunk.iter().map(|item| {
											let $s = item.borrow();
											$end
										}),
										tile_len,
									);
								}
								start_w.finish();
								end_w.finish();
							},
						);
						return;
					}
					begin_columnar_fallback::<Self>(buffer, count, with_len, || {
						let start_hint =
							<SeqAlg<T> as SequenceColumnExt<T>>::column_size_hint(
								values.iter().map(|item| {
									let $s = item.borrow();
									$start
								}),
								count,
							);
						let end_hint =
							<SeqAlg<T> as SequenceColumnExt<T>>::column_size_hint(
								values.iter().map(|item| {
									let $s = item.borrow();
									$end
								}),
								count,
							);
						start_hint.saturating_add(end_hint)
					});
					<SeqAlg<T> as SequenceColumnExt<T>>::serialize_column(
						values.iter().map(|item| {
							let $s = item.borrow();
							$start
						}),
						count,
						buffer,
					);
					<SeqAlg<T> as SequenceColumnExt<T>>::serialize_column(
						values.iter().map(|item| {
							let $s = item.borrow();
							$end
						}),
						count,
						buffer,
					);
				}

				fn column_serialized_len<'a, Iter>(
					values: Iter,
					count: usize,
				) -> usize
				where
					Self: 'a,
					Iter: Iterator<Item = &'a Self> + Clone,
				{
					let start_len =
						<SeqAlg<T> as SequenceColumnExt<T>>::column_serialized_len(
							values.clone().map(|$s| $start),
							count,
						);
					let end_len =
						<SeqAlg<T> as SequenceColumnExt<T>>::column_serialized_len(
							values.map(|$s| $end),
							count,
						);
					start_len + end_len
				}

				fn skip_column(
					reader: &mut BinReader<'_>,
					count: usize,
				) -> BinResult<()> {
					<SeqAlg<T> as SequenceColumnExt<T>>::skip_column(reader, count)?;
					<SeqAlg<T> as SequenceColumnExt<T>>::skip_column(reader, count)
				}

				fn deserialize_column_range(
					reader: &mut BinReader<'_>,
					count: usize,
					range: Range<usize>,
				) -> BinResult<Vec<Self::DeserTarget>> {
					let (mut col_start, mut col_end) = if range.len() == count {
						(
							<SeqAlg<T>>::open_cursor(reader, count)?,
							<SeqAlg<T>>::open_cursor(reader, count)?,
						)
					} else {
						(
							<SeqAlg<T>>::open_cursor_range(
								reader,
								count,
								range.clone(),
							)?,
							<SeqAlg<T>>::open_cursor_range(
								reader,
								count,
								range.clone(),
							)?,
						)
					};
					reader.collect_rows(range.len(), |row, reader| {
						let $a = col_start.next_row(row, reader)?;
						let $b = col_end.next_row(row, reader)?;
						Ok($ctor)
					})
				}

				fn deserialize_column_par(
					reader: &mut BinReader<'_>,
					count: usize,
				) -> BinResult<Vec<Self::DeserTarget>> {
					let mut col_start =
						<SeqAlg<T> as SequenceColumnExt<T>>::open_par_cursor(
							reader, count,
						)?
						.into_cursor()?;
					let mut col_end =
						<SeqAlg<T> as SequenceColumnExt<T>>::open_par_cursor(
							reader, count,
						)?
						.into_cursor()?;
					reader.collect_rows(count, |row, reader| {
						let $a = col_start.next_row(row, reader)?;
						let $b = col_end.next_row(row, reader)?;
						Ok($ctor)
					})
				}
			}
		)*
	};
}

impl_double_bound_range!(
	Range => (
		|range| (&range.start, &range.end),
		|start, end| Range { start, end }
	),
	RangeInclusive => (
		|range| (range.start(), range.end()),
		|start, end| RangeInclusive::new(start, end)
	),
);

macro_rules! impl_single_bound_range {
	($($ty:ident { $field:ident }),* $(,)?) => {
		$(
			impl<T: BinSerialize> BinSerialize for $ty<T> {
				type DeserTarget = $ty<T::DeserTarget>;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = ColumnarSequenceAlgorithm;
				const WIRE_WIDTH: WireWidth = T::WIRE_WIDTH;

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					self.$field.serialize(buffer);
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					self.$field.serialized_len()
				}

				#[inline]
				fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
					T::skip(reader)
				}

				#[inline]
				fn deserialize(
					reader: &mut BinReader<'_>,
				) -> BinResult<Self::DeserTarget> {
					Ok($ty { $field: T::deserialize(reader)? })
				}

				#[inline]
				fn deserialize_par(
					reader: &mut BinReader<'_>,
				) -> BinResult<Self::DeserTarget> {
					Ok($ty { $field: T::deserialize_par(reader)? })
				}
			}

			impl<T: FixedWidth> FixedWidth for $ty<T> {
				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					self.$field.encode_region(destination)
				}
			}

			impl<T: FixedRegionDecode> FixedRegionDecode for $ty<T> {
				#[inline]
				fn decode_region_fast(
					bytes: &[u8],
					budget: &BinReader<'_>,
					remaining_depth: u32,
					par: bool,
				) -> BinResult<Self::DeserTarget> {
					Ok($ty {
						$field: T::decode_region_fast(
							bytes,
							budget,
							remaining_depth,
							par,
						)?,
					})
				}
			}

			impl<T: BinSerialize> ColumnarSequence for $ty<T> {
				#[inline]
				fn min_column_bytes(count: usize) -> Option<usize> {
					<SeqAlg<T> as SequenceColumnExt<T>>::min_column_bytes(count)
				}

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
					if const { DirectOf::<T>::LAYOUT.supported() } {
						let mut col = DirectOf::<T>::default();
						if const { DirectOf::<T>::LAYOUT.needs_measure() } {
							for item in values {
								col.measure(&item.borrow().$field);
							}
						}
						let len_col = col.measured_len(count);
						write_reserved_with_len(
							buffer,
							count,
							with_len,
							len_col,
							|region| {
								let mut writer = col.init_writer(region, count);
								for chunk in values.chunks(64) {
									let vals = chunk
										.iter()
										.map(|item| &item.borrow().$field);
									<DirectOf<T> as DirectEncode<T>>::write_tile(
										&mut writer,
										vals,
										chunk.len(),
									);
								}
								writer.finish();
							},
						);
						return;
					}
					begin_columnar_fallback::<Self>(buffer, count, with_len, || {
						<SeqAlg<T> as SequenceColumnExt<T>>::column_size_hint(
							values.iter().map(|item| &item.borrow().$field),
							count,
						)
					});
					<SeqAlg<T> as SequenceColumnExt<T>>::serialize_column(
						values.iter().map(|item| &item.borrow().$field),
						count,
						buffer,
					);
				}

				fn column_serialized_len<'a, Iter>(
					values: Iter,
					count: usize,
				) -> usize
				where
					Self: 'a,
					Iter: Iterator<Item = &'a Self> + Clone,
				{
					<SeqAlg<T> as SequenceColumnExt<T>>::column_serialized_len(
						values.map(|item| &item.$field),
						count,
					)
				}

				fn skip_column(
					reader: &mut BinReader<'_>,
					count: usize,
				) -> BinResult<()> {
					<SeqAlg<T> as SequenceColumnExt<T>>::skip_column(reader, count)
				}

				fn deserialize_column_range(
					reader: &mut BinReader<'_>,
					count: usize,
					range: Range<usize>,
				) -> BinResult<Vec<Self::DeserTarget>> {
					let mut col = if range.len() == count {
						<SeqAlg<T>>::open_cursor(reader, count)?
					} else {
						<SeqAlg<T>>::open_cursor_range(reader, count, range.clone())?
					};
					reader.collect_rows(range.len(), |row, reader| {
						Ok($ty {
							$field: col.next_row(row, reader)?,
						})
					})
				}

				fn deserialize_column_par(
					reader: &mut BinReader<'_>,
					count: usize,
				) -> BinResult<Vec<Self::DeserTarget>> {
					let mut col =
						<SeqAlg<T> as SequenceColumnExt<T>>::open_par_cursor(
							reader, count,
						)?
						.into_cursor()?;
					reader.collect_rows(count, |row, reader| {
						Ok($ty {
							$field: col.next_row(row, reader)?,
						})
					})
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

impl_fixed_via!(
	Duration => ((u64, u32), StandardArrayAlgorithm, FixedRegionSequenceAlgorithm,
		|duration| (duration.as_secs(), duration.subsec_nanos()),
		|wire| {
			let (secs, nanos) = wire;
			if nanos >= 1_000_000_000 {
				return Err(BinError::InvalidValue {
					type_name: std::any::type_name::<Self>(),
					detail: "subsec_nanos must be < 1_000_000_000",
				});
			}
			Ok(Duration::new(secs, nanos))
		}),
	Ipv4Addr => ([u8; 4], StandardArrayAlgorithm, FixedRegionSequenceAlgorithm,
		|addr| addr.octets(), |octets| Ok(Ipv4Addr::from(octets))),
	Ipv6Addr => ([u8; 16], StandardArrayAlgorithm, FixedRegionSequenceAlgorithm,
		|addr| addr.octets(), |octets| Ok(Ipv6Addr::from(octets))),
	SocketAddrV4 => ((Ipv4Addr, u16), StandardArrayAlgorithm, FixedRegionSequenceAlgorithm,
		|addr| (*addr.ip(), addr.port()),
		|wire| Ok(SocketAddrV4::new(wire.0, wire.1))),
	SocketAddrV6 => (
		(Ipv6Addr, u16, u32, u32),
		StandardArrayAlgorithm,
		FixedRegionSequenceAlgorithm,
		|addr| (*addr.ip(), addr.port(), addr.flowinfo(), addr.scope_id()),
		|wire| Ok(SocketAddrV6::new(wire.0, wire.1, wire.2, wire.3))
	),
);

const V4_TAG: u8 = 0;
const V6_TAG: u8 = 1;

macro_rules! impl_v4_v6_enum {
	($($ty:ident => ($v4:ty, $v6:ty)),* $(,)?) => {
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
							buffer.push(V4_TAG);
							addr.serialize(buffer);
						}
						Self::V6(addr) => {
							buffer.push(V6_TAG);
							addr.serialize(buffer);
						}
					}
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					1 + match self {
						Self::V4(_) => const { fixed_width::<$v4>() },
						Self::V6(_) => const { fixed_width::<$v6>() },
					}
				}

				#[inline]
				fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
					match reader.read_u8()? {
						V4_TAG => reader.skip(const { fixed_width::<$v4>() }),
						V6_TAG => reader.skip(const { fixed_width::<$v6>() }),
						value => Err(invalid_tag::<Self>(value)),
					}
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
					match reader.read_u8()? {
						V4_TAG => Ok(Self::V4(<$v4>::deserialize(reader)?)),
						V6_TAG => Ok(Self::V6(<$v6>::deserialize(reader)?)),
						value => Err(invalid_tag::<Self>(value)),
					}
				}
			}
		)*
	};
}

impl_v4_v6_enum!(
	IpAddr => (Ipv4Addr, Ipv6Addr),
	SocketAddr => (SocketAddrV4, SocketAddrV6),
);

// ---------------------------------------------------------------------------
// Tuples (1..=12) with columnar sequence support
// ---------------------------------------------------------------------------

type SeqAlg<T> = <T as BinSerialize>::SequenceAlgorithm;
type DirectOf<T> = <SeqAlg<T> as SequenceColumnExt<T>>::Direct;

macro_rules! impl_tuple {
	($($idx:tt => ($name:ident, $col:ident)),+ $(,)?) => {
		impl<$($name: BinSerialize),+> BinSerialize for ($($name,)+) {
			type DeserTarget = ($($name::DeserTarget,)+);
			type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
			type SequenceAlgorithm = ColumnarSequenceAlgorithm;
			const WIRE_WIDTH: WireWidth =
				WireWidth::Zero $(.checked_add($name::WIRE_WIDTH))+;

			#[inline]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				if let Some(width) = const { Self::WIRE_WIDTH.as_fixed() } {
					buffer.reserve(width);
				}
				$(self.$idx.serialize(buffer);)+
			}

			#[inline]
			fn serialized_len(&self) -> usize {
				if let Some(width) = const { Self::WIRE_WIDTH.as_fixed() } {
					return width;
				}
				0usize $(+ self.$idx.serialized_len())+
			}

			#[inline]
			fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
				if let Some(width) = const { Self::WIRE_WIDTH.as_fixed() } {
					return reader.skip(width);
				}
				$($name::skip(reader)?;)+
				Ok(())
			}

			#[inline]
			fn deserialize(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				decode_fixed_or_var(Self::WIRE_WIDTH, reader, |sub| {
					Ok(($($name::deserialize(sub)?,)+))
				})
			}

			#[inline]
			fn deserialize_par(
				reader: &mut BinReader<'_>,
			) -> BinResult<Self::DeserTarget> {
				decode_fixed_or_var(Self::WIRE_WIDTH, reader, |sub| {
					Ok(($($name::deserialize_par(sub)?,)+))
				})
			}
		}

		impl<$($name: FixedWidth),+> FixedWidth for ($($name,)+) {
			#[inline]
			#[allow(unused_assignments)]
			fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
				check_region_len(destination.len(), const { fixed_width::<Self>() })?;
				let mut offset = 0usize;
				$(
					let end = offset + const { fixed_width::<$name>() };
					self.$idx.encode_region(&mut destination[offset..end])?;
					offset = end;
				)+
				Ok(())
			}
		}

		impl<$($name: FixedRegionDecode),+> FixedRegionDecode for ($($name,)+) {
			#[inline]
			#[allow(unused_assignments)]
			fn decode_region_fast(
				bytes: &[u8],
				budget: &BinReader<'_>,
				remaining_depth: u32,
				par: bool,
			) -> BinResult<Self::DeserTarget> {
				check_region_len(bytes.len(), const { fixed_width::<Self>() })?;
				let mut offset = 0usize;
				Ok(($({
					let end = offset + const { fixed_width::<$name>() };
					let val = $name::decode_region_fast(
						&bytes[offset..end],
						budget,
						remaining_depth,
						par,
					)?;
					offset = end;
					val
				},)+))
			}
		}

		impl<$($name: BinSerialize),+> ColumnarSequence for ($($name,)+) {
			#[inline]
			fn min_column_bytes(count: usize) -> Option<usize> {
				let mut total = 0usize;
				$(
					let col_bytes =
						<SeqAlg<$name> as SequenceColumnExt<$name>>::min_column_bytes(
							count,
						)?;
					total = total.checked_add(col_bytes)?;
				)+
				Some(total)
			}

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
				if const { true $(&& DirectOf::<$name>::LAYOUT.supported())+ } {
					$(let mut $col = DirectOf::<$name>::default();)+
					if const {
						false $(|| DirectOf::<$name>::LAYOUT.needs_measure())+
					} {
						for item in values {
							let item = item.borrow();
							$(
								if DirectOf::<$name>::LAYOUT.needs_measure() {
									$col.measure(&item.$idx);
								}
							)+
						}
					}
					let total = 0usize $(+ $col.measured_len(count))+;
					write_reserved_with_len(
						buffer,
						count,
						with_len,
						total,
						|mut region| {
							$(
								let len_col = $col.measured_len(count);
								let dst = region.take_prefix(len_col);
								let mut $col = $col.init_writer(dst, count);
							)+
							for chunk in values.chunks(64) {
								let tile_len = chunk.len();
								$(
									<DirectOf<$name> as DirectEncode<$name>>::write_tile(
										&mut $col,
										chunk.iter().map(|item| &item.borrow().$idx),
										tile_len,
									);
								)+
							}
							$($col.finish();)+
						},
					);
					return;
				}
				begin_columnar_fallback::<Self>(buffer, count, with_len, || {
					0usize $(.saturating_add(
						<SeqAlg<$name> as SequenceColumnExt<$name>>::column_size_hint(
							values.iter().map(|item| &item.borrow().$idx),
							count,
						)
					))+
				});
				$(
					<SeqAlg<$name> as SequenceColumnExt<$name>>::serialize_column(
						values.iter().map(|item| &item.borrow().$idx),
						count,
						buffer,
					);
				)+
			}

			fn column_serialized_len<'a, Iter>(values: Iter, count: usize) -> usize
			where
				Self: 'a,
				Iter: Iterator<Item = &'a Self> + Clone,
			{
				let mut total = 0usize;
				$(
					total += <SeqAlg<$name>>::column_serialized_len(
						values.clone().map(|item| &item.$idx),
						count,
					);
				)+
				total
			}

			fn skip_column(
				reader: &mut BinReader<'_>,
				count: usize,
			) -> BinResult<()> {
				$(
					<SeqAlg<$name> as SequenceColumnExt<$name>>::skip_column(
						reader, count,
					)?;
				)+
				Ok(())
			}

			fn deserialize_column_range(
				reader: &mut BinReader<'_>,
				count: usize,
				range: Range<usize>,
			) -> BinResult<Vec<Self::DeserTarget>> {
				$(
					let mut $col = if range.len() == count {
						<SeqAlg<$name>>::open_cursor(reader, count)?
					} else {
						<SeqAlg<$name>>::open_cursor_range(
							reader,
							count,
							range.clone(),
						)?
					};
				)+
				reader.collect_rows(range.len(), |row, reader| {
					Ok(($($col.next_row(row, reader)?,)+))
				})
			}

			fn deserialize_column_par(
				reader: &mut BinReader<'_>,
				count: usize,
			) -> BinResult<Vec<Self::DeserTarget>> {
				$(
					let mut $col =
						<SeqAlg<$name> as SequenceColumnExt<$name>>::open_par_cursor(
							reader, count,
						)?
						.into_cursor()?;
				)+
				reader.collect_rows(count, |row, reader| {
					Ok(($($col.next_row(row, reader)?,)+))
				})
			}
		}
	};
}

impl_tuple!(0 => (A, col_0));
impl_tuple!(0 => (A, col_0), 1 => (B, col_1));
impl_tuple!(0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2));
impl_tuple!(0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3));
impl_tuple!(
	0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3),
	4 => (E, col_4),
);
impl_tuple!(
	0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3),
	4 => (E, col_4), 5 => (F, col_5),
);
impl_tuple!(
	0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3),
	4 => (E, col_4), 5 => (F, col_5), 6 => (G, col_6),
);
impl_tuple!(
	0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3),
	4 => (E, col_4), 5 => (F, col_5), 6 => (G, col_6), 7 => (H, col_7),
);
impl_tuple!(
	0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3),
	4 => (E, col_4), 5 => (F, col_5), 6 => (G, col_6), 7 => (H, col_7),
	8 => (I, col_8),
);
impl_tuple!(
	0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3),
	4 => (E, col_4), 5 => (F, col_5), 6 => (G, col_6), 7 => (H, col_7),
	8 => (I, col_8), 9 => (J, col_9),
);
impl_tuple!(
	0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3),
	4 => (E, col_4), 5 => (F, col_5), 6 => (G, col_6), 7 => (H, col_7),
	8 => (I, col_8), 9 => (J, col_9), 10 => (K, col_10),
);
impl_tuple!(
	0 => (A, col_0), 1 => (B, col_1), 2 => (C, col_2), 3 => (D, col_3),
	4 => (E, col_4), 5 => (F, col_5), 6 => (G, col_6), 7 => (H, col_7),
	8 => (I, col_8), 9 => (J, col_9), 10 => (K, col_10), 11 => (L, col_11),
);
