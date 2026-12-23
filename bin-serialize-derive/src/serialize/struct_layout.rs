use quote::{format_ident, quote};
use syn::{Fields, Path};

use super::columnar_struct::expand_reordered_struct_columnar;
use super::{
	SerializeMethods, StructField, StructKind, checked_advance_cursor,
	construct_self, deserialize_field_expr, field_is_fixed, parse_struct_fields,
};

pub(crate) fn expand_reordered_struct(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	fields: &Fields,
	debug_print: bool,
	parallel_struct_enabled: bool,
) -> syn::Result<SerializeMethods> {
	let (kind, parsed) = parse_struct_fields(fields)?;
	let active: Vec<&StructField<'_>> =
		parsed.iter().filter(|f| !f.skipped).collect();

	let mut fixed_ser = Vec::new();
	let mut var_ser = Vec::new();
	let mut len_terms = Vec::new();
	let mut fixed_len_at = Vec::new();
	let mut var_len_at = Vec::new();

	for field in &active {
		let access = field.access(quote! { self });
		let ty = field.ty;
		let fixed = field_is_fixed(crate_path, ty);
		let advance = checked_advance_cursor(crate_path, ty);
		fixed_ser.push(quote! {
			if #fixed {
				#crate_path::BinSerialize::serialize(&#access, buffer);
			}
		});
		var_ser.push(quote! {
			if !#fixed {
				#crate_path::BinSerialize::serialize(&#access, buffer);
			}
		});
		len_terms.push(quote! {
			+ #crate_path::BinSerialize::serialized_len(&#access)
		});
		fixed_len_at.push(quote! {
			if #fixed {
				#advance
			}
		});
		var_len_at.push(quote! {
			if !#fixed {
				#advance
			}
		});
	}

	let serialize = quote! { #(#fixed_ser)* #(#var_ser)* };
	let serialized_len = quote! { 0usize #(#len_terms)* };
	let serialized_len_at = quote! {
		if offset > bytes.len() {
			return ::std::result::Result::Err(#crate_path::BinError::UnexpectedEof {
				needed: 0,
				remaining: 0,
			});
		}
		let mut cursor = offset;
		#(#fixed_len_at)*
		#(#var_len_at)*
		::std::result::Result::Ok(cursor - offset)
	};
	let deserialize = expand_reordered_struct_deserialize(
		crate_path,
		type_ident,
		&kind,
		&parsed,
		debug_print,
		false,
	);
	let deserialize_par = if parallel_struct_enabled {
		expand_parallel_struct_deserialize(
			crate_path,
			type_ident,
			&kind,
			&parsed,
			debug_print,
			false,
		)
	} else {
		expand_reordered_struct_deserialize(
			crate_path,
			type_ident,
			&kind,
			&parsed,
			debug_print,
			true,
		)
	};
	let columnar_impl = expand_reordered_struct_columnar(
		crate_path,
		type_ident,
		generics,
		&kind,
		&parsed,
		parallel_struct_enabled,
	);

	let field_types = active.iter().map(|field| field.ty);
	Ok(SerializeMethods {
		sequence_algorithm: quote! { #crate_path::__private::ColumnarSequenceAlgorithm },
		wire_width: quote! {
			if true #(&& <#field_types as #crate_path::BinSerialize>::WIRE_WIDTH.is_zero())* {
				#crate_path::WireWidth::Zero
			} else {
				#crate_path::WireWidth::Variable
			}
		},
		serialize,
		serialized_len,
		serialized_len_at,
		deserialize,
		deserialize_par,
		extra_impls: columnar_impl,
	})
}

pub(crate) fn expand_declaration_order_deserialize(
	crate_path: &Path,
	type_ident: &syn::Ident,
	kind: &StructKind,
	fields: &[StructField<'_>],
	use_par: bool,
	debug_print: bool,
) -> proc_macro2::TokenStream {
	let inits: Vec<proc_macro2::TokenStream> = fields
		.iter()
		.map(|field| {
			if field.skipped {
				field.init(quote! { ::std::default::Default::default() })
			} else {
				let label = field.label();
				let value = deserialize_field_expr(
					crate_path,
					type_ident,
					quote! { #label },
					field.ty,
					quote! { reader },
					use_par,
					debug_print,
				);
				field.init(value)
			}
		})
		.collect();
	let constructed = construct_self(kind, &inits);
	quote! { ::std::result::Result::Ok(#constructed) }
}

fn expand_reordered_struct_deserialize(
	crate_path: &Path,
	type_ident: &syn::Ident,
	kind: &StructKind,
	fields: &[StructField<'_>],
	debug_print: bool,
	use_par: bool,
) -> proc_macro2::TokenStream {
	if matches!(kind, StructKind::Unit) {
		return quote! { ::std::result::Result::Ok(Self) };
	}
	let mut slots = Vec::new();
	let mut fixed_pass = Vec::new();
	let mut variable_pass = Vec::new();
	let mut build = Vec::new();

	for field in fields {
		if field.skipped {
			build.push(field.init(quote! { ::std::default::Default::default() }));
			continue;
		}
		let slot = format_ident!("__bin_field_{}", field.index);
		let ty = field.ty;
		let fixed = field_is_fixed(crate_path, ty);
		let label = field.label();
		let decode = deserialize_field_expr(
			crate_path,
			type_ident,
			quote! { #label },
			ty,
			quote! { reader },
			use_par,
			debug_print,
		);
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
		build.push(field.init(quote! {
			#slot.ok_or(#crate_path::BinError::InvalidValue {
				type_name: ::std::any::type_name::<Self>(),
				detail: "missing decoded struct field",
			})?
		}));
	}

	let constructed = construct_self(kind, &build);
	quote! {
		#(#slots)*
		#(#fixed_pass)*
		#(#variable_pass)*
		::std::result::Result::Ok(#constructed)
	}
}

pub(crate) fn expand_parallel_struct_deserialize(
	crate_path: &Path,
	type_ident: &syn::Ident,
	kind: &StructKind,
	fields: &[StructField<'_>],
	debug_print: bool,
	fixed_layout: bool,
) -> proc_macro2::TokenStream {
	let active: Vec<&StructField<'_>> =
		fields.iter().filter(|f| !f.skipped).collect();
	if active.is_empty() {
		let inits: Vec<_> = fields
			.iter()
			.map(|f| f.init(quote! { ::std::default::Default::default() }))
			.collect();
		let constructed = construct_self(kind, &inits);
		return quote! { ::std::result::Result::Ok(#constructed) };
	}

	let mut scan_decls = Vec::new();
	let mut scan_fixed_fields = Vec::new();
	let mut scan_variable_fields = Vec::new();
	let mut slot_decls = Vec::new();
	let mut needs_scope_checks = Vec::new();
	let mut scoped_earlier = Vec::new();
	let mut inline_all = Vec::new();
	let mut take_fields = Vec::new();
	let mut decoded_values = Vec::new();
	let last_active_index = active.len() - 1;
	let mut scoped_last = quote! {};

	for (active_idx, field) in active.iter().enumerate() {
		let start = format_ident!("__bin_field_{active_idx}_start");
		let end = format_ident!("__bin_field_{active_idx}_end");
		let result = format_ident!("__bin_field_{active_idx}_result");
		let value = format_ident!("__bin_field_{active_idx}_value");
		let field_name_lit = field.label();
		let ty = field.ty;
		let deserialize = deserialize_field_expr(
			crate_path,
			type_ident,
			quote! { #field_name_lit },
			ty,
			quote! { &mut __bin_field_reader },
			true,
			debug_print,
		);

		scan_decls.push(quote! {
			let mut #start = 0usize;
			let mut #end = 0usize;
		});
		if fixed_layout {
			scan_fixed_fields.push(quote! {
				#start = __bin_cursor;
				let __bin_len = <#ty as #crate_path::FixedWidth>::WIDTH;
				__bin_cursor = __bin_cursor
					.checked_add(__bin_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
				#crate_path::__private::ensure_len_at(__bin_bytes, __bin_cursor, 0)?;
				#end = __bin_cursor;
			});
		} else {
			let fixed = field_is_fixed(crate_path, ty);
			let scan_step = quote! {
				#start = __bin_cursor;
				let __bin_len = <#ty as #crate_path::BinSerialize>::serialized_len_at(__bin_bytes, __bin_cursor)?;
				__bin_cursor = __bin_cursor
					.checked_add(__bin_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
				#crate_path::__private::ensure_len_at(__bin_bytes, __bin_cursor, 0)?;
				#end = __bin_cursor;
			};
			scan_fixed_fields.push(quote! { if #fixed { #scan_step } });
			scan_variable_fields.push(quote! { if !#fixed { #scan_step } });
		}

		slot_decls.push(quote! {
			let mut #result: ::std::option::Option<#crate_path::BinResult<#ty>> =
				::std::option::Option::None;
		});
		let decode_field = quote! {
			(|| -> #crate_path::BinResult<#ty> {
				let mut __bin_field_reader = #crate_path::BinReader::with_max_depth(
					&__bin_bytes[#start..#end],
					__bin_depth,
				);
				let value = #deserialize;
				if !__bin_field_reader.is_empty() {
					return ::std::result::Result::Err(#crate_path::BinError::TrailingBytes(
						__bin_field_reader.remaining(),
					));
				}
				::std::result::Result::Ok(value)
			})()
		};
		inline_all.push(quote! {
			#result = ::std::option::Option::Some(#decode_field);
		});
		if active_idx < last_active_index {
			let is_tiny_fixed = quote! {
				::std::matches!(
					<#ty as #crate_path::BinSerialize>::WIRE_WIDTH.as_fixed(),
					::std::option::Option::Some(width) if width <= 64
				)
			};
			needs_scope_checks.push(quote! { || !#is_tiny_fixed });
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
				.ok_or(#crate_path::BinError::PromiseCanceled)??;
		});
		decoded_values.push(quote! { #value });
	}

	let mut decoded_iter = decoded_values.into_iter();
	let inits: Vec<proc_macro2::TokenStream> = fields
		.iter()
		.map(|field| {
			if field.skipped {
				field.init(quote! { ::std::default::Default::default() })
			} else {
				let val = decoded_iter.next().expect("decoded field value");
				field.init(val)
			}
		})
		.collect();
	let constructed = construct_self(kind, &inits);

	quote! {
		let __bin_bytes = reader.rest();
		let __bin_depth = reader.remaining_depth();
		let mut __bin_cursor = 0usize;
		#(#scan_decls)*
		#(#scan_fixed_fields)*
		#(#scan_variable_fields)*
		#(#slot_decls)*
		let __bin_needs_scope = false #(#needs_scope_checks)*;
		if __bin_needs_scope {
			#crate_path::__private::par::scope(|scope| {
				#(#scoped_earlier)*
				#scoped_last
			});
		} else {
			#(#inline_all)*
		}
		reader.skip(__bin_cursor)?;
		#(#take_fields)*
		::std::result::Result::Ok(#constructed)
	}
}
