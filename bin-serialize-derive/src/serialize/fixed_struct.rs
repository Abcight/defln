use quote::{format_ident, quote};
use syn::{Fields, Path, Type};

use super::struct_layout::{
	expand_declaration_order_deserialize, expand_parallel_struct_deserialize,
};
use super::{
	SerializeMethods, StructField, StructKind, construct_self, parse_struct_fields,
};

pub(crate) fn expand_fixed_struct(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	fields: &Fields,
	debug_print: bool,
	parallel_struct_enabled: bool,
) -> syn::Result<SerializeMethods> {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let (kind, parsed) = parse_struct_fields(fields)?;
	let active: Vec<&StructField<'_>> =
		parsed.iter().filter(|f| !f.skipped).collect();
	let active_types: Vec<&Type> = active.iter().map(|f| f.ty).collect();
	let fixed_sizes: Vec<proc_macro2::TokenStream> = active_types
		.iter()
		.map(|ty| quote! { <#ty as #crate_path::FixedWidth>::WIDTH })
		.collect();
	let fixed_total = quote! {
		0usize #(.checked_add(#fixed_sizes).expect("fixed binary size overflows usize"))*
	};
	let fixed_total_const = quote! { const { <Self as #crate_path::FixedWidth>::WIDTH } };

	let serialize_fields = active.iter().map(|field| {
		let access = field.access(quote! { self });
		quote! { #crate_path::BinSerialize::serialize(&#access, buffer); }
	});
	let serialize = quote! {
		buffer.reserve(#fixed_total_const);
		#(#serialize_fields)*
	};

	let serialized_len = quote! { #fixed_total_const };
	let serialized_len_at = quote! {
		let size = #fixed_total_const;
		#crate_path::__private::ensure_len_at(bytes, offset, size)?;
		::std::result::Result::Ok(size)
	};

	let deserialize = if debug_print {
		let body = expand_declaration_order_deserialize(
			crate_path, type_ident, &kind, &parsed, false, true,
		);
		quote! {
			let _ = #fixed_total_const;
			#body
		}
	} else {
		quote! {
			let bytes = reader.read_exact(#fixed_total_const)?;
			<Self as #crate_path::FixedWidth>::decode_region(bytes)
		}
	};

	let deserialize_par = if parallel_struct_enabled {
		let body = expand_parallel_struct_deserialize(
			crate_path,
			type_ident,
			&kind,
			&parsed,
			debug_print,
			true,
		);
		quote! {
			let _ = #fixed_total_const;
			#body
		}
	} else {
		let body = expand_declaration_order_deserialize(
			crate_path,
			type_ident,
			&kind,
			&parsed,
			true,
			debug_print,
		);
		quote! {
			let _ = #fixed_total_const;
			#body
		}
	};

	let region_methods =
		expand_fixed_region_methods(crate_path, &kind, &parsed, &fixed_total_const);

	let fixed_impl = quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::FixedWidth for #type_ident #ty_generics #where_clause {
			const WIDTH: usize = #fixed_total;

			#region_methods
		}
	};

	Ok(SerializeMethods {
		sequence_algorithm: quote! { #crate_path::FixedSequenceAlgorithm },
		wire_width: quote! { #crate_path::WireWidth::fixed(<Self as #crate_path::FixedWidth>::WIDTH) },
		serialize,
		serialized_len,
		serialized_len_at,
		deserialize,
		deserialize_par,
		extra_impls: fixed_impl,
	})
}

fn expand_fixed_region_methods(
	crate_path: &Path,
	kind: &StructKind,
	fields: &[StructField<'_>],
	fixed_total: &proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
	let check_len_result = quote! {
		let __bin_expected = #fixed_total;
		if bytes.len() != __bin_expected {
			return ::std::result::Result::Err(#crate_path::BinError::InvalidRegionLength {
				expected: __bin_expected,
				actual: bytes.len(),
			});
		}
	};

	let mut encode_steps = Vec::new();
	let mut decode_steps = Vec::new();
	let mut decode_inits = Vec::new();
	let mut preceding_sizes: Vec<proc_macro2::TokenStream> = Vec::new();

	for field in fields {
		if field.skipped {
			decode_inits
				.push(field.init(quote! { ::std::default::Default::default() }));
			continue;
		}
		let ty = field.ty;
		let size = quote! { <#ty as #crate_path::FixedWidth>::WIDTH };
		let access = field.access(quote! { value });
		let slot = format_ident!("__bin_field_{}", field.index);

		let start_const = quote! {
			const {
				0usize #(.checked_add(#preceding_sizes).expect("fixed binary offset overflows usize"))*
			}
		};
		let end_const = quote! {
			const {
				0usize
					#(.checked_add(#preceding_sizes).expect("fixed binary offset overflows usize"))*
					.checked_add(#size)
					.expect("fixed binary offset overflows usize")
			}
		};
		preceding_sizes.push(size);

		encode_steps.push(quote! {
			<#ty as #crate_path::FixedWidth>::encode_region(&#access, &mut bytes[#start_const..#end_const])?;
		});

		decode_steps.push(quote! {
			let #slot = <#ty as #crate_path::FixedWidth>::decode_region(&bytes[#start_const..#end_const])?;
		});
		decode_inits.push(field.init(quote! { #slot }));
	}

	let decode_self = construct_self(kind, &decode_inits);

	quote! {
		#[inline]
		fn encode_region(&self, bytes: &mut [u8]) -> #crate_path::BinResult<()> {
			let value = self;
			#check_len_result
			#(#encode_steps)*
			::std::result::Result::Ok(())
		}

		#[inline]
		fn decode_region(bytes: &[u8]) -> #crate_path::BinResult<Self> {
			#check_len_result
			#(#decode_steps)*
			::std::result::Result::Ok(#decode_self)
		}
	}
}
