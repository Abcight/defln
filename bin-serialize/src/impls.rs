use crate::format::*;
use crate::*;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, LinkedList, VecDeque};
use std::hash::Hash;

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

impl BinSerialize for BinErrorReport {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.message.serialize(buffer);
		self.contexts.serialize(buffer);
	}

	fn serialized_len(&self) -> usize {
		self.message.serialized_len() + self.contexts.serialized_len()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		let message_len = String::serialized_len_at(bytes, offset)?;
		let contexts_offset = offset
			.checked_add(message_len)
			.ok_or(BinError::LengthOverflow(message_len as u64))?;
		let contexts_len = Vec::<String>::serialized_len_at(bytes, contexts_offset)?;
		message_len
			.checked_add(contexts_len)
			.ok_or(BinError::LengthOverflow(contexts_len as u64))
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Self {
			message: String::deserialize(reader)?,
			contexts: Vec::<String>::deserialize(reader)?,
		})
	}
}

macro_rules! impl_fixed_number {
	($($ty:ty => $size:ident),* $(,)?) => {
		$(
			impl BinSerialize for $ty {
				type DeserTarget = Self;
				type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
				type SequenceAlgorithm = FixedSequenceAlgorithm;
				const FIXED_WIDTH: Option<usize> = Some($size);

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
			}
		)*
	};
}

impl BinSerialize for u8 {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ByteSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(U8_SIZE);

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
}

impl BinSerialize for isize {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(I64_SIZE);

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
		isize::try_from(value).map_err(|_| BinError::LengthOverflow(value as u64))
	}

	#[inline]
	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		(*self as i64).encode_region(destination)
	}

	#[inline]
	fn decode_region(bytes: &[u8]) -> BinResult<isize> {
		let value = i64::decode_region(bytes)?;
		isize::try_from(value).map_err(|_| BinError::LengthOverflow(value as u64))
	}
}

impl BinSerialize for bool {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = PackedBoolArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(U8_SIZE);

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
}

impl BinSerialize for char {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = Some(U32_SIZE);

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

		#[cfg(feature = "simd-utf8")]
		let text = simdutf8::basic::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)?;

		#[cfg(not(feature = "simd-utf8"))]
		let text = std::str::from_utf8(bytes).map_err(|_| BinError::InvalidUtf8)?;

		Ok(text.to_owned())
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

impl BinSerialize for Cow<'static, str> {
	type DeserTarget = Self;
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
}

impl<T, const N: usize> BinSerialize for [T; N]
where
	T: BinSerialize,
{
	type DeserTarget = [T::DeserTarget; N];
	type ArrayAlgorithm<const M: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> =
		<T::ArrayAlgorithm<N> as BinaryArrayAlgorithm<T, N>>::FIXED_WIDTH;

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
		write_len(buffer, self.len());
		for item in self {
			item.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		serialized_len_prefix(self.len())
			+ self.iter().map(BinSerialize::serialized_len).sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		let mut items = VecDeque::with_capacity(
			bounded_capacity_for::<T::DeserTarget>(len, reader.remaining()),
		);
		for _ in 0..len {
			items.push_back(T::deserialize(reader)?);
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
		write_len(buffer, self.len());
		for item in self {
			item.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		serialized_len_prefix(self.len())
			+ self.iter().map(BinSerialize::serialized_len).sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		let mut items = LinkedList::new();
		for _ in 0..len {
			items.push_back(T::deserialize(reader)?);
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
}

impl<T> BinSerialize for Box<T>
where
	T: BinSerialize,
{
	type DeserTarget = Box<T::DeserTarget>;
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
	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		Ok(Box::new(T::deserialize(reader)?))
	}
}

impl<K, V> BinSerialize for HashMap<K, V>
where
	K: BinSerialize + Eq + Hash,
	V: BinSerialize,
	K::DeserTarget: Eq + Hash,
{
	type DeserTarget = HashMap<K::DeserTarget, V::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		write_len(buffer, self.len());
		for (key, value) in self {
			key.serialize(buffer);
			value.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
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
		let mut items = HashMap::with_capacity(bounded_capacity_for::<(
			K::DeserTarget,
			V::DeserTarget,
		)>(len, reader.remaining()));
		for _ in 0..len {
			let key = K::deserialize(reader)?;
			let value = V::deserialize(reader)?;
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
		write_len(buffer, self.len());
		for (key, value) in self {
			key.serialize(buffer);
			value.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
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
		let mut items = BTreeMap::new();
		for _ in 0..len {
			let key = K::deserialize(reader)?;
			let value = V::deserialize(reader)?;
			items.insert(key, value);
		}
		Ok(items)
	}
}

impl<T> BinSerialize for HashSet<T>
where
	T: BinSerialize + Eq + Hash,
	T::DeserTarget: Eq + Hash,
{
	type DeserTarget = HashSet<T::DeserTarget>;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = ScanningSequenceAlgorithm;
	const FIXED_WIDTH: Option<usize> = None;

	fn serialize(&self, buffer: &mut Vec<u8>) {
		write_len(buffer, self.len());
		for item in self {
			item.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		serialized_len_prefix(self.len())
			+ self.iter().map(BinSerialize::serialized_len).sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		let mut items = HashSet::with_capacity(
			bounded_capacity_for::<T::DeserTarget>(len, reader.remaining()),
		);
		for _ in 0..len {
			items.insert(T::deserialize(reader)?);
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
		write_len(buffer, self.len());
		for item in self {
			item.serialize(buffer);
		}
	}

	fn serialized_len(&self) -> usize {
		serialized_len_prefix(self.len())
			+ self.iter().map(BinSerialize::serialized_len).sum::<usize>()
	}

	fn serialized_len_at(bytes: &[u8], offset: usize) -> BinResult<usize> {
		serialized_len_of_sequence::<T>(bytes, offset)
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self::DeserTarget> {
		let len = read_len(reader)?;
		let mut items = BTreeSet::new();
		for _ in 0..len {
			items.insert(T::deserialize(reader)?);
		}
		Ok(items)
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
