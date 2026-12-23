use std::collections::HashSet;

use quote::{format_ident, quote};
use syn::{Fields, Path};

use crate::attrs::reject_enum_field_attrs;

use super::{SerializeMethods, checked_advance_cursor, deserialize_field_expr};

pub(crate) fn expand_enum_serialize(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	data: &syn::DataEnum,
	debug_print: bool,
) -> syn::Result<SerializeMethods> {
	let mut serialize_arms = Vec::new();
	let mut len_arms = Vec::new();
	let mut len_at_arms = Vec::new();
	let mut deserialize_arms = Vec::new();
	let mut deserialize_par_arms = Vec::new();
	let mut next_tag = Some(0u32);
	let mut seen_tags = HashSet::new();
	let mut variant_tags = Vec::with_capacity(data.variants.len());

	for variant in &data.variants {
		reject_enum_field_attrs(variant, "bin_serialize")?;
		let variant_ident = &variant.ident;
		let tag = next_variant_tag(variant, &mut next_tag, &mut seen_tags)?;
		variant_tags.push(tag);
		let tag_u64 = u64::from(tag);

		match &variant.fields {
			Fields::Named(_) | Fields::Unnamed(_) => {
				let is_named = matches!(variant.fields, Fields::Named(_));
				let fields_vec: Vec<&syn::Field> = variant.fields.iter().collect();
				let bindings: Vec<_> = (0..fields_vec.len())
					.map(|idx| format_ident!("__bin_field_{idx}"))
					.collect();
				let pat_inner: Vec<_> = fields_vec
					.iter()
					.zip(&bindings)
					.map(|(field, binding)| {
						if let Some(name) = &field.ident {
							quote! { #name: #binding }
						} else {
							quote! { #binding }
						}
					})
					.collect();
				let variant_pat = if is_named {
					quote! { #type_ident::#variant_ident { #(#pat_inner,)* } }
				} else {
					quote! { #type_ident::#variant_ident(#(#pat_inner,)*) }
				};
				let serialize_fields = bindings.iter().map(|binding| {
					quote! { #crate_path::BinSerialize::serialize(#binding, buffer); }
				});
				let len_fields = bindings.iter().map(|binding| {
					quote! { + #crate_path::BinSerialize::serialized_len(#binding) }
				});
				let len_at_fields = fields_vec
					.iter()
					.map(|field| checked_advance_cursor(crate_path, &field.ty));
				let make_deser = |parallel: bool| -> proc_macro2::TokenStream {
					let inits: Vec<_> = fields_vec
						.iter()
						.enumerate()
						.map(|(idx, field)| {
							let label = field
								.ident
								.as_ref()
								.map_or_else(|| idx.to_string(), ToString::to_string);
							let field_name = format!("{variant_ident}::{label}");
							let value = deserialize_field_expr(
								crate_path,
								type_ident,
								quote! { #field_name },
								&field.ty,
								quote! { reader },
								parallel,
								debug_print,
							);
							if let Some(name) = &field.ident {
								quote! { #name: #value }
							} else {
								value
							}
						})
						.collect();
					if is_named {
						quote! { #type_ident::#variant_ident { #(#inits,)* } }
					} else {
						quote! { #type_ident::#variant_ident(#(#inits,)*) }
					}
				};
				let deser_expr = make_deser(false);
				let deser_par_expr = make_deser(true);

				serialize_arms.push(quote! {
					#variant_pat => {
						#crate_path::__private::write_varint_u64(buffer, #tag_u64);
						#(#serialize_fields)*
					}
				});
				len_arms.push(quote! {
					#variant_pat => {
						#crate_path::__private::serialized_varint_u64_len(#tag_u64) #(#len_fields)*
					}
				});
				len_at_arms.push(quote! {
					#tag => {
						let mut cursor = offset
							.checked_add(__bin_tag_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
						#(#len_at_fields)*
						::std::result::Result::Ok(cursor - offset)
					}
				});
				deserialize_arms
					.push(quote! { #tag => ::std::result::Result::Ok(#deser_expr) });
				deserialize_par_arms.push(
					quote! { #tag => ::std::result::Result::Ok(#deser_par_expr) },
				);
			}
			Fields::Unit => {
				serialize_arms.push(quote! {
					#type_ident::#variant_ident => {
						#crate_path::__private::write_varint_u64(buffer, #tag_u64);
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident => #crate_path::__private::serialized_varint_u64_len(#tag_u64)
				});
				len_at_arms.push(quote! {
					#tag => ::std::result::Result::Ok(__bin_tag_len)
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

	let all_unit = !data.variants.is_empty()
		&& data
			.variants
			.iter()
			.all(|variant| matches!(variant.fields, Fields::Unit));

	let (sequence_algorithm, extra_impls) = if all_unit {
		let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
		let max_tag = variant_tags.iter().copied().max().unwrap_or(0);
		let all_tags_1byte = max_tag <= 63;
		let dense_tags = (variant_tags.len() as u64) == (u64::from(max_tag) + 1);
		let to_wire_arms: Vec<_> = data
			.variants
			.iter()
			.zip(&variant_tags)
			.map(|(variant, &tag)| {
				let v_ident = &variant.ident;
				quote! { #type_ident::#v_ident => #tag }
			})
			.collect();
		let from_wire_arms: Vec<_> = data
			.variants
			.iter()
			.zip(&variant_tags)
			.map(|(variant, &tag)| {
				let v_ident = &variant.ident;
				quote! { #tag => ::std::option::Option::Some(#type_ident::#v_ident) }
			})
			.collect();
		(
			quote! { #crate_path::__private::UnitEnumSequenceAlgorithm },
			quote! {
				impl #impl_generics #crate_path::__private::UnitEnumColumn for #type_ident #ty_generics #where_clause {
					const ALL_TAGS_1BYTE: bool = #all_tags_1byte;
					const MAX_TAG: u32 = #max_tag;
					const DENSE_TAGS: bool = #dense_tags;

					#[inline(always)]
					fn to_wire_tag(&self) -> u32 {
						match self {
							#(#to_wire_arms,)*
						}
					}

					#[inline(always)]
					fn from_wire_tag(tag: u32) -> ::std::option::Option<Self> {
						match tag {
							#(#from_wire_arms,)*
							_ => ::std::option::Option::None,
						}
					}
				}
			},
		)
	} else {
		(
			quote! { #crate_path::__private::ColumnarSequenceAlgorithm },
			expand_enum_columnar(
				crate_path,
				type_ident,
				generics,
				data,
				&variant_tags,
			),
		)
	};

	Ok(SerializeMethods {
		sequence_algorithm,
		wire_width: quote! { #crate_path::WireWidth::Variable },
		serialize: quote! {
			match self {
				#(#serialize_arms,)*
			}
		},
		serialized_len: quote! {
			match self {
				#(#len_arms,)*
			}
		},
		serialized_len_at: quote! {
			let (tag, __bin_tag_len) =
				#crate_path::__private::read_varint_u32_at_with_prefix_len(bytes, offset)?;
			match tag {
				#(#len_at_arms,)*
				other => ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		deserialize: quote! {
			let tag = #crate_path::__private::read_varint_u32(reader)?;
			match tag {
				#(#deserialize_arms,)*
				other => ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		deserialize_par: quote! {
			let tag = #crate_path::__private::read_varint_u32(reader)?;
			match tag {
				#(#deserialize_par_arms,)*
				other => ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		extra_impls,
	})
}

fn enum_variant_field_pattern(
	type_ident: &syn::Ident,
	variant: &syn::Variant,
	field_idx: usize,
) -> proc_macro2::TokenStream {
	let variant_ident = &variant.ident;
	match &variant.fields {
		Fields::Named(named) => {
			let field_ident = named.named[field_idx]
				.ident
				.as_ref()
				.expect("named enum field");
			quote! { #type_ident::#variant_ident { #field_ident: __bin_val, .. } }
		}
		Fields::Unnamed(unnamed) => {
			let total = unnamed.unnamed.len();
			let before = (0..field_idx).map(|_| quote! { _ });
			let after = (field_idx + 1..total).map(|_| quote! { _ });
			quote! { #type_ident::#variant_ident(#(#before,)* __bin_val, #(#after,)*) }
		}
		Fields::Unit => unreachable!("unit variant has no fields"),
	}
}

fn enum_variant_wild_pattern(
	type_ident: &syn::Ident,
	variant: &syn::Variant,
) -> proc_macro2::TokenStream {
	let variant_ident = &variant.ident;
	match &variant.fields {
		Fields::Named(_) => quote! { #type_ident::#variant_ident { .. } },
		Fields::Unnamed(_) => quote! { #type_ident::#variant_ident(..) },
		Fields::Unit => quote! { #type_ident::#variant_ident },
	}
}

fn expand_enum_columnar(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	data: &syn::DataEnum,
	variant_tags: &[u32],
) -> proc_macro2::TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let variant_count = data.variants.len();

	if variant_count == 0 {
		return expand_empty_enum_columnar(crate_path, type_ident, generics);
	}

	let all_tags_1byte = variant_tags.iter().all(|&t| t <= 63);
	let tags_are_identity = variant_tags
		.iter()
		.enumerate()
		.all(|(i, &t)| i as u32 == t);

	let item_to_vidx_and_tag_arms: Vec<_> = data
		.variants
		.iter()
		.enumerate()
		.zip(variant_tags)
		.map(|((v_idx, variant), &wire_tag)| {
			let pat = enum_variant_wild_pattern(type_ident, variant);
			quote! { #pat => (#v_idx, #wire_tag) }
		})
		.collect();

	let wire_tag_to_vidx_arms: Vec<_> = variant_tags
		.iter()
		.enumerate()
		.map(|(v_idx, &wire_tag)| {
			quote! { #wire_tag => #v_idx }
		})
		.collect();

	let map_wire_tag_expr = |tag_expr: proc_macro2::TokenStream| {
		if tags_are_identity {
			quote! {
				{
					let __bin_t: u32 = #tag_expr;
					let __bin_idx = __bin_t as usize;
					if __bin_idx >= #variant_count {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: __bin_t,
						});
					}
					__bin_idx
				}
			}
		} else {
			quote! {
				match #tag_expr {
					#(#wire_tag_to_vidx_arms,)*
					__bin_other => return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
						type_name: ::std::any::type_name::<Self>(),
						tag: __bin_other,
					}),
				}
			}
		}
	};

	let map_1byte_tag = map_wire_tag_expr(quote! { u32::from(__bin_b) });
	let map_varint_tag = map_wire_tag_expr(quote! { __bin_tag_u32 });

	let (
		tag_serialize,
		tag_len_tally_and_expr,
		tag_read_and_tally,
		tag_at_and_tally,
		tag_elem_and_rank,
		tag_reconstruct_loop_head,
		tag_reconstruct_vidx,
	) = if all_tags_1byte {
		let max_tag_u8 = variant_tags.iter().copied().max().unwrap_or(0) as u8;
		let validate_1byte_error = quote! {
			let mut __bin_err_reader = #crate_path::BinReader::new(__bin_err_slice);
			for _ in 0..count {
				let __bin_tag_u32 = #crate_path::__private::read_varint_u32(&mut __bin_err_reader)?;
				let _ = #map_varint_tag;
			}
			return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
				type_name: ::std::any::type_name::<Self>(),
				tag: #max_tag_u8 as u32 + 1,
			});
		};
		let tally_1byte = if tags_are_identity {
			quote! {
				let mut __bin_counts = [0usize; #variant_count];
				for &__bin_b in __bin_tag_bytes {
					if __bin_b >= #variant_count as u8 {
						#validate_1byte_error
					}
					__bin_counts[usize::from(__bin_b)] += 1;
				}
			}
		} else {
			quote! {
				let mut __bin_counts = [0usize; #variant_count];
				for &__bin_b in __bin_tag_bytes {
					if __bin_b >= 0x40 {
						#validate_1byte_error
					}
					let __bin_idx = #map_1byte_tag;
					__bin_counts[__bin_idx] += 1;
				}
			}
		};
		let recon_vidx = if tags_are_identity {
			quote! { usize::from(__bin_b) }
		} else {
			quote! { #map_1byte_tag }
		};
		(
			quote! {
				buffer.reserve(__bin_count);
				for __bin_item in __bin_iter.clone() {
					let (__bin_idx, __bin_wire_tag) = match __bin_item { #(#item_to_vidx_and_tag_arms,)* };
					__bin_counts[__bin_idx] += 1;
					buffer.push(__bin_wire_tag as u8);
				}
			},
			quote! {
				let mut __bin_counts = [0usize; #variant_count];
				for __bin_item in __bin_iter.clone() {
					let (__bin_idx, _) = match __bin_item { #(#item_to_vidx_and_tag_arms,)* };
					__bin_counts[__bin_idx] += 1;
				}
				let mut __bin_total: usize = __bin_count;
			},
			quote! {
				let __bin_err_slice = reader.rest();
				let __bin_tag_bytes = reader.read_exact(count)?;
				#tally_1byte
			},
			quote! {
				#crate_path::__private::ensure_len_at(bytes, offset, count)?;
				let __bin_err_slice = &bytes[offset..];
				let __bin_tag_bytes = &bytes[offset..offset + count];
				#tally_1byte
				let mut __bin_cursor = offset
					.checked_add(count)
					.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
			},
			quote! {
				#crate_path::__private::ensure_len_at(bytes, offset, count)?;
				let __bin_err_slice = &bytes[offset..];
				let __bin_tag_bytes = &bytes[offset..offset + count];
				let mut __bin_counts = [0usize; #variant_count];
				let mut __bin_target_tag = 0usize;
				let mut __bin_target_rank = 0usize;
				for (__bin_i, &__bin_b) in __bin_tag_bytes.iter().enumerate() {
					if __bin_b >= 0x40 {
						#validate_1byte_error
					}
					let __bin_idx = #map_1byte_tag;
					if __bin_i == index {
						__bin_target_tag = __bin_idx;
						__bin_target_rank = __bin_counts[__bin_idx];
					}
					__bin_counts[__bin_idx] += 1;
				}
				let mut __bin_cursor = offset
					.checked_add(count)
					.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
			},
			quote! { for &__bin_b in __bin_tag_bytes },
			recon_vidx,
		)
	} else {
		(
			quote! {
				buffer.reserve(__bin_count);
				for __bin_item in __bin_iter.clone() {
					let (__bin_idx, __bin_wire_tag) = match __bin_item { #(#item_to_vidx_and_tag_arms,)* };
					__bin_counts[__bin_idx] += 1;
					#crate_path::__private::write_varint_u64(buffer, u64::from(__bin_wire_tag));
				}
			},
			quote! {
				let mut __bin_counts = [0usize; #variant_count];
				let mut __bin_total: usize = 0;
				for __bin_item in __bin_iter.clone() {
					let (__bin_idx, __bin_wire_tag) = match __bin_item { #(#item_to_vidx_and_tag_arms,)* };
					__bin_counts[__bin_idx] += 1;
					__bin_total += #crate_path::__private::serialized_varint_u64_len(u64::from(__bin_wire_tag));
				}
			},
			quote! {
				let __bin_start_rest = reader.rest();
				let mut __bin_counts = [0usize; #variant_count];
				for _ in 0..count {
					let __bin_tag_u32 = #crate_path::__private::read_varint_u32(reader)?;
					let __bin_idx = #map_varint_tag;
					__bin_counts[__bin_idx] += 1;
				}
				let __bin_tag_bytes = &__bin_start_rest[..__bin_start_rest.len() - reader.remaining()];
				let mut __bin_tag_reader = #crate_path::BinReader::new(__bin_tag_bytes);
			},
			quote! {
				#crate_path::__private::ensure_len_at(bytes, offset, count)?;
				let mut __bin_cursor = offset;
				let mut __bin_counts = [0usize; #variant_count];
				for _ in 0..count {
					let (__bin_tag_u32, __bin_plen) =
						#crate_path::__private::read_varint_u32_at_with_prefix_len(bytes, __bin_cursor)?;
					let __bin_idx = #map_varint_tag;
					__bin_counts[__bin_idx] += 1;
					__bin_cursor = __bin_cursor
						.checked_add(__bin_plen)
						.ok_or(#crate_path::BinError::LengthOverflow(__bin_plen as u64))?;
				}
			},
			quote! {
				#crate_path::__private::ensure_len_at(bytes, offset, count)?;
				let mut __bin_cursor = offset;
				let mut __bin_counts = [0usize; #variant_count];
				let mut __bin_target_tag = 0usize;
				let mut __bin_target_rank = 0usize;
				for __bin_i in 0..count {
					let (__bin_tag_u32, __bin_plen) =
						#crate_path::__private::read_varint_u32_at_with_prefix_len(bytes, __bin_cursor)?;
					let __bin_idx = #map_varint_tag;
					if __bin_i == index {
						__bin_target_tag = __bin_idx;
						__bin_target_rank = __bin_counts[__bin_idx];
					}
					__bin_counts[__bin_idx] += 1;
					__bin_cursor = __bin_cursor
						.checked_add(__bin_plen)
						.ok_or(#crate_path::BinError::LengthOverflow(__bin_plen as u64))?;
				}
			},
			quote! { for _ in 0..count },
			quote! {
				{
					let __bin_tag_u32 = #crate_path::__private::read_varint_u32(&mut __bin_tag_reader)?;
					#map_varint_tag
				}
			},
		)
	};

	let mut variant_ser_blocks = Vec::new();
	let mut variant_len_blocks = Vec::new();
	let mut variant_len_at_blocks = Vec::new();
	let mut variant_deser_blocks = Vec::new();
	let mut variant_deser_par_blocks = Vec::new();
	let mut range_fields = Vec::new();
	let mut reconstruct_arms = Vec::new();
	let mut elem_blocks = Vec::new();

	// Zero-alloc direct-scatter pieces (when every variant field is byte-aligned direct).
	let mut direct_field_checks = Vec::new();
	let mut direct_measure_decls = Vec::new();
	let mut direct_measure_ifs = Vec::new();
	let mut direct_len_decls = Vec::new();
	let mut direct_writer_inits = Vec::new();
	let mut direct_scatter_arms = Vec::new();
	let mut direct_writer_finishes = Vec::new();

	for (v_idx, variant) in data.variants.iter().enumerate() {
		let variant_ident = &variant.ident;
		let wire_tag = variant_tags[v_idx];
		let direct_write_tag = if all_tags_1byte {
			let tag_u8 = wire_tag as u8;
			quote! { __bin_tag_writer.write_u8(#tag_u8); }
		} else {
			let tag_usize = wire_tag as usize;
			quote! { __bin_tag_writer.write_quic_len(#tag_usize); }
		};

		match &variant.fields {
			Fields::Unit => {
				direct_scatter_arms.push(quote! {
					#type_ident::#variant_ident => {
						#direct_write_tag
					}
				});
				reconstruct_arms.push(quote! {
					#v_idx => #type_ident::#variant_ident
				});
				elem_blocks.push(quote! {
					if __bin_target_tag == #v_idx {
						return ::std::result::Result::Ok(#type_ident::#variant_ident);
					}
				});
			}
			Fields::Named(_) | Fields::Unnamed(_) => {
				let is_named = matches!(variant.fields, Fields::Named(_));
				let mut field_ser = Vec::new();
				let mut field_len = Vec::new();
				let mut field_len_at = Vec::new();
				let mut field_deser = Vec::new();
				let mut field_deser_par = Vec::new();
				let mut field_reconstruct = Vec::new();
				let mut field_elem_decode = Vec::new();
				let mut elem_inits = Vec::new();
				let mut direct_pat_fields = Vec::new();
				let mut direct_variant_needs_measure = Vec::new();
				let mut direct_measure_steps = Vec::new();
				let mut direct_write_steps = Vec::new();

				let field_count = variant.fields.len();
				for (f_idx, field) in variant.fields.iter().enumerate() {
					let ty = &field.ty;
					let seq_alg = quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
					let direct_ty = quote! {
						<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::Direct
					};
					let pat = enum_variant_field_pattern(type_ident, variant, f_idx);
					let col_iter = format_ident!("__bin_v{v_idx}_f{f_idx}");
					let elem_var = format_ident!("__bin_elem_v{v_idx}_f{f_idx}");
					let f_bind = format_ident!("__bin_f{f_idx}");
					let m_ident = format_ident!("__bin_m_v{v_idx}_f{f_idx}");
					let dlen_ident = format_ident!("__bin_dlen_v{v_idx}_f{f_idx}");
					let w_ident = format_ident!("__bin_w_v{v_idx}_f{f_idx}");

					direct_field_checks.push(quote! {
						&& <#direct_ty as #crate_path::__private::DirectEncode<#ty>>::LAYOUT.byte_aligned()
					});
					direct_variant_needs_measure.push(quote! {
						|| <#direct_ty as #crate_path::__private::DirectEncode<#ty>>::LAYOUT.needs_measure()
					});
					direct_measure_decls.push(quote! {
						let mut #m_ident = <#direct_ty as ::std::default::Default>::default();
					});
					let bind_pat = if let Some(f_ident) = &field.ident {
						quote! { #f_ident: #f_bind }
					} else {
						quote! { #f_bind }
					};
					direct_pat_fields.push(bind_pat);
					direct_measure_steps.push(quote! {
						if <#direct_ty as #crate_path::__private::DirectEncode<#ty>>::LAYOUT.needs_measure() {
							#crate_path::__private::DirectEncode::<#ty>::measure(
								&mut #m_ident,
								#f_bind,
							);
						}
					});
					direct_len_decls.push(quote! {
						let #dlen_ident = if __bin_counts[#v_idx] > 0 {
							let __bin_l = #crate_path::__private::DirectEncode::<#ty>::measured_len(
								&#m_ident,
								__bin_counts[#v_idx],
							);
							__bin_total += __bin_l;
							__bin_l
						} else {
							0usize
						};
					});
					direct_writer_inits.push(quote! {
						let mut #w_ident = if __bin_counts[#v_idx] > 0 {
							let __bin_col_dst = __bin_region.take_prefix(#dlen_ident);
							#crate_path::__private::DirectEncode::<#ty>::init_writer(
								&#m_ident,
								__bin_col_dst,
								__bin_counts[#v_idx],
							)
						} else {
							<<#direct_ty as #crate_path::__private::DirectEncode<#ty>>::Writer<'_> as ::std::default::Default>::default()
						};
					});
					direct_write_steps.push(quote! {
						<#direct_ty as #crate_path::__private::DirectEncode<#ty>>::write_one(
							&mut #w_ident,
							#f_bind,
						);
					});
					direct_writer_finishes.push(quote! {
						#crate_path::__private::Finish::finish(#w_ident);
					});

					field_ser.push(quote! {
						<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::serialize_column(
							__bin_iter.clone().filter_map(|__bin_item| match __bin_item {
								#pat => ::std::option::Option::Some(__bin_val),
								_ => ::std::option::Option::None,
							}),
							__bin_vcount,
							buffer,
						);
					});
					field_len.push(quote! {
						__bin_total += <#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::column_serialized_len(
							__bin_iter.clone().filter_map(|__bin_item| match __bin_item {
								#pat => ::std::option::Option::Some(__bin_val),
								_ => ::std::option::Option::None,
							}),
							__bin_vcount,
						);
					});
					field_len_at.push(quote! {
						let __bin_len = <#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::column_serialized_len_at(
							bytes, __bin_cursor, __bin_vcount,
						)?;
						__bin_cursor = __bin_cursor
							.checked_add(__bin_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
					});
					let make_field_deser = |method: proc_macro2::TokenStream| {
						quote! {
							let mut #col_iter = if __bin_counts[#v_idx] > 0 {
								<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::#method(
									reader, __bin_counts[#v_idx],
								)?
							} else {
								::std::vec::Vec::new()
							}
							.into_iter();
						}
					};
					range_fields.push(quote! {
						let mut #col_iter =
							<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::read_column_range(
								reader, __bin_counts[#v_idx], __bin_ranges[#v_idx].clone(),
							)?.into_iter();
					});
					field_deser.push(make_field_deser(quote! { deserialize_column }));
					field_deser_par
						.push(make_field_deser(quote! { deserialize_column_par }));
					let next_val = quote! {
						#col_iter.next().ok_or(#crate_path::BinError::UnexpectedEof {
							needed: 1,
							remaining: 0,
						})?
					};
					if let Some(f_ident) = &field.ident {
						field_reconstruct.push(quote! { #f_ident: #next_val });
						elem_inits.push(quote! { #f_ident: #elem_var });
					} else {
						field_reconstruct.push(next_val);
						elem_inits.push(quote! { #elem_var });
					}
					if f_idx + 1 < field_count {
						field_elem_decode.push(quote! {
							let (#elem_var, __bin_len) =
								<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::deserialize_column_element_with_len(
									bytes, __bin_cursor, __bin_vcount, __bin_target_rank,
								)?;
							__bin_cursor = __bin_cursor
								.checked_add(__bin_len)
								.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
						});
					} else {
						// Final field of the target variant: no need to advance `__bin_cursor`.
						field_elem_decode.push(quote! {
							let #elem_var = <#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::deserialize_column_element(
								bytes, __bin_cursor, __bin_vcount, __bin_target_rank,
							)?;
						});
					}
				}

				let wrap_variant = |items: &[proc_macro2::TokenStream]| {
					if is_named {
						quote! { #type_ident::#variant_ident { #(#items,)* } }
					} else {
						quote! { #type_ident::#variant_ident(#(#items,)*) }
					}
				};
				let direct_pat = wrap_variant(&direct_pat_fields);
				let reconstruct_expr = wrap_variant(&field_reconstruct);
				let elem_expr = wrap_variant(&elem_inits);

				direct_measure_ifs.push(quote! {
					if const { false #(#direct_variant_needs_measure)* } {
						if let #direct_pat = __bin_item {
							#(#direct_measure_steps)*
						}
					}
				});
				direct_scatter_arms.push(quote! {
					#direct_pat => {
						#direct_write_tag
						#(#direct_write_steps)*
					}
				});

				variant_ser_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						#(#field_ser)*
					}
				});
				variant_len_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						#(#field_len)*
					}
				});
				variant_len_at_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						#(#field_len_at)*
					}
				});
				variant_deser_blocks.push(quote! { #(#field_deser)* });
				variant_deser_par_blocks.push(quote! { #(#field_deser_par)* });
				reconstruct_arms.push(quote! { #v_idx => #reconstruct_expr });
				elem_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_target_tag == #v_idx {
						#(#field_elem_decode)*
						return ::std::result::Result::Ok(#elem_expr);
					} else if __bin_vcount > 0 {
						#(#field_len_at)*
					}
				});
			}
		}
	}

	let enum_ser_body = quote! {
		let mut __bin_counts = [0usize; #variant_count];
		#tag_serialize
		#(#variant_ser_blocks)*
	};

	let direct_pass1 = if all_tags_1byte {
		quote! {
			for __bin_item in __bin_iter.clone() {
				let (__bin_idx, _) = match __bin_item { #(#item_to_vidx_and_tag_arms,)* };
				__bin_counts[__bin_idx] += 1;
				#(#direct_measure_ifs)*
			}
			let __bin_tag_len: usize = __bin_count;
		}
	} else {
		quote! {
			let mut __bin_tag_len: usize = 0;
			for __bin_item in __bin_iter.clone() {
				let (__bin_idx, __bin_wire_tag) = match __bin_item { #(#item_to_vidx_and_tag_arms,)* };
				__bin_counts[__bin_idx] += 1;
				__bin_tag_len += #crate_path::__private::serialized_varint_u64_len(u64::from(__bin_wire_tag));
				#(#direct_measure_ifs)*
			}
		}
	};

	let make_direct_block = |with_len_prefix: bool| -> proc_macro2::TokenStream {
		let reserve_and_prefix = if with_len_prefix {
			quote! {
				let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count);
				buffer.reserve(__bin_prefix + __bin_total);
				#crate_path::__private::write_len(buffer, __bin_count);
			}
		} else {
			quote! {}
		};
		quote! {
			if const { true #(#direct_field_checks)* } {
				let mut __bin_counts = [0usize; #variant_count];
				#(#direct_measure_decls)*
				#direct_pass1
				let mut __bin_total: usize = __bin_tag_len;
				#(#direct_len_decls)*
				#reserve_and_prefix
				#crate_path::__private::append_reserved_vec(
					buffer,
					__bin_total,
					|mut __bin_region| {
						let mut __bin_tag_writer =
							__bin_region.take_prefix(__bin_tag_len).into_writer();
						#(#direct_writer_inits)*
						for __bin_item in __bin_iter {
							match __bin_item {
								#(#direct_scatter_arms,)*
							}
						}
						__bin_tag_writer.finish();
						#(#direct_writer_finishes)*
					},
				);
				return;
			}
		}
	};

	let direct_slice_with_len = make_direct_block(true);
	let direct_col = make_direct_block(false);

	let make_deser_body = |blocks: &[proc_macro2::TokenStream]| {
		quote! {
			#tag_read_and_tally
			#(#blocks)*
			let mut __bin_out = ::std::vec::Vec::with_capacity(count);
			#tag_reconstruct_loop_head {
				let __bin_tag = #tag_reconstruct_vidx;
				let __bin_val = match __bin_tag {
					#(#reconstruct_arms,)*
					__bin_other => {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: __bin_other as u32,
						});
					}
				};
				__bin_out.push(__bin_val);
			}
			::std::result::Result::Ok(__bin_out)
		}
	};
	let deser_col_body = make_deser_body(&variant_deser_blocks);
	let deser_col_par_body = make_deser_body(&variant_deser_par_blocks);

	quote! {
		#[allow(unused_variables, unused_mut, unreachable_patterns, unreachable_code)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			const HAS_ZERO_WIRE_WIDTH: bool = false;

			#[inline]
			fn min_column_bytes(count: usize) -> ::std::option::Option<usize> {
				::std::option::Option::Some(count)
			}

			fn serialize_slice_with_len(
				values: &[Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				let __bin_count = values.len();
				if __bin_count == 0 {
					#crate_path::__private::write_len(buffer, 0);
					return;
				}
				let __bin_iter = values.iter();
				#direct_slice_with_len
				let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count);
				let __bin_min_needed = __bin_prefix.saturating_add(
					<Self as #crate_path::__private::ColumnarSequence>::min_column_bytes(__bin_count)
						.unwrap_or(usize::MAX),
				);
				if buffer.capacity() - buffer.len() < __bin_min_needed {
					buffer.reserve(
						__bin_prefix.saturating_add(
							<Self as #crate_path::__private::ColumnarSequence>::column_size_hint_slice(values),
						),
					);
				}
				#crate_path::__private::write_len(buffer, __bin_count);
				<Self as #crate_path::__private::ColumnarSequence>::serialize_column_slice(values, buffer);
			}

			fn serialize_column_slice(
				values: &[Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				let __bin_iter = values.iter();
				let __bin_count = values.len();
				#direct_col
				#enum_ser_body
			}

			fn serialize_column_refs(
				values: &[&Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				let __bin_iter = values.iter().copied();
				let __bin_count = values.len();
				#direct_col
				#enum_ser_body
			}

			fn column_serialized_len_slice(values: &[Self]) -> usize {
				let __bin_iter = values.iter();
				let __bin_count = values.len();
				#tag_len_tally_and_expr
				#(#variant_len_blocks)*
				__bin_total
			}

			fn column_serialized_len_refs(values: &[&Self]) -> usize {
				let __bin_iter = values.iter().copied();
				let __bin_count = values.len();
				#tag_len_tally_and_expr
				#(#variant_len_blocks)*
				__bin_total
			}

			fn column_serialized_len_at(
				bytes: &[u8],
				offset: usize,
				count: usize,
			) -> #crate_path::BinResult<usize> {
				#tag_at_and_tally
				#(#variant_len_at_blocks)*
				::std::result::Result::Ok(__bin_cursor - offset)
			}

			fn deserialize_column(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#deser_col_body
			}

			fn deserialize_column_par(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#deser_col_par_body
			}

			fn deserialize_column_range(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
				range: ::std::ops::Range<usize>,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#tag_read_and_tally
				let mut __bin_ranges = [const { 0usize..0usize }; #variant_count];
				let mut __bin_tags = ::std::vec::Vec::with_capacity(range.len());
				let mut __bin_row = 0usize;
				#tag_reconstruct_loop_head {
					if __bin_row == range.end {
						break;
					}
					let __bin_tag = #tag_reconstruct_vidx;
					let bucket = &mut __bin_ranges[__bin_tag];
					if __bin_row < range.start {
						bucket.start += 1;
					} else {
						__bin_tags.push(__bin_tag);
					}
					bucket.end += 1;
					__bin_row += 1;
				}
				#(#range_fields)*
				let mut __bin_out = ::std::vec::Vec::with_capacity(range.len());
				for __bin_tag in __bin_tags {
					__bin_out.push(match __bin_tag {
						#(#reconstruct_arms,)*
						__bin_other => return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: __bin_other as u32,
						}),
					});
				}
				::std::result::Result::Ok(__bin_out)
			}

			fn deserialize_column_element(
				bytes: &[u8],
				offset: usize,
				count: usize,
				index: usize,
			) -> #crate_path::BinResult<Self> {
				#tag_elem_and_rank
				#(#elem_blocks)*
				::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: __bin_target_tag as u32,
				})
			}
		}
	}
}

fn expand_empty_enum_columnar(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
) -> proc_macro2::TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			fn serialize_column_slice(
				_values: &[Self],
				_buffer: &mut ::std::vec::Vec<u8>,
			) {}
			fn serialize_column_refs(
				_values: &[&Self],
				_buffer: &mut ::std::vec::Vec<u8>,
			) {}
			fn column_serialized_len_slice(_values: &[Self]) -> usize {
				0
			}
			fn column_serialized_len_refs(_values: &[&Self]) -> usize {
				0
			}
			fn column_serialized_len_at(
				_bytes: &[u8],
				_offset: usize,
				count: usize,
			) -> #crate_path::BinResult<usize> {
				if count == 0 {
					::std::result::Result::Ok(0)
				} else {
					::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
						type_name: ::std::any::type_name::<Self>(),
						tag: 0,
					})
				}
			}
			fn deserialize_column(
				_reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				if count == 0 {
					::std::result::Result::Ok(::std::vec::Vec::new())
				} else {
					::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
						type_name: ::std::any::type_name::<Self>(),
						tag: 0,
					})
				}
			}
			fn deserialize_column_element(
				_bytes: &[u8],
				_offset: usize,
				_count: usize,
				_index: usize,
			) -> #crate_path::BinResult<Self> {
				::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: 0,
				})
			}
		}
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
