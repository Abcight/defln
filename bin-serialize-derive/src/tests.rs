use quote::ToTokens;
use syn::{DeriveInput, parse_quote};

use crate::attrs::{reflect_type_options, serialize_type_options};
use crate::bounds::{add_accessor_bounds, add_reflect_bounds, add_serialize_bounds};
use crate::reflect::expand_bin_reflect;
use crate::serialize::{
	effective_accessor_vis, expand_bin_serialize, expand_field_accessors_impl,
};
use crate::versioned::expand_bin_versioned;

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
		"expected #[bin_serialize(skip | no_accessor | accessor = \"...\")]",
	);
	assert_serialize_err(
		parse_quote! {
			struct NameValue {
				#[bin_serialize = "skip"]
				x: u32,
			}
		},
		"expected #[bin_serialize(skip | no_accessor | accessor = \"...\")]",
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
			#[bin_serialize(debug_print = true)]
			struct BadDebugPrint {
				x: u32,
			}
		},
		"expected #[bin_serialize(debug_print)]",
	);
	assert_serialize_err(
		parse_quote! {
			#[bin_serialize()]
			struct EmptyTypeAttr {
				x: u32,
			}
		},
		"expected #[bin_serialize(debug_print | fixed | par | bound = \"...\" | crate = path)]",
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
			#[bin_serialize(par = true)]
			struct ParValue {
				x: u32,
			}
		},
		"expected #[bin_serialize(par)]",
	);
	assert_serialize_err(
		parse_quote! {
			#[bin_serialize(par)]
			enum ParEnum {
				A,
			}
		},
		"#[bin_serialize(par)] only supports structs",
	);
	assert_serialize_err(
		parse_quote! {
			#[bin_serialize(bound = "T::")]
			struct BadSerializeBound<T> {
				x: T,
			}
		},
		"invalid bound predicate",
	);
	assert_serialize_err(
		parse_quote! {
			#[bin_serialize(crate = my_a, crate = my_b)]
			struct DuplicateCrate {
				x: u32,
			}
		},
		"duplicate bin_serialize(crate = ...)",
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
			#[bin_reflect(unknown)]
			struct UnknownReflectAttr {
				x: u32,
			}
		},
		"unsupported bin_reflect attribute",
	);
	assert_reflect_err(
		parse_quote! {
			#[bin_reflect()]
			struct EmptyReflectAttr {
				x: u32,
			}
		},
		"expected #[bin_reflect(bound = \"...\" | crate = path)]",
	);
	assert_reflect_err(
		parse_quote! {
			#[bin_reflect(bound = "T::")]
			struct BadReflectBound<T> {
				x: T,
			}
		},
		"invalid bound predicate",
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
	assert_versioned_err(
		parse_quote! {
			#[bin_versioned(latest = V1, bound = "T::")]
			enum BadVersionBound<T> {
				V1(V1<T>),
			}
		},
		"invalid bound predicate",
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

#[test]
fn default_struct_has_no_send_bound_or_par_scope() {
	let tokens = expand_bin_serialize(&parse_quote! {
		pub struct Pair<A, B> {
			pub a: A,
			pub b: B,
		}
	})
	.expect("expand default generic struct");
	let rendered = tokens.to_string();
	assert!(
		!rendered.contains("Send"),
		"unexpected Send bound: {rendered}"
	);
	assert!(
		!rendered.contains("par :: scope"),
		"unexpected par::scope without #[bin_serialize(par)]: {rendered}"
	);
}

#[test]
fn par_attribute_adds_par_scope_and_send_only_for_multiple_active_fields() {
	let single_input: DeriveInput = parse_quote! {
		#[bin_serialize(par)]
		pub struct SingleActive<T, U> {
			pub value: T,
			#[bin_serialize(skip)]
			pub cached: U,
		}
	};
	let single =
		expand_bin_serialize(&single_input).expect("expand single-field par");
	let single_str = single.to_string();
	assert!(
		!single_str.contains("par :: scope"),
		"1 active field should not spawn par::scope: {single_str}"
	);
	assert!(
		!single_str.contains("Send"),
		"1 active field should not require Send: {single_str}"
	);

	let multi_input: DeriveInput = parse_quote! {
		#[bin_serialize(par)]
		pub struct MultiActive<T, U> {
			pub a: T,
			pub b: T,
			#[bin_serialize(skip)]
			pub cached: U,
		}
	};
	let options = serialize_type_options(&multi_input).expect("options");
	let trait_generics =
		add_serialize_bounds(&multi_input, &options, true).expect("bounds");
	let trait_where = trait_generics.where_clause.to_token_stream().to_string();
	assert_eq!(
		trait_where
			.matches("T : :: bin_serialize :: BinSerialize")
			.count(),
		1,
		"expected deduplicated BinSerialize bound: {trait_where}"
	);
	assert_eq!(
		trait_where.matches("T : :: std :: marker :: Send").count(),
		1,
		"expected deduplicated Send bound: {trait_where}"
	);
	assert!(trait_where.contains("U : :: std :: default :: Default"));

	let accessor_generics =
		add_accessor_bounds(&multi_input, &options, true).expect("accessor bounds");
	let accessor_where = accessor_generics.where_clause.to_token_stream().to_string();
	assert!(
		!accessor_where.contains("Send"),
		"accessors must not require Send: {accessor_where}"
	);
	assert!(
		!accessor_where.contains("Default"),
		"accessors must not require Default: {accessor_where}"
	);

	let expanded =
		expand_bin_serialize(&multi_input).expect("expand multi-field par");
	assert!(expanded.to_string().contains("par :: scope"));
}

#[test]
fn omits_empty_inherent_impl_for_enums_tuples_units_and_all_skipped_structs() {
	let cases: Vec<DeriveInput> = vec![
		parse_quote! { enum MyEnum { A(u32), B } },
		parse_quote! { struct MyUnit; },
		parse_quote! { struct MyTuple(u32, String); },
		parse_quote! {
			struct AllSkipped {
				#[bin_serialize(skip)]
				a: u32,
			}
		},
	];
	for input in cases {
		let options = serialize_type_options(&input).expect("options");
		let accessors =
			expand_field_accessors_impl(&input, &options, false).expect("accessors");
		assert!(
			accessors.is_empty(),
			"expected no inherent impl for {}, got: {accessors}",
			input.ident
		);
	}
}

#[test]
fn bounds_do_not_leak_private_wrapper_types_and_cap_accessor_visibility() {
	let input: DeriveInput = parse_quote! {
		pub(crate) struct CrateStruct<T> {
			pub pub_field: u32,
			inner: PrivateWrapper<T>,
		}
	};
	let options = serialize_type_options(&input).expect("options");
	let trait_generics =
		add_serialize_bounds(&input, &options, false).expect("bounds");
	let where_str = trait_generics.where_clause.to_token_stream().to_string();
	assert!(
		!where_str.contains("PrivateWrapper"),
		"private field type leaked into where clause: {where_str}"
	);
	assert!(
		where_str
			.contains("T : :: bin_serialize :: BinSerialize < DeserTarget = T >")
	);

	let accessors = expand_field_accessors_impl(&input, &options, false)
		.expect("accessors")
		.to_string();
	assert!(
		accessors.contains("pub (crate) fn deserialize_pub_field"),
		"expected capped pub(crate) accessor: {accessors}"
	);
	assert!(
		!accessors.contains("pub fn deserialize_pub_field"),
		"unexpected uncapped pub accessor: {accessors}"
	);
	assert!(
		accessors.contains("fn deserialize_inner")
			&& !accessors.contains("pub fn deserialize_inner")
			&& !accessors.contains("pub (crate) fn deserialize_inner"),
		"expected private accessor for private field: {accessors}"
	);

	let priv_vis: syn::Visibility = syn::Visibility::Inherited;
	let pub_vis: syn::Visibility = parse_quote! { pub };
	let crate_vis: syn::Visibility = parse_quote! { pub(crate) };
	let super_vis: syn::Visibility = parse_quote! { pub(super) };
	let super2_vis: syn::Visibility = parse_quote! { pub(in super::super) };
	let self_vis: syn::Visibility = parse_quote! { pub(self) };
	let sub_a_vis: syn::Visibility = parse_quote! { pub(in crate::a) };
	let sub_ab_vis: syn::Visibility = parse_quote! { pub(in crate::a::b) };

	let render = |s: &syn::Visibility, f: &syn::Visibility| {
		effective_accessor_vis(s, f).to_token_stream().to_string()
	};
	assert_eq!(render(&priv_vis, &pub_vis), "");
	assert_eq!(render(&super_vis, &crate_vis), "pub (super)");
	assert_eq!(render(&crate_vis, &super_vis), "pub (super)");
	assert_eq!(render(&super_vis, &super2_vis), "pub (super)");
	assert_eq!(render(&super2_vis, &super_vis), "pub (super)");
	assert_eq!(render(&sub_a_vis, &sub_ab_vis), "pub (in crate :: a :: b)");
	assert_eq!(render(&sub_ab_vis, &sub_a_vis), "pub (in crate :: a :: b)");
	assert_eq!(render(&sub_a_vis, &self_vis), "");
	assert_eq!(render(&super_vis, &sub_a_vis), "");
}

#[test]
fn custom_crate_path_and_raw_identifiers_expand_cleanly() {
	let ser_tokens = expand_bin_serialize(&parse_quote! {
		#[bin_serialize(crate = my_ser)]
		struct CustomPath<T> {
			r#type: T,
		}
	})
	.expect("expand custom crate path serialize")
	.to_string();
	assert!(ser_tokens.contains("my_ser :: BinSerialize"));
	assert!(!ser_tokens.contains(":: bin_serialize"));
	assert!(ser_tokens.contains("fn deserialize_type"));

	let reflect_tokens = expand_bin_reflect(&parse_quote! {
		#[bin_reflect(crate = "my_ser")]
		struct RawReflect {
			r#type: u32,
		}
	})
	.expect("expand raw ident reflect")
	.to_string();
	assert!(reflect_tokens.contains("my_ser :: BinReflect"));
	assert!(!reflect_tokens.contains(":: bin_serialize"));
	assert!(reflect_tokens.contains("\"type\""));
	assert!(!reflect_tokens.contains("\"r#type\""));

	let versioned_tokens = expand_bin_versioned(&parse_quote! {
		#[bin_versioned(latest = V1, crate = my_ser)]
		enum CustomVersioned {
			V1(V1),
		}
	})
	.expect("expand custom crate path versioned")
	.to_string();
	assert!(versioned_tokens.contains("my_ser :: BinVersioned"));
	assert!(!versioned_tokens.contains(":: bin_serialize"));
}

#[test]
fn fixed_par_structs_emit_compile_time_fixed_checks() {
	let tokens = expand_bin_serialize(&parse_quote! {
		#[bin_serialize(fixed, par)]
		struct GenericFixedPar<T> {
			a: u32,
			b: T,
		}
	})
	.expect("expand fixed par struct")
	.to_string();
	assert!(tokens.contains("const {"));
	assert!(tokens.contains("par :: scope"));
}

#[test]
fn custom_empty_bound_suppresses_auto_bounds() {
	let ser_input: DeriveInput = parse_quote! {
		#[bin_serialize(bound = "")]
		pub struct NoBounds<T> {
			pub value: CustomContainer<T>,
		}
	};
	let ser_options = serialize_type_options(&ser_input).expect("options");
	assert!(
		add_serialize_bounds(&ser_input, &ser_options, false)
			.expect("bounds")
			.where_clause
			.is_none()
	);
	assert!(
		add_accessor_bounds(&ser_input, &ser_options, false)
			.expect("accessor bounds")
			.where_clause
			.is_none()
	);

	let refl_input: DeriveInput = parse_quote! {
		#[bin_reflect(bound = "")]
		pub struct NoReflectBounds<T> {
			pub value: CustomContainer<T>,
		}
	};
	let refl_options = reflect_type_options(&refl_input).expect("options");
	assert!(
		add_reflect_bounds(&refl_input, &refl_options)
			.expect("reflect bounds")
			.where_clause
			.is_none()
	);
}

#[test]
fn detects_accessor_name_collisions_and_supports_rename_or_suppress() {
	let colliding: DeriveInput = parse_quote! {
		struct Record {
			x: u8,
			column_x: u32,
		}
	};
	let err = expand_bin_serialize(&colliding)
		.expect_err("expected accessor collision error");
	let messages: Vec<String> = err.into_iter().map(|e| e.to_string()).collect();
	assert_eq!(
		messages.len(),
		2,
		"expected diagnostic pointing to both fields"
	);
	assert!(messages[0].contains("deserialize_column_x"));
	assert!(messages[0].contains("column_x"));
	assert!(messages[0].contains("`x`"));
	assert!(messages[1].contains("deserialize_column_x"));
	assert!(messages[1].contains("`x`"));

	let renamed: DeriveInput = parse_quote! {
		struct RecordRenamed {
			x: u8,
			#[bin_serialize(accessor = "col_x_field")]
			column_x: u32,
		}
	};
	let tokens = expand_bin_serialize(&renamed)
		.expect("renamed accessor should expand")
		.to_string();
	assert!(tokens.contains("fn deserialize_col_x_field"));
	assert!(tokens.contains("fn deserialize_column_col_x_field"));

	let suppressed: DeriveInput = parse_quote! {
		struct RecordSuppressed {
			x: u8,
			#[bin_serialize(no_accessor)]
			column_x: u32,
		}
	};
	let tokens = expand_bin_serialize(&suppressed)
		.expect("suppressed accessor should expand")
		.to_string();
	assert!(tokens.contains("fn deserialize_x"));
	assert!(tokens.contains("fn deserialize_column_x"));
	assert!(!tokens.contains("fn deserialize_column_column_x"));

	let all_suppressed: DeriveInput = parse_quote! {
		struct NoAccessors {
			#[bin_serialize(no_accessor)]
			x: u8,
		}
	};
	let opts = serialize_type_options(&all_suppressed).expect("options");
	let acc =
		expand_field_accessors_impl(&all_suppressed, &opts, false).expect("expand");
	assert!(
		acc.is_empty(),
		"all-suppressed struct should omit empty impl"
	);

	assert_serialize_err(
		parse_quote! {
			struct Conflict {
				#[bin_serialize(no_accessor, accessor = "alt")]
				x: u8,
			}
		},
		"cannot both be specified",
	);
	assert_serialize_err(
		parse_quote! {
			struct BadIdent {
				#[bin_serialize(accessor = "not an ident")]
				x: u8,
			}
		},
		"expected valid Rust identifier",
	);
}
