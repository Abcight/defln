use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Type};

use crate::attrs::{SerializeTypeOptions, serialize_field_options};
use crate::bounds::{add_accessor_bounds, fixed_accessor_method_where};

use super::{field_is_fixed, skip_field_stmt};

fn vis_path_segments(path: &syn::Path) -> Vec<String> {
	path.segments
		.iter()
		.map(|seg| seg.ident.to_string())
		.collect()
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
		(syn::Visibility::Restricted(s), syn::Visibility::Restricted(f)) => {
			let s_segs = vis_path_segments(&s.path);
			let f_segs = vis_path_segments(&f.path);
			let is_self = |segs: &[String]| segs.len() == 1 && segs[0] == "self";
			let is_crate = |segs: &[String]| segs.len() == 1 && segs[0] == "crate";

			if is_self(&s_segs) || is_self(&f_segs) {
				return syn::Visibility::Inherited;
			}
			if s_segs == f_segs {
				return struct_vis.clone();
			}
			if is_crate(&f_segs) {
				return struct_vis.clone();
			}
			if is_crate(&s_segs) {
				return field_vis.clone();
			}
			if s_segs.iter().all(|seg| seg == "super")
				&& f_segs.iter().all(|seg| seg == "super")
			{
				return if s_segs.len() <= f_segs.len() {
					struct_vis.clone()
				} else {
					field_vis.clone()
				};
			}
			if s_segs.first().map(String::as_str) == Some("crate")
				&& f_segs.first().map(String::as_str) == Some("crate")
			{
				if s_segs.starts_with(&f_segs) {
					return struct_vis.clone();
				}
				if f_segs.starts_with(&s_segs) {
					return field_vis.clone();
				}
			}
			syn::Visibility::Inherited
		}
	}
}

pub(super) fn expand_field_accessors_impl(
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

	let crate_path = &options.crate_path;
	let ident = &input.ident;
	let field_options = fields
		.named
		.iter()
		.map(serialize_field_options)
		.collect::<syn::Result<Vec<_>>>()?;
	let active = fields
		.named
		.iter()
		.zip(&field_options)
		.filter(|(_, opts)| !opts.skip)
		.map(|(field, _)| &field.ty);
	let (zero_width, min_bytes) =
		super::columnar_struct::column_limits(crate_path, active);

	let mut seen_methods: std::collections::BTreeMap<
		String,
		(proc_macro2::Span, String),
	> = std::collections::BTreeMap::new();
	let mut accessors = Vec::new();
	for (index, field) in fields.named.iter().enumerate() {
		if field_options[index].skip || field_options[index].no_accessor {
			continue;
		}
		let vis = effective_accessor_vis(&input.vis, &field.vis);
		let name = field.ident.as_ref().expect("named field");
		let raw_name = name.to_string();
		let clean_field_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
		let (accessor_suffix, accessor_span) =
			if let Some(ref custom) = field_options[index].accessor {
				let s = custom.to_string();
				let stripped = s.strip_prefix("r#").unwrap_or(&s).to_owned();
				(stripped, custom.span())
			} else {
				(clean_field_name.to_owned(), name.span())
			};
		let method =
			format_ident!("deserialize_{accessor_suffix}", span = accessor_span);
		let method_with = format_ident!(
			"deserialize_{accessor_suffix}_with",
			span = accessor_span
		);
		let mut check_collision = |method_name: String,
		                           span: proc_macro2::Span|
		 -> syn::Result<()> {
			if let Some((first_span, first_field)) = seen_methods.get(&method_name) {
				let mut err = syn::Error::new(
					span,
					format!(
						"generated accessor `{method_name}` for field `{clean_field_name}` collides with generated accessor for field `{first_field}`; use #[bin_serialize(accessor = \"...\")] or #[bin_serialize(no_accessor)] to resolve"
					),
				);
				err.combine(syn::Error::new(
					*first_span,
					format!(
						"first `{method_name}` accessor generated here for field `{first_field}`"
					),
				));
				return Err(err);
			}
			seen_methods.insert(method_name, (span, clean_field_name.to_owned()));
			Ok(())
		};
		check_collision(method.to_string(), accessor_span)?;
		check_collision(method_with.to_string(), accessor_span)?;
		let ty = &field.ty;

		if options.fixed {
			let preceding_types: Vec<&Type> = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| !field_options[*i].skip)
				.map(|(_, f)| &f.ty)
				.collect();
			let preceding_sizes = preceding_types
				.iter()
				.map(|t| quote! { <#t as #crate_path::FixedWidth>::WIDTH });
			let target_size = quote! { <#ty as #crate_path::FixedWidth>::WIDTH };
			let mut bound_types = preceding_types.clone();
			bound_types.push(ty);
			let method_where =
				fixed_accessor_method_where(&input.generics, options, &bound_types);
			accessors.push(quote! {
				#[inline]
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #method(bytes: &[u8]) -> #crate_path::BinResult<#ty>
				#method_where
				{
					Self::#method_with(bytes, #crate_path::DecodeOptions::DEFAULT)
				}

				#[inline]
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #method_with(
					bytes: &[u8],
					options: #crate_path::DecodeOptions,
				) -> #crate_path::BinResult<#ty>
				#method_where
				{
					let offset = const {
						0usize #(.checked_add(#preceding_sizes).expect("fixed binary offset overflows usize"))*
					};
					let size = const { #target_size };
					#crate_path::__private::ensure_len_at(bytes, offset, size)?;
					<#ty as #crate_path::FixedWidth>::decode_region_with(
						&bytes[offset..offset + size],
						options,
					)
				}
			});
		} else {
			let target_fixed = field_is_fixed(crate_path, ty);
			let make_advance = |pred: bool,
			                    limit: usize,
			                    step: fn(&syn::Path, &Type) -> proc_macro2::TokenStream| {
				fields
					.named
					.iter()
					.enumerate()
					.take(limit)
					.filter(|(i, _)| !field_options[*i].skip)
					.map(move |(_, field)| {
						let preceding_ty = &field.ty;
						let preceding_fixed =
							field_is_fixed(crate_path, preceding_ty);
						let cond = if pred {
							preceding_fixed
						} else {
							quote! { !#preceding_fixed }
						};
						let advance = step(crate_path, preceding_ty);
						quote! { if #cond { #advance } }
					})
			};
			let skip_col_step = |crate_path: &syn::Path, preceding_ty: &Type| {
				let seq_alg = quote! { <#preceding_ty as #crate_path::BinSerialize>::SequenceAlgorithm };
				quote! {
					<#seq_alg as #crate_path::__private::SequenceColumnExt<#preceding_ty>>::skip_column(
						reader, count,
					)?;
				}
			};
			let fixed_preceding = make_advance(true, index, skip_field_stmt);
			let all_fixed = make_advance(true, fields.named.len(), skip_field_stmt);
			let variable_preceding = make_advance(false, index, skip_field_stmt);
			let col_method = format_ident!(
				"deserialize_column_{accessor_suffix}",
				span = accessor_span
			);
			let col_method_with = format_ident!(
				"deserialize_column_{accessor_suffix}_with",
				span = accessor_span
			);
			check_collision(col_method.to_string(), accessor_span)?;
			check_collision(col_method_with.to_string(), accessor_span)?;
			let col_fixed_preceding = make_advance(true, index, skip_col_step);
			let col_all_fixed = make_advance(true, fields.named.len(), skip_col_step);
			let col_variable_preceding = make_advance(false, index, skip_col_step);
			let target_seq_alg =
				quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
			accessors.push(quote! {
				#[inline]
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #method(bytes: &[u8]) -> #crate_path::BinResult<#ty> {
					Self::#method_with(bytes, #crate_path::DecodeOptions::DEFAULT)
				}

				#[inline]
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #method_with(
					bytes: &[u8],
					options: #crate_path::DecodeOptions,
				) -> #crate_path::BinResult<#ty> {
					let mut reader = #crate_path::BinReader::with_options(bytes, options);
					let reader = &mut reader;
					if #target_fixed {
						#(#fixed_preceding)*
					} else {
						#(#all_fixed)*
						#(#variable_preceding)*
					}
					<#ty as #crate_path::BinSerialize>::deserialize(reader)
				}

				#[inline]
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #col_method(bytes: &[u8]) -> #crate_path::BinResult<::std::vec::Vec<#ty>> {
					Self::#col_method_with(bytes, #crate_path::DecodeOptions::DEFAULT)
				}

				#[inline]
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #col_method_with(
					bytes: &[u8],
					options: #crate_path::DecodeOptions,
				) -> #crate_path::BinResult<::std::vec::Vec<#ty>> {
					let mut reader = #crate_path::BinReader::with_options(bytes, options);
					let count = #crate_path::__private::read_len(&mut reader)?;
					if count == 0 {
						return ::std::result::Result::Ok(::std::vec::Vec::new());
					}
					if const { #zero_width } {
						reader.charge_zero_width_mut(count)?;
					} else {
						let needed = (|| #min_bytes)()
							.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
						#crate_path::__private::ensure_len_at(reader.rest(), 0, needed)?;
					}
					let mut guard = reader.enter_nested()?;
					let reader = &mut *guard;
					if #target_fixed {
						#(#col_fixed_preceding)*
					} else {
						#(#col_all_fixed)*
						#(#col_variable_preceding)*
					}
					<#target_seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::deserialize_column(
						reader,
						count,
					)
				}
			});
		}
	}

	if accessors.is_empty() {
		return Ok(quote! {});
	}

	let accessor_generics = if options.fixed && options.custom_bounds.is_none() {
		input.generics.clone()
	} else {
		add_accessor_bounds(input, options, parallel_struct_enabled)?
	};
	let (impl_generics, ty_generics, where_clause) =
		accessor_generics.split_for_impl();
	Ok(quote! {
		impl #impl_generics #ident #ty_generics #where_clause {
			#(#accessors)*
		}
	})
}
