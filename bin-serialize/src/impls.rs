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
	PackedBoolArrayAlgorithm, PackedBoolSequenceAlgorithm, ScanningSequenceAlgorithm,
	StandardArrayAlgorithm, StringCollectionAlgorithm, validate_utf8,
};
use crate::api::{
	BinSerialize, BinaryArrayAlgorithm, BinarySequenceAlgorithm, ColumnCursor,
	ColumnarSequence, FixedWidth, ParColumnCursor, SequenceColumnExt,
	check_region_len, decode_fixed_or_var, deserialize_column_scanning,
	skip_collection, skip_value_checked,
};
use crate::direct::{DirectEncode, Finish, append_reserved_vec};
use crate::error::{BinError, BinResult};
use crate::format::{
	WireWidth, read_len, serialized_len_prefix, skip_bytes, write_len,
};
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
					check_region_len(destination.len(), 0)
				}

				#[inline]
				fn decode_region_in(
					bytes: &[u8],
					_budget: &BinReader<'_>,
					_remaining_depth: u32,
					_par: bool,
				) -> BinResult<Self> {
					Self::decode_region(bytes)
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> BinResult<Self> {
					check_region_len(bytes.len(), 0)?;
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
					check_region_len(destination.len(), Self::WIDTH)?;
					destination.copy_from_slice(&self.to_le_bytes());
					Ok(())
				}

				// Numeric slots neither allocate nor consume a nesting level.
				#[inline(always)]
				fn decode_region_in(
					bytes: &[u8],
					_budget: &BinReader<'_>,
					_remaining_depth: u32,
					_par: bool,
				) -> BinResult<Self> {
					Self::decode_region(bytes)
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
				fn decode_region_in(
					bytes: &[u8],
					_budget: &BinReader<'_>,
					_remaining_depth: u32,
					_par: bool,
				) -> BinResult<Self> {
					Self::decode_region(bytes)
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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		skip_bytes(reader)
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
				($as_inner).serialize(buffer);
			}

			#[inline]
			fn serialized_len(&self) -> usize {
				let $s = self;
				($as_inner).serialized_len()
			}

			#[inline]
			fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
				<$inner as BinSerialize>::skip(reader)
			}

			#[inline]
			fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				let $v = <$inner as BinSerialize>::deserialize(reader)?;
				$(let $context = &*reader;)?
				Ok($wrap)
			}

			#[inline]
			fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				let $v = <$inner as BinSerialize>::deserialize_par(reader)?;
				$(let $context = &*reader;)?
				Ok($wrap)
			}
		}
	};
}

impl_delegate_bin_serialize!(
	impl[] String => (Self, str, StringCollectionAlgorithm, StringCollectionAlgorithm)
	where []
	as_inner = |s| s.as_str(),
	wrap = |v| v
);

impl_delegate_bin_serialize!(
	impl['a] Cow<'a, str> => (Cow<'static, str>, str, StandardArrayAlgorithm, ScanningSequenceAlgorithm)
	where []
	as_inner = |s| s.as_ref(),
	wrap = |v| Cow::Owned(v)
);

impl_delegate_bin_serialize!(
	impl['a, T] Cow<'a, [T]> => (Cow<'static, [T::DeserTarget]>, [T], StandardArrayAlgorithm, ScanningSequenceAlgorithm)
	where [T: BinSerialize + Clone, T::DeserTarget: Clone + 'static]
	as_inner = |s| s.as_ref(),
	wrap = |v| Cow::Owned(v)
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
	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::serialized_len_at(
			bytes, offset,
		)
	}

	#[inline]
	fn serialized_len_at_with(
		bytes: &[u8],
		offset: usize,
		options: DecodeOptions,
	) -> BinResult<usize> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::serialized_len_at_with(
			bytes, offset, options,
		)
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
	const WIDTH: usize =
		match <T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::WIRE_WIDTH
			.as_fixed()
		{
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
	fn decode_region_in(
		bytes: &[u8],
		budget: &BinReader<'_>,
		remaining_depth: u32,
		par: bool,
	) -> BinResult<Self::DeserTarget> {
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::decode_region_in(
			bytes,
			budget,
			remaining_depth,
			par,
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

impl_delegate_bin_serialize!(
	impl[T] Vec<T> => (Vec<T::DeserTarget>, [T], StandardArrayAlgorithm, ColumnarVecAlgorithm)
	where [T: BinSerialize]
	as_inner = |s| s.as_slice(),
	wrap = |v| v
);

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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		match reader.read_u8()? {
			0 => Ok(()),
			1 => T::skip(reader),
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
	fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
		match reader.read_u8()? {
			0 => T::skip(reader),
			1 => E::skip(reader),
			value => Err(BinError::InvalidEnumTag {
				type_name: "core::result::Result",
				tag: u32::from(value),
			}),
		}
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
	($ptr:ident, $overhead:expr) => {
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
			impl[T] $ptr<[T]> => ($ptr<[T::DeserTarget]>, [T], StandardArrayAlgorithm, ScanningSequenceAlgorithm)
			where [T: BinSerialize]
			as_inner = |s| s.as_ref(),
			wrap = |v, context| {
				if $overhead != 0 {
					context.charge_array::<T::DeserTarget>(v.len())?;
					context.charge_memory($overhead)?;
				}
				$ptr::from(v)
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
fn hash_table_bytes<E>(len: usize) -> BinResult<usize> {
	if len == 0 {
		return Ok(0);
	}
	// Hashbrown uses ~7/8 max load factor rounded up to a power of two,
	// with 1 control byte per bucket plus element storage.
	let buckets = if len <= 3 {
		4
	} else {
		len.checked_mul(8)
			.and_then(|v| v.checked_div(7))
			.and_then(usize::checked_next_power_of_two)
			.ok_or(BinError::MemoryLimitExceeded)?
	};
	let stride = size_of::<E>()
		.checked_add(1)
		.ok_or(BinError::MemoryLimitExceeded)?;
	buckets
		.checked_mul(stride)
		.ok_or(BinError::MemoryLimitExceeded)
}

#[inline]
fn btree_bytes<E>(len: usize) -> BinResult<usize> {
	if len == 0 {
		return Ok(0);
	}
	// Rust std BTree uses B = 6 (11 entries per node, 2-word header, plus
	// 12 child pointers per internal node).
	const CAP: usize = 11;
	let leaf_node = CAP
		.checked_mul(size_of::<E>())
		.and_then(|b| b.checked_add(2 * size_of::<usize>()))
		.ok_or(BinError::MemoryLimitExceeded)?;
	let nodes = len.div_ceil(CAP);
	let leaf_bytes = nodes
		.checked_mul(leaf_node)
		.ok_or(BinError::MemoryLimitExceeded)?;
	let internal_nodes = if nodes > 1 { nodes.div_ceil(6) } else { 0 };
	let internal_extra = internal_nodes
		.checked_mul(12 * size_of::<usize>())
		.ok_or(BinError::MemoryLimitExceeded)?;
	leaf_bytes
		.checked_add(internal_extra)
		.ok_or(BinError::MemoryLimitExceeded)
}

#[inline]
fn linked_list_bytes<T>(len: usize) -> BinResult<usize> {
	let stride = size_of::<T>()
		.checked_add(2 * size_of::<usize>())
		.ok_or(BinError::MemoryLimitExceeded)?;
	len.checked_mul(stride).ok_or(BinError::MemoryLimitExceeded)
}

#[inline(always)]
fn deserialize_collection<T, C>(
	reader: &mut BinReader<'_>,
	width: WireWidth,
	bytes_for: impl FnOnce(usize) -> BinResult<usize>,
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
	reader.charge_memory_mut(bytes_for(len)?)?;
	let mut reserved = count.initial_capacity().max(1);
	try_reserve(&mut items, reserved)?;
	for i in 0..len {
		if i == reserved {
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

			fn deserialize($reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				let $par = false;
				$deser
			}

			fn deserialize_par($reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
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
			serialize = |s, buf| serialize_iter_seq(s.iter(), buf),
			serialized_len = |s| serialized_len_iter_seq(s.iter()),
			skip = |r| skip_collection(r, T::WIRE_WIDTH, skip_value_checked::<T>),
			deserialize = |$reader, $par| $deser
		);
	};
}

impl_seq_collection!(
	impl[T] VecDeque<T> => VecDeque<T::DeserTarget>
	where [T: BinSerialize]
	deserialize = |r, par| {
		let mut r = r.enter_nested()?;
		let count = r.read_count::<T::DeserTarget>(T::WIRE_WIDTH)?;
		deserialize_column_scanning::<T>(&mut r, count.len(), par).map(VecDeque::from)
	}
);

impl_seq_collection!(
	impl[T] LinkedList<T> => LinkedList<T::DeserTarget>
	where [T: BinSerialize]
	deserialize = |r, par| deserialize_collection(
		r,
		T::WIRE_WIDTH,
		linked_list_bytes::<T::DeserTarget>,
		LinkedList::new(),
		|_, _| Ok(()),
		|r| r.read_element::<T>(par),
		LinkedList::push_back,
	)
);

impl_seq_collection!(
	impl[T, S] HashSet<T, S> => HashSet<T::DeserTarget, S>
	where [T: BinSerialize + Eq + Hash, T::DeserTarget: Eq + Hash, S: BuildHasher + Default]
	deserialize = |r, par| deserialize_collection(
		r,
		T::WIRE_WIDTH,
		hash_table_bytes::<T::DeserTarget>,
		HashSet::with_hasher(S::default()),
		|s, add| s.try_reserve(add).map_err(|_| BinError::AllocationFailed),
		|r| r.read_element::<T>(par),
		|s, v| { s.insert(v); },
	)
);

impl_seq_collection!(
	impl[T] BTreeSet<T> => BTreeSet<T::DeserTarget>
	where [T: BinSerialize + Ord, T::DeserTarget: Ord]
	deserialize = |r, par| deserialize_collection(
		r,
		T::WIRE_WIDTH,
		btree_bytes::<T::DeserTarget>,
		BTreeSet::new(),
		|_, _| Ok(()),
		|r| r.read_element::<T>(par),
		|s, v| { s.insert(v); },
	)
);

#[inline]
const fn pair_wire_width<K: BinSerialize, V: BinSerialize>() -> WireWidth {
	K::WIRE_WIDTH.checked_add(V::WIRE_WIDTH)
}

fn serialize_iter_map<'a, K: BinSerialize + 'a, V: BinSerialize + 'a>(
	iter: impl ExactSizeIterator<Item = (&'a K, &'a V)>,
	buffer: &mut Vec<u8>,
) {
	let len = iter.len();
	if let Some(entry_width) = const { pair_wire_width::<K, V>() }.as_fixed() {
		buffer.reserve(
			serialized_len_prefix(len)
				.saturating_add(len.saturating_mul(entry_width)),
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

macro_rules! impl_map_collection {
	(
		impl[$($gen:tt)*] $ty:ty => $target:ty
		where [$($bound:tt)*]
		deserialize = |$reader:ident, $par:ident| $deser:expr
	) => {
		impl_std_collection!(
			impl[$($gen)*] $ty => $target
			where [$($bound)*]
			serialize = |s, buf| serialize_iter_map(s.iter(), buf),
			serialized_len = |s| serialized_len_iter_map(s.iter()),
			skip = |r| skip_collection(r, const { pair_wire_width::<K, V>() }, |r| {
				skip_value_checked::<K>(r)?;
				skip_value_checked::<V>(r)
			}),
			deserialize = |$reader, $par| $deser
		);
	};
}

impl_map_collection!(
	impl[K, V, S] HashMap<K, V, S> => HashMap<K::DeserTarget, V::DeserTarget, S>
	where [K: BinSerialize + Eq + Hash, V: BinSerialize, K::DeserTarget: Eq + Hash, S: BuildHasher + Default]
	deserialize = |r, par| deserialize_collection(
		r,
		const { pair_wire_width::<K, V>() },
		hash_table_bytes::<(K::DeserTarget, V::DeserTarget)>,
		HashMap::with_hasher(S::default()),
		|m, add| m.try_reserve(add).map_err(|_| BinError::AllocationFailed),
		|r| Ok((r.read_element::<K>(par)?, r.read_element::<V>(par)?)),
		|m, (k, v)| { m.insert(k, v); },
	)
);

impl_map_collection!(
	impl[K, V] BTreeMap<K, V> => BTreeMap<K::DeserTarget, V::DeserTarget>
	where [K: BinSerialize + Ord, V: BinSerialize, K::DeserTarget: Ord]
	deserialize = |r, par| deserialize_collection(
		r,
		const { pair_wire_width::<K, V>() },
		btree_bytes::<(K::DeserTarget, V::DeserTarget)>,
		BTreeMap::new(),
		|_, _| Ok(()),
		|r| Ok((r.read_element::<K>(par)?, r.read_element::<V>(par)?)),
		|m, (k, v)| { m.insert(k, v); },
	)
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
				const WIRE_WIDTH: WireWidth = T::WIRE_WIDTH.checked_add(T::WIRE_WIDTH);

				#[inline]
				fn serialize(&self, buffer: &mut Vec<u8>) {
					let $s = self;
					($start).serialize(buffer);
					($end).serialize(buffer);
				}

				#[inline]
				fn serialized_len(&self) -> usize {
					if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
						return width;
					}
					let $s = self;
					($start).serialized_len() + ($end).serialized_len()
				}

				#[inline]
				fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
					if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
						return reader.skip(width);
					}
					T::skip(reader)?;
					T::skip(reader)
				}

				#[inline]
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					decode_fixed_or_var::<Self>(reader, |r| {
						let ($a, $b) = (T::deserialize(r)?, T::deserialize(r)?);
						Ok($ctor)
					})
				}

				#[inline]
				fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					decode_fixed_or_var::<Self>(reader, |r| {
						let ($a, $b) = (T::deserialize_par(r)?, T::deserialize_par(r)?);
						Ok($ctor)
					})
				}
			}

			impl<T: FixedWidth> FixedWidth for $ty<T> {
				const WIDTH: usize = T::WIDTH
					.checked_mul(2)
					.expect("fixed range byte width overflows usize");

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					check_region_len(destination.len(), Self::WIDTH)?;
					let $s = self;
					($start).encode_region(&mut destination[..T::WIDTH])?;
					($end).encode_region(&mut destination[T::WIDTH..])
				}

				#[inline]
				fn decode_region_in(
					bytes: &[u8],
					budget: &BinReader<'_>,
					remaining_depth: u32,
					par: bool,
				) -> BinResult<Self::DeserTarget> {
					check_region_len(bytes.len(), Self::WIDTH)?;
					let $a = T::decode_region_in(&bytes[..T::WIDTH], budget, remaining_depth, par)?;
					let $b = T::decode_region_in(&bytes[T::WIDTH..], budget, remaining_depth, par)?;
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
				fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					Ok($ty { $field: T::deserialize(reader)? })
				}

				#[inline]
				fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
					Ok($ty { $field: T::deserialize_par(reader)? })
				}
			}

			impl<T: FixedWidth> FixedWidth for $ty<T> {
				const WIDTH: usize = T::WIDTH;

				#[inline]
				fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
					self.$field.encode_region(destination)
				}

				#[inline]
				fn decode_region_in(
					bytes: &[u8],
					budget: &BinReader<'_>,
					remaining_depth: u32,
					par: bool,
				) -> BinResult<Self::DeserTarget> {
					Ok($ty {
						$field: T::decode_region_in(bytes, budget, remaining_depth, par)?,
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
				Self::decode_region(reader.read_exact($width)?)
			}
		}

		impl FixedWidth for $ty {
			const WIDTH: usize = $width;

			#[inline]
			fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
				check_region_len(destination.len(), $width)?;
				$({
					let $s = self;
					($get).encode_region(&mut destination[$start..$end])?;
				})+
				Ok(())
			}

			#[inline]
			fn decode_region_in(
				bytes: &[u8],
				_budget: &BinReader<'_>,
				_remaining_depth: u32,
				_par: bool,
			) -> BinResult<Self> {
				Self::decode_region(bytes)
			}

			#[inline]
			fn decode_region(bytes: &[u8]) -> BinResult<Self> {
				check_region_len(bytes.len(), $width)?;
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

impl_fixed_via!(
	Ipv4Addr => ([u8; 4], StandardArrayAlgorithm, FixedSequenceAlgorithm,
		|s| s.octets(), |v| Ok(Ipv4Addr::from(v))),
	Ipv6Addr => ([u8; 16], StandardArrayAlgorithm, FixedSequenceAlgorithm,
		|s| s.octets(), |v| Ok(Ipv6Addr::from(v))),
);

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
				fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
					match reader.read_u8()? {
						0 => reader.skip($v4_len),
						1 => reader.skip($v6_len),
						value => Err(BinError::InvalidEnumTag {
							type_name: stringify!($ty),
							tag: u32::from(value),
						}),
					}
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
			const WIRE_WIDTH: WireWidth = WireWidth::Zero $(.checked_add($name::WIRE_WIDTH))+;

			#[inline]
			#[allow(non_snake_case)]
			fn serialize(&self, buffer: &mut Vec<u8>) {
				if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
					buffer.reserve(width);
				}
				let ($($name,)+) = self;
				$($name.serialize(buffer);)+
			}

			#[inline]
			#[allow(non_snake_case)]
			fn serialized_len(&self) -> usize {
				if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
					return width;
				}
				let ($($name,)+) = self;
				0usize $(+ $name.serialized_len())+
			}

			#[inline]
			fn skip(reader: &mut BinReader<'_>) -> BinResult<()> {
				if let Some(width) = Self::WIRE_WIDTH.as_fixed() {
					return reader.skip(width);
				}
				$($name::skip(reader)?;)+
				Ok(())
			}

			#[inline]
			fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				decode_fixed_or_var::<Self>(reader, |r| Ok(($($name::deserialize(r)?,)+)))
			}

			#[inline]
			fn deserialize_par(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
				decode_fixed_or_var::<Self>(reader, |r| Ok(($($name::deserialize_par(r)?,)+)))
			}
		}

		impl<$($name: FixedWidth),+> FixedWidth for ($($name,)+) {
			const WIDTH: usize = 0usize
				$(.checked_add($name::WIDTH).expect("fixed tuple byte width overflows usize"))+;

			#[inline]
			#[allow(unused_assignments)]
			fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
				check_region_len(destination.len(), Self::WIDTH)?;
				let mut offset = 0usize;
				$(
					let end = offset + $name::WIDTH;
					self.$idx.encode_region(&mut destination[offset..end])?;
					offset = end;
				)+
				Ok(())
			}

			#[inline]
			#[allow(unused_assignments)]
			fn decode_region_in(
				bytes: &[u8],
				budget: &BinReader<'_>,
				remaining_depth: u32,
				par: bool,
			) -> BinResult<Self::DeserTarget> {
				check_region_len(bytes.len(), Self::WIDTH)?;
				let mut offset = 0usize;
				Ok(($({
					let end = offset + $name::WIDTH;
					let val = $name::decode_region_in(&bytes[offset..end], budget, remaining_depth, par)?;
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

			fn column_serialized_len<'a, Iter>(values: Iter, count: usize) -> usize
			where
				Self: 'a,
				Iter: Iterator<Item = &'a Self> + Clone,
			{
				0usize $(+ <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::column_serialized_len(
					values.clone().map(|item| &item.$idx),
					count,
				))+
			}

			fn skip_column(reader: &mut BinReader<'_>, count: usize) -> BinResult<()> {
				$(
					<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::skip_column(
						reader, count,
					)?;
				)+
				Ok(())
			}

			#[allow(non_snake_case)]
			fn deserialize_column_range(
				reader: &mut BinReader<'_>,
				count: usize,
				range: Range<usize>,
			) -> BinResult<Vec<Self::DeserTarget>> {
				$(
					let mut $name = if range.len() == count {
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_cursor(reader, count)?
					} else {
						<$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_cursor_range(
							reader, count, range.clone(),
						)?
					};
				)+
				reader.collect_rows(range.len(), |row, reader| {
					Ok(($($name.next_row(row, reader)?,)+))
				})
			}

			#[allow(non_snake_case)]
			fn deserialize_column_par(
				reader: &mut BinReader<'_>,
				count: usize,
			) -> BinResult<Vec<Self::DeserTarget>> {
				$(
					let mut $name = <$name::SequenceAlgorithm as SequenceColumnExt<$name>>::open_par_cursor(
						reader, count,
					)?.into_cursor()?;
				)+
				reader.collect_rows(count, |row, reader| {
					Ok(($($name.next_row(row, reader)?,)+))
				})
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
