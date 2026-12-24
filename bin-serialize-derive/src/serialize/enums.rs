use std::collections::HashSet;

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Field, Fields, Ident, Path, Variant};

use crate::attrs::reject_enum_field_attrs;

use super::{SerializeMethods, deserialize_field_expr, skip_field_stmt};

fn emit_tag_dispatch(crate_path: &Path, arms: &[TokenStream]) -> TokenStream {
	quote! {
		let tag = #crate_path::__private::read_varint_u32(reader)?;
		match tag {
			#(#arms,)*
			other => ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
				type_name: ::std::any::type_name::<Self>(),
				tag: other,
			}),
		}
	}
}

fn wrap_variant_fields(
	type_ident: &Ident,
	variant: &Variant,
	items: &[TokenStream],
) -> TokenStream {
	let variant_ident = &variant.ident;
	match &variant.fields {
		Fields::Named(_) => quote! { #type_ident::#variant_ident { #(#items,)* } },
		Fields::Unnamed(_) => quote! { #type_ident::#variant_ident(#(#items,)*) },
		Fields::Unit => quote! { #type_ident::#variant_ident },
	}
}

pub(crate) fn expand_enum_serialize(
	crate_path: &Path,
	type_ident: &Ident,
	generics: &syn::Generics,
	data: &syn::DataEnum,
	debug_print: bool,
) -> syn::Result<SerializeMethods> {
	let mut serialize_arms = Vec::new();
	let mut len_arms = Vec::new();
	let mut skip_arms = Vec::new();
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

		let fields_vec: Vec<&Field> = variant.fields.iter().collect();
		let bindings: Vec<_> = (0..fields_vec.len())
			.map(|idx| format_ident!("__bin_field_{idx}"))
			.collect();
		let pat_inner: Vec<_> = fields_vec
			.iter()
			.zip(&bindings)
			.map(|(field, binding)| match &field.ident {
				Some(name) => quote! { #name: #binding },
				None => quote! { #binding },
			})
			.collect();
		let variant_pat = wrap_variant_fields(type_ident, variant, &pat_inner);
		let serialize_fields = bindings.iter().map(|b| {
			quote! { #crate_path::BinSerialize::serialize(#b, buffer); }
		});
		let len_fields = bindings.iter().map(|b| {
			quote! { + #crate_path::BinSerialize::serialized_len(#b) }
		});
		let skip_fields = fields_vec
			.iter()
			.map(|field| skip_field_stmt(crate_path, &field.ty));
		let make_deser = |parallel: bool| -> TokenStream {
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
					match &field.ident {
						Some(name) => quote! { #name: #value },
						None => value,
					}
				})
				.collect();
			wrap_variant_fields(type_ident, variant, &inits)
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
			#variant_pat => #crate_path::__private::serialized_varint_u64_len(#tag_u64) #(#len_fields)*
		});
		skip_arms.push(quote! {
			#tag => { #(#skip_fields)* ::std::result::Result::Ok(()) }
		});
		deserialize_arms
			.push(quote! { #tag => ::std::result::Result::Ok(#deser_expr) });
		deserialize_par_arms
			.push(quote! { #tag => ::std::result::Result::Ok(#deser_par_expr) });
	}

	let all_unit = !data.variants.is_empty()
		&& data
			.variants
			.iter()
			.all(|variant| matches!(variant.fields, Fields::Unit));

	let (sequence_algorithm, extra_impls) = if all_unit {
		(
			quote! { #crate_path::__private::UnitEnumSequenceAlgorithm },
			expand_unit_enum_column(
				crate_path,
				type_ident,
				generics,
				data,
				&variant_tags,
			),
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
		serialize: quote! { match self { #(#serialize_arms,)* } },
		serialized_len: quote! { match self { #(#len_arms,)* } },
		skip: emit_tag_dispatch(crate_path, &skip_arms),
		deserialize: emit_tag_dispatch(crate_path, &deserialize_arms),
		deserialize_par: emit_tag_dispatch(crate_path, &deserialize_par_arms),
		extra_impls,
	})
}

fn expand_unit_enum_column(
	crate_path: &Path,
	type_ident: &Ident,
	generics: &syn::Generics,
	data: &syn::DataEnum,
	variant_tags: &[u32],
) -> TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let max_tag = variant_tags.iter().copied().max().unwrap_or(0);
	let all_tags_1byte = max_tag <= 63;
	let dense_tags = (variant_tags.len() as u64) == (u64::from(max_tag) + 1);
	let to_wire_arms = data.variants.iter().zip(variant_tags).map(|(v, &tag)| {
		let v_ident = &v.ident;
		quote! { #type_ident::#v_ident => #tag }
	});
	let from_wire_arms = data.variants.iter().zip(variant_tags).map(|(v, &tag)| {
		let v_ident = &v.ident;
		quote! { #tag => ::std::option::Option::Some(#type_ident::#v_ident) }
	});
	quote! {
		impl #impl_generics #crate_path::__private::UnitEnumColumn for #type_ident #ty_generics #where_clause {
			const ALL_TAGS_1BYTE: bool = #all_tags_1byte;
			const MAX_TAG: u32 = #max_tag;
			const DENSE_TAGS: bool = #dense_tags;

			#[inline(always)]
			fn to_wire_tag(&self) -> u32 {
				match self { #(#to_wire_arms,)* }
			}

			#[inline(always)]
			fn from_wire_tag(tag: u32) -> ::std::option::Option<Self> {
				match tag {
					#(#from_wire_arms,)*
					_ => ::std::option::Option::None,
				}
			}
		}
	}
}

struct VariantField<'a> {
	v_idx: usize,
	field: &'a Field,
	pat: TokenStream,
	col_ext: TokenStream,
	direct_ty: TokenStream,
	direct_ext: TokenStream,
	col_iter: Ident,
	bind: Ident,
	measure: Ident,
	dlen: Ident,
	writer: Ident,
}

struct EnumVariant<'a> {
	variant: &'a Variant,
	v_idx: usize,
	wire_tag: u32,
	wild_pat: TokenStream,
	direct_pat: TokenStream,
	fields: Vec<VariantField<'a>>,
}

fn build_enum_variants<'a>(
	crate_path: &Path,
	type_ident: &Ident,
	data: &'a syn::DataEnum,
	variant_tags: &[u32],
) -> Vec<EnumVariant<'a>> {
	data.variants
		.iter()
		.enumerate()
		.map(|(v_idx, variant)| {
			let v_ident = &variant.ident;
			let wild_pat = match &variant.fields {
				Fields::Named(_) => quote! { #type_ident::#v_ident { .. } },
				Fields::Unnamed(_) => quote! { #type_ident::#v_ident(..) },
				Fields::Unit => quote! { #type_ident::#v_ident },
			};
			let fields: Vec<_> = variant
				.fields
				.iter()
				.enumerate()
				.map(|(f_idx, field)| {
					let ty = &field.ty;
					let seq_alg =
						quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
					let col_ext = quote! { <#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>> };
					let direct_ty = quote! { #col_ext::Direct };
					let direct_ext = quote! { <#direct_ty as #crate_path::__private::DirectEncode<#ty>> };
					let pat = match &variant.fields {
						Fields::Named(named) => {
							let f_ident = named.named[f_idx].ident.as_ref().expect("named");
							quote! { #type_ident::#v_ident { #f_ident: __bin_val, .. } }
						}
						Fields::Unnamed(unnamed) => {
							let before = (0..f_idx).map(|_| quote! { _ });
							let after = (f_idx + 1..unnamed.unnamed.len()).map(|_| quote! { _ });
							quote! { #type_ident::#v_ident(#(#before,)* __bin_val, #(#after,)*) }
						}
						Fields::Unit => unreachable!(),
					};
					VariantField {
						v_idx,
						field,
						pat,
						col_ext,
						direct_ty,
						direct_ext,
						col_iter: format_ident!("__bin_v{v_idx}_f{f_idx}"),
						bind: format_ident!("__bin_f{f_idx}"),
						measure: format_ident!("__bin_m_v{v_idx}_f{f_idx}"),
						dlen: format_ident!("__bin_dlen_v{v_idx}_f{f_idx}"),
						writer: format_ident!("__bin_w_v{v_idx}_f{f_idx}"),
					}
				})
				.collect();
			let pat_fields: Vec<_> = fields
				.iter()
				.map(|f| {
					let bind = &f.bind;
					match &f.field.ident {
						Some(id) => quote! { #id: #bind },
						None => quote! { #bind },
					}
				})
				.collect();
			EnumVariant {
				variant,
				v_idx,
				wire_tag: variant_tags[v_idx],
				wild_pat,
				direct_pat: wrap_variant_fields(type_ident, variant, &pat_fields),
				fields,
			}
		})
		.collect()
}

fn emit_enum_direct_serialize(
	crate_path: &Path,
	variants: &[EnumVariant<'_>],
	all_tags_1byte: bool,
	item_to_vidx_and_tag_arms: &[TokenStream],
) -> TokenStream {
	let variant_count = variants.len();
	let all_fields: Vec<&VariantField<'_>> =
		variants.iter().flat_map(|v| &v.fields).collect();
	let checks = all_fields.iter().map(|f| {
		let d = &f.direct_ext;
		quote! { && #d::LAYOUT.supported() }
	});
	let measure_decls = all_fields.iter().map(|f| {
		let (m, dty) = (&f.measure, &f.direct_ty);
		quote! { let mut #m = <#dty as ::std::default::Default>::default(); }
	});
	let measure_ifs = variants.iter().filter(|v| !v.fields.is_empty()).map(|v| {
		let pat = &v.direct_pat;
		let needs = v.fields.iter().map(|f| {
			let d = &f.direct_ext;
			quote! { || #d::LAYOUT.needs_measure() }
		});
		let steps = v.fields.iter().map(|f| {
			let (ty, m, bind, d) = (&f.field.ty, &f.measure, &f.bind, &f.direct_ext);
			quote! {
				if #d::LAYOUT.needs_measure() {
					#crate_path::__private::DirectEncode::<#ty>::measure(&mut #m, #bind);
				}
			}
		});
		quote! {
			if const { false #(#needs)* } {
				if let #pat = __bin_item { #(#steps)* }
			}
		}
	});
	let len_decls = all_fields.iter().map(|f| {
		let (ty, v_idx, m, dlen) = (&f.field.ty, f.v_idx, &f.measure, &f.dlen);
		quote! {
			let #dlen = if __bin_counts[#v_idx] > 0 {
				let __bin_l = #crate_path::__private::DirectEncode::<#ty>::measured_len(&#m, __bin_counts[#v_idx]);
				__bin_total += __bin_l;
				__bin_l
			} else { 0usize };
		}
	});
	let writer_inits = all_fields.iter().map(|f| {
		let (ty, v_idx, m, dlen, w, d) =
			(&f.field.ty, f.v_idx, &f.measure, &f.dlen, &f.writer, &f.direct_ext);
		quote! {
			let mut #w = if __bin_counts[#v_idx] > 0 {
				let __bin_col_dst = __bin_region.take_prefix(#dlen);
				#crate_path::__private::DirectEncode::<#ty>::init_writer(&#m, __bin_col_dst, __bin_counts[#v_idx])
			} else {
				<#d::Writer<'_> as ::std::default::Default>::default()
			};
		}
	});
	let scatter_arms = variants.iter().map(|v| {
		let pat = &v.direct_pat;
		let write_tag = if all_tags_1byte {
			let tag_u8 = v.wire_tag as u8;
			quote! { __bin_tag_writer.write_u8(#tag_u8); }
		} else {
			let tag_usize = v.wire_tag as usize;
			quote! { __bin_tag_writer.write_quic_len(#tag_usize); }
		};
		let writes = v.fields.iter().map(|f| {
			let (d, w, bind) = (&f.direct_ext, &f.writer, &f.bind);
			quote! { #d::write_one(&mut #w, #bind); }
		});
		quote! { #pat => { #write_tag #(#writes)* } }
	});
	let writer_finishes = all_fields.iter().map(|f| {
		let w = &f.writer;
		quote! { #crate_path::__private::Finish::finish(#w); }
	});

	quote! {
		if const { true #(#checks)* } {
			let mut __bin_counts = [0usize; #variant_count];
			#(#measure_decls)*
			let mut __bin_tag_len: usize = if #all_tags_1byte { __bin_count } else { 0 };
			for __bin_raw in values {
				let __bin_item: &Self = ::std::borrow::Borrow::borrow(__bin_raw);
				let (__bin_idx, __bin_wire_tag) = match __bin_item { #(#item_to_vidx_and_tag_arms,)* };
				__bin_counts[__bin_idx] += 1;
				if !#all_tags_1byte {
					__bin_tag_len += #crate_path::__private::serialized_varint_u64_len(u64::from(__bin_wire_tag));
				}
				#(#measure_ifs)*
			}
			let mut __bin_total: usize = __bin_tag_len;
			#(#len_decls)*
			if with_len {
				let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count);
				buffer.reserve(__bin_prefix + __bin_total);
				#crate_path::__private::write_len(buffer, __bin_count);
			}
			#crate_path::__private::append_reserved_vec(buffer, __bin_total, |mut __bin_region| {
				let mut __bin_tag_writer = __bin_region.take_prefix(__bin_tag_len).into_writer();
				#(#writer_inits)*
				for __bin_raw in values {
					match ::std::borrow::Borrow::borrow(__bin_raw) { #(#scatter_arms,)* }
				}
				__bin_tag_writer.finish();
				#(#writer_finishes)*
			});
			return;
		}
	}
}

fn emit_enum_deserialize_body(
	crate_path: &Path,
	variants: &[EnumVariant<'_>],
	all_tags_1byte: bool,
	map_tag_fn: &TokenStream,
	build_reconstruct_val: &TokenStream,
	method: TokenStream,
) -> TokenStream {
	let variant_count = variants.len();
	let field_desers = variants.iter().flat_map(|v| &v.fields).map(|f| {
		let (ext, col_iter, v_idx) = (&f.col_ext, &f.col_iter, f.v_idx);
		quote! {
			let mut #col_iter = if __bin_counts[#v_idx] > 0 {
				#ext::#method(reader, __bin_counts[#v_idx])?
			} else {
				::std::vec::Vec::new()
			}
			.into_iter();
		}
	});
	quote! {
		let __bin_map_tag = #map_tag_fn;
		let (__bin_tag_bytes, __bin_counts) =
			#crate_path::__private::read_enum_tags_and_tally::<#variant_count, #all_tags_1byte>(
				reader, count, ::std::any::type_name::<Self>(), __bin_map_tag,
			)?;
		#(#field_desers)*
		let mut __bin_out = reader.alloc_vec(count)?;
		let mut __bin_tags =
			#crate_path::__private::EnumTagIter::<#all_tags_1byte>::new(__bin_tag_bytes, count);
		while let ::std::option::Option::Some(__bin_wire_tag) = __bin_tags.next_tag()? {
			let __bin_tag = __bin_map_tag(__bin_wire_tag).ok_or(
				#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: __bin_wire_tag,
				},
			)?;
			__bin_out.push(#build_reconstruct_val);
		}
		::std::result::Result::Ok(__bin_out)
	}
}

fn expand_enum_columnar(
	crate_path: &Path,
	type_ident: &Ident,
	generics: &syn::Generics,
	data: &syn::DataEnum,
	variant_tags: &[u32],
) -> TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let variant_count = data.variants.len();

	if variant_count == 0 {
		let empty_err = quote! {
			::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
				type_name: ::std::any::type_name::<Self>(),
				tag: 0,
			})
		};
		return quote! {
			#[allow(unused_variables, unused_mut)]
			impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
				fn serialize_column_items<__BinS: ::std::borrow::Borrow<Self>>(
					values: &[__BinS], with_len: bool, buffer: &mut ::std::vec::Vec<u8>,
				) {
					if with_len { #crate_path::__private::write_len(buffer, values.len()); }
				}
				fn column_serialized_len<'__bin_a, __BinI>(_values: __BinI, _count: usize) -> usize
				where Self: '__bin_a, __BinI: ::std::iter::Iterator<Item = &'__bin_a Self> + ::std::clone::Clone { 0 }
				fn skip_column(_reader: &mut #crate_path::BinReader<'_>, count: usize) -> #crate_path::BinResult<()> {
					if count == 0 { ::std::result::Result::Ok(()) } else { #empty_err }
				}
				fn deserialize_column_range(
					_reader: &mut #crate_path::BinReader<'_>, count: usize, _range: ::std::ops::Range<usize>,
				) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
					if count == 0 { ::std::result::Result::Ok(::std::vec::Vec::new()) } else { #empty_err }
				}
			}
		};
	}

	let all_tags_1byte = variant_tags.iter().all(|&t| t <= 63);
	let tags_are_identity =
		variant_tags.iter().enumerate().all(|(i, &t)| i as u32 == t);
	let variants = build_enum_variants(crate_path, type_ident, data, variant_tags);

	let item_to_vidx_and_tag_arms: Vec<_> = variants
		.iter()
		.map(|v| {
			let (pat, v_idx, wire_tag) = (&v.wild_pat, v.v_idx, v.wire_tag);
			quote! { #pat => (#v_idx, #wire_tag) }
		})
		.collect();

	let map_tag_fn = if tags_are_identity {
		quote! {
			|__bin_t: u32| ((__bin_t as usize) < #variant_count).then_some(__bin_t as usize)
		}
	} else {
		let wire_tag_to_vidx_arms = variants.iter().map(|v| {
			let (v_idx, wire_tag) = (v.v_idx, v.wire_tag);
			quote! { #wire_tag => ::std::option::Option::Some(#v_idx) }
		});
		quote! {
			|__bin_t: u32| match __bin_t {
				#(#wire_tag_to_vidx_arms,)*
				_ => ::std::option::Option::None,
			}
		}
	};

	let reconstruct_arms = variants.iter().map(|v| {
		let v_idx = v.v_idx;
		let inits: Vec<_> = v
			.fields
			.iter()
			.map(|f| {
				let col_iter = &f.col_iter;
				let next_val = quote! {
					#col_iter.next().ok_or(#crate_path::BinError::UnexpectedEof {
						needed: 1,
						remaining: 0,
					})?
				};
				match &f.field.ident {
					Some(id) => quote! { #id: #next_val },
					None => next_val,
				}
			})
			.collect();
		let expr = wrap_variant_fields(type_ident, v.variant, &inits);
		quote! { #v_idx => #expr }
	});
	let build_reconstruct_val = quote! {
		match __bin_tag {
			#(#reconstruct_arms,)*
			__bin_other => return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
				type_name: ::std::any::type_name::<Self>(),
				tag: __bin_other as u32,
			}),
		}
	};

	let direct_ser = emit_enum_direct_serialize(
		crate_path,
		&variants,
		all_tags_1byte,
		&item_to_vidx_and_tag_arms,
	);
	let guarded = |emit: fn(&VariantField<'_>) -> TokenStream| -> Vec<TokenStream> {
		variants
			.iter()
			.filter(|v| !v.fields.is_empty())
			.map(|v| {
				let v_idx = v.v_idx;
				let steps = v.fields.iter().map(emit);
				quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 { #(#steps)* }
				}
			})
			.collect()
	};
	let variant_ser_blocks = guarded(|f| {
		let (ext, pat) = (&f.col_ext, &f.pat);
		quote! {
			#ext::serialize_column(
				values.iter().filter_map(|__bin_raw| match ::std::borrow::Borrow::borrow(__bin_raw) {
					#pat => ::std::option::Option::Some(__bin_val),
					_ => ::std::option::Option::None,
				}),
				__bin_vcount,
				buffer,
			);
		}
	});
	let variant_len_blocks = guarded(|f| {
		let (ext, pat) = (&f.col_ext, &f.pat);
		quote! {
			__bin_total += #ext::column_serialized_len(
				values.clone().filter_map(|__bin_item| match __bin_item {
					#pat => ::std::option::Option::Some(__bin_val),
					_ => ::std::option::Option::None,
				}),
				__bin_vcount,
			);
		}
	});
	let variant_skip_blocks = guarded(|f| {
		let ext = &f.col_ext;
		quote! { #ext::skip_column(reader, __bin_vcount)?; }
	});
	let range_fields = variants.iter().flat_map(|v| &v.fields).map(|f| {
		let (ext, col_iter, v_idx) = (&f.col_ext, &f.col_iter, f.v_idx);
		quote! {
			let mut #col_iter = #ext::read_column_range(
				reader, __bin_counts[#v_idx], __bin_ranges[#v_idx].clone(),
			)?.into_iter();
		}
	});
	let deser_col_body = emit_enum_deserialize_body(
		crate_path,
		&variants,
		all_tags_1byte,
		&map_tag_fn,
		&build_reconstruct_val,
		quote! { deserialize_column },
	);
	let deser_col_par_body = emit_enum_deserialize_body(
		crate_path,
		&variants,
		all_tags_1byte,
		&map_tag_fn,
		&build_reconstruct_val,
		quote! { deserialize_column_par },
	);

	quote! {
		#[allow(unused_variables, unused_mut, unreachable_patterns, unreachable_code)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			#[inline]
			fn min_column_bytes(count: usize) -> ::std::option::Option<usize> {
				::std::option::Option::Some(count)
			}

			fn serialize_column_items<__BinS: ::std::borrow::Borrow<Self>>(
				values: &[__BinS],
				with_len: bool,
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				let __bin_count = values.len();
				if __bin_count == 0 {
					if with_len { #crate_path::__private::write_len(buffer, 0); }
					return;
				}
				#direct_ser
				if with_len {
					buffer.reserve(
						#crate_path::__private::serialized_len_prefix(__bin_count)
							.saturating_add(__bin_count),
					);
					#crate_path::__private::write_len(buffer, __bin_count);
				} else {
					buffer.reserve(__bin_count);
				}
				let mut __bin_counts = [0usize; #variant_count];
				for __bin_raw in values {
					let (__bin_idx, __bin_wire_tag) = match ::std::borrow::Borrow::borrow(__bin_raw) {
						#(#item_to_vidx_and_tag_arms,)*
					};
					__bin_counts[__bin_idx] += 1;
					if #all_tags_1byte {
						buffer.push(__bin_wire_tag as u8);
					} else {
						#crate_path::__private::write_varint_u64(buffer, u64::from(__bin_wire_tag));
					}
				}
				#(#variant_ser_blocks)*
			}

			fn column_serialized_len<'__bin_a, __BinI>(values: __BinI, __bin_count: usize) -> usize
			where
				Self: '__bin_a,
				__BinI: ::std::iter::Iterator<Item = &'__bin_a Self> + ::std::clone::Clone,
			{
				let mut __bin_counts = [0usize; #variant_count];
				let mut __bin_total: usize = if #all_tags_1byte { __bin_count } else { 0 };
				for __bin_item in values.clone() {
					let (__bin_idx, __bin_wire_tag) = match __bin_item {
						#(#item_to_vidx_and_tag_arms,)*
					};
					__bin_counts[__bin_idx] += 1;
					if !#all_tags_1byte {
						__bin_total += #crate_path::__private::serialized_varint_u64_len(u64::from(__bin_wire_tag));
					}
				}
				#(#variant_len_blocks)*
				__bin_total
			}

			fn skip_column(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<()> {
				let (_, __bin_counts) =
					#crate_path::__private::read_enum_tags_and_tally::<#variant_count, #all_tags_1byte>(
						reader, count, ::std::any::type_name::<Self>(), #map_tag_fn,
					)?;
				#(#variant_skip_blocks)*
				::std::result::Result::Ok(())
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
				let __bin_map_tag = #map_tag_fn;
				let (__bin_tag_bytes, __bin_counts) =
					#crate_path::__private::read_enum_tags_and_tally::<#variant_count, #all_tags_1byte>(
						reader, count, ::std::any::type_name::<Self>(), __bin_map_tag,
					)?;
				let mut __bin_ranges = [const { 0usize..0usize }; #variant_count];
				let mut __bin_selected_tags = reader.alloc_vec(range.len())?;
				let mut __bin_tags =
					#crate_path::__private::EnumTagIter::<#all_tags_1byte>::new(__bin_tag_bytes, count);
				let mut __bin_row = 0usize;
				while let ::std::option::Option::Some(__bin_wire_tag) = __bin_tags.next_tag()? {
					if __bin_row == range.end {
						break;
					}
					let __bin_tag = __bin_map_tag(__bin_wire_tag).ok_or(
						#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: __bin_wire_tag,
						},
					)?;
					let bucket = &mut __bin_ranges[__bin_tag];
					if __bin_row < range.start {
						bucket.start += 1;
					} else {
						__bin_selected_tags.push(__bin_tag);
					}
					bucket.end += 1;
					__bin_row += 1;
				}
				#(#range_fields)*
				let mut __bin_out = reader.alloc_vec(range.len())?;
				for __bin_tag in __bin_selected_tags {
					__bin_out.push(#build_reconstruct_val);
				}
				::std::result::Result::Ok(__bin_out)
			}
		}
	}
}

fn next_variant_tag(
	variant: &Variant,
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
