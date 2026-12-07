#![forbid(unsafe_code)]

use std::collections::HashSet;

use proc_macro::TokenStream;
use quote::{ToTokens, format_ident, quote};
use syn::{
	Data, DeriveInput, Fields, GenericArgument, Meta, PathArguments, ReturnType,
	Type, TypeParamBound, parse_macro_input, spanned::Spanned,
};

/// Derives `BinSerialize` for structs and enums, plus direct `deserialize_<field>`
/// accessors for named structs.
///
/// # Layout
///
/// - **Default structs**: serialize all fixed-width active fields first in
///   declaration order, followed by all variable-width active fields in
///   declaration order.
/// - **`#[bin_serialize(fixed)]` structs**: every active field must have a fixed
///   width; fields serialize strictly in declaration order and `Vec<Self>` uses
///   `FixedSequenceAlgorithm`.
/// - **Enums**: serialize a 4-byte little-endian `u32` tag (starting at `0` and
///   honoring explicit `u32` discriminants) followed by variant fields in
///   declaration order.
///
/// # Attributes
///
/// - `#[bin_serialize(fixed)]` — fixed-width struct layout in declaration order.
/// - `#[bin_serialize(par)]` — opt-in parallel field decoding inside
///   `deserialize_par` / `from_bytes_par` (structs only).
/// - `#[bin_serialize(skip)]` — omit a struct field from the wire format and
///   populate it with `Default::default()` on deserialization.
/// - `#[bin_serialize(bound = "...")]` — override automatically inferred `where`
///   bounds (`bound = ""` suppresses automatic bounds).
/// - `#[bin_serialize(debug_print)]` / `#[debug_print]` — print per-field timing
///   diagnostics during deserialization.
#[proc_macro_derive(BinSerialize, attributes(bin_serialize, debug_print))]
pub fn derive_bin_serialize(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match expand_bin_serialize(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}

/// Derives `BinReflect` for structs and enums.
///
/// # Attributes
///
/// - `#[bin_reflect(skip)]` — omit a struct field from reflected metadata and
///   field access.
/// - `#[bin_reflect(bound = "...")]` — override automatically inferred `where`
///   bounds (`bound = ""` suppresses automatic bounds).
#[proc_macro_derive(BinReflect, attributes(bin_reflect))]
pub fn derive_bin_reflect(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match expand_bin_reflect(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}

/// Convenience derive that expands both `#[derive(BinSerialize)]` and
/// `#[derive(BinReflect)]`, satisfying the `BinFormat` blanket trait.
#[proc_macro_derive(BinFormat, attributes(bin_reflect, bin_serialize, debug_print))]
pub fn derive_bin_format(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match (expand_bin_serialize(&input), expand_bin_reflect(&input)) {
		(Ok(serialize), Ok(reflect)) => quote! {
			#serialize
			#reflect
		}
		.into(),
		(Err(mut err), Err(other)) => {
			err.combine(other);
			err.to_compile_error().into()
		}
		(Err(err), _) | (_, Err(err)) => err.to_compile_error().into(),
	}
}

/// Derives `BinVersioned` for versioned single-field tuple enums.
///
/// Requires `#[bin_versioned(latest = TargetType)]` and chains `From`
/// conversions sequentially from each earlier variant through later variants
/// into `TargetType`. Supports `#[bin_versioned(bound = "...")]`.
#[proc_macro_derive(BinVersioned, attributes(bin_versioned))]
pub fn derive_bin_versioned(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match expand_bin_versioned(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}

fn expand_bin_serialize(
	input: &DeriveInput,
) -> syn::Result<proc_macro2::TokenStream> {
	let ident = &input.ident;
	let options = serialize_type_options(input)?;
	if options.fixed && !matches!(input.data, Data::Struct(_)) {
		return Err(syn::Error::new_spanned(
			input,
			"#[bin_serialize(fixed)] only supports structs",
		));
	}
	if options.par && !matches!(input.data, Data::Struct(_)) {
		return Err(syn::Error::new_spanned(
			input,
			"#[bin_serialize(par)] only supports structs",
		));
	}
	let parallel_struct_enabled = options.par
		&& match &input.data {
			Data::Struct(data) => active_serialize_field_count(&data.fields)? >= 2,
			Data::Enum(_) | Data::Union(_) => false,
		};
	let generics = add_serialize_bounds(input, &options, parallel_struct_enabled)?;
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

	let (
		general_serialize_body,
		serialized_len_body,
		serialized_len_at_body,
		deserialize_body,
		deserialize_par_body,
	) = match &input.data {
		Data::Struct(data) => expand_struct_serialize(
			ident,
			&data.fields,
			options.debug_print,
			parallel_struct_enabled,
		)?,
		Data::Enum(data) => expand_enum_serialize(ident, data, options.debug_print)?,
		Data::Union(_) => {
			return Err(syn::Error::new_spanned(
				input,
				"BinSerialize derive does not support unions",
			));
		}
	};
	let general_serialize_body = if options.fixed {
		general_serialize_body
	} else if let Data::Struct(data) = &input.data {
		expand_reordered_struct_serialize(&data.fields)?
	} else {
		general_serialize_body
	};
	let fixed_fields = match &input.data {
		Data::Struct(data) => {
			let mut types = Vec::new();
			for field in &data.fields {
				if !field_skip_serialize(field)? {
					types.push(&field.ty);
				}
			}
			types
		}
		Data::Enum(_) | Data::Union(_) => Vec::new(),
	};
	let fixed_size = quote! {
		0usize #(.checked_add(match <#fixed_fields as ::bin_serialize::BinSerialize>::FIXED_WIDTH {
			::std::option::Option::Some(width) => width,
			::std::option::Option::None => panic!("fixed struct contains a variable-width field"),
		}).expect("fixed binary size overflows usize"))*
	};
	let deserialize_body = if options.fixed {
		if options.debug_print {
			deserialize_body
		} else {
			quote! {
				let bytes = reader.read_exact(#fixed_size)?;
				<Self as ::bin_serialize::BinSerialize>::decode_region(bytes)
			}
		}
	} else if let Data::Struct(data) = &input.data {
		expand_reordered_struct_deserialize(
			ident,
			&data.fields,
			options.debug_print,
			false,
		)?
	} else {
		deserialize_body
	};
	let deserialize_par_body = if options.fixed || parallel_struct_enabled {
		deserialize_par_body
	} else if let Data::Struct(data) = &input.data {
		expand_reordered_struct_deserialize(
			ident,
			&data.fields,
			options.debug_print,
			true,
		)?
	} else {
		deserialize_par_body
	};
	let serialized_len_body = if options.fixed {
		quote! { #fixed_size }
	} else {
		serialized_len_body
	};
	let serialized_len_at_body = if options.fixed {
		quote! {
			let size = #fixed_size;
			::bin_serialize::__private::ensure_len_at(bytes, offset, size)?;
			::std::result::Result::Ok(size)
		}
	} else if let Data::Struct(data) = &input.data {
		expand_reordered_struct_len_at(&data.fields)?
	} else {
		serialized_len_at_body
	};
	let sequence_algorithm = if options.fixed {
		quote! { ::bin_serialize::FixedSequenceAlgorithm }
	} else {
		quote! { ::bin_serialize::ScanningSequenceAlgorithm }
	};
	let (fixed_width, validated_region_mode, region_methods) = if options.fixed {
		let fixed_serialize_body = expand_fixed_struct_serialize(&input.data)?;
		let fixed_deserialize_body = expand_fixed_struct_deserialize(&input.data)?;
		let fixed_validate_body = expand_fixed_struct_validate(&input.data)?;
		let fixed_is_valid_body = expand_fixed_struct_is_valid(&input.data)?;
		let fixed_decode_validated_body = expand_fixed_struct_decode_validated(&input.data)?;
		(
			quote! { ::std::option::Option::Some(#fixed_size) },
			quote! {
				::bin_serialize::__private::ValidatedRegionMode::Infallible
					#(.combine(<#fixed_fields as ::bin_serialize::BinSerialize>::VALIDATED_REGION_MODE))*
			},
			quote! {
				#[inline]
				fn encode_region(&self, bytes: &mut [u8]) -> ::bin_serialize::BinResult<()> {
					let value = self;
					#fixed_serialize_body
				}

				#[inline]
				fn decode_region(bytes: &[u8]) -> ::bin_serialize::BinResult<Self> {
					#fixed_deserialize_body
				}

				#[inline]
				fn validate_region(bytes: &[u8]) -> ::bin_serialize::BinResult<()> {
					#fixed_validate_body
				}

				#[inline]
				fn is_valid_region(bytes: &[u8]) -> bool {
					#fixed_is_valid_body
				}

				#[inline]
				fn decode_validated_region(bytes: &[u8]) -> Self {
					#fixed_decode_validated_body
				}
			},
		)
	} else {
		(
			quote! { ::std::option::Option::None },
			quote! { ::bin_serialize::__private::ValidatedRegionMode::Unsupported },
			quote! {
				fn encode_region(&self, bytes: &mut [u8]) -> ::bin_serialize::BinResult<()> {
					::bin_serialize::__private::encode_region_via_serialize(self, bytes)
				}

				fn decode_region(bytes: &[u8]) -> ::bin_serialize::BinResult<Self> {
					::bin_serialize::__private::decode_region_via_deserialize::<Self>(bytes)
				}
			},
		)
	};
	let serialize_body = if options.fixed {
		quote! {
			buffer.reserve(#fixed_size);
			#general_serialize_body
		}
	} else {
		general_serialize_body
	};
	let accessors_impl = expand_field_accessors_impl(input, &options, parallel_struct_enabled)?;
	Ok(quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics ::bin_serialize::BinSerialize for #ident #ty_generics #where_clause {
			type DeserTarget = Self;
			type ArrayAlgorithm<const __BIN_ARRAY_LEN: usize> = ::bin_serialize::StandardArrayAlgorithm;
			type SequenceAlgorithm = #sequence_algorithm;
			const FIXED_WIDTH: ::std::option::Option<usize> = #fixed_width;
			const VALIDATED_REGION_MODE: ::bin_serialize::__private::ValidatedRegionMode = #validated_region_mode;

			fn serialize(&self, buffer: &mut ::std::vec::Vec<u8>) {
				#serialize_body
			}

			#[inline]
			fn serialized_len(&self) -> usize {
				#serialized_len_body
			}

			#[inline]
			fn serialized_len_at(
				bytes: &[u8],
				offset: usize,
			) -> ::bin_serialize::BinResult<usize> {
				#serialized_len_at_body
			}

			fn deserialize(
				reader: &mut ::bin_serialize::BinReader<'_>
			) -> ::bin_serialize::BinResult<Self> {
				#deserialize_body
			}

			fn deserialize_par(
				reader: &mut ::bin_serialize::BinReader<'_>
			) -> ::bin_serialize::BinResult<Self> {
				#deserialize_par_body
			}

			#region_methods
		}

		#accessors_impl
	})
}

fn expand_fixed_struct_serialize(
	data: &Data,
) -> syn::Result<proc_macro2::TokenStream> {
	let Data::Struct(data) = data else {
		return Ok(quote! {});
	};
	let mut active_fields = Vec::new();
	for (index, field) in data.fields.iter().enumerate() {
		if !field_skip_serialize(field)? {
			active_fields.push((index, field));
		}
	}
	let sizes = active_fields
		.iter()
		.map(|(_, field)| fixed_size_of(&field.ty))
		.collect::<Vec<_>>();
	let expected = quote! { 0usize #(+ #sizes)* };
	let mut start = quote! { 0usize };
	let writes = active_fields
		.iter()
		.map(|(index, field)| {
			let ty = &field.ty;
			let size = fixed_size_of(ty);
			let end = quote! { #start + #size };
			let access = match &data.fields {
				Fields::Named(_) => {
					let name = field.ident.as_ref().expect("named field");
					quote! { value.#name }
				}
				Fields::Unnamed(_) => {
					let index = syn::Index::from(*index);
					quote! { value.#index }
				}
				Fields::Unit => unreachable!(),
			};
			let write = quote! {
				<#ty as ::bin_serialize::BinSerialize>::encode_region(&#access, &mut bytes[#start..#end])?;
			};
			start = end;
			write
		})
		.collect::<Vec<_>>();
	Ok(quote! {
		if bytes.len() != #expected {
			return ::std::result::Result::Err(::bin_serialize::BinError::InvalidRegionLength {
				expected: #expected,
				actual: bytes.len(),
			});
		}
		#(#writes)*
		::std::result::Result::Ok(())
	})
}

fn expand_fixed_struct_deserialize(
	data: &Data,
) -> syn::Result<proc_macro2::TokenStream> {
	let Data::Struct(data) = data else {
		return Ok(quote! {});
	};
	let mut sizes = Vec::new();
	let mut start = quote! { 0usize };
	let mut values = Vec::new();
	for field in &data.fields {
		if field_skip_serialize(field)? {
			values.push(quote! { ::std::default::Default::default() });
		} else {
			let ty = &field.ty;
			let size = fixed_size_of(ty);
			sizes.push(size.clone());
			let end = quote! { #start + #size };
			values.push(quote! {
				<#ty as ::bin_serialize::BinSerialize>::decode_region(&bytes[#start..#end])?
			});
			start = end;
		}
	}
	let expected = quote! { 0usize #(+ #sizes)* };
	let check = quote! {
		if bytes.len() != #expected {
			return ::std::result::Result::Err(::bin_serialize::BinError::InvalidRegionLength {
				expected: #expected,
				actual: bytes.len(),
			});
		}
	};
	Ok(match &data.fields {
		Fields::Named(fields) => {
			let fields =
				fields
					.named
					.iter()
					.zip(values.iter())
					.map(|(field, value)| {
						let name = field.ident.as_ref().expect("named field");
						quote! { #name: #value }
					});
			quote! { #check ::std::result::Result::Ok(Self { #(#fields,)* }) }
		}
		Fields::Unnamed(fields) => {
			let fields = fields
				.unnamed
				.iter()
				.zip(values.iter())
				.map(|(_, value)| value);
			quote! { #check ::std::result::Result::Ok(Self(#(#fields,)*)) }
		}
		Fields::Unit => quote! { #check ::std::result::Result::Ok(Self) },
	})
}

fn expand_fixed_struct_validate(
	data: &Data,
) -> syn::Result<proc_macro2::TokenStream> {
	let Data::Struct(data) = data else {
		return Ok(quote! {});
	};
	let mut sizes = Vec::new();
	let mut start = quote! { 0usize };
	let mut checks = Vec::new();
	for field in &data.fields {
		if !field_skip_serialize(field)? {
			let ty = &field.ty;
			let size = fixed_size_of(ty);
			sizes.push(size.clone());
			let end = quote! { #start + #size };
			checks.push(quote! {
				if !matches!(
					<#ty as ::bin_serialize::BinSerialize>::VALIDATED_REGION_MODE,
					::bin_serialize::__private::ValidatedRegionMode::Infallible
				) {
					<#ty as ::bin_serialize::BinSerialize>::validate_region(&bytes[#start..#end])?;
				}
			});
			start = end;
		}
	}
	let expected = quote! { 0usize #(+ #sizes)* };
	Ok(quote! {
		if bytes.len() != #expected {
			return ::std::result::Result::Err(::bin_serialize::BinError::InvalidRegionLength {
				expected: #expected,
				actual: bytes.len(),
			});
		}
		#(#checks)*
		::std::result::Result::Ok(())
	})
}

fn expand_fixed_struct_is_valid(
	data: &Data,
) -> syn::Result<proc_macro2::TokenStream> {
	let Data::Struct(data) = data else {
		return Ok(quote! { false });
	};
	let mut sizes = Vec::new();
	let mut start = quote! { 0usize };
	let mut checks = Vec::new();
	for field in &data.fields {
		if !field_skip_serialize(field)? {
			let ty = &field.ty;
			let size = fixed_size_of(ty);
			sizes.push(size.clone());
			let end = quote! { #start + #size };
			checks.push(quote! {
				(matches!(
					<#ty as ::bin_serialize::BinSerialize>::VALIDATED_REGION_MODE,
					::bin_serialize::__private::ValidatedRegionMode::Infallible
				) || <#ty as ::bin_serialize::BinSerialize>::is_valid_region(&bytes[#start..#end]))
			});
			start = end;
		}
	}
	let expected = quote! { 0usize #(+ #sizes)* };
	Ok(quote! {
		if bytes.len() != #expected {
			return false;
		}
		let mut ok = true;
		#(ok &= #checks;)*
		ok
	})
}

fn expand_fixed_struct_decode_validated(
	data: &Data,
) -> syn::Result<proc_macro2::TokenStream> {
	let Data::Struct(data) = data else {
		return Ok(quote! {});
	};
	let mut sizes = Vec::new();
	let mut start = quote! { 0usize };
	let mut values = Vec::new();
	for field in &data.fields {
		if field_skip_serialize(field)? {
			values.push(quote! { ::std::default::Default::default() });
		} else {
			let ty = &field.ty;
			let size = fixed_size_of(ty);
			sizes.push(size.clone());
			let end = quote! { #start + #size };
			values.push(quote! {
				<#ty as ::bin_serialize::BinSerialize>::decode_validated_region(&bytes[#start..#end])
			});
			start = end;
		}
	}
	let expected = quote! { 0usize #(+ #sizes)* };
	let check = quote! {
		assert_eq!(bytes.len(), #expected, "validated fixed struct region length");
	};
	Ok(match &data.fields {
		Fields::Named(fields) => {
			let fields =
				fields
					.named
					.iter()
					.zip(values.iter())
					.map(|(field, value)| {
						let name = field.ident.as_ref().expect("named field");
						quote! { #name: #value }
					});
			quote! { #check Self { #(#fields,)* } }
		}
		Fields::Unnamed(fields) => {
			let fields = fields
				.unnamed
				.iter()
				.zip(values.iter())
				.map(|(_, value)| value);
			quote! { #check Self(#(#fields,)*) }
		}
		Fields::Unit => quote! { #check Self },
	})
}

fn fixed_size_of(ty: &Type) -> proc_macro2::TokenStream {
	quote! {
		match <#ty as ::bin_serialize::BinSerialize>::FIXED_WIDTH {
			::std::option::Option::Some(width) => width,
			::std::option::Option::None => panic!("fixed structure contains a variable-width field"),
		}
	}
}

fn effective_accessor_vis(
	struct_vis: &syn::Visibility,
	field_vis: &syn::Visibility,
) -> syn::Visibility {
	match (struct_vis, field_vis) {
		(syn::Visibility::Inherited, _) | (_, syn::Visibility::Inherited) => {
			syn::Visibility::Inherited
		}
		(_, syn::Visibility::Public(_)) => struct_vis.clone(),
		(syn::Visibility::Public(_), _) => field_vis.clone(),
		_ => field_vis.clone(),
	}
}

fn expand_field_accessors_impl(
	input: &DeriveInput,
	options: &SerializeTypeOptions,
	parallel_struct_enabled: bool,
) -> syn::Result<proc_macro2::TokenStream> {
	let Data::Struct(data) = &input.data else {
		return Ok(quote! {});
	};
	let Fields::Named(fields) = &data.fields else {
		return Ok(quote! {});
	};

	let mut active_flags = Vec::with_capacity(fields.named.len());
	for field in &fields.named {
		active_flags.push(!field_skip_serialize(field)?);
	}
	if !active_flags.iter().any(|&active| active) {
		return Ok(quote! {});
	}

	let ident = &input.ident;
	let type_params = type_param_names(&input.generics);
	let existing_where = existing_where_keys(&input.generics);

	let mut accessors = Vec::new();
	for (index, field) in fields.named.iter().enumerate() {
		if !active_flags[index] {
			continue;
		}
		let vis = effective_accessor_vis(&input.vis, &field.vis);
		let name = field.ident.as_ref().expect("named field");
		let raw_name = name.to_string();
		let clean_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
		let method = format_ident!("deserialize_{clean_name}", span = name.span());
		let ty = &field.ty;

		if options.fixed {
			let preceding_fields = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, f)| f)
				.collect::<Vec<_>>();
			let preceding_sizes = preceding_fields.iter().map(|f| fixed_size_of(&f.ty));
			let target_size = fixed_size_of(ty);
			let method_where = if options.custom_bounds.is_none() && !type_params.is_empty() {
				let mut targets = Vec::new();
				for preceding in &preceding_fields {
					collect_bound_targets(&preceding.ty, &type_params, &mut targets);
				}
				collect_bound_targets(ty, &type_params, &mut targets);
				let mut seen = existing_where.clone();
				let mut predicates = syn::punctuated::Punctuated::<syn::WherePredicate, syn::Token![,]>::new();
				for target in targets {
					let predicate: syn::WherePredicate = syn::parse_quote! {
						#target: ::bin_serialize::BinSerialize<DeserTarget = #target>
					};
					push_unique_predicate(&mut predicates, &mut seen, predicate);
				}
				if predicates.is_empty() {
					quote! {}
				} else {
					quote! { where #predicates }
				}
			} else {
				quote! {}
			};
			accessors.push(quote! {
				#[inline]
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #method(bytes: &[u8]) -> ::bin_serialize::BinResult<#ty>
				#method_where
				{
					let offset = 0usize #(.checked_add(#preceding_sizes).expect("fixed binary offset overflows usize"))*;
					let size = #target_size;
					::bin_serialize::__private::ensure_len_at(bytes, offset, size)?;
					<#ty as ::bin_serialize::BinSerialize>::decode_region(&bytes[offset..offset + size])
				}
			});
		} else {
			let target_fixed = field_is_fixed(ty);
			let fixed_preceding = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, field)| {
					let preceding_ty = &field.ty;
					let preceding_fixed = field_is_fixed(preceding_ty);
					quote! {
						if #preceding_fixed {
							cursor += <#preceding_ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
						}
					}
				});
			let all_fixed = fields
				.named
				.iter()
				.enumerate()
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, field)| {
					let preceding_ty = &field.ty;
					let preceding_fixed = field_is_fixed(preceding_ty);
					quote! {
						if #preceding_fixed {
							cursor += <#preceding_ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
						}
					}
				});
			let variable_preceding = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, field)| {
					let preceding_ty = &field.ty;
					let preceding_fixed = field_is_fixed(preceding_ty);
					quote! {
						if !#preceding_fixed {
							cursor += <#preceding_ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
						}
					}
				});
			accessors.push(quote! {
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #method(bytes: &[u8]) -> ::bin_serialize::BinResult<#ty> {
					let mut cursor = 0usize;
					if #target_fixed {
						#(#fixed_preceding)*
					} else {
						#(#all_fixed)*
						#(#variable_preceding)*
					}
					let mut reader = ::bin_serialize::BinReader::new(bytes);
					reader.skip(cursor)?;
					<#ty as ::bin_serialize::BinSerialize>::deserialize(&mut reader)
				}
			});
		}
	}

	let accessor_generics = if options.fixed && options.custom_bounds.is_none() {
		input.generics.clone()
	} else {
		add_accessor_bounds(input, options, parallel_struct_enabled)?
	};
	let (impl_generics, ty_generics, where_clause) = accessor_generics.split_for_impl();
	Ok(quote! {
		impl #impl_generics #ident #ty_generics #where_clause {
			#(#accessors)*
		}
	})
}

fn expand_bin_reflect(input: &DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
	let ident = &input.ident;
	let options = reflect_type_options(input)?;
	let generics = add_reflect_bounds(input, &options)?;
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

	let (
		field_count,
		field_name_arms,
		field_type_arms,
		get_arms,
		set_arms,
		active_variant,
	) = match &input.data {
		Data::Struct(data) => {
			let (count, names, types, get, set) =
				expand_struct_reflect(&data.fields)?;
			let active = quote! {
				::std::option::Option::None
			};
			(count, names, types, get, set, active)
		}
		Data::Enum(data) => expand_enum_reflect(ident, data)?,
		Data::Union(_) => {
			return Err(syn::Error::new_spanned(
				input,
				"BinReflect derive does not support unions",
			));
		}
	};

	Ok(quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics ::bin_serialize::BinReflect for #ident #ty_generics #where_clause {
			fn field_count() -> usize
			where
				Self: Sized,
			{
				#field_count
			}

			fn field_name(index: usize) -> ::std::option::Option<&'static str>
			where
				Self: Sized,
			{
				match index {
					#(#field_name_arms,)*
					_ => ::std::option::Option::None,
				}
			}

			fn field_type_name(index: usize) -> ::std::option::Option<&'static str>
			where
				Self: Sized,
			{
				match index {
					#(#field_type_arms,)*
					_ => ::std::option::Option::None,
				}
			}

			fn active_variant(&self) -> ::std::option::Option<usize> {
				#active_variant
			}

			fn get_field(
				&self,
				index: usize,
				buffer: &mut ::std::vec::Vec<u8>,
			) -> ::std::result::Result<(), ::bin_serialize::BinReflectError> {
				match index {
					#(#get_arms,)*
					_ => ::std::result::Result::Err(
						::bin_serialize::BinReflectError::InvalidField { index },
					),
				}
			}

			fn set_field(
				&mut self,
				index: usize,
				data: &[u8],
			) -> ::std::result::Result<(), ::bin_serialize::BinReflectError> {
				match index {
					#(#set_arms,)*
					_ => ::std::result::Result::Err(
						::bin_serialize::BinReflectError::InvalidField { index },
					),
				}
			}
		}
	})
}

type StructReflectExpansion = (
	usize,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
);

fn expand_struct_reflect(fields: &Fields) -> syn::Result<StructReflectExpansion> {
	let mut field_name_arms = Vec::new();
	let mut field_type_arms = Vec::new();
	let mut get_arms = Vec::new();
	let mut set_arms = Vec::new();

	match fields {
		Fields::Named(fields) => {
			for field in fields.named.iter() {
				if field_skip_reflect(field)? {
					continue;
				}
				let field_index = field_name_arms.len();
				let name = field.ident.as_ref().expect("named field");
				let name_text = name.to_string();
				let ty = &field.ty;
				push_reflect_arms(
					field_index,
					quote! { #name_text },
					quote! { ::std::stringify!(#ty) },
					quote! { self.#name },
					quote! { self.#name },
					ty,
					&mut field_name_arms,
					&mut field_type_arms,
					&mut get_arms,
					&mut set_arms,
				);
			}
			Ok((
				field_name_arms.len(),
				field_name_arms,
				field_type_arms,
				get_arms,
				set_arms,
			))
		}
		Fields::Unnamed(fields) => {
			for (tuple_field_index, field) in fields.unnamed.iter().enumerate() {
				if field_skip_reflect(field)? {
					continue;
				}
				let field_index = field_name_arms.len();
				let tuple_index = syn::Index::from(tuple_field_index);
				let name_text = tuple_field_index.to_string();
				let ty = &field.ty;
				push_reflect_arms(
					field_index,
					quote! { #name_text },
					quote! { ::std::stringify!(#ty) },
					quote! { self.#tuple_index },
					quote! { self.#tuple_index },
					ty,
					&mut field_name_arms,
					&mut field_type_arms,
					&mut get_arms,
					&mut set_arms,
				);
			}
			Ok((
				field_name_arms.len(),
				field_name_arms,
				field_type_arms,
				get_arms,
				set_arms,
			))
		}
		Fields::Unit => Ok((0, field_name_arms, field_type_arms, get_arms, set_arms)),
	}
}

type EnumReflectExpansion = (
	usize,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	proc_macro2::TokenStream,
);

fn expand_enum_reflect(
	ident: &syn::Ident,
	data: &syn::DataEnum,
) -> syn::Result<EnumReflectExpansion> {
	let mut field_name_arms = Vec::new();
	let mut field_type_arms = Vec::new();
	let mut get_arms = Vec::new();
	let mut set_arms = Vec::new();
	let mut active_variant_arms = Vec::new();

	for (index, variant) in data.variants.iter().enumerate() {
		reject_enum_field_attrs(variant, "bin_reflect")?;
		let variant_ident = &variant.ident;
		let variant_name = variant_ident.to_string();

		field_name_arms.push(quote! {
			#index => ::std::option::Option::Some(#variant_name)
		});
		field_type_arms.push(quote! {
			#index => ::std::option::Option::Some(::std::concat!(
				::std::module_path!(),
				"::",
				::std::stringify!(#ident),
				"::",
				::std::stringify!(#variant_ident),
			))
		});

		match &variant.fields {
			Fields::Named(fields) => {
				let field_idents = fields
					.named
					.iter()
					.map(|field| field.ident.as_ref().expect("named field"))
					.collect::<Vec<_>>();
				let bindings = fields
					.named
					.iter()
					.enumerate()
					.map(|(field_index, _)| {
						format_ident!("__bin_field_{field_index}")
					})
					.collect::<Vec<_>>();
				let field_types = fields
					.named
					.iter()
					.map(|field| &field.ty)
					.collect::<Vec<_>>();

				active_variant_arms.push(quote! {
					#ident::#variant_ident { .. } => ::std::option::Option::Some(#index)
				});
				get_arms.push(quote! {
					#index => match self {
						#ident::#variant_ident { #(#field_idents: #bindings),* } => {
							#(::bin_serialize::BinSerialize::serialize(#bindings, buffer);)*
							::std::result::Result::Ok(())
						}
						_ => ::std::result::Result::Err(
							::bin_serialize::BinReflectError::InactiveVariant { index: #index },
						),
					}
				});
				set_arms.push(quote! {
					#index => {
						let mut __bin_reader = ::bin_serialize::BinReader::new(data);
						#(
							let #bindings = <#field_types as ::bin_serialize::BinSerialize>::deserialize(&mut __bin_reader)?;
						)*
						if !__bin_reader.is_empty() {
							return ::std::result::Result::Err(
								::bin_serialize::BinReflectError::Deserialize(
									::bin_serialize::BinError::TrailingBytes(__bin_reader.remaining()),
								),
							);
						}
						*self = #ident::#variant_ident { #(#field_idents: #bindings),* };
						::std::result::Result::Ok(())
					}
				});
			}
			Fields::Unnamed(fields) => {
				let bindings = fields
					.unnamed
					.iter()
					.enumerate()
					.map(|(field_index, _)| {
						format_ident!("__bin_field_{field_index}")
					})
					.collect::<Vec<_>>();
				let field_types = fields
					.unnamed
					.iter()
					.map(|field| &field.ty)
					.collect::<Vec<_>>();

				active_variant_arms.push(quote! {
					#ident::#variant_ident(..) => ::std::option::Option::Some(#index)
				});
				get_arms.push(quote! {
					#index => match self {
						#ident::#variant_ident(#(#bindings),*) => {
							#(::bin_serialize::BinSerialize::serialize(#bindings, buffer);)*
							::std::result::Result::Ok(())
						}
						_ => ::std::result::Result::Err(
							::bin_serialize::BinReflectError::InactiveVariant { index: #index },
						),
					}
				});
				set_arms.push(quote! {
					#index => {
						let mut __bin_reader = ::bin_serialize::BinReader::new(data);
						#(
							let #bindings = <#field_types as ::bin_serialize::BinSerialize>::deserialize(&mut __bin_reader)?;
						)*
						if !__bin_reader.is_empty() {
							return ::std::result::Result::Err(
								::bin_serialize::BinReflectError::Deserialize(
									::bin_serialize::BinError::TrailingBytes(__bin_reader.remaining()),
								),
							);
						}
						*self = #ident::#variant_ident(#(#bindings),*);
						::std::result::Result::Ok(())
					}
				});
			}
			Fields::Unit => {
				active_variant_arms.push(quote! {
					#ident::#variant_ident => ::std::option::Option::Some(#index)
				});
				get_arms.push(quote! {
					#index => match self {
						#ident::#variant_ident => ::std::result::Result::Ok(()),
						_ => ::std::result::Result::Err(
							::bin_serialize::BinReflectError::InactiveVariant { index: #index },
						),
					}
				});
				set_arms.push(quote! {
					#index => {
						if data.is_empty() {
							*self = #ident::#variant_ident;
							::std::result::Result::Ok(())
						} else {
							::std::result::Result::Err(
								::bin_serialize::BinReflectError::Deserialize(
									::bin_serialize::BinError::TrailingBytes(data.len()),
								),
							)
						}
					}
				});
			}
		}
	}

	Ok((
		data.variants.len(),
		field_name_arms,
		field_type_arms,
		get_arms,
		set_arms,
		quote! {
			match self {
				#(#active_variant_arms),*
			}
		},
	))
}

fn reject_enum_field_attrs(
	variant: &syn::Variant,
	attr_name: &str,
) -> syn::Result<()> {
	for field in &variant.fields {
		for attr in &field.attrs {
			if attr.path().is_ident(attr_name) {
				return Err(syn::Error::new_spanned(
					attr,
					format!(
						"#[{attr_name}(...)] is not supported on enum variant fields"
					),
				));
			}
		}
	}
	Ok(())
}

fn field_skip_reflect(field: &syn::Field) -> syn::Result<bool> {
	let mut skip = false;
	for attr in &field.attrs {
		if !attr.path().is_ident("bin_reflect") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(
				attr,
				"expected #[bin_reflect(skip)]",
			));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("skip") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_reflect(skip)]"));
				}
				skip = true;
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_reflect attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(
				attr,
				"expected #[bin_reflect(skip)]",
			));
		}
	}
	Ok(skip)
}

fn field_skip_serialize(field: &syn::Field) -> syn::Result<bool> {
	let mut skip = false;
	for attr in &field.attrs {
		if !attr.path().is_ident("bin_serialize") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(
				attr,
				"expected #[bin_serialize(skip)]",
			));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("skip") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(skip)]"));
				}
				skip = true;
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_serialize attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(
				attr,
				"expected #[bin_serialize(skip)]",
			));
		}
	}
	Ok(skip)
}

#[allow(clippy::too_many_arguments)]
fn push_reflect_arms(
	field_index: usize,
	field_name: proc_macro2::TokenStream,
	field_type_name: proc_macro2::TokenStream,
	get_target: proc_macro2::TokenStream,
	set_target: proc_macro2::TokenStream,
	ty: &Type,
	field_name_arms: &mut Vec<proc_macro2::TokenStream>,
	field_type_arms: &mut Vec<proc_macro2::TokenStream>,
	get_arms: &mut Vec<proc_macro2::TokenStream>,
	set_arms: &mut Vec<proc_macro2::TokenStream>,
) {
	field_name_arms.push(quote! {
		#field_index => ::std::option::Option::Some(#field_name)
	});
	field_type_arms.push(quote! {
		#field_index => ::std::option::Option::Some(#field_type_name)
	});
	get_arms.push(quote! {
		#field_index => {
			::bin_serialize::BinSerialize::serialize(&#get_target, buffer);
			::std::result::Result::Ok(())
		}
	});
	set_arms.push(quote! {
		#field_index => {
			#set_target = ::bin_serialize::from_bytes::<#ty>(data)?;
			::std::result::Result::Ok(())
		}
	});
}

fn field_is_fixed(ty: &Type) -> proc_macro2::TokenStream {
	quote! {
		<#ty as ::bin_serialize::BinSerialize>::FIXED_WIDTH.is_some()
	}
}

fn expand_reordered_struct_serialize(
	fields: &Fields,
) -> syn::Result<proc_macro2::TokenStream> {
	let mut fixed_fields = Vec::new();
	let mut variable_fields = Vec::new();
	match fields {
		Fields::Named(fields) => {
			for field in &fields.named {
				if field_skip_serialize(field)? {
					continue;
				}
				let name = field.ident.as_ref().expect("named field");
				let ty = &field.ty;
				let fixed = field_is_fixed(ty);
				fixed_fields.push(quote! {
					if #fixed {
						::bin_serialize::BinSerialize::serialize(&self.#name, buffer);
					}
				});
				variable_fields.push(quote! {
					if !#fixed {
						::bin_serialize::BinSerialize::serialize(&self.#name, buffer);
					}
				});
			}
		}
		Fields::Unnamed(fields) => {
			for (index, field) in fields.unnamed.iter().enumerate() {
				if field_skip_serialize(field)? {
					continue;
				}
				let index = syn::Index::from(index);
				let ty = &field.ty;
				let fixed = field_is_fixed(ty);
				fixed_fields.push(quote! {
					if #fixed {
						::bin_serialize::BinSerialize::serialize(&self.#index, buffer);
					}
				});
				variable_fields.push(quote! {
					if !#fixed {
						::bin_serialize::BinSerialize::serialize(&self.#index, buffer);
					}
				});
			}
		}
		Fields::Unit => {}
	}
	Ok(quote! { #(#fixed_fields)* #(#variable_fields)* })
}

fn expand_reordered_struct_deserialize(
	type_ident: &syn::Ident,
	fields: &Fields,
	debug_print: bool,
	use_par: bool,
) -> syn::Result<proc_macro2::TokenStream> {
	match fields {
		Fields::Named(fields) => {
			let mut skipped = Vec::with_capacity(fields.named.len());
			for field in &fields.named {
				skipped.push(field_skip_serialize(field)?);
			}
			let mut slots = Vec::new();
			let mut fixed_pass = Vec::new();
			let mut variable_pass = Vec::new();
			let mut build = Vec::new();
			for (index, field) in fields.named.iter().enumerate() {
				let name = field.ident.as_ref().expect("named field");
				if skipped[index] {
					build.push(quote! { #name: ::std::default::Default::default() });
					continue;
				}
				let slot = format_ident!("__bin_field_{index}");
				let ty = &field.ty;
				let fixed = field_is_fixed(ty);
				let field_name = name.to_string();
				let decode = if use_par {
					deserialize_value_par(
						type_ident,
						quote! { #field_name },
						ty,
						debug_print,
					)
				} else {
					deserialize_value(
						type_ident,
						quote! { #field_name },
						ty,
						debug_print,
					)
				};
				slots.push(quote! {
					let mut #slot: ::std::option::Option<#ty> = ::std::option::Option::None;
				});
				fixed_pass.push(quote! {
					if #fixed {
						#slot = ::std::option::Option::Some(#decode);
					}
				});
				variable_pass.push(quote! {
					if !#fixed {
						#slot = ::std::option::Option::Some(#decode);
					}
				});
				build.push(quote! {
					#name: #slot.expect("generated field decode was skipped")
				});
			}
			Ok(quote! {
				#(#slots)*
				#(#fixed_pass)*
				#(#variable_pass)*
				::std::result::Result::Ok(Self { #(#build,)* })
			})
		}
		Fields::Unnamed(fields) => {
			let mut skipped = Vec::with_capacity(fields.unnamed.len());
			for field in &fields.unnamed {
				skipped.push(field_skip_serialize(field)?);
			}
			let mut slots = Vec::new();
			let mut fixed_pass = Vec::new();
			let mut variable_pass = Vec::new();
			let mut build = Vec::new();
			for (index, field) in fields.unnamed.iter().enumerate() {
				if skipped[index] {
					build.push(quote! { ::std::default::Default::default() });
					continue;
				}
				let slot = format_ident!("__bin_field_{index}");
				let ty = &field.ty;
				let fixed = field_is_fixed(ty);
				let field_name = index.to_string();
				let decode = if use_par {
					deserialize_value_par(
						type_ident,
						quote! { #field_name },
						ty,
						debug_print,
					)
				} else {
					deserialize_value(
						type_ident,
						quote! { #field_name },
						ty,
						debug_print,
					)
				};
				slots.push(quote! {
					let mut #slot: ::std::option::Option<#ty> = ::std::option::Option::None;
				});
				fixed_pass.push(quote! {
					if #fixed {
						#slot = ::std::option::Option::Some(#decode);
					}
				});
				variable_pass.push(quote! {
					if !#fixed {
						#slot = ::std::option::Option::Some(#decode);
					}
				});
				build.push(quote! {
					#slot.expect("generated field decode was skipped")
				});
			}
			Ok(quote! {
				#(#slots)*
				#(#fixed_pass)*
				#(#variable_pass)*
				::std::result::Result::Ok(Self(#(#build,)*))
			})
		}
		Fields::Unit => Ok(quote! { ::std::result::Result::Ok(Self) }),
	}
}

fn expand_reordered_struct_len_at(
	fields: &Fields,
) -> syn::Result<proc_macro2::TokenStream> {
	let mut active_fields = Vec::new();
	match fields {
		Fields::Named(fields) => {
			for field in &fields.named {
				if !field_skip_serialize(field)? {
					active_fields.push(field);
				}
			}
		}
		Fields::Unnamed(fields) => {
			for field in &fields.unnamed {
				if !field_skip_serialize(field)? {
					active_fields.push(field);
				}
			}
		}
		Fields::Unit => {}
	}
	let fixed_fields = active_fields.iter().map(|field| {
		let ty = &field.ty;
		let fixed = field_is_fixed(ty);
		quote! {
			if #fixed {
				cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
			}
		}
	});
	let variable_fields = active_fields.iter().map(|field| {
		let ty = &field.ty;
		let fixed = field_is_fixed(ty);
		quote! {
			if !#fixed {
				cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
			}
		}
	});
	Ok(quote! {
		if offset > bytes.len() {
			return ::std::result::Result::Err(::bin_serialize::BinError::UnexpectedEof {
				needed: 0,
				remaining: 0,
			});
		}
		let mut cursor = offset;
		#(#fixed_fields)*
		#(#variable_fields)*
		::std::result::Result::Ok(cursor - offset)
	})
}

type SerializeExpansion = (
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
);

fn expand_struct_serialize(
	type_ident: &syn::Ident,
	fields: &Fields,
	debug_print: bool,
	parallel_struct_enabled: bool,
) -> syn::Result<SerializeExpansion> {
	match fields {
		Fields::Named(fields) => {
			let mut skipped = Vec::with_capacity(fields.named.len());
			for field in &fields.named {
				skipped.push(field_skip_serialize(field)?);
			}
			let serialize_fields = fields
				.named
				.iter()
				.enumerate()
				.filter(|(i, _)| !skipped[*i])
				.map(|(_, field)| {
					let name = field.ident.as_ref().expect("named field");
					quote! {
						::bin_serialize::BinSerialize::serialize(&self.#name, buffer);
					}
				});
			let len_fields = fields
				.named
				.iter()
				.enumerate()
				.filter(|(i, _)| !skipped[*i])
				.map(|(_, field)| {
					let name = field.ident.as_ref().expect("named field");
					quote! {
						+ ::bin_serialize::BinSerialize::serialized_len(&self.#name)
					}
				});
			let len_at_fields = fields
				.named
				.iter()
				.enumerate()
				.filter(|(i, _)| !skipped[*i])
				.map(|(_, field)| {
					let ty = &field.ty;
					quote! {
						cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
					}
				});
			let deserialize_fields = fields
				.named
				.iter()
				.enumerate()
				.map(|(i, field)| {
					let name = field.ident.as_ref().expect("named field");
					if skipped[i] {
						quote! { #name: ::std::default::Default::default() }
					} else {
						let field_name = name.to_string();
						let ty = &field.ty;
						let value = deserialize_value(
							type_ident,
							quote! { #field_name },
							ty,
							debug_print,
						);
						quote! { #name: #value }
					}
				})
				.collect::<Vec<_>>();

			let deserialize_par = if parallel_struct_enabled {
				let par_fields = fields
					.named
					.iter()
					.enumerate()
					.filter(|(i, _)| !skipped[*i])
					.map(|(_, field)| {
						let name = field.ident.as_ref().expect("named field");
						(name.to_string(), &field.ty)
					})
					.collect::<Vec<_>>();
				parallel_struct_deserialize(
					type_ident,
					par_fields,
					|values| {
						let mut values = values.into_iter();
						let inits = fields.named.iter().enumerate().map(|(i, field)| {
							let name = field.ident.as_ref().expect("named field");
							if skipped[i] {
								quote! { #name: ::std::default::Default::default() }
							} else {
								let val = values.next().expect("decoded field value");
								quote! { #name: #val }
							}
						});
						quote! { ::std::result::Result::Ok(Self { #(#inits,)* }) }
					},
					debug_print,
				)
			} else {
				let deserialize_par_fields = fields.named.iter().enumerate().map(|(i, field)| {
					let name = field.ident.as_ref().expect("named field");
					if skipped[i] {
						quote! { #name: ::std::default::Default::default() }
					} else {
						let field_name = name.to_string();
						let ty = &field.ty;
						let value = deserialize_value_par(
							type_ident,
							quote! { #field_name },
							ty,
							debug_print,
						);
						quote! { #name: #value }
					}
				});
				quote! { ::std::result::Result::Ok(Self { #(#deserialize_par_fields,)* }) }
			};
			Ok((
				quote! { #(#serialize_fields)* },
				quote! { 0usize #(#len_fields)* },
				quote! {
					if offset > bytes.len() {
						return ::std::result::Result::Err(::bin_serialize::BinError::UnexpectedEof {
							needed: 0,
							remaining: 0,
						});
					}
					let mut cursor = offset;
					#(#len_at_fields)*
					::std::result::Result::Ok(cursor - offset)
				},
				quote! { ::std::result::Result::Ok(Self { #(#deserialize_fields,)* }) },
				deserialize_par,
			))
		}
		Fields::Unnamed(fields) => {
			let mut skipped = Vec::with_capacity(fields.unnamed.len());
			for field in &fields.unnamed {
				skipped.push(field_skip_serialize(field)?);
			}
			let serialize_fields = fields
				.unnamed
				.iter()
				.enumerate()
				.filter(|(i, _)| !skipped[*i])
				.map(|(index, _)| {
					let index = syn::Index::from(index);
					quote! {
						::bin_serialize::BinSerialize::serialize(&self.#index, buffer);
					}
				});
			let len_fields = fields
				.unnamed
				.iter()
				.enumerate()
				.filter(|(i, _)| !skipped[*i])
				.map(|(index, _)| {
					let index = syn::Index::from(index);
					quote! {
						+ ::bin_serialize::BinSerialize::serialized_len(&self.#index)
					}
				});
			let len_at_fields = fields
				.unnamed
				.iter()
				.enumerate()
				.filter(|(i, _)| !skipped[*i])
				.map(|(_, field)| {
					let ty = &field.ty;
					quote! {
						cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
					}
				});
			let deserialize_fields = fields
				.unnamed
				.iter()
				.enumerate()
				.map(|(index, field)| {
					if skipped[index] {
						quote! { ::std::default::Default::default() }
					} else {
						let field_name = index.to_string();
						let ty = &field.ty;
						deserialize_value(
							type_ident,
							quote! { #field_name },
							ty,
							debug_print,
						)
					}
				})
				.collect::<Vec<_>>();

			let deserialize_par = if parallel_struct_enabled {
				let par_fields = fields
					.unnamed
					.iter()
					.enumerate()
					.filter(|(i, _)| !skipped[*i])
					.map(|(index, field)| (index.to_string(), &field.ty))
					.collect::<Vec<_>>();
				parallel_struct_deserialize(
					type_ident,
					par_fields,
					|values| {
						let mut values = values.into_iter();
						let inits = fields.unnamed.iter().enumerate().map(|(i, _)| {
							if skipped[i] {
								quote! { ::std::default::Default::default() }
							} else {
								values.next().expect("decoded field value")
							}
						});
						quote! { ::std::result::Result::Ok(Self(#(#inits,)*)) }
					},
					debug_print,
				)
			} else {
				let deserialize_par_fields =
					fields.unnamed.iter().enumerate().map(|(index, field)| {
						if skipped[index] {
							quote! { ::std::default::Default::default() }
						} else {
							let field_name = index.to_string();
							let ty = &field.ty;
							deserialize_value_par(
								type_ident,
								quote! { #field_name },
								ty,
								debug_print,
							)
						}
					});
				quote! { ::std::result::Result::Ok(Self(#(#deserialize_par_fields,)*)) }
			};
			Ok((
				quote! { #(#serialize_fields)* },
				quote! { 0usize #(#len_fields)* },
				quote! {
					if offset > bytes.len() {
						return ::std::result::Result::Err(::bin_serialize::BinError::UnexpectedEof {
							needed: 0,
							remaining: 0,
						});
					}
					let mut cursor = offset;
					#(#len_at_fields)*
					::std::result::Result::Ok(cursor - offset)
				},
				quote! { ::std::result::Result::Ok(Self(#(#deserialize_fields,)*)) },
				deserialize_par,
			))
		}
		Fields::Unit => Ok((
			quote! {},
			quote! { 0usize },
			quote! {
				if offset > bytes.len() {
					return ::std::result::Result::Err(::bin_serialize::BinError::UnexpectedEof {
						needed: 0,
						remaining: 0,
					});
				}
				::std::result::Result::Ok(0usize)
			},
			quote! { ::std::result::Result::Ok(Self) },
			quote! { ::std::result::Result::Ok(Self) },
		)),
	}
}

fn expand_enum_serialize(
	type_ident: &syn::Ident,
	data: &syn::DataEnum,
	debug_print: bool,
) -> syn::Result<SerializeExpansion> {
	let mut serialize_arms = Vec::new();
	let mut len_arms = Vec::new();
	let mut len_at_arms = Vec::new();
	let mut deserialize_arms = Vec::new();
	let mut deserialize_par_arms = Vec::new();
	let mut next_tag = Some(0u32);
	let mut seen_tags = HashSet::new();

	for variant in &data.variants {
		reject_enum_field_attrs(variant, "bin_serialize")?;
		let variant_ident = &variant.ident;
		let tag = next_variant_tag(variant, &mut next_tag, &mut seen_tags)?;

		match &variant.fields {
			Fields::Named(fields) => {
				let names = fields
					.named
					.iter()
					.map(|field| field.ident.as_ref().expect("named field"))
					.collect::<Vec<_>>();
				let bindings = fields
					.named
					.iter()
					.enumerate()
					.map(|(field_index, _)| {
						format_ident!("__bin_field_{field_index}")
					})
					.collect::<Vec<_>>();
				let serialize_fields = bindings.iter().map(|binding| {
					quote! {
						::bin_serialize::BinSerialize::serialize(#binding, buffer);
					}
				});
				let len_fields = bindings.iter().map(|binding| {
					quote! {
						+ ::bin_serialize::BinSerialize::serialized_len(#binding)
					}
				});
				let len_at_fields = fields.named.iter().map(|field| {
					let ty = &field.ty;
					quote! {
						cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
					}
				});
				let deserialize_fields = fields.named.iter().map(|field| {
					let name = field.ident.as_ref().expect("named field");
					let field_name = format!("{variant_ident}::{name}");
					let ty = &field.ty;
					let value = deserialize_value(
						type_ident,
						quote! { #field_name },
						ty,
						debug_print,
					);
					quote! { #name: #value }
				});
				let deserialize_par_fields = fields.named.iter().map(|field| {
					let name = field.ident.as_ref().expect("named field");
					let field_name = format!("{variant_ident}::{name}");
					let ty = &field.ty;
					let value = deserialize_value_par(
						type_ident,
						quote! { #field_name },
						ty,
						debug_print,
					);
					quote! { #name: #value }
				});

				serialize_arms.push(quote! {
					#type_ident::#variant_ident { #(#names: #bindings,)* } => {
						::bin_serialize::BinSerialize::serialize(&#tag, buffer);
						#(#serialize_fields)*
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident { #(#names: #bindings,)* } => {
						::bin_serialize::BinSerialize::serialized_len(&#tag) #(#len_fields)*
					}
				});
				len_at_arms.push(quote! {
					#tag => {
						let mut cursor = offset
							+ <u32 as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, offset)?;
						#(#len_at_fields)*
						::std::result::Result::Ok(cursor - offset)
					}
				});
				deserialize_arms.push(quote! {
					#tag => ::std::result::Result::Ok(#type_ident::#variant_ident { #(#deserialize_fields,)* })
				});
				deserialize_par_arms.push(quote! {
					#tag => ::std::result::Result::Ok(#type_ident::#variant_ident { #(#deserialize_par_fields,)* })
				});
			}
			Fields::Unnamed(fields) => {
				let bindings = fields
					.unnamed
					.iter()
					.enumerate()
					.map(|(field_index, _)| {
						syn::Ident::new(
							&format!("__bin_field_{field_index}"),
							variant.span(),
						)
					})
					.collect::<Vec<_>>();
				let serialize_fields = bindings.iter().map(|binding| {
					quote! {
						::bin_serialize::BinSerialize::serialize(#binding, buffer);
					}
				});
				let len_fields = bindings.iter().map(|binding| {
					quote! {
						+ ::bin_serialize::BinSerialize::serialized_len(#binding)
					}
				});
				let len_at_fields = fields.unnamed.iter().map(|field| {
					let ty = &field.ty;
					quote! {
						cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
					}
				});
				let deserialize_fields =
					fields.unnamed.iter().enumerate().map(|(index, field)| {
						let field_name = format!("{variant_ident}::{index}");
						let ty = &field.ty;
						deserialize_value(
							type_ident,
							quote! { #field_name },
							ty,
							debug_print,
						)
					});
				let deserialize_par_fields =
					fields.unnamed.iter().enumerate().map(|(index, field)| {
						let field_name = format!("{variant_ident}::{index}");
						let ty = &field.ty;
						deserialize_value_par(
							type_ident,
							quote! { #field_name },
							ty,
							debug_print,
						)
					});

				serialize_arms.push(quote! {
					#type_ident::#variant_ident(#(#bindings,)*) => {
						::bin_serialize::BinSerialize::serialize(&#tag, buffer);
						#(#serialize_fields)*
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident(#(#bindings,)*) => {
						::bin_serialize::BinSerialize::serialized_len(&#tag) #(#len_fields)*
					}
				});
				len_at_arms.push(quote! {
					#tag => {
						let mut cursor = offset
							+ <u32 as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, offset)?;
						#(#len_at_fields)*
						::std::result::Result::Ok(cursor - offset)
					}
				});
				deserialize_arms.push(quote! {
					#tag => ::std::result::Result::Ok(#type_ident::#variant_ident(#(#deserialize_fields,)*))
				});
				deserialize_par_arms.push(quote! {
					#tag => ::std::result::Result::Ok(#type_ident::#variant_ident(#(#deserialize_par_fields,)*))
				});
			}
			Fields::Unit => {
				serialize_arms.push(quote! {
					#type_ident::#variant_ident => {
						::bin_serialize::BinSerialize::serialize(&#tag, buffer);
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident => ::bin_serialize::BinSerialize::serialized_len(&#tag)
				});
				len_at_arms.push(quote! {
					#tag => <u32 as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, offset)
				});
				deserialize_arms.push(quote! {
					#tag => ::std::result::Result::Ok(#type_ident::#variant_ident)
				});
				deserialize_par_arms.push(quote! {
					#tag => ::std::result::Result::Ok(#type_ident::#variant_ident)
				});
			}
		}
	}

	Ok((
		quote! {
			match self {
				#(#serialize_arms,)*
			}
		},
		quote! {
			match self {
				#(#len_arms,)*
			}
		},
		quote! {
			if offset > bytes.len() {
				return ::std::result::Result::Err(::bin_serialize::BinError::UnexpectedEof {
					needed: ::bin_serialize::U32_SIZE,
					remaining: 0,
				});
			}
			let mut tag_reader = ::bin_serialize::BinReader::new(&bytes[offset..]);
			let tag = <u32 as ::bin_serialize::BinSerialize>::deserialize(&mut tag_reader)?;
			match tag {
				#(#len_at_arms,)*
				other => ::std::result::Result::Err(::bin_serialize::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		quote! {
			let tag = <u32 as ::bin_serialize::BinSerialize>::deserialize(reader)?;
			match tag {
				#(#deserialize_arms,)*
				other => ::std::result::Result::Err(::bin_serialize::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		quote! {
			let tag = <u32 as ::bin_serialize::BinSerialize>::deserialize(reader)?;
			match tag {
				#(#deserialize_par_arms,)*
				other => ::std::result::Result::Err(::bin_serialize::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
	))
}

fn parallel_struct_deserialize<F>(
	type_ident: &syn::Ident,
	fields: Vec<(String, &Type)>,
	build: F,
	debug_print: bool,
) -> proc_macro2::TokenStream
where
	F: FnOnce(Vec<proc_macro2::TokenStream>) -> proc_macro2::TokenStream,
{
	if fields.is_empty() {
		return build(Vec::new());
	}

	let mut scan_decls = Vec::new();
	let mut scan_fixed_fields = Vec::new();
	let mut scan_variable_fields = Vec::new();
	let mut slot_decls = Vec::new();
	let mut needs_scope_checks = Vec::new();
	let mut scoped_earlier = Vec::new();
	let mut inline_all = Vec::new();
	let mut take_fields = Vec::new();
	let mut values = Vec::new();
	let last_index = fields.len() - 1;
	let mut scoped_last = quote! {};

	for (index, (field_name, ty)) in fields.iter().enumerate() {
		let start = format_ident!("__bin_field_{index}_start");
		let end = format_ident!("__bin_field_{index}_end");
		let result = format_ident!("__bin_field_{index}_result");
		let value = format_ident!("__bin_field_{index}_value");
		let field_name_lit = field_name.clone();
		let deserialize = deserialize_slice_value(
			type_ident,
			quote! { #field_name_lit },
			ty,
			quote! { __bin_field_reader },
			debug_print,
		);
		let fixed = field_is_fixed(ty);

		scan_decls.push(quote! {
			let mut #start = 0usize;
			let mut #end = 0usize;
		});
		scan_fixed_fields.push(quote! {
			if #fixed {
				#start = __bin_cursor;
				let __bin_len = <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(__bin_bytes, __bin_cursor)?;
				__bin_cursor = __bin_cursor
					.checked_add(__bin_len)
					.ok_or(::bin_serialize::BinError::LengthOverflow(__bin_len as u64))?;
				::bin_serialize::__private::ensure_len_at(__bin_bytes, __bin_cursor, 0)?;
				#end = __bin_cursor;
			}
		});
		scan_variable_fields.push(quote! {
			if !#fixed {
				#start = __bin_cursor;
				let __bin_len = <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(__bin_bytes, __bin_cursor)?;
				__bin_cursor = __bin_cursor
					.checked_add(__bin_len)
					.ok_or(::bin_serialize::BinError::LengthOverflow(__bin_len as u64))?;
				::bin_serialize::__private::ensure_len_at(__bin_bytes, __bin_cursor, 0)?;
				#end = __bin_cursor;
			}
		});
		slot_decls.push(quote! {
			let mut #result: ::std::option::Option<::bin_serialize::BinResult<#ty>> =
				::std::option::Option::None;
		});
		let decode_field = quote! {
			(|| -> ::bin_serialize::BinResult<#ty> {
				let mut __bin_field_reader =
					::bin_serialize::BinReader::new(&__bin_bytes[#start..#end]);
				let value = #deserialize;
				if !__bin_field_reader.is_empty() {
					return ::std::result::Result::Err(::bin_serialize::BinError::TrailingBytes(
						__bin_field_reader.remaining(),
					));
				}
				::std::result::Result::Ok(value)
			})()
		};
		inline_all.push(quote! {
			#result = ::std::option::Option::Some(#decode_field);
		});
		if index < last_index {
			let is_tiny_fixed = quote! {
				::std::matches!(
					<#ty as ::bin_serialize::BinSerialize>::FIXED_WIDTH,
					::std::option::Option::Some(width) if width <= 64
				)
			};
			needs_scope_checks.push(quote! {
				|| !#is_tiny_fixed
			});
			scoped_earlier.push(quote! {
				if #is_tiny_fixed {
					#result = ::std::option::Option::Some(#decode_field);
				} else {
					let __bin_slot = &mut #result;
					scope.spawn(move |_| {
						*__bin_slot = ::std::option::Option::Some(#decode_field);
					});
				}
			});
		} else {
			scoped_last = quote! {
				#result = ::std::option::Option::Some(#decode_field);
			};
		}
		take_fields.push(quote! {
			let #value = #result
				.expect("bin field worker did not write result")?;
		});
		values.push(quote! { #value });
	}

	let build_value = build(values);
	quote! {
		let __bin_bytes = reader.bytes();
		let __bin_base = reader.position();
		let mut __bin_cursor = __bin_base;
		#(#scan_decls)*
		#(#scan_fixed_fields)*
		#(#scan_variable_fields)*
		#(#slot_decls)*
		let __bin_needs_scope = false #(#needs_scope_checks)*;
		if __bin_needs_scope {
			::bin_serialize::__private::rayon::scope(|scope| {
				#(#scoped_earlier)*
				#scoped_last
			});
		} else {
			#(#inline_all)*
		}
		reader.skip(__bin_cursor - __bin_base)?;
		#(#take_fields)*
		#build_value
	}
}

fn deserialize_value(
	type_ident: &syn::Ident,
	field_name: proc_macro2::TokenStream,
	ty: &Type,
	debug_print: bool,
) -> proc_macro2::TokenStream {
	if !debug_print {
		return quote! {
			<#ty as ::bin_serialize::BinSerialize>::deserialize(reader)?
		};
	}
	quote! {{
		let started = ::std::time::Instant::now();
		let value = <#ty as ::bin_serialize::BinSerialize>::deserialize(reader)?;
		::std::eprintln!(
			"[bin_serialize] {}::{} deserialized in {:?}",
			::std::stringify!(#type_ident),
			#field_name,
			started.elapsed(),
		);
		value
	}}
}

fn deserialize_value_par(
	type_ident: &syn::Ident,
	field_name: proc_macro2::TokenStream,
	ty: &Type,
	debug_print: bool,
) -> proc_macro2::TokenStream {
	if !debug_print {
		return quote! {
			<#ty as ::bin_serialize::BinSerialize>::deserialize_par(reader)?
		};
	}
	quote! {{
		let started = ::std::time::Instant::now();
		let value = <#ty as ::bin_serialize::BinSerialize>::deserialize_par(reader)?;
		::std::eprintln!(
			"[bin_serialize] {}::{} deserialized in {:?}",
			::std::stringify!(#type_ident),
			#field_name,
			started.elapsed(),
		);
		value
	}}
}

fn deserialize_slice_value(
	type_ident: &syn::Ident,
	field_name: proc_macro2::TokenStream,
	ty: &Type,
	reader: proc_macro2::TokenStream,
	debug_print: bool,
) -> proc_macro2::TokenStream {
	if !debug_print {
		return quote! {
			<#ty as ::bin_serialize::BinSerialize>::deserialize_par(&mut #reader)?
		};
	}
	quote! {{
		let started = ::std::time::Instant::now();
		let value = <#ty as ::bin_serialize::BinSerialize>::deserialize_par(&mut #reader)?;
		::std::eprintln!(
			"[bin_serialize] {}::{} deserialized in {:?}",
			::std::stringify!(#type_ident),
			#field_name,
			started.elapsed(),
		);
		value
	}}
}

struct SerializeTypeOptions {
	debug_print: bool,
	fixed: bool,
	par: bool,
	custom_bounds: Option<Vec<syn::WherePredicate>>,
}

struct ReflectTypeOptions {
	custom_bounds: Option<Vec<syn::WherePredicate>>,
}

struct VersionedTypeOptions {
	latest: Type,
	custom_bounds: Option<Vec<syn::WherePredicate>>,
}

fn parse_where_predicates_lit(lit: &syn::LitStr) -> syn::Result<Vec<syn::WherePredicate>> {
	let text = lit.value();
	if text.trim().is_empty() {
		return Ok(Vec::new());
	}
	let parsed = syn::parse::Parser::parse_str(
		syn::punctuated::Punctuated::<syn::WherePredicate, syn::Token![,]>::parse_terminated,
		&text,
	)
	.map_err(|err| syn::Error::new(lit.span(), format!("invalid bound predicate: {err}")))?;
	Ok(parsed.into_iter().collect())
}

fn serialize_type_options(input: &DeriveInput) -> syn::Result<SerializeTypeOptions> {
	let mut options = SerializeTypeOptions {
		debug_print: false,
		fixed: false,
		par: false,
		custom_bounds: None,
	};
	for attr in &input.attrs {
		if attr.path().is_ident("debug_print") {
			if !matches!(attr.meta, Meta::Path(_)) {
				return Err(syn::Error::new_spanned(attr, "expected #[debug_print]"));
			}
			options.debug_print = true;
			continue;
		}
		if !attr.path().is_ident("bin_serialize") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(
				attr,
				r#"expected #[bin_serialize(debug_print | fixed | par | bound = "...")]"#,
			));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("debug_print") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(debug_print)]"));
				}
				options.debug_print = true;
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("fixed") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(fixed)]"));
				}
				options.fixed = true;
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("par") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(par)]"));
				}
				options.par = true;
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("bound") {
				let value = meta.value()?;
				let lit: syn::LitStr = value.parse()?;
				let preds = parse_where_predicates_lit(&lit)?;
				options.custom_bounds.get_or_insert_with(Vec::new).extend(preds);
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_serialize attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(
				attr,
				r#"expected #[bin_serialize(debug_print | fixed | par | bound = "...")]"#,
			));
		}
	}
	Ok(options)
}

fn reflect_type_options(input: &DeriveInput) -> syn::Result<ReflectTypeOptions> {
	let mut options = ReflectTypeOptions {
		custom_bounds: None,
	};
	for attr in &input.attrs {
		if !attr.path().is_ident("bin_reflect") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(
				attr,
				r#"expected #[bin_reflect(bound = "...")]"#,
			));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("bound") {
				let value = meta.value()?;
				let lit: syn::LitStr = value.parse()?;
				let preds = parse_where_predicates_lit(&lit)?;
				options.custom_bounds.get_or_insert_with(Vec::new).extend(preds);
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_reflect attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(
				attr,
				r#"expected #[bin_reflect(bound = "...")]"#,
			));
		}
	}
	Ok(options)
}

fn expand_bin_versioned(
	input: &DeriveInput,
) -> syn::Result<proc_macro2::TokenStream> {
	let ident = &input.ident;
	let options = parse_versioned_options(input)?;
	let latest_ty = &options.latest;
	let data = match &input.data {
		Data::Enum(data) => data,
		_ => {
			return Err(syn::Error::new_spanned(
				input,
				"BinVersioned derive only supports enum version wrappers",
			));
		}
	};

	let generics = add_version_bounds(input, data, &options)?;
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	if data.variants.is_empty() {
		return Err(syn::Error::new_spanned(
			input,
			"BinVersioned requires at least one variant",
		));
	}

	let mut arms = Vec::new();
	let version_types = data
		.variants
		.iter()
		.map(single_unnamed_field_type)
		.collect::<syn::Result<Vec<_>>>()?;
	for (variant_index, variant) in data.variants.iter().enumerate() {
		let variant_ident = &variant.ident;
		let bindings = quote! { value };

		let mut migration_steps = Vec::new();
		for target_ty in version_types.iter().skip(variant_index + 1) {
			migration_steps.push(quote! {
				let value: #target_ty = ::std::convert::Into::into(value);
			});
		}

		arms.push(quote! {
			#ident::#variant_ident(#bindings) => {
				#(#migration_steps)*
				value
			}
		});
	}

	Ok(quote! {
		impl #impl_generics ::bin_serialize::BinVersioned for #ident #ty_generics #where_clause {
			type Latest = #latest_ty;

			fn latest(self) -> <Self as ::bin_serialize::BinVersioned>::Latest {
				match self {
					#(#arms,)*
				}
			}
		}
	})
}

fn active_serialize_field_count(fields: &Fields) -> syn::Result<usize> {
	let mut count = 0usize;
	for field in fields {
		if !field_skip_serialize(field)? {
			count += 1;
		}
	}
	Ok(count)
}

fn type_param_names(generics: &syn::Generics) -> HashSet<String> {
	generics
		.type_params()
		.map(|param| param.ident.to_string())
		.collect()
}

fn existing_where_keys(generics: &syn::Generics) -> HashSet<String> {
	generics
		.where_clause
		.iter()
		.flat_map(|clause| clause.predicates.iter())
		.map(|pred| pred.to_token_stream().to_string())
		.collect()
}

fn push_unique_predicate(
	predicates: &mut syn::punctuated::Punctuated<syn::WherePredicate, syn::Token![,]>,
	seen: &mut HashSet<String>,
	predicate: syn::WherePredicate,
) {
	let key = predicate.to_token_stream().to_string();
	if seen.insert(key) {
		predicates.push(predicate);
	}
}

fn apply_custom_bounds(
	mut generics: syn::Generics,
	custom_bounds: &[syn::WherePredicate],
) -> syn::Generics {
	if custom_bounds.is_empty() {
		return generics;
	}
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for predicate in custom_bounds {
		push_unique_predicate(predicates, &mut seen, predicate.clone());
	}
	generics
}

fn collect_bound_targets(ty: &Type, params: &HashSet<String>, out: &mut Vec<Type>) {
	match ty {
		Type::Path(type_path) => {
			if type_path.qself.is_some() {
				if type_mentions_param(ty, params) && !type_contains_self_keyword(ty) {
					out.push(ty.clone());
				}
				return;
			}
			if type_path.path.leading_colon.is_none()
				&& let Some(first) = type_path.path.segments.first()
				&& params.contains(&first.ident.to_string())
			{
				if !type_contains_self_keyword(ty) {
					out.push(ty.clone());
				}
				return;
			}
			for segment in &type_path.path.segments {
				collect_path_arg_targets(&segment.arguments, params, out);
			}
		}
		Type::Array(array) => collect_bound_targets(&array.elem, params, out),
		Type::Group(group) => collect_bound_targets(&group.elem, params, out),
		Type::Paren(paren) => collect_bound_targets(&paren.elem, params, out),
		Type::Ptr(ptr) => collect_bound_targets(&ptr.elem, params, out),
		Type::Reference(reference) => collect_bound_targets(&reference.elem, params, out),
		Type::Slice(slice) => collect_bound_targets(&slice.elem, params, out),
		Type::Tuple(tuple) => {
			for elem in &tuple.elems {
				collect_bound_targets(elem, params, out);
			}
		}
		Type::BareFn(bare_fn) => {
			for arg in &bare_fn.inputs {
				collect_bound_targets(&arg.ty, params, out);
			}
			if let ReturnType::Type(_, ret_ty) = &bare_fn.output {
				collect_bound_targets(ret_ty, params, out);
			}
		}
		Type::TraitObject(trait_obj) => {
			for bound in &trait_obj.bounds {
				collect_param_bound_targets(bound, params, out);
			}
		}
		Type::ImplTrait(impl_trait) => {
			for bound in &impl_trait.bounds {
				collect_param_bound_targets(bound, params, out);
			}
		}
		_ => {}
	}
}

fn collect_path_arg_targets(
	args: &PathArguments,
	params: &HashSet<String>,
	out: &mut Vec<Type>,
) {
	match args {
		PathArguments::None => {}
		PathArguments::AngleBracketed(angle) => {
			for arg in &angle.args {
				match arg {
					GenericArgument::Type(ty) => collect_bound_targets(ty, params, out),
					GenericArgument::AssocType(assoc) => {
						collect_bound_targets(&assoc.ty, params, out);
						if let Some(generics) = &assoc.generics {
							for inner in &generics.args {
								if let GenericArgument::Type(ty) = inner {
									collect_bound_targets(ty, params, out);
								}
							}
						}
					}
					GenericArgument::Constraint(constraint) => {
						for bound in &constraint.bounds {
							collect_param_bound_targets(bound, params, out);
						}
					}
					_ => {}
				}
			}
		}
		PathArguments::Parenthesized(paren) => {
			for ty in &paren.inputs {
				collect_bound_targets(ty, params, out);
			}
			if let ReturnType::Type(_, ret_ty) = &paren.output {
				collect_bound_targets(ret_ty, params, out);
			}
		}
	}
}

fn collect_param_bound_targets(
	bound: &TypeParamBound,
	params: &HashSet<String>,
	out: &mut Vec<Type>,
) {
	if let TypeParamBound::Trait(trait_bound) = bound {
		for segment in &trait_bound.path.segments {
			collect_path_arg_targets(&segment.arguments, params, out);
		}
	}
}

/// Collects `Default` bound targets for `#[bin_serialize(skip)]` fields.
///
/// Only bare type parameters (`U`), associated types (`T::Cache`, `<T as Trait>::Cache`),
/// and their direct appearances inside tuples/arrays are bounded automatically. Composite
/// container paths (`Option<T>`, `PhantomData<T>`, `Vec<T>`, `PrivateCache<T>`) are left
/// unbounded so they neither over-constrain unconditional `Default` containers nor leak
/// private types into public `where` clauses.
fn collect_skipped_default_targets(
	ty: &Type,
	params: &HashSet<String>,
	out: &mut Vec<Type>,
) {
	match ty {
		Type::Group(group) => collect_skipped_default_targets(&group.elem, params, out),
		Type::Paren(paren) => collect_skipped_default_targets(&paren.elem, params, out),
		Type::Tuple(tuple) => {
			for elem in &tuple.elems {
				collect_skipped_default_targets(elem, params, out);
			}
		}
		Type::Array(array) => collect_skipped_default_targets(&array.elem, params, out),
		Type::Path(type_path) => {
			if type_path.qself.is_some() {
				if type_mentions_param(ty, params) && !type_contains_self_keyword(ty) {
					out.push(ty.clone());
				}
				return;
			}
			if type_path.path.leading_colon.is_none()
				&& let Some(first) = type_path.path.segments.first()
				&& params.contains(&first.ident.to_string())
				&& !type_contains_self_keyword(ty)
			{
				out.push(ty.clone());
			}
		}
		_ => {}
	}
}

fn type_mentions_param(ty: &Type, params: &HashSet<String>) -> bool {
	match ty {
		Type::Path(type_path) => {
			if let Some(qself) = &type_path.qself
				&& type_mentions_param(&qself.ty, params)
			{
				return true;
			}
			if type_path.qself.is_none()
				&& type_path.path.leading_colon.is_none()
				&& let Some(first) = type_path.path.segments.first()
				&& params.contains(&first.ident.to_string())
			{
				return true;
			}
			type_path
				.path
				.segments
				.iter()
				.any(|segment| path_args_mention_param(&segment.arguments, params))
		}
		Type::Array(array) => type_mentions_param(&array.elem, params),
		Type::Group(group) => type_mentions_param(&group.elem, params),
		Type::Paren(paren) => type_mentions_param(&paren.elem, params),
		Type::Ptr(ptr) => type_mentions_param(&ptr.elem, params),
		Type::Reference(reference) => type_mentions_param(&reference.elem, params),
		Type::Slice(slice) => type_mentions_param(&slice.elem, params),
		Type::Tuple(tuple) => tuple
			.elems
			.iter()
			.any(|elem| type_mentions_param(elem, params)),
		Type::BareFn(bare_fn) => {
			bare_fn
				.inputs
				.iter()
				.any(|arg| type_mentions_param(&arg.ty, params))
				|| matches!(
					&bare_fn.output,
					ReturnType::Type(_, ty) if type_mentions_param(ty, params)
				)
		}
		Type::TraitObject(trait_obj) => trait_obj
			.bounds
			.iter()
			.any(|bound| bound_mentions_param(bound, params)),
		Type::ImplTrait(impl_trait) => impl_trait
			.bounds
			.iter()
			.any(|bound| bound_mentions_param(bound, params)),
		_ => false,
	}
}

fn path_args_mention_param(args: &PathArguments, params: &HashSet<String>) -> bool {
	match args {
		PathArguments::None => false,
		PathArguments::AngleBracketed(angle) => {
			angle.args.iter().any(|arg| match arg {
				GenericArgument::Type(ty) => type_mentions_param(ty, params),
				GenericArgument::AssocType(assoc) => {
					type_mentions_param(&assoc.ty, params)
						|| assoc.generics.as_ref().is_some_and(|g| {
							g.args.iter().any(|inner| match inner {
								GenericArgument::Type(ty) => {
									type_mentions_param(ty, params)
								}
								_ => false,
							})
						})
				}
				GenericArgument::Constraint(constraint) => constraint
					.bounds
					.iter()
					.any(|bound| bound_mentions_param(bound, params)),
				_ => false,
			})
		}
		PathArguments::Parenthesized(paren) => {
			paren
				.inputs
				.iter()
				.any(|ty| type_mentions_param(ty, params))
				|| matches!(
					&paren.output,
					ReturnType::Type(_, ty) if type_mentions_param(ty, params)
				)
		}
	}
}

fn bound_mentions_param(bound: &TypeParamBound, params: &HashSet<String>) -> bool {
	match bound {
		TypeParamBound::Trait(trait_bound) => trait_bound
			.path
			.segments
			.iter()
			.any(|segment| path_args_mention_param(&segment.arguments, params)),
		_ => false,
	}
}

fn type_contains_self_keyword(ty: &Type) -> bool {
	let targets: HashSet<String> = [String::from("Self")].into_iter().collect();
	type_mentions_param(ty, &targets)
}

fn add_serialize_bounds(
	input: &DeriveInput,
	options: &SerializeTypeOptions,
	parallel_struct_enabled: bool,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	if let Some(custom_bounds) = &options.custom_bounds {
		return Ok(apply_custom_bounds(generics, custom_bounds));
	}
	let type_params = type_param_names(&input.generics);
	if type_params.is_empty() {
		return Ok(generics);
	}
	let (serialized, skipped) = split_serialize_field_types(input)?;
	let mut serialized_targets = Vec::new();
	for ty in &serialized {
		collect_bound_targets(ty, &type_params, &mut serialized_targets);
	}
	let mut skipped_targets = Vec::new();
	for ty in &skipped {
		collect_skipped_default_targets(ty, &type_params, &mut skipped_targets);
	}
	if serialized_targets.is_empty() && skipped_targets.is_empty() {
		return Ok(generics);
	}
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for target in &serialized_targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: ::bin_serialize::BinSerialize<DeserTarget = #target>
		};
		push_unique_predicate(predicates, &mut seen, predicate);
		if parallel_struct_enabled {
			let predicate: syn::WherePredicate = syn::parse_quote! {
				#target: ::std::marker::Send
			};
			push_unique_predicate(predicates, &mut seen, predicate);
		}
	}
	for target in &skipped_targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: ::std::default::Default
		};
		push_unique_predicate(predicates, &mut seen, predicate);
	}
	Ok(generics)
}

fn type_references_self_type(ty: &Type, self_ident: &syn::Ident) -> bool {
	let targets: HashSet<String> = [String::from("Self"), self_ident.to_string()]
		.into_iter()
		.collect();
	type_mentions_param(ty, &targets)
}

fn add_accessor_bounds(
	input: &DeriveInput,
	options: &SerializeTypeOptions,
	parallel_struct_enabled: bool,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	if let Some(custom_bounds) = &options.custom_bounds {
		return Ok(apply_custom_bounds(generics, custom_bounds));
	}
	let type_params = type_param_names(&input.generics);
	if type_params.is_empty() {
		return Ok(generics);
	}
	let (serialized, _) = split_serialize_field_types(input)?;
	if serialized
		.iter()
		.any(|ty| type_references_self_type(ty, &input.ident))
	{
		// Accessors invoke `<FieldTy as BinSerialize>::serialized_len_at`, which for
		// self-referential fields depends on `Self: BinSerialize` and its full bounds.
		return add_serialize_bounds(input, options, parallel_struct_enabled);
	}
	let mut targets = Vec::new();
	for ty in &serialized {
		collect_bound_targets(ty, &type_params, &mut targets);
	}
	if targets.is_empty() {
		return Ok(generics);
	}
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for target in &targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: ::bin_serialize::BinSerialize<DeserTarget = #target>
		};
		push_unique_predicate(predicates, &mut seen, predicate);
	}
	Ok(generics)
}

fn add_reflect_bounds(
	input: &DeriveInput,
	options: &ReflectTypeOptions,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	if let Some(custom_bounds) = &options.custom_bounds {
		return Ok(apply_custom_bounds(generics, custom_bounds));
	}
	let type_params = type_param_names(&input.generics);
	if type_params.is_empty() {
		return Ok(generics);
	}
	let mut targets = Vec::new();
	for ty in reflect_field_types(input)? {
		collect_bound_targets(&ty, &type_params, &mut targets);
	}
	if targets.is_empty() {
		return Ok(generics);
	}
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for target in &targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: ::bin_serialize::BinSerialize<DeserTarget = #target>
		};
		push_unique_predicate(predicates, &mut seen, predicate);
	}
	Ok(generics)
}

fn add_version_bounds(
	input: &DeriveInput,
	data: &syn::DataEnum,
	options: &VersionedTypeOptions,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	if let Some(custom_bounds) = &options.custom_bounds {
		return Ok(apply_custom_bounds(generics, custom_bounds));
	}
	let type_params = type_param_names(&input.generics);
	if type_params.is_empty() {
		return Ok(generics);
	}
	let mut seen = existing_where_keys(&generics);
	for window in data.variants.iter().collect::<Vec<_>>().windows(2) {
		let from_ty = single_unnamed_field_type(window[0])?;
		let to_ty = single_unnamed_field_type(window[1])?;
		let needs_bound = (type_mentions_param(from_ty, &type_params)
			|| type_mentions_param(to_ty, &type_params))
			&& !type_contains_self_keyword(from_ty)
			&& !type_contains_self_keyword(to_ty);
		if needs_bound {
			let predicate: syn::WherePredicate = syn::parse_quote! {
				#to_ty: ::std::convert::From<#from_ty>
			};
			push_unique_predicate(
				&mut generics.make_where_clause().predicates,
				&mut seen,
				predicate,
			);
		}
	}
	Ok(generics)
}

fn reflect_field_types(input: &DeriveInput) -> syn::Result<Vec<Type>> {
	match &input.data {
		Data::Struct(data) => {
			let mut types = Vec::new();
			for field in &data.fields {
				if !field_skip_reflect(field)? {
					types.push(field.ty.clone());
				}
			}
			Ok(types)
		}
		Data::Enum(data) => Ok(data
			.variants
			.iter()
			.flat_map(|variant| variant.fields.iter().map(|field| field.ty.clone()))
			.collect()),
		Data::Union(_) => Ok(Vec::new()),
	}
}

fn split_serialize_field_types(
	input: &DeriveInput,
) -> syn::Result<(Vec<Type>, Vec<Type>)> {
	match &input.data {
		Data::Struct(data) => {
			let mut serialized = Vec::new();
			let mut skipped = Vec::new();
			for field in &data.fields {
				if field_skip_serialize(field)? {
					skipped.push(field.ty.clone());
				} else {
					serialized.push(field.ty.clone());
				}
			}
			Ok((serialized, skipped))
		}
		Data::Enum(data) => Ok((
			data.variants
				.iter()
				.flat_map(|variant| {
					variant.fields.iter().map(|field| field.ty.clone())
				})
				.collect(),
			Vec::new(),
		)),
		Data::Union(_) => Ok((Vec::new(), Vec::new())),
	}
}

fn next_variant_tag(
	variant: &syn::Variant,
	next_tag: &mut Option<u32>,
	seen_tags: &mut HashSet<u32>,
) -> syn::Result<u32> {
	let tag = if let Some((_, expr)) = &variant.discriminant {
		if let syn::Expr::Lit(expr_lit) = expr
			&& let syn::Lit::Int(value) = &expr_lit.lit
		{
			value.base10_parse::<u32>()?
		} else {
			return Err(syn::Error::new_spanned(
				expr,
				"BinSerialize enum discriminants must be u32 integer literals",
			));
		}
	} else {
		next_tag.ok_or_else(|| {
			syn::Error::new_spanned(variant, "BinSerialize enum tag overflows u32")
		})?
	};
	if !seen_tags.insert(tag) {
		return Err(syn::Error::new_spanned(
			variant,
			format!("duplicate BinSerialize enum tag {tag}"),
		));
	}
	*next_tag = tag.checked_add(1);
	Ok(tag)
}

fn parse_versioned_options(input: &DeriveInput) -> syn::Result<VersionedTypeOptions> {
	let mut latest: Option<Type> = None;
	let mut custom_bounds: Option<Vec<syn::WherePredicate>> = None;
	for attr in &input.attrs {
		if !attr.path().is_ident("bin_versioned") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(
				attr,
				"expected #[bin_versioned(latest = Type)]",
			));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("latest") {
				if latest.is_some() {
					return Err(meta.error("duplicate bin_versioned(latest = ...)"));
				}
				let value = meta.value()?;
				latest = Some(value.parse::<Type>()?);
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("bound") {
				let value = meta.value()?;
				let lit: syn::LitStr = value.parse()?;
				let preds = parse_where_predicates_lit(&lit)?;
				custom_bounds.get_or_insert_with(Vec::new).extend(preds);
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_versioned attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(
				attr,
				"expected #[bin_versioned(latest = Type)]",
			));
		}
	}
	let latest = latest.ok_or_else(|| {
		syn::Error::new_spanned(input, "missing #[bin_versioned(latest = Type)]")
	})?;
	Ok(VersionedTypeOptions {
		latest,
		custom_bounds,
	})
}

fn single_unnamed_field_type(variant: &syn::Variant) -> syn::Result<&Type> {
	let Fields::Unnamed(fields) = &variant.fields else {
		return Err(syn::Error::new_spanned(
			variant,
			"BinVersioned variants must be tuple variants with one version payload",
		));
	};
	if fields.unnamed.len() != 1 {
		return Err(syn::Error::new_spanned(
			variant,
			"BinVersioned variants must contain exactly one version payload",
		));
	}
	Ok(&fields.unnamed.first().expect("checked length").ty)
}

#[cfg(test)]
mod tests;
