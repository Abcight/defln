use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Type};

use crate::attrs::{
	SerializeTypeOptions, field_skip_serialize, serialize_field_options,
};
use crate::bounds::{add_accessor_bounds, fixed_accessor_method_where};

use super::{checked_advance_cursor, field_is_fixed};

fn vis_path_segments(path: &syn::Path) -> Vec<String> {
	path.segments
		.iter()
		.map(|seg| seg.ident.to_string())
		.collect()
}

pub(crate) fn effective_accessor_vis(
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

pub(crate) fn expand_field_accessors_impl(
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

	let crate_path = &options.crate_path;
	let ident = &input.ident;
	let mut field_options = Vec::with_capacity(fields.named.len());
	for field in &fields.named {
		field_options.push(serialize_field_options(field)?);
	}

	let col_is_zero_wire_width_terms: Vec<_> = fields
		.named
		.iter()
		.enumerate()
		.filter(|(i, _)| active_flags[*i])
		.map(|(_, field)| {
			let fty = &field.ty;
			quote! {
				<<#fty as #crate_path::BinSerialize>::SequenceAlgorithm as #crate_path::__private::SequenceColumnExt<#fty>>::IS_ZERO_WIRE_WIDTH
			}
		})
		.collect();
	let col_min_bytes_checks: Vec<_> = fields
		.named
		.iter()
		.enumerate()
		.filter(|(i, _)| active_flags[*i])
		.map(|(_, field)| {
			let fty = &field.ty;
			quote! {
				__bin_min = __bin_min
					.checked_add(
						<<#fty as #crate_path::BinSerialize>::SequenceAlgorithm as #crate_path::__private::SequenceColumnExt<#fty>>::min_column_bytes(count)
							.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?,
					)
					.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
			}
		})
		.collect();

	let mut seen_methods: std::collections::BTreeMap<
		String,
		(proc_macro2::Span, String),
	> = std::collections::BTreeMap::new();
	let mut accessors = Vec::new();
	for (index, field) in fields.named.iter().enumerate() {
		if !active_flags[index] || field_options[index].no_accessor {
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
		let ty = &field.ty;

		if options.fixed {
			let preceding_types: Vec<&Type> = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| active_flags[*i])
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
					let offset = const {
						0usize #(.checked_add(#preceding_sizes).expect("fixed binary offset overflows usize"))*
					};
					let size = const { #target_size };
					#crate_path::__private::ensure_len_at(bytes, offset, size)?;
					<#ty as #crate_path::FixedWidth>::decode_region(&bytes[offset..offset + size])
				}
			});
		} else {
			let target_fixed = field_is_fixed(crate_path, ty);
			let fixed_preceding = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, field)| {
					let preceding_ty = &field.ty;
					let preceding_fixed = field_is_fixed(crate_path, preceding_ty);
					let advance = checked_advance_cursor(crate_path, preceding_ty);
					quote! {
						if #preceding_fixed {
							#advance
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
					let preceding_fixed = field_is_fixed(crate_path, preceding_ty);
					let advance = checked_advance_cursor(crate_path, preceding_ty);
					quote! {
						if #preceding_fixed {
							#advance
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
					let preceding_fixed = field_is_fixed(crate_path, preceding_ty);
					let advance = checked_advance_cursor(crate_path, preceding_ty);
					quote! {
						if !#preceding_fixed {
							#advance
						}
					}
				});
			let col_method = format_ident!(
				"deserialize_column_{accessor_suffix}",
				span = accessor_span
			);
			check_collision(col_method.to_string(), accessor_span)?;
			let make_col_advance = |pred: bool, limit: usize| {
				fields
					.named
					.iter()
					.enumerate()
					.take(limit)
					.filter(|(i, _)| active_flags[*i])
					.map(move |(_, field)| {
						let preceding_ty = &field.ty;
						let preceding_fixed = field_is_fixed(crate_path, preceding_ty);
						let cond = if pred {
							preceding_fixed
						} else {
							quote! { !#preceding_fixed }
						};
						let seq_alg = quote! { <#preceding_ty as #crate_path::BinSerialize>::SequenceAlgorithm };
						quote! {
							if #cond {
								let __bin_len = <#seq_alg as #crate_path::__private::SequenceColumnExt<#preceding_ty>>::column_serialized_len_at(
									bytes, cursor, count,
								)?;
								cursor = cursor
									.checked_add(__bin_len)
									.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
							}
						}
					})
			};
			let col_fixed_preceding = make_col_advance(true, index);
			let col_all_fixed = make_col_advance(true, fields.named.len());
			let col_variable_preceding = make_col_advance(false, index);
			let target_seq_alg =
				quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
			accessors.push(quote! {
				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #method(bytes: &[u8]) -> #crate_path::BinResult<#ty> {
					let mut cursor = 0usize;
					if #target_fixed {
						#(#fixed_preceding)*
					} else {
						#(#all_fixed)*
						#(#variable_preceding)*
					}
					let mut reader = #crate_path::BinReader::new(bytes);
					reader.skip(cursor)?;
					<#ty as #crate_path::BinSerialize>::deserialize(&mut reader)
				}

				#[allow(dead_code, unused_mut, non_snake_case)]
				#vis fn #col_method(bytes: &[u8]) -> #crate_path::BinResult<::std::vec::Vec<#ty>> {
					let (count, prefix_len) =
						#crate_path::__private::read_len_at_with_prefix_len(bytes, 0)?;
					if count == 0 {
						return ::std::result::Result::Ok(::std::vec::Vec::new());
					}
					if const { true #(&& #col_is_zero_wire_width_terms)* } {
						#crate_path::__private::ensure_collection_len::<Self>(
							count,
							0,
							#crate_path::WireWidth::Zero,
							0,
						)?;
					} else {
						let mut __bin_min = 0usize;
						#(#col_min_bytes_checks)*
						let __bin_rem = bytes.len().saturating_sub(prefix_len);
						if __bin_min > __bin_rem {
							return ::std::result::Result::Err(
								#crate_path::BinError::UnexpectedEof {
									needed: __bin_min,
									remaining: __bin_rem,
								},
							);
						}
					}
					let mut cursor = prefix_len;
					if #target_fixed {
						#(#col_fixed_preceding)*
					} else {
						#(#col_all_fixed)*
						#(#col_variable_preceding)*
					}
					let mut reader = #crate_path::BinReader::new(bytes);
					reader.skip(cursor)?;
					<#target_seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::deserialize_column(
						&mut reader,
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
