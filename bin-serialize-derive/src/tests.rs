use syn::{DeriveInput, parse_quote};

use crate::reflect::expand_bin_reflect;
use crate::serialize::expand_bin_serialize;
use crate::versioned::expand_bin_versioned;

fn assert_serialize_err(input: DeriveInput) {
	assert!(
		expand_bin_serialize(&input).is_err(),
		"expected BinSerialize expansion error for {}",
		input.ident
	);
}

fn assert_reflect_err(input: DeriveInput) {
	assert!(
		expand_bin_reflect(&input).is_err(),
		"expected BinReflect expansion error for {}",
		input.ident
	);
}

fn assert_versioned_err(input: DeriveInput) {
	assert!(
		expand_bin_versioned(&input).is_err(),
		"expected BinVersioned expansion error for {}",
		input.ident
	);
}

#[test]
fn rejects_invalid_field_serialize_attributes() {
	assert_serialize_err(parse_quote! {
		struct BadTypo {
			#[bin_serialize(skpi)]
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		struct EmptyList {
			#[bin_serialize()]
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		struct NameValue {
			#[bin_serialize = "skip"]
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		struct SkipWithValue {
			#[bin_serialize(skip = true)]
			x: u32,
		}
	});
}

#[test]
fn rejects_invalid_field_reflect_attributes() {
	assert_reflect_err(parse_quote! {
		struct BadTypo {
			#[bin_reflect(skpi)]
			x: u32,
		}
	});
	assert_reflect_err(parse_quote! {
		struct EmptyList {
			#[bin_reflect()]
			x: u32,
		}
	});
	assert_reflect_err(parse_quote! {
		struct NameValue {
			#[bin_reflect = "skip"]
			x: u32,
		}
	});
}

#[test]
fn rejects_field_attributes_on_enum_variants() {
	assert_serialize_err(parse_quote! {
		enum EnumSkip {
			A {
				#[bin_serialize(skip)]
				x: u32,
			},
		}
	});
	assert_serialize_err(parse_quote! {
		enum TupleEnumSkip {
			A(#[bin_serialize(skip)] u32),
		}
	});
	assert_reflect_err(parse_quote! {
		enum EnumReflectSkip {
			A {
				#[bin_reflect(skip)]
				x: u32,
			},
		}
	});
}

#[test]
fn rejects_invalid_type_level_attributes() {
	assert_serialize_err(parse_quote! {
		#[bin_serialize(debug_print = true)]
		struct BadDebugPrint {
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		#[bin_serialize()]
		struct EmptyTypeAttr {
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		#[bin_serialize(fixed = true)]
		struct FixedValue {
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		#[bin_serialize(par = true)]
		struct ParValue {
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		#[bin_serialize(par)]
		enum ParEnum {
			A,
		}
	});
	assert_serialize_err(parse_quote! {
		#[bin_serialize(bound = "T::")]
		struct BadSerializeBound<T> {
			x: T,
		}
	});
	assert_serialize_err(parse_quote! {
		#[bin_serialize(crate = my_a, crate = my_b)]
		struct DuplicateCrate {
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		#[bin_serialize(unknown)]
		struct UnknownTypeAttr {
			x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		#[bin_serialize(fixed)]
		enum FixedEnum {
			A,
		}
	});
	assert_serialize_err(parse_quote! {
		union MyUnion {
			a: u32,
			b: f32,
		}
	});
	assert_reflect_err(parse_quote! {
		#[bin_reflect(unknown)]
		struct UnknownReflectAttr {
			x: u32,
		}
	});
	assert_reflect_err(parse_quote! {
		#[bin_reflect()]
		struct EmptyReflectAttr {
			x: u32,
		}
	});
	assert_reflect_err(parse_quote! {
		#[bin_reflect(bound = "T::")]
		struct BadReflectBound<T> {
			x: T,
		}
	});
	assert_reflect_err(parse_quote! {
		union MyUnion {
			a: u32,
			b: f32,
		}
	});
}

#[test]
fn rejects_duplicate_and_overflowing_enum_discriminants() {
	assert_serialize_err(parse_quote! {
		enum DuplicateExplicit {
			A = 1,
			B = 1,
		}
	});
	assert_serialize_err(parse_quote! {
		enum DuplicateImplicitCollision {
			A = 1,
			B,
			C = 2,
		}
	});
	assert_serialize_err(parse_quote! {
		enum OverflowTag {
			A = 4294967295,
			B,
		}
	});
}

#[test]
fn rejects_invalid_and_duplicate_bin_versioned_attributes() {
	assert_versioned_err(parse_quote! {
		enum MissingAttr {
			V1(V1),
		}
	});
	assert_versioned_err(parse_quote! {
		#[bin_versioned()]
		enum EmptyAttr {
			V1(V1),
		}
	});
	assert_versioned_err(parse_quote! {
		#[bin_versioned(latest = V1)]
		#[bin_versioned(latest = V2)]
		enum DuplicateLatest {
			V1(V1),
			V2(V2),
		}
	});
	assert_versioned_err(parse_quote! {
		#[bin_versioned(latest = V1)]
		#[bin_versioned(bogus = V2)]
		enum TrailingInvalidAttr {
			V1(V1),
		}
	});
	assert_versioned_err(parse_quote! {
		#[bin_versioned(latest = V1, bound = "T::")]
		enum BadVersionBound<T> {
			V1(V1<T>),
		}
	});
}

#[test]
fn rejects_accessor_name_collisions_and_invalid_accessor_attributes() {
	assert_serialize_err(parse_quote! {
		struct Record {
			x: u8,
			column_x: u32,
		}
	});
	assert_serialize_err(parse_quote! {
		struct Conflict {
			#[bin_serialize(no_accessor, accessor = "alt")]
			x: u8,
		}
	});
	assert_serialize_err(parse_quote! {
		struct BadIdent {
			#[bin_serialize(accessor = "not an ident")]
			x: u8,
		}
	});
	assert_serialize_err(parse_quote! {
		struct BareKeyword {
			#[bin_serialize(accessor = "type")]
			x: u8,
		}
	});
	assert_serialize_err(parse_quote! {
		struct RawAccessorCollision {
			#[bin_serialize(accessor = "r#type")]
			id: u8,
			r#type: u16,
		}
	});
	let raw_ok: DeriveInput = parse_quote! {
		struct RawAccessorOk {
			#[bin_serialize(accessor = "r#type")]
			id: u8,
		}
	};
	assert!(expand_bin_serialize(&raw_ok).is_ok());

	assert_serialize_err(parse_quote! {
		struct TupleAccessor(#[bin_serialize(accessor = "val")] u8);
	});
	assert_serialize_err(parse_quote! {
		struct TupleNoAccessor(#[bin_serialize(no_accessor)] u8);
	});
	assert_serialize_err(parse_quote! {
		struct SkipWithAccessor {
			#[bin_serialize(skip, accessor = "val")]
			x: u8,
		}
	});
	assert_serialize_err(parse_quote! {
		struct SkipWithNoAccessor {
			#[bin_serialize(skip, no_accessor)]
			x: u8,
		}
	});
}
