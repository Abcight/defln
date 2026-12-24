use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Type};

use crate::attrs::{SerializeTypeOptions, serialize_field_options};
use crate::bounds::{add_accessor_bounds, fixed_accessor_method_where};

use super::columnar_struct::{fields_zero_width, min_column_bytes_expr};
use super::field_is_fixed;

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
	let active_fields: Vec<(usize, &Type)> = fields
		.named
		.iter()
		.enumerate()
		.filter(|(i, _)| !field_options[*i].skip)
		.map(|(i, field)| (i, &field.ty))
		.collect();
	let use_fixed_offset_table =
		options.fixed && input.generics.type_params().next().is_none();

	let mut seen_methods: std::collections::BTreeMap<
		String,
		(proc_macro2::Span, String),
	> = std::collections::BTreeMap::new();
	let mut accessors = Vec::new();
	let mut active_pos = 0usize;
	for (index, field) in fields.named.iter().enumerate() {
		if field_options[index].skip {
			continue;
		}
		let current_active_pos = active_pos;
		active_pos += 1;
		if field_options[index].no_accessor {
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
			let target_size = quote! { <#ty as #crate_path::FixedWidth>::WIDTH };
			let (offset_expr, method_where) = if use_fixed_offset_table {
				(
					quote! { Self::__BIN_FIXED_OFFSETS[#current_active_pos] },
					quote! {},
				)
			} else {
				let preceding_types: Vec<&Type> = active_fields
					.iter()
					.take(current_active_pos)
					.map(|(_, ty)| *ty)
					.collect();
				let preceding_sizes: Vec<_> = preceding_types
					.iter()
					.map(|t| quote! { <#t as #crate_path::FixedWidth>::WIDTH })
					.collect();
				let mut bound_types = preceding_types;
				bound_types.push(ty);
				let method_where = fixed_accessor_method_where(
					&input.generics,
					options,
					&bound_types,
				);
				(
					quote! {
						0usize #(.checked_add(#preceding_sizes).expect("fixed binary offset overflows usize"))*
					},
					method_where,
				)
			};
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
					let offset = const { #offset_expr };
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
					Self::__bin_seek_field::<#index>(&mut reader, #target_fixed)?;
					<#ty as #crate_path::BinSerialize>::deserialize(&mut reader)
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
					let count = Self::__bin_prepare_column(&mut reader)?;
					if count == 0 {
						return ::std::result::Result::Ok(::std::vec::Vec::new());
					}
					let mut guard = reader.enter_nested()?;
					Self::__bin_seek_column::<#index>(&mut guard, count, #target_fixed)?;
					<#target_seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::deserialize_column(
						&mut guard,
						count,
					)
				}
			});
		}
	}

	if accessors.is_empty() {
		return Ok(quote! {});
	}

	let helpers = if use_fixed_offset_table {
		let active_count = active_fields.len();
		let offset_steps = active_fields.iter().enumerate().map(|(pos, (_, ty))| {
			quote! {
				__bin_offsets[#pos] = __bin_pos;
				__bin_pos = __bin_pos
					.checked_add(<#ty as #crate_path::FixedWidth>::WIDTH)
					.expect("fixed binary offset overflows usize");
			}
		});
		quote! {
			#[allow(dead_code)]
			const __BIN_FIXED_OFFSETS: [usize; #active_count] = {
				let mut __bin_offsets = [0usize; #active_count];
				let mut __bin_pos = 0usize;
				#(#offset_steps)*
				__bin_offsets
			};
		}
	} else if !options.fixed {
		let zero_width =
			fields_zero_width(crate_path, active_fields.iter().map(|(_, ty)| *ty));
		let min_bytes = min_column_bytes_expr(
			crate_path,
			active_fields.iter().map(|(_, ty)| *ty),
		);
		let fixed_field_skips = active_fields.iter().map(|(idx, ty)| {
			let is_fixed = field_is_fixed(crate_path, ty);
			quote! {
				if (!target_fixed || #idx < __BIN_TARGET) && #is_fixed {
					<#ty as #crate_path::BinSerialize>::skip(reader)?;
				}
			}
		});
		let var_field_skips = active_fields.iter().map(|(idx, ty)| {
			let is_fixed = field_is_fixed(crate_path, ty);
			quote! {
				if #idx < __BIN_TARGET && !#is_fixed {
					<#ty as #crate_path::BinSerialize>::skip(reader)?;
				}
			}
		});
		let fixed_col_skips = active_fields.iter().map(|(idx, ty)| {
			let is_fixed = field_is_fixed(crate_path, ty);
			let seq_alg =
				quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
			quote! {
				if (!target_fixed || #idx < __BIN_TARGET) && #is_fixed {
					<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::skip_column(
						reader,
						count,
					)?;
				}
			}
		});
		let var_col_skips = active_fields.iter().map(|(idx, ty)| {
			let is_fixed = field_is_fixed(crate_path, ty);
			let seq_alg =
				quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
			quote! {
				if #idx < __BIN_TARGET && !#is_fixed {
					<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::skip_column(
						reader,
						count,
					)?;
				}
			}
		});
		quote! {
			#[inline(always)]
			#[allow(dead_code, unused_variables, unused_mut)]
			fn __bin_seek_field<const __BIN_TARGET: usize>(
				reader: &mut #crate_path::BinReader<'_>,
				target_fixed: bool,
			) -> #crate_path::BinResult<()> {
				#(#fixed_field_skips)*
				if !target_fixed {
					#(#var_field_skips)*
				}
				::std::result::Result::Ok(())
			}

			#[inline]
			#[allow(dead_code, unused_variables, unused_mut)]
			fn __bin_prepare_column(
				reader: &mut #crate_path::BinReader<'_>,
			) -> #crate_path::BinResult<usize> {
				let count = #crate_path::__private::read_len(reader)?;
				if count == 0 {
					return ::std::result::Result::Ok(0);
				}
				if const { #zero_width } {
					reader.charge_zero_width_mut(count)?;
				} else {
					let needed = (|| #min_bytes)()
						.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
					#crate_path::__private::ensure_len_at(reader.rest(), 0, needed)?;
				}
				::std::result::Result::Ok(count)
			}

			#[inline(always)]
			#[allow(dead_code, unused_variables, unused_mut)]
			fn __bin_seek_column<const __BIN_TARGET: usize>(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
				target_fixed: bool,
			) -> #crate_path::BinResult<()> {
				#(#fixed_col_skips)*
				if !target_fixed {
					#(#var_col_skips)*
				}
				::std::result::Result::Ok(())
			}
		}
	} else {
		quote! {}
	};

	let accessor_generics = if options.fixed && options.custom_bounds.is_none() {
		input.generics.clone()
	} else {
		add_accessor_bounds(input, options, parallel_struct_enabled)?
	};
	let (impl_generics, ty_generics, where_clause) =
		accessor_generics.split_for_impl();
	Ok(quote! {
		impl #impl_generics #ident #ty_generics #where_clause {
			#helpers
			#(#accessors)*
		}
	})
}
