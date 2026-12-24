#![deny(warnings)]
#![deny(unreachable_pub)]

use std::collections::HashMap;
use std::hash::RandomState;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use bin_serialize::{
	BinFormat, BinReader, BinReflect, BinResult, BinSerialize, BinVersioned,
	FixedSequenceAlgorithm, FixedWidth, StandardArrayAlgorithm, WireWidth,
	from_bytes, from_bytes_par, to_bytes,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct NonDefaultNonSerialize;

#[derive(Debug, Clone, PartialEq, Eq)]
struct NonSendValue(Rc<u32>);

impl FixedWidth for NonSendValue {
	const WIDTH: usize = 4;

	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		(*self.0).encode_region(destination)
	}

	fn decode_region(bytes: &[u8]) -> BinResult<Self> {
		Ok(Self(Rc::new(u32::decode_region(bytes)?)))
	}
}

impl BinSerialize for NonSendValue {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(4);

	fn serialize(&self, buffer: &mut Vec<u8>) {
		(*self.0).serialize(buffer);
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self(Rc::new(u32::deserialize(reader)?)))
	}
}

pub mod private_generic_wrappers {
	use bin_serialize::{BinFormat, BinSerialize};

	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	struct PrivateWrapper<T>(T);

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct PrivateFixed<T>(T);

	#[derive(Debug, Clone, PartialEq, Eq)]
	struct PrivateCache<T>(Option<T>);

	impl<T> Default for PrivateCache<T> {
		fn default() -> Self {
			Self(None)
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
	pub struct PublicGeneric<T, U> {
		pub id: u32,
		inner: PrivateWrapper<T>,
		#[bin_serialize(skip)]
		#[bin_reflect(skip)]
		cache: PrivateCache<U>,
	}

	impl<T, U> PublicGeneric<T, U> {
		pub fn new(id: u32, inner: T) -> Self {
			Self {
				id,
				inner: PrivateWrapper(inner),
				cache: PrivateCache(None),
			}
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	pub struct PublicParGeneric<T> {
		pub id: u32,
		inner: PrivateWrapper<T>,
	}

	impl<T> PublicParGeneric<T> {
		pub fn new(id: u32, inner: T) -> Self {
			Self {
				id,
				inner: PrivateWrapper(inner),
			}
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	pub struct PublicFixedGeneric<T> {
		pub magic: u32,
		inner: PrivateFixed<T>,
	}

	impl<T> PublicFixedGeneric<T> {
		pub fn new(magic: u32, inner: T) -> Self {
			Self {
				magic,
				inner: PrivateFixed(inner),
			}
		}
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	struct PrivateStructWithPubField {
		#[allow(unreachable_pub)]
		pub x: u32,
	}

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	pub(crate) struct CrateStructWithPubField {
		#[allow(unreachable_pub)]
		pub x: u32,
		pub(crate) r#type: u16,
	}

	pub(crate) fn check_private_accessors() {
		let p = PrivateStructWithPubField { x: 99 };
		assert_eq!(
			PrivateStructWithPubField::deserialize_x(&to_bytes(&p)),
			Ok(99)
		);

		let c = CrateStructWithPubField { x: 7, r#type: 12 };
		let bytes = to_bytes(&c);
		assert_eq!(CrateStructWithPubField::deserialize_x(&bytes), Ok(7));
		assert_eq!(CrateStructWithPubField::deserialize_type(&bytes), Ok(12));
	}

	use bin_serialize::to_bytes;
}

#[test]
fn private_generic_field_types_and_visibility_capping_compile_cleanly() {
	private_generic_wrappers::check_private_accessors();

	let value = private_generic_wrappers::PublicGeneric::<
		String,
		NonDefaultNonSerialize,
	>::new(11, String::from("hello"));
	let bytes = to_bytes(&value);
	assert_eq!(
		from_bytes::<
			private_generic_wrappers::PublicGeneric<String, NonDefaultNonSerialize>,
		>(&bytes),
		Ok(value.clone())
	);
	assert_eq!(
		private_generic_wrappers::PublicGeneric::<String, NonDefaultNonSerialize>::deserialize_id(
			&bytes
		),
		Ok(11)
	);
	assert_eq!(
		private_generic_wrappers::PublicGeneric::<String, NonDefaultNonSerialize>::field_count(),
		2
	);

	let par_val =
		private_generic_wrappers::PublicParGeneric::new(5, String::from("par"));
	let par_bytes = to_bytes(&par_val);
	assert_eq!(
		from_bytes_par::<private_generic_wrappers::PublicParGeneric<String>>(
			&par_bytes
		),
		Ok(par_val)
	);
	assert_eq!(
		private_generic_wrappers::PublicParGeneric::<NonSendValue>::deserialize_id(
			&par_bytes
		),
		Ok(5)
	);

	let fixed_val = private_generic_wrappers::PublicFixedGeneric::new(0x1234, 42u16);
	let fixed_bytes = to_bytes(&fixed_val);
	assert_eq!(
		from_bytes::<private_generic_wrappers::PublicFixedGeneric<u16>>(&fixed_bytes),
		Ok(fixed_val)
	);
	// Fixed accessor for leading field does not require trailing generic field to implement BinSerialize.
	assert_eq!(
		private_generic_wrappers::PublicFixedGeneric::<NonDefaultNonSerialize>::deserialize_magic(
			&fixed_bytes
		),
		Ok(0x1234)
	);
}

#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
struct NonSendStruct {
	first: NonSendValue,
	second: NonSendValue,
}

#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
struct GenericMultiField<A, B> {
	a: A,
	b: B,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(par)]
struct SingleActivePar<T, U> {
	value: T,
	#[bin_serialize(skip)]
	cached: Option<U>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(par)]
struct ParInner {
	left: String,
	right: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct OuterWrappingPar {
	header: u32,
	inner: ParInner,
}

#[test]
fn non_send_structs_work_by_default_and_par_opt_in_propagates() {
	let local = NonSendStruct {
		first: NonSendValue(Rc::new(1)),
		second: NonSendValue(Rc::new(2)),
	};
	let bytes = to_bytes(&local);
	assert_eq!(from_bytes::<NonSendStruct>(&bytes), Ok(local.clone()));
	assert_eq!(from_bytes_par::<NonSendStruct>(&bytes), Ok(local));

	let generic_local = GenericMultiField {
		a: NonSendValue(Rc::new(3)),
		b: NonSendValue(Rc::new(4)),
	};
	let gbytes = to_bytes(&generic_local);
	assert_eq!(
		from_bytes::<GenericMultiField<NonSendValue, NonSendValue>>(&gbytes),
		Ok(generic_local.clone())
	);
	assert_eq!(
		from_bytes_par::<GenericMultiField<NonSendValue, NonSendValue>>(&gbytes),
		Ok(generic_local)
	);

	// 1 active field with #[bin_serialize(par)] skips rayon::scope and Send bound.
	let single: SingleActivePar<NonSendValue, NonDefaultNonSerialize> =
		SingleActivePar {
			value: NonSendValue(Rc::new(9)),
			cached: None,
		};
	let sbytes = to_bytes(&single);
	assert_eq!(
		from_bytes_par::<SingleActivePar<NonSendValue, NonDefaultNonSerialize>>(
			&sbytes
		),
		Ok(single)
	);

	// Non-par outer struct still propagates deserialize_par into #[bin_serialize(par)] inner struct.
	let outer = OuterWrappingPar {
		header: 77,
		inner: ParInner {
			left: String::from("hello"),
			right: vec![1, 2, 3],
		},
	};
	assert_eq!(
		from_bytes_par::<OuterWrappingPar>(&to_bytes(&outer)),
		Ok(outer)
	);
}

#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
struct RecursiveTupleTree<T> {
	children: Vec<(T, RecursiveTupleTree<T>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(par)]
struct ParRecursiveTree<T> {
	value: T,
	children: Vec<ParRecursiveTree<T>>,
}

#[test]
fn recursive_generic_types_extract_param_bounds_inside_self_references() {
	let tree = RecursiveTupleTree {
		children: vec![(
			String::from("branch"),
			RecursiveTupleTree {
				children: vec![(
					String::from("leaf"),
					RecursiveTupleTree {
						children: Vec::new(),
					},
				)],
			},
		)],
	};
	let bytes = to_bytes(&tree);
	assert_eq!(from_bytes::<RecursiveTupleTree<String>>(&bytes), Ok(tree));

	let par_tree = ParRecursiveTree {
		value: 1u32,
		children: vec![ParRecursiveTree {
			value: 2u32,
			children: Vec::new(),
		}],
	};
	let pbytes = to_bytes(&par_tree);
	assert_eq!(
		from_bytes_par::<ParRecursiveTree<u32>>(&pbytes),
		Ok(par_tree)
	);
}

trait Config {
	type Id;
	type Tag;
}

struct NonSerializableConfig;

impl Config for NonSerializableConfig {
	type Id = u64;
	type Tag = String;
}

#[derive(BinFormat)]
struct AssocPacket<C: Config> {
	id: C::Id,
	tags: Vec<<C as Config>::Tag>,
}

#[derive(Debug, PartialEq, Eq, BinFormat)]
enum AssociatedItemNameCollision<T> {
	DeserTarget(T),
	SequenceAlgorithm,
}

#[test]
fn associated_type_bounds_and_associated_item_variant_names_work() {
	let pkt = AssocPacket::<NonSerializableConfig> {
		id: 42,
		tags: vec![String::from("a"), String::from("b")],
	};
	let bytes = to_bytes(&pkt);
	let decoded = from_bytes::<AssocPacket<NonSerializableConfig>>(&bytes).unwrap();
	assert_eq!(decoded.id, 42);
	assert_eq!(decoded.tags, vec![String::from("a"), String::from("b")]);
	assert_eq!(
		AssocPacket::<NonSerializableConfig>::deserialize_id(&bytes),
		Ok(42)
	);
	assert_eq!(AssocPacket::<NonSerializableConfig>::field_count(), 2);

	let variant = AssociatedItemNameCollision::DeserTarget(123u32);
	assert_eq!(
		from_bytes::<AssociatedItemNameCollision<u32>>(&to_bytes(&variant)),
		Ok(variant)
	);
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct SkippedGenericVariety<T, U, V> {
	id: u32,
	value: T,
	#[bin_serialize(skip)]
	bare_default: U,
	#[bin_serialize(skip)]
	opt_non_default: Option<V>,
	#[bin_serialize(skip)]
	tuple_mixed: (U, Option<V>),
}

#[derive(Debug, BinSerialize)]
pub struct PublicSkippedStdWrappers<T, U, S = RandomState> {
	pub id: u8,
	#[bin_serialize(skip)]
	boxed: Box<T>,
	#[bin_serialize(skip)]
	boxed_slice: Box<[U]>,
	#[bin_serialize(skip)]
	shared: Arc<Mutex<T>>,
	#[bin_serialize(skip)]
	map_default_hasher: HashMap<U, u32>,
	#[bin_serialize(skip)]
	map_custom_hasher: HashMap<U, u32, S>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PubConditionalDefault<U>(pub U);

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
pub struct PublicSkippedPubWrapper<T> {
	pub id: u8,
	#[bin_serialize(skip)]
	pub cache: PubConditionalDefault<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct PrivateSkippedCustomWrapper<T> {
	id: u8,
	#[bin_serialize(skip)]
	cache: ConditionalDefault<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct RawAccessorRenamed {
	#[bin_serialize(accessor = "r#type")]
	id: u8,
	label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedRawAccessorRenamed {
	#[bin_serialize(accessor = "r#match")]
	code: u16,
	flags: u8,
}

#[test]
fn skipped_fields_bound_bare_params_without_overconstraining_containers_or_accessors()
{
	let item: SkippedGenericVariety<u16, String, NonDefaultNonSerialize> =
		SkippedGenericVariety {
			id: 5,
			value: 10,
			bare_default: String::from("ignored"),
			opt_non_default: Some(NonDefaultNonSerialize),
			tuple_mixed: (String::from("ignored"), Some(NonDefaultNonSerialize)),
		};
	let bytes = to_bytes(&item);
	assert_eq!(
		from_bytes::<SkippedGenericVariety<u16, String, NonDefaultNonSerialize>>(
			&bytes
		),
		Ok(SkippedGenericVariety {
			id: 5,
			value: 10,
			bare_default: String::new(),
			opt_non_default: None,
			tuple_mixed: (String::new(), None),
		})
	);
	// Inherent field accessors do not require skipped generic param `U: Default`.
	assert_eq!(
		SkippedGenericVariety::<u16, NonDefaultNonSerialize, NonDefaultNonSerialize>::deserialize_id(
			&bytes
		),
		Ok(5)
	);

	// Wrapped generic skipped fields (`Box<T>`, `Arc<Mutex<T>>`, `Box<[U]>`, `HashMap<U, _, S>`)
	// infer conditional `Default` bounds without over-constraining `U: !Default`.
	let std_wrapped: PublicSkippedStdWrappers<u32, NonDefaultNonSerialize> =
		PublicSkippedStdWrappers {
			id: 7,
			boxed: Box::new(99),
			boxed_slice: Box::new([NonDefaultNonSerialize]),
			shared: Arc::new(Mutex::new(55)),
			map_default_hasher: HashMap::new(),
			map_custom_hasher: HashMap::new(),
		};
	let wrapped_bytes = to_bytes(&std_wrapped);
	let decoded =
		from_bytes::<PublicSkippedStdWrappers<u32, NonDefaultNonSerialize>>(
			&wrapped_bytes,
		)
		.unwrap();
	assert_eq!(decoded.id, 7);
	assert_eq!(*decoded.boxed, 0);
	assert!(decoded.boxed_slice.is_empty());
	assert_eq!(*decoded.shared.lock().unwrap(), 0);
	assert!(decoded.map_default_hasher.is_empty());
	assert!(decoded.map_custom_hasher.is_empty());
	assert_eq!(
		PublicSkippedStdWrappers::<
			NonDefaultNonSerialize,
			NonDefaultNonSerialize,
			NonDefaultNonSerialize,
		>::deserialize_id(&wrapped_bytes),
		Ok(7)
	);

	let pub_wrap = PublicSkippedPubWrapper {
		id: 3,
		cache: PubConditionalDefault(42u16),
	};
	assert_eq!(
		from_bytes::<PublicSkippedPubWrapper<u16>>(&to_bytes(&pub_wrap)),
		Ok(PublicSkippedPubWrapper {
			id: 3,
			cache: PubConditionalDefault(0),
		})
	);

	let priv_wrap = PrivateSkippedCustomWrapper {
		id: 4,
		cache: ConditionalDefault(42u16),
	};
	assert_eq!(
		from_bytes::<PrivateSkippedCustomWrapper<u16>>(&to_bytes(&priv_wrap)),
		Ok(PrivateSkippedCustomWrapper {
			id: 4,
			cache: ConditionalDefault(0),
		})
	);
}

#[test]
fn raw_accessor_renames_generate_usable_methods() {
	let row = RawAccessorRenamed {
		id: 9,
		label: String::from("ok"),
	};
	let wire = to_bytes(&row);
	assert_eq!(RawAccessorRenamed::deserialize_type(&wire), Ok(9));
	assert_eq!(
		RawAccessorRenamed::deserialize_type_with(
			&wire,
			bin_serialize::DecodeOptions::DEFAULT,
		),
		Ok(9)
	);
	let batch = vec![
		row.clone(),
		RawAccessorRenamed {
			id: 10,
			label: "hi".into(),
		},
	];
	let batch_wire = to_bytes(&batch);
	assert_eq!(
		RawAccessorRenamed::deserialize_column_type(&batch_wire),
		Ok(vec![9, 10])
	);
	assert_eq!(
		RawAccessorRenamed::deserialize_column_type_with(
			&batch_wire,
			bin_serialize::DecodeOptions::DEFAULT,
		),
		Ok(vec![9, 10])
	);

	let fixed = FixedRawAccessorRenamed {
		code: 0x1234,
		flags: 5,
	};
	let fixed_wire = to_bytes(&fixed);
	assert_eq!(
		FixedRawAccessorRenamed::deserialize_match(&fixed_wire),
		Ok(0x1234)
	);
	assert_eq!(
		FixedRawAccessorRenamed::deserialize_match_with(
			&fixed_wire,
			bin_serialize::DecodeOptions::DEFAULT,
		),
		Ok(0x1234)
	);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AlwaysSerializableWrapper<T> {
	tag: u32,
	_marker: PhantomData<T>,
}

impl<T> FixedWidth for AlwaysSerializableWrapper<T> {
	const WIDTH: usize = 4;

	fn encode_region(&self, destination: &mut [u8]) -> BinResult<()> {
		self.tag.encode_region(destination)
	}

	fn decode_region(bytes: &[u8]) -> BinResult<Self> {
		Ok(Self {
			tag: u32::decode_region(bytes)?,
			_marker: PhantomData,
		})
	}
}

impl<T> BinSerialize for AlwaysSerializableWrapper<T> {
	type DeserTarget = Self;
	type ArrayAlgorithm<const N: usize> = StandardArrayAlgorithm;
	type SequenceAlgorithm = FixedSequenceAlgorithm;
	const WIRE_WIDTH: WireWidth = WireWidth::fixed(4);

	fn serialize(&self, buffer: &mut Vec<u8>) {
		self.tag.serialize(buffer);
	}

	fn deserialize(reader: &mut BinReader<'_>) -> BinResult<Self> {
		Ok(Self {
			tag: u32::deserialize(reader)?,
			_marker: PhantomData,
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq, BinFormat)]
#[bin_serialize(bound = "")]
#[bin_reflect(bound = "")]
struct CustomEmptyBoundStruct<T> {
	wrapped: AlwaysSerializableWrapper<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ConditionalDefault<U>(U);

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(
	bound = "T: bin_serialize::BinSerialize<DeserTarget = T>, U: Default"
)]
struct CustomExplicitBoundStruct<T, U> {
	value: T,
	#[bin_serialize(skip)]
	cached: ConditionalDefault<U>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
#[bin_serialize(fixed)]
struct FixedWithConstAndLifetime<'a, T = u32, const N: usize = 2> {
	items: [T; N],
	#[bin_serialize(skip)]
	_marker: PhantomData<&'a ()>,
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct VersionV1<T>(T);

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
struct VersionV2<T> {
	value: T,
	revision: u32,
}

impl<T> From<VersionV1<T>> for VersionV2<T> {
	fn from(v: VersionV1<T>) -> Self {
		Self {
			value: v.0,
			revision: 2,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinVersioned)]
#[bin_versioned(latest = VersionV2<T>)]
enum GenericVersioned<T> {
	V1(VersionV1<T>),
	V2(VersionV2<T>),
}

#[derive(Debug, Clone, PartialEq, Eq, BinSerialize, BinVersioned)]
#[bin_versioned(latest = (u32, T), bound = "")]
enum TupleLatestVersioned<T> {
	Latest((u32, T)),
}

#[test]
fn custom_bounds_const_generics_lifetimes_and_generic_versioned_work() {
	let empty_bound = CustomEmptyBoundStruct::<NonDefaultNonSerialize> {
		wrapped: AlwaysSerializableWrapper {
			tag: 88,
			_marker: PhantomData,
		},
	};
	let bytes = to_bytes(&empty_bound);
	assert_eq!(
		from_bytes::<CustomEmptyBoundStruct<NonDefaultNonSerialize>>(&bytes),
		Ok(empty_bound)
	);
	assert_eq!(
		CustomEmptyBoundStruct::<NonDefaultNonSerialize>::field_count(),
		1
	);

	let explicit = CustomExplicitBoundStruct {
		value: 12u32,
		cached: ConditionalDefault(99u16),
	};
	assert_eq!(
		from_bytes::<CustomExplicitBoundStruct<u32, u16>>(&to_bytes(&explicit)),
		Ok(CustomExplicitBoundStruct {
			value: 12,
			cached: ConditionalDefault(0),
		})
	);

	let fixed_default: FixedWithConstAndLifetime<'_> = FixedWithConstAndLifetime {
		items: [1, 2],
		_marker: PhantomData,
	};
	assert_eq!(
		<FixedWithConstAndLifetime<'_>>::WIRE_WIDTH,
		WireWidth::fixed(8)
	);
	assert_eq!(
		from_bytes::<FixedWithConstAndLifetime<'_>>(&to_bytes(&fixed_default)),
		Ok(fixed_default)
	);

	let v1 = GenericVersioned::V1(VersionV1(String::from("migrated")));
	let decoded = from_bytes::<GenericVersioned<String>>(&to_bytes(&v1)).unwrap();
	assert_eq!(
		decoded.latest(),
		VersionV2 {
			value: String::from("migrated"),
			revision: 2,
		}
	);

	let tuple_latest = TupleLatestVersioned::Latest((7, NonSendValue(Rc::new(3))));
	let decoded_tuple =
		from_bytes::<TupleLatestVersioned<NonSendValue>>(&to_bytes(&tuple_latest))
			.unwrap();
	assert_eq!(decoded_tuple.latest(), (7, NonSendValue(Rc::new(3))));
}
