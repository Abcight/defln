use super::*;
use syn::parse_quote;

fn assert_serialize_err(input: DeriveInput, expected: &str) {
	let err = expand_bin_serialize(&input)
		.expect_err("expected BinSerialize expansion error");
	let msg = err.to_string();
	assert!(
		msg.contains(expected),
		"expected error containing {expected:?}, got {msg:?}"
	);
}

fn assert_reflect_err(input: DeriveInput, expected: &str) {
	let err =
		expand_bin_reflect(&input).expect_err("expected BinReflect expansion error");
	let msg = err.to_string();
	assert!(
		msg.contains(expected),
		"expected error containing {expected:?}, got {msg:?}"
	);
}

fn assert_versioned_err(input: DeriveInput, expected: &str) {
	let err = expand_bin_versioned(&input)
		.expect_err("expected BinVersioned expansion error");
	let msg = err.to_string();
	assert!(
		msg.contains(expected),
		"expected error containing {expected:?}, got {msg:?}"
	);
}

#[test]
fn rejects_invalid_field_serialize_attributes() {
	assert_serialize_err(
		parse_quote! {
			struct BadTypo {
				#[bin_serialize(skpi)]
				x: u32,
			}
		},
		"unsupported bin_serialize attribute",
	);
	assert_serialize_err(
		parse_quote! {
			struct EmptyList {
				#[bin_serialize()]
				x: u32,
			}
		},
		"expected #[bin_serialize(skip)]",
	);
	assert_serialize_err(
		parse_quote! {
			struct NameValue {
				#[bin_serialize = "skip"]
				x: u32,
			}
		},
		"expected #[bin_serialize(skip)]",
	);
	assert_serialize_err(
		parse_quote! {
			struct SkipWithValue {
				#[bin_serialize(skip = true)]
				x: u32,
			}
		},
		"expected #[bin_serialize(skip)]",
	);
}

#[test]
fn rejects_invalid_field_reflect_attributes() {
	assert_reflect_err(
		parse_quote! {
			struct BadTypo {
				#[bin_reflect(skpi)]
				x: u32,
			}
		},
		"unsupported bin_reflect attribute",
	);
	assert_reflect_err(
		parse_quote! {
			struct EmptyList {
				#[bin_reflect()]
				x: u32,
			}
		},
		"expected #[bin_reflect(skip)]",
	);
	assert_reflect_err(
		parse_quote! {
			struct NameValue {
				#[bin_reflect = "skip"]
				x: u32,
			}
		},
		"expected #[bin_reflect(skip)]",
	);
}

#[test]
fn rejects_field_attributes_on_enum_variants() {
	assert_serialize_err(
		parse_quote! {
			enum EnumSkip {
				A {
					#[bin_serialize(skip)]
					x: u32,
				},
			}
		},
		"not supported on enum variant fields",
	);
	assert_serialize_err(
		parse_quote! {
			enum TupleEnumSkip {
				A(#[bin_serialize(skip)] u32),
			}
		},
		"not supported on enum variant fields",
	);
	assert_reflect_err(
		parse_quote! {
			enum EnumReflectSkip {
				A {
					#[bin_reflect(skip)]
					x: u32,
				},
			}
		},
		"not supported on enum variant fields",
	);
}

#[test]
fn rejects_invalid_type_level_attributes() {
	assert_serialize_err(
		parse_quote! {
			#[debug_print(foo)]
			struct BadDebugPrint {
				x: u32,
			}
		},
		"expected #[debug_print]",
	);
	assert_serialize_err(
		parse_quote! {
			#[bin_serialize()]
			struct EmptyTypeAttr {
				x: u32,
			}
		},
		"expected #[bin_serialize(debug_print)] or #[bin_serialize(fixed)]",
	);
	assert_serialize_err(
		parse_quote! {
			#[bin_serialize(fixed = true)]
			struct FixedValue {
				x: u32,
			}
		},
		"expected #[bin_serialize(fixed)]",
	);
	assert_serialize_err(
		parse_quote! {
			#[bin_serialize(unknown)]
			struct UnknownTypeAttr {
				x: u32,
			}
		},
		"unsupported bin_serialize attribute",
	);
	assert_serialize_err(
		parse_quote! {
			#[bin_serialize(fixed)]
			enum FixedEnum {
				A,
			}
		},
		"only supports structs",
	);
	assert_serialize_err(
		parse_quote! {
			union MyUnion {
				a: u32,
				b: f32,
			}
		},
		"does not support unions",
	);
	assert_reflect_err(
		parse_quote! {
			union MyUnion {
				a: u32,
				b: f32,
			}
		},
		"does not support unions",
	);
}

#[test]
fn rejects_duplicate_and_overflowing_enum_discriminants() {
	assert_serialize_err(
		parse_quote! {
			enum DuplicateExplicit {
				A = 1,
				B = 1,
			}
		},
		"duplicate BinSerialize enum tag 1",
	);
	assert_serialize_err(
		parse_quote! {
			enum DuplicateImplicitCollision {
				A = 1,
				B,
				C = 2,
			}
		},
		"duplicate BinSerialize enum tag 2",
	);
	assert_serialize_err(
		parse_quote! {
			enum OverflowTag {
				A = 4294967295,
				B,
			}
		},
		"overflows u32",
	);
}

#[test]
fn rejects_invalid_and_duplicate_bin_versioned_attributes() {
	assert_versioned_err(
		parse_quote! {
			enum MissingAttr {
				V1(V1),
			}
		},
		"missing #[bin_versioned(latest = Type)]",
	);
	assert_versioned_err(
		parse_quote! {
			#[bin_versioned()]
			enum EmptyAttr {
				V1(V1),
			}
		},
		"expected #[bin_versioned(latest = Type)]",
	);
	assert_versioned_err(
		parse_quote! {
			#[bin_versioned(latest = V1)]
			#[bin_versioned(latest = V2)]
			enum DuplicateLatest {
				V1(V1),
				V2(V2),
			}
		},
		"duplicate bin_versioned(latest = ...)",
	);
	assert_versioned_err(
		parse_quote! {
			#[bin_versioned(latest = V1)]
			#[bin_versioned(bogus = V2)]
			enum TrailingInvalidAttr {
				V1(V1),
			}
		},
		"unsupported bin_versioned attribute",
	);
}

#[test]
fn debug_print_emits_timing_code_for_reordered_structs() {
	let tokens = expand_bin_serialize(&parse_quote! {
		#[bin_serialize(debug_print)]
		struct Reordered {
			name: String,
			id: u32,
		}
	})
	.expect("expand debug_print struct");
	let rendered = tokens.to_string();
	assert!(rendered.contains("deserialized in"));
}
