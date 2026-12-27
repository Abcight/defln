use quote::{format_ident, quote};
use syn::{Path, Type};

use super::columnar_struct::{
	expand_reordered_struct_columnar, reordered_wire_width,
};
use super::{
	ParsedStruct, SerializeMethods, StructField, StructKind, construct_self,
	deserialize_field_expr, emit_wire_order, field_is_fixed, fixed_width_expr,
	skip_field_stmt,
};

pub(crate) fn expand_fixed_struct(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	parsed: &ParsedStruct<'_>,
	debug_print: bool,
	parallel_struct_enabled: bool,
) -> SerializeMethods {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let kind = &parsed.kind;
	let fields = &parsed.fields;
	let active: Vec<&StructField<'_>> =
		fields.iter().filter(|f| !f.is_skipped()).collect();
	let active_types: Vec<&Type> = active.iter().map(|f| f.ty).collect();
	let fixed_sizes: Vec<proc_macro2::TokenStream> = active_types
		.iter()
		.map(|ty| fixed_width_expr(crate_path, quote! { #ty }))
		.collect();
	let fixed_total = quote! {
		0usize #(.checked_add(#fixed_sizes).expect("fixed binary size overflows usize"))*
	};
	let self_width = fixed_width_expr(crate_path, quote! { Self });
	let fixed_total_const = quote! { const { #self_width } };

	let serialize_fields = active.iter().map(|field| {
		let access = field.access(quote! { self });
		quote! { #crate_path::BinSerialize::serialize(&#access, buffer); }
	});
	let serialize = quote! {
		buffer.reserve(#fixed_total_const);
		#(#serialize_fields)*
	};
	let serialized_len = quote! { #fixed_total_const };
	let skip = quote! { reader.skip(#fixed_total_const) };
	let make_fixed_deser = |par: bool| {
		if debug_print {
			let body = expand_declaration_order_deserialize(
				crate_path, type_ident, kind, fields, par, true,
			);
			quote! {
				let __bin_bytes = reader.read_exact(#fixed_total_const)?;
				#crate_path::__private::decode_region(
					reader,
					__bin_bytes,
					reader.remaining_depth(),
					|reader| { #body },
				)
			}
		} else {
			quote! {
				let __bin_bytes = reader.read_exact(#fixed_total_const)?;
				<Self as #crate_path::__private::FixedRegionDecode>::decode_region_fast(
					__bin_bytes,
					reader,
					reader.remaining_depth(),
					#par,
				)
			}
		}
	};
	let deserialize = make_fixed_deser(false);
	let deserialize_par = if parallel_struct_enabled {
		expand_parallel_struct_deserialize(
			crate_path,
			type_ident,
			kind,
			fields,
			debug_print,
			Some(&fixed_total_const),
		)
	} else {
		make_fixed_deser(true)
	};
	let (encode_region_method, decode_region_fast_method) =
		expand_fixed_region_methods(
			crate_path,
			kind,
			fields,
			&fixed_total_const,
			parallel_struct_enabled || debug_print,
		);
	let fixed_impl = quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::FixedWidth for #type_ident #ty_generics #where_clause {
			#encode_region_method
		}

		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::__private::FixedRegionDecode for #type_ident #ty_generics #where_clause {
			#decode_region_fast_method
		}
	};

	SerializeMethods {
		sequence_algorithm: quote! { #crate_path::__private::FixedRegionSequenceAlgorithm },
		wire_width: quote! { #crate_path::WireWidth::fixed(#fixed_total) },
		serialize,
		serialized_len,
		skip,
		deserialize,
		deserialize_par,
		extra_impls: fixed_impl,
	}
}

fn expand_fixed_region_methods(
	crate_path: &Path,
	kind: &StructKind,
	fields: &[StructField<'_>],
	fixed_total: &proc_macro2::TokenStream,
	delegate_par_to_deserialize: bool,
) -> (proc_macro2::TokenStream, proc_macro2::TokenStream) {
	let check_len_result = quote! {
		#crate_path::__private::check_region_len(bytes.len(), #fixed_total)?;
	};

	let mut encode_steps = Vec::new();
	let mut decode_steps = Vec::new();
	let mut decode_inits = Vec::new();

	for field in fields {
		if field.is_skipped() {
			decode_inits
				.push(field.init(quote! { ::std::default::Default::default() }));
			continue;
		}
		let ty = field.ty;
		let width = fixed_width_expr(crate_path, quote! { #ty });
		let size = quote! { const { #width } };
		let access = field.access(quote! { value });
		let slot = format_ident!("__bin_field_{}", field.index);

		encode_steps.push(quote! {
			let __bin_end = __bin_offset + #size;
			<#ty as #crate_path::FixedWidth>::encode_region(&#access, &mut bytes[__bin_offset..__bin_end])?;
			__bin_offset = __bin_end;
		});
		decode_steps.push(quote! {
			let __bin_end = __bin_offset + #size;
			let #slot = (&&#crate_path::__private::RegionDecoder::<#ty>::NEW).decode_in(
				&bytes[__bin_offset..__bin_end], budget, remaining_depth, par,
			)?;
			__bin_offset = __bin_end;
		});
		decode_inits.push(field.init(quote! { #slot }));
	}

	let decode_self = construct_self(kind, &decode_inits);
	let par_dispatch = delegate_par_to_deserialize.then(|| {
		quote! {
			if par {
				return #crate_path::__private::decode_region(
					budget,
					bytes,
					remaining_depth,
					<Self as #crate_path::BinSerialize>::deserialize_par,
				);
			}
		}
	});
	(
		quote! {
			#[inline]
			fn encode_region(&self, bytes: &mut [u8]) -> #crate_path::BinResult<()> {
				let value = self;
				#check_len_result
				let mut __bin_offset = 0usize;
				#(#encode_steps)*
				::std::result::Result::Ok(())
			}
		},
		quote! {
			#[inline]
			fn decode_region_fast(
				bytes: &[u8],
				budget: &#crate_path::BinReader<'_>,
				remaining_depth: u32,
				par: bool,
			) -> #crate_path::BinResult<Self> {
				#[allow(unused_imports)]
				use #crate_path::__private::{
					FallbackRegionDispatch as _, FastRegionDispatch as _,
				};
				#check_len_result
				#par_dispatch
				let mut __bin_offset = 0usize;
				#(#decode_steps)*
				::std::result::Result::Ok(#decode_self)
			}
		},
	)
}

fn emit_reordered_passes<'a>(
	crate_path: &Path,
	fields: &[&StructField<'a>],
	mut step: impl FnMut(&StructField<'a>) -> proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
	emit_wire_order(
		fields,
		|field| field_is_fixed(crate_path, field.ty),
		|field| step(field),
	)
}

pub(crate) fn expand_reordered_struct(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	parsed: &ParsedStruct<'_>,
	debug_print: bool,
	parallel_struct_enabled: bool,
) -> SerializeMethods {
	let kind = &parsed.kind;
	let fields = &parsed.fields;
	let active: Vec<&StructField<'_>> =
		fields.iter().filter(|f| !f.is_skipped()).collect();

	let serialize = emit_reordered_passes(crate_path, &active, |field| {
		let access = field.access(quote! { self });
		quote! { #crate_path::BinSerialize::serialize(&#access, buffer); }
	});
	let len_terms = active.iter().map(|field| {
		let access = field.access(quote! { self });
		quote! { + #crate_path::BinSerialize::serialized_len(&#access) }
	});
	let serialized_len = quote! { 0usize #(#len_terms)* };
	let skip_passes = emit_reordered_passes(crate_path, &active, |field| {
		skip_field_stmt(crate_path, field.ty)
	});
	let skip = quote! {
		#skip_passes
		::std::result::Result::Ok(())
	};
	let deserialize = expand_reordered_struct_deserialize(
		crate_path,
		type_ident,
		kind,
		fields,
		debug_print,
		false,
	);
	let deserialize_par = if parallel_struct_enabled {
		expand_parallel_struct_deserialize(
			crate_path,
			type_ident,
			kind,
			fields,
			debug_print,
			None,
		)
	} else {
		expand_reordered_struct_deserialize(
			crate_path,
			type_ident,
			kind,
			fields,
			debug_print,
			true,
		)
	};
	let columnar_impl = expand_reordered_struct_columnar(
		crate_path,
		type_ident,
		generics,
		kind,
		fields,
		parallel_struct_enabled,
	);

	SerializeMethods {
		sequence_algorithm: quote! { #crate_path::__private::ColumnarSequenceAlgorithm },
		wire_width: reordered_wire_width(crate_path, active.iter().map(|f| f.ty)),
		serialize,
		serialized_len,
		skip,
		deserialize,
		deserialize_par,
		extra_impls: columnar_impl,
	}
}

fn expand_declaration_order_deserialize(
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
			if field.is_skipped() {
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
	let active: Vec<&StructField<'_>> =
		fields.iter().filter(|f| !f.is_skipped()).collect();
	let slots = active.iter().map(|field| {
		let slot = format_ident!("__bin_field_{}", field.index);
		let ty = field.ty;
		quote! {
			let mut #slot: ::std::option::Option<#ty> = ::std::option::Option::None;
		}
	});
	let passes = emit_reordered_passes(crate_path, &active, |field| {
		let slot = format_ident!("__bin_field_{}", field.index);
		let label = field.label();
		let decode = deserialize_field_expr(
			crate_path,
			type_ident,
			quote! { #label },
			field.ty,
			quote! { reader },
			use_par,
			debug_print,
		);
		quote! { #slot = ::std::option::Option::Some(#decode); }
	});
	let build: Vec<_> = fields
		.iter()
		.map(|field| {
			if field.is_skipped() {
				field.init(quote! { ::std::default::Default::default() })
			} else {
				let slot = format_ident!("__bin_field_{}", field.index);
				field.init(quote! {
					#slot.ok_or(#crate_path::BinError::InvalidValue {
						type_name: ::std::any::type_name::<Self>(),
						detail: "missing decoded struct field",
					})?
				})
			}
		})
		.collect();

	let constructed = construct_self(kind, &build);
	quote! {
		#(#slots)*
		#passes
		::std::result::Result::Ok(#constructed)
	}
}

fn expand_parallel_struct_deserialize(
	crate_path: &Path,
	type_ident: &syn::Ident,
	kind: &StructKind,
	fields: &[StructField<'_>],
	debug_print: bool,
	fixed_total: Option<&proc_macro2::TokenStream>,
) -> proc_macro2::TokenStream {
	let active: Vec<&StructField<'_>> =
		fields.iter().filter(|f| !f.is_skipped()).collect();
	debug_assert!(!active.is_empty());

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
			quote! { __bin_field_reader },
			true,
			debug_print,
		);

		scan_decls.push(quote! {
			let mut #start = 0usize;
			let mut #end = 0usize;
		});
		if fixed_total.is_some() {
			let width = fixed_width_expr(crate_path, quote! { #ty });
			scan_fixed_fields.push(quote! {
				#start = __bin_offset;
				__bin_offset += const { #width };
				#end = __bin_offset;
			});
		} else {
			let fixed = field_is_fixed(crate_path, ty);
			let scan_step = quote! {
				#start = __bin_total - __bin_scan.remaining();
				__bin_scan.skip::<#ty>()?;
				#end = __bin_total - __bin_scan.remaining();
			};
			scan_fixed_fields.push(quote! { if #fixed { #scan_step } });
			scan_variable_fields.push(quote! { if !#fixed { #scan_step } });
		}

		slot_decls.push(quote! {
			let mut #result: ::std::option::Option<#crate_path::BinResult<#ty>> =
				::std::option::Option::None;
		});
		let decode_field = quote! {
			#crate_path::__private::decode_field_slice(
				__bin_parent,
				&__bin_bytes[#start..#end],
				|__bin_field_reader| {
					let __bin_value = #deserialize;
					::std::result::Result::Ok(__bin_value)
				},
			)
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
			if field.is_skipped() {
				field.init(quote! { ::std::default::Default::default() })
			} else {
				let val = decoded_iter.next().expect("decoded field value");
				field.init(val)
			}
		})
		.collect();
	let constructed = construct_self(kind, &inits);

	let (prepare_region, advance_reader) = if let Some(total_width) = fixed_total {
		(
			quote! {
				let __bin_bytes = reader.read_exact(#total_width)?;
				let __bin_parent = &*reader;
				let mut __bin_offset = 0usize;
				#(#scan_decls)*
				#(#scan_fixed_fields)*
			},
			quote! {},
		)
	} else {
		(
			quote! {
				let __bin_bytes = reader.rest();
				let __bin_parent = &*reader;
				let mut __bin_scan = #crate_path::__private::Scan::new(__bin_parent);
				let __bin_total = __bin_scan.remaining();
				#(#scan_decls)*
				#(#scan_fixed_fields)*
				#(#scan_variable_fields)*
				let __bin_consumed = __bin_total - __bin_scan.remaining();
			},
			quote! {
				reader.skip(__bin_consumed)?;
			},
		)
	};

	quote! {
		#prepare_region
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
		#advance_reader
		#(#take_fields)*
		::std::result::Result::Ok(#constructed)
	}
}
