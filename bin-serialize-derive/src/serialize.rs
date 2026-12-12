use std::collections::HashSet;

use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Path, Type, spanned::Spanned};

use crate::attrs::{
	SerializeTypeOptions, active_serialize_field_count, field_skip_serialize,
	reject_enum_field_attrs, serialize_type_options,
};
use crate::bounds::{
	add_accessor_bounds, add_serialize_bounds, fixed_accessor_method_where,
};

struct SerializeMethods {
	sequence_algorithm: proc_macro2::TokenStream,
	fixed_width: proc_macro2::TokenStream,
	validated_region_mode: proc_macro2::TokenStream,
	serialize: proc_macro2::TokenStream,
	serialized_len: proc_macro2::TokenStream,
	serialized_len_at: proc_macro2::TokenStream,
	deserialize: proc_macro2::TokenStream,
	deserialize_par: proc_macro2::TokenStream,
	region_methods: proc_macro2::TokenStream,
	columnar_impl: proc_macro2::TokenStream,
}

enum StructKind {
	Named,
	Unnamed,
	Unit,
}

struct StructField<'a> {
	index: usize,
	ident: Option<&'a syn::Ident>,
	ty: &'a Type,
	skipped: bool,
}

impl<'a> StructField<'a> {
	fn label(&self) -> String {
		match self.ident {
			Some(ident) => ident.to_string(),
			None => self.index.to_string(),
		}
	}

	fn access(&self, receiver: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
		match self.ident {
			Some(ident) => quote! { #receiver.#ident },
			None => {
				let index = syn::Index::from(self.index);
				quote! { #receiver.#index }
			}
		}
	}

	fn init(&self, expr: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
		match self.ident {
			Some(ident) => quote! { #ident: #expr },
			None => expr,
		}
	}
}

fn parse_struct_fields(
	fields: &Fields,
) -> syn::Result<(StructKind, Vec<StructField<'_>>)> {
	let kind = match fields {
		Fields::Named(_) => StructKind::Named,
		Fields::Unnamed(_) => StructKind::Unnamed,
		Fields::Unit => StructKind::Unit,
	};
	let mut parsed = Vec::with_capacity(fields.len());
	for (index, field) in fields.iter().enumerate() {
		parsed.push(StructField {
			index,
			ident: field.ident.as_ref(),
			ty: &field.ty,
			skipped: field_skip_serialize(field)?,
		});
	}
	Ok((kind, parsed))
}

fn construct_self(
	kind: &StructKind,
	inits: &[proc_macro2::TokenStream],
) -> proc_macro2::TokenStream {
	match kind {
		StructKind::Named => quote! { Self { #(#inits,)* } },
		StructKind::Unnamed => quote! { Self(#(#inits,)*) },
		StructKind::Unit => quote! { Self },
	}
}

fn checked_advance_cursor(crate_path: &Path, ty: &Type) -> proc_macro2::TokenStream {
	quote! {
		let __bin_len = <#ty as #crate_path::BinSerialize>::serialized_len_at(bytes, cursor)?;
		cursor = cursor
			.checked_add(__bin_len)
			.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
	}
}

pub(crate) fn expand_bin_serialize(
	input: &DeriveInput,
) -> syn::Result<proc_macro2::TokenStream> {
	let ident = &input.ident;
	let options = serialize_type_options(input)?;
	let crate_path = &options.crate_path;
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

	let methods = match &input.data {
		Data::Struct(data) if options.fixed => expand_fixed_struct(
			crate_path,
			ident,
			&data.fields,
			options.debug_print,
			parallel_struct_enabled,
		)?,
		Data::Struct(data) => expand_reordered_struct(
			crate_path,
			ident,
			&generics,
			&data.fields,
			options.debug_print,
			parallel_struct_enabled,
		)?,
		Data::Enum(data) => expand_enum_serialize(
			crate_path,
			ident,
			&generics,
			data,
			options.debug_print,
		)?,
		Data::Union(_) => {
			return Err(syn::Error::new_spanned(
				input,
				"BinSerialize derive does not support unions",
			));
		}
	};

	let accessors_impl =
		expand_field_accessors_impl(input, &options, parallel_struct_enabled)?;
	let sequence_algorithm = methods.sequence_algorithm;
	let fixed_width = methods.fixed_width;
	let validated_region_mode = methods.validated_region_mode;
	let serialize_body = methods.serialize;
	let serialized_len_body = methods.serialized_len;
	let serialized_len_at_body = methods.serialized_len_at;
	let deserialize_body = methods.deserialize;
	let deserialize_par_body = methods.deserialize_par;
	let region_methods = methods.region_methods;
	let columnar_impl = methods.columnar_impl;

	Ok(quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::BinSerialize for #ident #ty_generics #where_clause {
			type DeserTarget = Self;
			type ArrayAlgorithm<const __BIN_ARRAY_LEN: usize> = #crate_path::StandardArrayAlgorithm;
			type SequenceAlgorithm = #sequence_algorithm;
			const FIXED_WIDTH: ::std::option::Option<usize> = #fixed_width;
			const VALIDATED_REGION_MODE: #crate_path::__private::ValidatedRegionMode = #validated_region_mode;

			fn serialize(&self, buffer: &mut ::std::vec::Vec<u8>) -> #crate_path::BinResult<()> {
				#serialize_body
			}

			#[inline]
			fn serialized_len(&self) -> #crate_path::BinResult<usize> {
				#serialized_len_body
			}

			#[inline]
			fn serialized_len_at(
				bytes: &[u8],
				offset: usize,
			) -> #crate_path::BinResult<usize> {
				#serialized_len_at_body
			}

			fn deserialize(
				reader: &mut #crate_path::BinReader<'_>
			) -> #crate_path::BinResult<Self> {
				#deserialize_body
			}

			fn deserialize_par(
				reader: &mut #crate_path::BinReader<'_>
			) -> #crate_path::BinResult<Self> {
				#deserialize_par_body
			}

			#region_methods
		}

		#columnar_impl
		#accessors_impl
	})
}

fn expand_fixed_struct(
	crate_path: &Path,
	type_ident: &syn::Ident,
	fields: &Fields,
	debug_print: bool,
	parallel_struct_enabled: bool,
) -> syn::Result<SerializeMethods> {
	let (kind, parsed) = parse_struct_fields(fields)?;
	let active: Vec<&StructField<'_>> =
		parsed.iter().filter(|f| !f.skipped).collect();
	let active_types: Vec<&Type> = active.iter().map(|f| f.ty).collect();
	let fixed_sizes: Vec<proc_macro2::TokenStream> = active_types
		.iter()
		.map(|ty| fixed_size_of(crate_path, ty))
		.collect();
	let fixed_total = quote! {
		0usize #(.checked_add(#fixed_sizes).expect("fixed binary size overflows usize"))*
	};
	// Force compile-time (post-monomorphization) validation of FIXED_WIDTH even for
	// generic `#[bin_serialize(fixed)]` structs instantiated with variable-width types.
	let fixed_total_const = quote! { const { #fixed_total } };

	let serialize_fields = active.iter().map(|field| {
		let access = field.access(quote! { self });
		quote! { #crate_path::BinSerialize::serialize(&#access, buffer)?; }
	});
	let serialize = quote! {
		buffer.reserve(#fixed_total_const);
		#(#serialize_fields)*
		::std::result::Result::Ok(())
	};

	let serialized_len = quote! { ::std::result::Result::Ok(#fixed_total_const) };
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
			<Self as #crate_path::BinSerialize>::decode_region(bytes)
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

	Ok(SerializeMethods {
		sequence_algorithm: quote! { #crate_path::FixedSequenceAlgorithm },
		fixed_width: quote! { ::std::option::Option::Some(#fixed_total) },
		validated_region_mode: quote! {
			#crate_path::__private::ValidatedRegionMode::Infallible
				#(.combine(<#active_types as #crate_path::BinSerialize>::VALIDATED_REGION_MODE))*
		},
		serialize,
		serialized_len,
		serialized_len_at,
		deserialize,
		deserialize_par,
		region_methods,
		columnar_impl: quote! {},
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
	let mut validate_steps = Vec::new();
	let mut is_valid_steps = Vec::new();
	let mut decode_validated_steps = Vec::new();
	let mut decode_validated_inits = Vec::new();
	let mut preceding_sizes: Vec<proc_macro2::TokenStream> = Vec::new();

	for field in fields {
		if field.skipped {
			let default_expr = quote! { ::std::default::Default::default() };
			decode_inits.push(field.init(default_expr.clone()));
			decode_validated_inits.push(field.init(default_expr));
			continue;
		}
		let ty = field.ty;
		let size = fixed_size_of(crate_path, ty);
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
			<#ty as #crate_path::BinSerialize>::encode_region(&#access, &mut bytes[#start_const..#end_const])?;
		});

		decode_steps.push(quote! {
			let #slot = <#ty as #crate_path::BinSerialize>::decode_region(&bytes[#start_const..#end_const])?;
		});
		decode_inits.push(field.init(quote! { #slot }));

		validate_steps.push(quote! {
			if !matches!(
				<#ty as #crate_path::BinSerialize>::VALIDATED_REGION_MODE,
				#crate_path::__private::ValidatedRegionMode::Infallible
			) {
				<#ty as #crate_path::BinSerialize>::validate_region(&bytes[#start_const..#end_const])?;
			}
		});

		is_valid_steps.push(quote! {
			ok &= matches!(
				<#ty as #crate_path::BinSerialize>::VALIDATED_REGION_MODE,
				#crate_path::__private::ValidatedRegionMode::Infallible
			) || <#ty as #crate_path::BinSerialize>::is_valid_region(&bytes[#start_const..#end_const]);
		});

		decode_validated_steps.push(quote! {
			let #slot = <#ty as #crate_path::BinSerialize>::decode_validated_region(&bytes[#start_const..#end_const])?;
		});
		decode_validated_inits.push(field.init(quote! { #slot }));
	}

	let decode_self = construct_self(kind, &decode_inits);
	let decode_validated_self = construct_self(kind, &decode_validated_inits);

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

		#[inline]
		fn validate_region(bytes: &[u8]) -> #crate_path::BinResult<()> {
			#check_len_result
			#(#validate_steps)*
			::std::result::Result::Ok(())
		}

		#[inline]
		fn is_valid_region(bytes: &[u8]) -> bool {
			if bytes.len() != #fixed_total {
				return false;
			}
			let mut ok = true;
			#(#is_valid_steps)*
			ok
		}

		#[inline]
		fn decode_validated_region(bytes: &[u8]) -> #crate_path::BinResult<Self> {
			#check_len_result
			#(#decode_validated_steps)*
			::std::result::Result::Ok(#decode_validated_self)
		}
	}
}

fn expand_reordered_struct(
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
				#crate_path::BinSerialize::serialize(&#access, buffer)?;
			}
		});
		var_ser.push(quote! {
			if !#fixed {
				#crate_path::BinSerialize::serialize(&#access, buffer)?;
			}
		});
		len_terms.push(quote! {
			let __bin_len = #crate_path::BinSerialize::serialized_len(&#access)?;
			__bin_total = __bin_total
				.checked_add(__bin_len)
				.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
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

	let serialize =
		quote! { #(#fixed_ser)* #(#var_ser)* ::std::result::Result::Ok(()) };
	let serialized_len = quote! {
		let mut __bin_total = 0usize;
		#(#len_terms)*
		::std::result::Result::Ok(__bin_total)
	};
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

	Ok(SerializeMethods {
		sequence_algorithm: quote! { #crate_path::ColumnarSequenceAlgorithm },
		fixed_width: quote! { ::std::option::Option::None },
		validated_region_mode: quote! { #crate_path::__private::ValidatedRegionMode::Unsupported },
		serialize,
		serialized_len,
		serialized_len_at,
		deserialize,
		deserialize_par,
		region_methods: default_region_methods(crate_path),
		columnar_impl,
	})
}

fn expand_reordered_struct_columnar(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	kind: &StructKind,
	fields: &[StructField<'_>],
	parallel_struct_enabled: bool,
) -> proc_macro2::TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let active: Vec<&StructField<'_>> =
		fields.iter().filter(|f| !f.skipped).collect();

	if active.is_empty() {
		let default_inits: Vec<_> = fields
			.iter()
			.map(|f| f.init(quote! { ::std::default::Default::default() }))
			.collect();
		let default_self = construct_self(kind, &default_inits);
		return quote! {
			#[allow(unused_variables, unused_mut)]
			impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
				const HAS_ZERO_WIRE_WIDTH: bool = true;

				fn serialize_column_slice(
					_values: &[Self],
					_buffer: &mut ::std::vec::Vec<u8>,
				) -> #crate_path::BinResult<()> {
					::std::result::Result::Ok(())
				}
				fn serialize_column_refs(
					_values: &[&Self],
					_buffer: &mut ::std::vec::Vec<u8>,
				) -> #crate_path::BinResult<()> {
					::std::result::Result::Ok(())
				}
				fn column_serialized_len_slice(_values: &[Self]) -> #crate_path::BinResult<usize> {
					::std::result::Result::Ok(0)
				}
				fn column_serialized_len_refs(_values: &[&Self]) -> #crate_path::BinResult<usize> {
					::std::result::Result::Ok(0)
				}
				fn column_serialized_len_at(
					bytes: &[u8],
					offset: usize,
					_count: usize,
				) -> #crate_path::BinResult<usize> {
					#crate_path::__private::ensure_len_at(bytes, offset, 0)?;
					::std::result::Result::Ok(0)
				}
				fn deserialize_column(
					_reader: &mut #crate_path::BinReader<'_>,
					count: usize,
				) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
					let mut out = ::std::vec::Vec::with_capacity(count);
					for _ in 0..count {
						out.push(#default_self);
					}
					::std::result::Result::Ok(out)
				}
				fn deserialize_column_par(
					reader: &mut #crate_path::BinReader<'_>,
					count: usize,
				) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
					Self::deserialize_column(reader, count)
				}
				fn deserialize_column_element(
					bytes: &[u8],
					offset: usize,
					_count: usize,
					_index: usize,
				) -> #crate_path::BinResult<Self> {
					#crate_path::__private::ensure_len_at(bytes, offset, 0)?;
					::std::result::Result::Ok(#default_self)
				}
			}
		};
	}

	let total_slots = fields.len();
	let mut min_bytes_terms = Vec::new();
	let mut all_hints = Vec::new();
	let mut all_direct_checks = Vec::new();
	let mut fixed_direct_checks = Vec::new();
	let mut needs_measure_checks = Vec::new();
	let mut measure_decls = Vec::new();
	let mut measure_steps = Vec::new();
	let mut measured_len_decls = Vec::new();
	let mut writer_decls = Vec::new();
	let mut fixed_writer_inits = Vec::new();
	let mut var_writer_inits = Vec::new();
	let mut all_tile_writes_slice = Vec::new();
	let mut all_tile_writes_refs = Vec::new();
	let mut all_writer_finishes = Vec::new();
	let mut fixed_only_len_decls = Vec::new();
	let mut fixed_only_writer_decls = Vec::new();
	let mut fixed_only_writer_inits = Vec::new();
	let mut fixed_only_tile_writes_slice = Vec::new();
	let mut fixed_only_tile_writes_refs = Vec::new();
	let mut fixed_only_writer_finishes = Vec::new();
	let mut fixed_ser = Vec::new();
	let mut var_ser = Vec::new();
	let mut fixed_len = Vec::new();
	let mut var_len = Vec::new();
	let mut fixed_len_at = Vec::new();
	let mut var_len_at = Vec::new();
	let mut fixed_deser = Vec::new();
	let mut var_deser = Vec::new();
	let mut fixed_deser_par_seq = Vec::new();
	let mut var_deser_par_seq = Vec::new();
	let mut drop_loops = Vec::new();
	let mut skip_inits = Vec::new();
	let mut elem_slots = Vec::new();
	let mut elem_fixed = Vec::new();
	let mut elem_var = Vec::new();
	let mut elem_inits = Vec::new();

	// Parallel column-decode pieces (used when `#[bin_serialize(par)]` & active >= 2).
	let mut par_send_checks = Vec::new();
	let mut par_scan_decls = Vec::new();
	let mut par_scan_fixed = Vec::new();
	let mut par_scan_var = Vec::new();
	let mut par_res_decls = Vec::new();
	let mut par_needs_scope_checks = Vec::new();
	let mut par_spawn_earlier = Vec::new();
	let mut par_inline_all = Vec::new();
	let mut par_take = Vec::new();
	let mut par_last = quote! {};
	let last_active_idx = active.len() - 1;

	for field in fields {
		let ty = field.ty;
		let slot_idx = field.index;
		let drop_place = field.access(quote! { (*__bin_ptr.add(__bin_i)) });
		drop_loops.push(quote! {
			if ::std::mem::needs_drop::<#ty>() {
				let __bin_written =
					__bin_counts[#slot_idx].load(::std::sync::atomic::Ordering::Acquire);
				for __bin_i in 0..__bin_written {
					unsafe {
						::std::ptr::drop_in_place(::std::ptr::addr_of_mut!(#drop_place));
					}
				}
			}
		});
		if field.skipped {
			let skip_place =
				field.access(quote! { (*__bin_ptr.as_ptr().add(__bin_idx)) });
			skip_inits.push(quote! {
				{
					let mut __bin_tracker = __bin_guard.tracker(#slot_idx);
					for __bin_idx in 0..count {
						unsafe {
							::std::ptr::addr_of_mut!(#skip_place)
								.write(::std::default::Default::default());
						}
						if ::std::mem::needs_drop::<#ty>() {
							__bin_tracker.mark_written(__bin_idx);
						}
					}
				}
			});
		}
	}

	for (active_idx, field) in active.iter().enumerate() {
		let ty = field.ty;
		let slot_idx = field.index;
		let fixed = field_is_fixed(crate_path, ty);
		let access_item = field.access(quote! { __bin_item });
		let write_place =
			field.access(quote! { (*__bin_ptr.as_ptr().add(__bin_idx)) });
		let seq_alg =
			quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
		let elem_slot = format_ident!("__bin_elem_{}", field.index);
		let m_ident = format_ident!("__bin_m_{}", field.index);
		let len_ident = format_ident!("__bin_dlen_{}", field.index);
		let w_ident = format_ident!("__bin_w_{}", field.index);

		all_direct_checks.push(quote! {
			&& <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::SUPPORTS_DIRECT_ENCODE
		});
		fixed_direct_checks.push(quote! {
			&& (!#fixed || (<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::SUPPORTS_DIRECT_ENCODE
				&& !<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE))
		});
		needs_measure_checks.push(quote! {
			|| <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE
		});
		measure_decls.push(quote! {
			let mut #m_ident = #crate_path::__private::DirectColumnMeasure::default();
		});
		measure_steps.push(quote! {
			if <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE {
				<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_measure_one(
					&#access_item,
					&mut #m_ident,
				)?;
			}
		});
		measured_len_decls.push(quote! {
			let #len_ident = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_measured_len(
				__bin_count,
				&#m_ident,
			)?;
			__bin_total = __bin_total
				.checked_add(#len_ident)
				.ok_or(#crate_path::BinError::LengthOverflow(#len_ident as u64))?;
		});
		writer_decls.push(quote! {
			let mut #w_ident = #crate_path::__private::DirectColumnWriter::single(&mut []);
		});
		fixed_writer_inits.push(quote! {
			if #fixed {
				let __bin_rem = __bin_spare.len();
				let (__bin_col_dst, __bin_rest) =
					::std::mem::take(&mut __bin_spare)
						.split_at_mut_checked(#len_ident)
						.ok_or(#crate_path::BinError::InvalidRegionLength {
							expected: #len_ident,
							actual: __bin_rem,
						})?;
				__bin_spare = __bin_rest;
				#w_ident = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_init_writer(
					__bin_col_dst,
					__bin_count,
					&#m_ident,
				)?;
			}
		});
		var_writer_inits.push(quote! {
			if !#fixed {
				let __bin_rem = __bin_spare.len();
				let (__bin_col_dst, __bin_rest) =
					::std::mem::take(&mut __bin_spare)
						.split_at_mut_checked(#len_ident)
						.ok_or(#crate_path::BinError::InvalidRegionLength {
							expected: #len_ident,
							actual: __bin_rem,
						})?;
				__bin_spare = __bin_rest;
				#w_ident = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_init_writer(
					__bin_col_dst,
					__bin_count,
					&#m_ident,
				)?;
			}
		});
		all_tile_writes_slice.push(quote! {
			<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_write_tile(
				&mut #w_ident,
				__bin_chunk.iter().map(|__bin_item| &#access_item),
				__bin_tile_len,
			)?;
		});
		all_tile_writes_refs.push(quote! {
			<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_write_tile(
				&mut #w_ident,
				__bin_chunk.iter().copied().map(|__bin_item| &#access_item),
				__bin_tile_len,
			)?;
		});
		all_writer_finishes.push(quote! {
			#w_ident.finish()?;
		});

		fixed_only_len_decls.push(quote! {
			let #len_ident = if #fixed {
				let __bin_l = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_measured_len(
					__bin_count,
					&#crate_path::__private::DirectColumnMeasure::default(),
				)?;
				__bin_fixed_total = __bin_fixed_total
					.checked_add(__bin_l)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_l as u64))?;
				__bin_l
			} else {
				0usize
			};
		});
		fixed_only_writer_decls.push(quote! {
			let mut #w_ident = #crate_path::__private::DirectColumnWriter::single(&mut []);
		});
		fixed_only_writer_inits.push(quote! {
			if #fixed {
				let __bin_rem = __bin_spare.len();
				let (__bin_col_dst, __bin_rest) =
					::std::mem::take(&mut __bin_spare)
						.split_at_mut_checked(#len_ident)
						.ok_or(#crate_path::BinError::InvalidRegionLength {
							expected: #len_ident,
							actual: __bin_rem,
						})?;
				__bin_spare = __bin_rest;
				#w_ident = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_init_writer(
					__bin_col_dst,
					__bin_count,
					&#crate_path::__private::DirectColumnMeasure::default(),
				)?;
			}
		});
		fixed_only_tile_writes_slice.push(quote! {
			if #fixed {
				<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_write_tile(
					&mut #w_ident,
					__bin_chunk.iter().map(|__bin_item| &#access_item),
					__bin_tile_len,
				)?;
			}
		});
		fixed_only_tile_writes_refs.push(quote! {
			if #fixed {
				<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_write_tile(
					&mut #w_ident,
					__bin_chunk.iter().copied().map(|__bin_item| &#access_item),
					__bin_tile_len,
				)?;
			}
		});
		fixed_only_writer_finishes.push(quote! {
			if #fixed {
				#w_ident.finish()?;
			}
		});

		min_bytes_terms.push(quote! {
			__bin_min = __bin_min.checked_add(
				<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::min_column_bytes(count)?,
			)?;
		});
		all_hints.push(quote! {
			__bin_total_hint = __bin_total_hint.saturating_add(
				<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_size_hint(
					__bin_iter.clone().map(|__bin_item| &#access_item),
					__bin_count,
				),
			);
		});

		let ser_step = quote! {
			<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::serialize_column(
				__bin_iter.clone().map(|__bin_item| &#access_item),
				__bin_count,
				buffer,
			)?;
		};
		let len_step = quote! {
			let __bin_col_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len(
				__bin_iter.clone().map(|__bin_item| &#access_item),
				__bin_count,
			)?;
			__bin_total = __bin_total
				.checked_add(__bin_col_len)
				.ok_or(#crate_path::BinError::LengthOverflow(__bin_col_len as u64))?;
		};
		let len_at_step = quote! {
			let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len_at(
				bytes,
				__bin_cursor,
				count,
			)?;
			__bin_cursor = __bin_cursor
				.checked_add(__bin_len)
				.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
		};
		let deser_step = quote! {
			{
				let mut __bin_tracker = __bin_guard.tracker(#slot_idx);
				<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::decode_column_into(
					reader,
					count,
					|__bin_idx, __bin_val| {
						unsafe {
							::std::ptr::addr_of_mut!(#write_place).write(__bin_val);
						}
						if ::std::mem::needs_drop::<#ty>() {
							__bin_tracker.mark_written(__bin_idx);
						}
					},
				)?;
			}
		};
		let deser_par_seq_step = quote! {
			{
				let mut __bin_tracker = __bin_guard.tracker(#slot_idx);
				<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::decode_column_par_into(
					reader,
					count,
					|__bin_idx, __bin_val| {
						unsafe {
							::std::ptr::addr_of_mut!(#write_place).write(__bin_val);
						}
						if ::std::mem::needs_drop::<#ty>() {
							__bin_tracker.mark_written(__bin_idx);
						}
					},
				)?;
			}
		};
		let elem_step = quote! {
			#elem_slot = ::std::option::Option::Some(
				<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::deserialize_column_element(
					bytes,
					__bin_cursor,
					count,
					index,
				)?,
			);
			let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len_at(
				bytes,
				__bin_cursor,
				count,
			)?;
			__bin_cursor = __bin_cursor
				.checked_add(__bin_len)
				.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
		};

		fixed_ser.push(quote! { if #fixed { #ser_step } });
		var_ser.push(quote! { if !#fixed { #ser_step } });
		fixed_len.push(quote! { if #fixed { #len_step } });
		var_len.push(quote! { if !#fixed { #len_step } });
		fixed_len_at.push(quote! { if #fixed { #len_at_step } });
		var_len_at.push(quote! { if !#fixed { #len_at_step } });

		fixed_deser.push(quote! { if #fixed { #deser_step } });
		var_deser.push(quote! { if !#fixed { #deser_step } });
		fixed_deser_par_seq.push(quote! { if #fixed { #deser_par_seq_step } });
		var_deser_par_seq.push(quote! { if !#fixed { #deser_par_seq_step } });

		elem_slots.push(quote! {
			let mut #elem_slot: ::std::option::Option<#ty> = ::std::option::Option::None;
		});
		elem_fixed.push(quote! { if #fixed { #elem_step } });
		elem_var.push(quote! { if !#fixed { #elem_step } });

		if parallel_struct_enabled {
			par_send_checks.push(quote! {
				#crate_path::__private::assert_send::<#ty>();
			});
			let start = format_ident!("__bin_col_{active_idx}_start");
			let end = format_ident!("__bin_col_{active_idx}_end");
			let res = format_ident!("__bin_col_{active_idx}_res");
			par_scan_decls.push(quote! {
				let mut #start = 0usize;
				let mut #end = 0usize;
			});
			let scan_step = quote! {
				#start = __bin_cursor;
				let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len_at(
					__bin_bytes,
					__bin_cursor,
					count,
				)?;
				__bin_cursor = __bin_cursor
					.checked_add(__bin_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
				#end = __bin_cursor;
			};
			par_scan_fixed.push(quote! { if #fixed { #scan_step } });
			par_scan_var.push(quote! { if !#fixed { #scan_step } });
			par_res_decls.push(quote! {
				let mut #res: ::std::option::Option<#crate_path::BinResult<()>> =
					::std::option::Option::None;
			});
			let decode_col_with_tracker = quote! {
				(|| -> #crate_path::BinResult<()> {
					let mut __bin_col_reader =
						#crate_path::BinReader::new(&__bin_bytes[#start..#end]);
					<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::decode_column_par_into(
						&mut __bin_col_reader,
						count,
						|__bin_idx, __bin_val| {
							unsafe {
								::std::ptr::addr_of_mut!(#write_place).write(__bin_val);
							}
							if ::std::mem::needs_drop::<#ty>() {
								__bin_tracker.mark_written(__bin_idx);
							}
						},
					)?;
					if !__bin_col_reader.is_empty() {
						return ::std::result::Result::Err(#crate_path::BinError::TrailingBytes(
							__bin_col_reader.remaining(),
						));
					}
					::std::result::Result::Ok(())
				})()
			};
			par_inline_all.push(quote! {
				{
					let mut __bin_tracker = __bin_guard.tracker(#slot_idx);
					#res = ::std::option::Option::Some(#decode_col_with_tracker);
				}
			});
			if active_idx < last_active_idx {
				par_needs_scope_checks.push(quote! { || (#end - #start > 256) });
				par_spawn_earlier.push(quote! {
					if #end - #start <= 256 {
						let mut __bin_tracker = #crate_path::__private::ColumnTracker::new(&__bin_counts[#slot_idx]);
						#res = ::std::option::Option::Some(#decode_col_with_tracker);
					} else {
						let __bin_slot = &mut #res;
						let mut __bin_tracker = #crate_path::__private::ColumnTracker::new(&__bin_counts[#slot_idx]);
						scope.spawn(move |_| {
							*__bin_slot = ::std::option::Option::Some(#decode_col_with_tracker);
						});
					}
				});
			} else {
				par_last = quote! {
					{
						let mut __bin_tracker = #crate_path::__private::ColumnTracker::new(&__bin_counts[#slot_idx]);
						#res = ::std::option::Option::Some(#decode_col_with_tracker);
					}
				};
			}
			par_take.push(quote! {
				#res.ok_or(#crate_path::BinError::PromiseCanceled)??;
			});
		}
	}

	for field in fields {
		if field.skipped {
			elem_inits
				.push(field.init(quote! { ::std::default::Default::default() }));
		} else {
			let elem_slot = format_ident!("__bin_elem_{}", field.index);
			elem_inits.push(field.init(quote! {
				#elem_slot.ok_or(#crate_path::BinError::InvalidValue {
					type_name: ::std::any::type_name::<Self>(),
					detail: "missing decoded column element field",
				})?
			}));
		}
	}

	let build_elem = construct_self(kind, &elem_inits);

	let reserve_block = quote! {
		let __bin_min_hint =
			<Self as #crate_path::__private::ColumnarSequence>::min_column_bytes(__bin_count)
				.unwrap_or(usize::MAX);
		if buffer.capacity() - buffer.len() < __bin_min_hint {
			let mut __bin_total_hint = 0usize;
			#(#all_hints)*
			buffer.reserve(__bin_total_hint);
		}
	};

	let min_bytes_check = quote! {
		let __bin_min_bytes =
			<Self as #crate_path::__private::ColumnarSequence>::min_column_bytes(count)
				.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
		if __bin_min_bytes > reader.remaining() {
			return ::std::result::Result::Err(#crate_path::BinError::UnexpectedEof {
				needed: __bin_min_bytes,
				remaining: reader.remaining(),
			});
		}
	};

	let guard_init = quote! {
		let __bin_guard = #crate_path::__private::ColumnInitGuard::<Self, #total_slots, _>::new(
			count,
			|__bin_ptr, __bin_counts| {
				#(#drop_loops)*
			},
		);
		let __bin_ptr = __bin_guard.base_ptr();
	};

	let deser_par_body = if parallel_struct_enabled {
		quote! {
			#(#par_send_checks)*
			#min_bytes_check
			let __bin_bytes = reader.bytes();
			let __bin_base = reader.position();
			let mut __bin_cursor = __bin_base;
			#(#par_scan_decls)*
			#(#par_scan_fixed)*
			#(#par_scan_var)*
			#guard_init
			#(#par_res_decls)*
			let __bin_needs_scope = false #(#par_needs_scope_checks)*;
			if __bin_needs_scope {
				let __bin_counts = __bin_guard.counts();
				#crate_path::__private::par::scope(|scope| {
					#(#par_spawn_earlier)*
					#par_last
				});
			} else {
				#(#par_inline_all)*
			}
			reader.skip(__bin_cursor - __bin_base)?;
			#(#par_take)*
			#(#skip_inits)*
			::std::result::Result::Ok(unsafe { __bin_guard.into_vec() })
		}
	} else {
		quote! {
			#min_bytes_check
			#guard_init
			#(#fixed_deser_par_seq)*
			#(#var_deser_par_seq)*
			#(#skip_inits)*
			::std::result::Result::Ok(unsafe { __bin_guard.into_vec() })
		}
	};

	quote! {
		#[allow(unused_variables, unused_mut, unsafe_code)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			#[inline]
			fn min_column_bytes(count: usize) -> ::std::option::Option<usize> {
				let mut __bin_min = 0usize;
				#(#min_bytes_terms)*
				::std::option::Option::Some(__bin_min)
			}

			fn column_size_hint_slice(values: &[Self]) -> usize {
				let __bin_iter = values.iter();
				let __bin_count = values.len();
				let mut __bin_total_hint = 0usize;
				#(#all_hints)*
				__bin_total_hint
			}

			fn serialize_slice_with_len(
				values: &[Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) -> #crate_path::BinResult<()> {
				let __bin_count = values.len();
				if __bin_count == 0 {
					return #crate_path::__private::write_len(buffer, 0);
				}
				let __bin_all_direct = true #(#all_direct_checks)*;
				if __bin_all_direct {
					#(#measure_decls)*
					let __bin_needs_measure = false #(#needs_measure_checks)*;
					if __bin_needs_measure {
						for __bin_item in values {
							#(#measure_steps)*
						}
					}
					let mut __bin_total = 0usize;
					#(#measured_len_decls)*
					let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count)?;
					let __bin_reserve = __bin_prefix
						.checked_add(__bin_total)
						.ok_or(#crate_path::BinError::LengthOverflow(__bin_total as u64))?;
					buffer.reserve(__bin_reserve);
					#crate_path::__private::write_len(buffer, __bin_count)?;
					let __bin_start = buffer.len();
					let __bin_spare_all = buffer.spare_capacity_mut();
					let __bin_spare_len = __bin_spare_all.len();
					let mut __bin_spare = __bin_spare_all.get_mut(..__bin_total).ok_or(
						#crate_path::BinError::InvalidRegionLength {
							expected: __bin_total,
							actual: __bin_spare_len,
						},
					)?;
					#(#writer_decls)*
					#(#fixed_writer_inits)*
					#(#var_writer_inits)*
					let _ = __bin_spare;
					for __bin_chunk in values.chunks(64) {
						let __bin_tile_len = __bin_chunk.len();
						#(#all_tile_writes_slice)*
					}
					#(#all_writer_finishes)*
					unsafe {
						buffer.set_len(__bin_start + __bin_total);
					}
					return ::std::result::Result::Ok(());
				}
				let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count)?;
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
				#crate_path::__private::write_len(buffer, __bin_count)?;
				<Self as #crate_path::__private::ColumnarSequence>::serialize_column_slice(values, buffer)
			}

			fn serialize_column_slice(
				values: &[Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) -> #crate_path::BinResult<()> {
				let __bin_count = values.len();
				let __bin_all_direct = true #(#all_direct_checks)*;
				if __bin_all_direct {
					#(#measure_decls)*
					let __bin_needs_measure = false #(#needs_measure_checks)*;
					if __bin_needs_measure {
						for __bin_item in values {
							#(#measure_steps)*
						}
					}
					let mut __bin_total = 0usize;
					#(#measured_len_decls)*
					buffer.reserve(__bin_total);
					let __bin_start = buffer.len();
					let __bin_spare_all = buffer.spare_capacity_mut();
					let __bin_spare_len = __bin_spare_all.len();
					let mut __bin_spare = __bin_spare_all.get_mut(..__bin_total).ok_or(
						#crate_path::BinError::InvalidRegionLength {
							expected: __bin_total,
							actual: __bin_spare_len,
						},
					)?;
					#(#writer_decls)*
					#(#fixed_writer_inits)*
					#(#var_writer_inits)*
					let _ = __bin_spare;
					for __bin_chunk in values.chunks(64) {
						let __bin_tile_len = __bin_chunk.len();
						#(#all_tile_writes_slice)*
					}
					#(#all_writer_finishes)*
					unsafe {
						buffer.set_len(__bin_start + __bin_total);
					}
					return ::std::result::Result::Ok(());
				}
				let __bin_iter = values.iter();
				#reserve_block
				let __bin_fixed_direct = true #(#fixed_direct_checks)*;
				if __bin_fixed_direct {
					let mut __bin_fixed_total = 0usize;
					#(#fixed_only_len_decls)*
					if __bin_fixed_total > 0 {
						buffer.reserve(__bin_fixed_total);
						let __bin_start = buffer.len();
						let __bin_spare_all = buffer.spare_capacity_mut();
						let __bin_spare_len = __bin_spare_all.len();
						let mut __bin_spare = __bin_spare_all
							.get_mut(..__bin_fixed_total)
							.ok_or(#crate_path::BinError::InvalidRegionLength {
								expected: __bin_fixed_total,
								actual: __bin_spare_len,
							})?;
						#(#fixed_only_writer_decls)*
						#(#fixed_only_writer_inits)*
						let _ = __bin_spare;
						for __bin_chunk in values.chunks(64) {
							let __bin_tile_len = __bin_chunk.len();
							#(#fixed_only_tile_writes_slice)*
						}
						#(#fixed_only_writer_finishes)*
						unsafe {
							buffer.set_len(__bin_start + __bin_fixed_total);
						}
					}
				} else {
					#(#fixed_ser)*
				}
				#(#var_ser)*
				::std::result::Result::Ok(())
			}

			fn serialize_column_refs(
				values: &[&Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) -> #crate_path::BinResult<()> {
				let __bin_count = values.len();
				let __bin_all_direct = true #(#all_direct_checks)*;
				if __bin_all_direct {
					#(#measure_decls)*
					let __bin_needs_measure = false #(#needs_measure_checks)*;
					if __bin_needs_measure {
						for &__bin_item in values {
							#(#measure_steps)*
						}
					}
					let mut __bin_total = 0usize;
					#(#measured_len_decls)*
					buffer.reserve(__bin_total);
					let __bin_start = buffer.len();
					let __bin_spare_all = buffer.spare_capacity_mut();
					let __bin_spare_len = __bin_spare_all.len();
					let mut __bin_spare = __bin_spare_all.get_mut(..__bin_total).ok_or(
						#crate_path::BinError::InvalidRegionLength {
							expected: __bin_total,
							actual: __bin_spare_len,
						},
					)?;
					#(#writer_decls)*
					#(#fixed_writer_inits)*
					#(#var_writer_inits)*
					let _ = __bin_spare;
					for __bin_chunk in values.chunks(64) {
						let __bin_tile_len = __bin_chunk.len();
						#(#all_tile_writes_refs)*
					}
					#(#all_writer_finishes)*
					unsafe {
						buffer.set_len(__bin_start + __bin_total);
					}
					return ::std::result::Result::Ok(());
				}
				let __bin_iter = values.iter().copied();
				#reserve_block
				let __bin_fixed_direct = true #(#fixed_direct_checks)*;
				if __bin_fixed_direct {
					let mut __bin_fixed_total = 0usize;
					#(#fixed_only_len_decls)*
					if __bin_fixed_total > 0 {
						buffer.reserve(__bin_fixed_total);
						let __bin_start = buffer.len();
						let __bin_spare_all = buffer.spare_capacity_mut();
						let __bin_spare_len = __bin_spare_all.len();
						let mut __bin_spare = __bin_spare_all
							.get_mut(..__bin_fixed_total)
							.ok_or(#crate_path::BinError::InvalidRegionLength {
								expected: __bin_fixed_total,
								actual: __bin_spare_len,
							})?;
						#(#fixed_only_writer_decls)*
						#(#fixed_only_writer_inits)*
						let _ = __bin_spare;
						for __bin_chunk in values.chunks(64) {
							let __bin_tile_len = __bin_chunk.len();
							#(#fixed_only_tile_writes_refs)*
						}
						#(#fixed_only_writer_finishes)*
						unsafe {
							buffer.set_len(__bin_start + __bin_fixed_total);
						}
					}
				} else {
					#(#fixed_ser)*
				}
				#(#var_ser)*
				::std::result::Result::Ok(())
			}

			fn column_serialized_len_slice(values: &[Self]) -> #crate_path::BinResult<usize> {
				let __bin_iter = values.iter();
				let __bin_count = values.len();
				let mut __bin_total = 0usize;
				#(#fixed_len)*
				#(#var_len)*
				::std::result::Result::Ok(__bin_total)
			}

			fn column_serialized_len_refs(values: &[&Self]) -> #crate_path::BinResult<usize> {
				let __bin_iter = values.iter().copied();
				let __bin_count = values.len();
				let mut __bin_total = 0usize;
				#(#fixed_len)*
				#(#var_len)*
				::std::result::Result::Ok(__bin_total)
			}

			fn column_serialized_len_at(
				bytes: &[u8],
				offset: usize,
				count: usize,
			) -> #crate_path::BinResult<usize> {
				let mut __bin_cursor = offset;
				#(#fixed_len_at)*
				#(#var_len_at)*
				::std::result::Result::Ok(__bin_cursor - offset)
			}

			fn deserialize_column(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#min_bytes_check
				#guard_init
				#(#fixed_deser)*
				#(#var_deser)*
				#(#skip_inits)*
				::std::result::Result::Ok(unsafe { __bin_guard.into_vec() })
			}

			fn deserialize_column_par(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#deser_par_body
			}

			fn deserialize_column_element(
				bytes: &[u8],
				offset: usize,
				count: usize,
				index: usize,
			) -> #crate_path::BinResult<Self> {
				let mut __bin_cursor = offset;
				#(#elem_slots)*
				#(#elem_fixed)*
				#(#elem_var)*
				::std::result::Result::Ok(#build_elem)
			}
		}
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

fn expand_parallel_struct_deserialize(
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
			let size = fixed_size_of(crate_path, ty);
			scan_fixed_fields.push(quote! {
				#start = __bin_cursor;
				let __bin_len = const { #size };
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
				let mut __bin_field_reader =
					#crate_path::BinReader::new(&__bin_bytes[#start..#end]);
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
			// Tiny fixed-width fields decode in a few instructions; spawning them onto
			// the thread pool costs more than decoding them inline.
			let is_tiny_fixed = quote! {
				::std::matches!(
					<#ty as #crate_path::BinSerialize>::FIXED_WIDTH,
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
		let __bin_bytes = reader.bytes();
		let __bin_base = reader.position();
		let mut __bin_cursor = __bin_base;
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
		reader.skip(__bin_cursor - __bin_base)?;
		#(#take_fields)*
		::std::result::Result::Ok(#constructed)
	}
}

fn expand_enum_serialize(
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
				let bindings = (0..fields.named.len())
					.map(|field_index| format_ident!("__bin_field_{field_index}"))
					.collect::<Vec<_>>();
				let serialize_fields = bindings.iter().map(|binding| {
					quote! { #crate_path::BinSerialize::serialize(#binding, buffer)?; }
				});
				let len_fields = bindings.iter().map(|binding| {
					quote! {
						let __bin_len = #crate_path::BinSerialize::serialized_len(#binding)?;
						__bin_total = __bin_total
							.checked_add(__bin_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
					}
				});
				let len_at_fields = fields
					.named
					.iter()
					.map(|field| checked_advance_cursor(crate_path, &field.ty));
				let deserialize_fields = fields.named.iter().map(|field| {
					let name = field.ident.as_ref().expect("named field");
					let field_name = format!("{variant_ident}::{name}");
					let value = deserialize_field_expr(
						crate_path,
						type_ident,
						quote! { #field_name },
						&field.ty,
						quote! { reader },
						false,
						debug_print,
					);
					quote! { #name: #value }
				});
				let deserialize_par_fields = fields.named.iter().map(|field| {
					let name = field.ident.as_ref().expect("named field");
					let field_name = format!("{variant_ident}::{name}");
					let value = deserialize_field_expr(
						crate_path,
						type_ident,
						quote! { #field_name },
						&field.ty,
						quote! { reader },
						true,
						debug_print,
					);
					quote! { #name: #value }
				});

				serialize_arms.push(quote! {
					#type_ident::#variant_ident { #(#names: #bindings,)* } => {
						#crate_path::BinSerialize::serialize(&#tag, buffer)?;
						#(#serialize_fields)*
						::std::result::Result::Ok(())
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident { #(#names: #bindings,)* } => {
						let mut __bin_total = #crate_path::BinSerialize::serialized_len(&#tag)?;
						#(#len_fields)*
						::std::result::Result::Ok(__bin_total)
					}
				});
				len_at_arms.push(quote! {
					#tag => {
						let __bin_tag_len = <u32 as #crate_path::BinSerialize>::serialized_len_at(bytes, offset)?;
						let mut cursor = offset
							.checked_add(__bin_tag_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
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
				let bindings = (0..fields.unnamed.len())
					.map(|field_index| {
						syn::Ident::new(
							&format!("__bin_field_{field_index}"),
							variant.span(),
						)
					})
					.collect::<Vec<_>>();
				let serialize_fields = bindings.iter().map(|binding| {
					quote! { #crate_path::BinSerialize::serialize(#binding, buffer)?; }
				});
				let len_fields = bindings.iter().map(|binding| {
					quote! {
						let __bin_len = #crate_path::BinSerialize::serialized_len(#binding)?;
						__bin_total = __bin_total
							.checked_add(__bin_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
					}
				});
				let len_at_fields = fields
					.unnamed
					.iter()
					.map(|field| checked_advance_cursor(crate_path, &field.ty));
				let deserialize_fields =
					fields.unnamed.iter().enumerate().map(|(index, field)| {
						let field_name = format!("{variant_ident}::{index}");
						deserialize_field_expr(
							crate_path,
							type_ident,
							quote! { #field_name },
							&field.ty,
							quote! { reader },
							false,
							debug_print,
						)
					});
				let deserialize_par_fields =
					fields.unnamed.iter().enumerate().map(|(index, field)| {
						let field_name = format!("{variant_ident}::{index}");
						deserialize_field_expr(
							crate_path,
							type_ident,
							quote! { #field_name },
							&field.ty,
							quote! { reader },
							true,
							debug_print,
						)
					});

				serialize_arms.push(quote! {
					#type_ident::#variant_ident(#(#bindings,)*) => {
						#crate_path::BinSerialize::serialize(&#tag, buffer)?;
						#(#serialize_fields)*
						::std::result::Result::Ok(())
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident(#(#bindings,)*) => {
						let mut __bin_total = #crate_path::BinSerialize::serialized_len(&#tag)?;
						#(#len_fields)*
						::std::result::Result::Ok(__bin_total)
					}
				});
				len_at_arms.push(quote! {
					#tag => {
						let __bin_tag_len = <u32 as #crate_path::BinSerialize>::serialized_len_at(bytes, offset)?;
						let mut cursor = offset
							.checked_add(__bin_tag_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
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
						#crate_path::BinSerialize::serialize(&#tag, buffer)
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident => #crate_path::BinSerialize::serialized_len(&#tag)
				});
				len_at_arms.push(quote! {
					#tag => <u32 as #crate_path::BinSerialize>::serialized_len_at(bytes, offset)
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

	let (sequence_algorithm, columnar_impl) = if all_unit {
		let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
		let variant_count = data.variants.len();
		let to_dense_arms: Vec<_> = data
			.variants
			.iter()
			.enumerate()
			.map(|(v_idx, variant)| {
				let v_ident = &variant.ident;
				quote! { #type_ident::#v_ident => #v_idx }
			})
			.collect();
		let from_dense_arms: Vec<_> = data
			.variants
			.iter()
			.enumerate()
			.map(|(v_idx, variant)| {
				let v_ident = &variant.ident;
				quote! { #v_idx => ::std::option::Option::Some(#type_ident::#v_ident) }
			})
			.collect();
		(
			quote! { #crate_path::UnitEnumSequenceAlgorithm },
			quote! {
				impl #impl_generics #crate_path::__private::UnitEnumColumn for #type_ident #ty_generics #where_clause {
					const VARIANT_COUNT: usize = #variant_count;

					#[inline]
					fn to_dense_tag(&self) -> usize {
						match self {
							#(#to_dense_arms,)*
						}
					}

					#[inline]
					fn from_dense_tag(tag: usize) -> ::std::option::Option<Self> {
						match tag {
							#(#from_dense_arms,)*
							_ => ::std::option::Option::None,
						}
					}
				}
			},
		)
	} else {
		(
			quote! { #crate_path::ColumnarSequenceAlgorithm },
			expand_enum_columnar(crate_path, type_ident, generics, data),
		)
	};

	Ok(SerializeMethods {
		sequence_algorithm,
		fixed_width: quote! { ::std::option::Option::None },
		validated_region_mode: quote! { #crate_path::__private::ValidatedRegionMode::Unsupported },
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
			if offset > bytes.len() {
				return ::std::result::Result::Err(#crate_path::BinError::UnexpectedEof {
					needed: ::std::mem::size_of::<u32>(),
					remaining: 0,
				});
			}
			let mut tag_reader = #crate_path::BinReader::new(&bytes[offset..]);
			let tag = <u32 as #crate_path::BinSerialize>::deserialize(&mut tag_reader)?;
			match tag {
				#(#len_at_arms,)*
				other => ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		deserialize: quote! {
			let tag = <u32 as #crate_path::BinSerialize>::deserialize(reader)?;
			match tag {
				#(#deserialize_arms,)*
				other => ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		deserialize_par: quote! {
			let tag = <u32 as #crate_path::BinSerialize>::deserialize(reader)?;
			match tag {
				#(#deserialize_par_arms,)*
				other => ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		region_methods: default_region_methods(crate_path),
		columnar_impl,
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
) -> proc_macro2::TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let variant_count = data.variants.len();

	if variant_count == 0 {
		return quote! {
			#[allow(unused_variables, unused_mut)]
			impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
				fn serialize_column_slice(
					_values: &[Self],
					_buffer: &mut ::std::vec::Vec<u8>,
				) -> #crate_path::BinResult<()> {
					::std::result::Result::Ok(())
				}
				fn serialize_column_refs(
					_values: &[&Self],
					_buffer: &mut ::std::vec::Vec<u8>,
				) -> #crate_path::BinResult<()> {
					::std::result::Result::Ok(())
				}
				fn column_serialized_len_slice(_values: &[Self]) -> #crate_path::BinResult<usize> {
					::std::result::Result::Ok(0)
				}
				fn column_serialized_len_refs(_values: &[&Self]) -> #crate_path::BinResult<usize> {
					::std::result::Result::Ok(0)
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
		};
	}

	let all_unit = data
		.variants
		.iter()
		.all(|v| matches!(v.fields, Fields::Unit));
	let has_zero_wire_width = variant_count == 1 && all_unit;

	// Build tag classification match arms: `&Self -> usize` (dense variant index).
	let tag_index_arms: Vec<_> = data
		.variants
		.iter()
		.enumerate()
		.map(|(v_idx, variant)| {
			let pat = enum_variant_wild_pattern(type_ident, variant);
			quote! { #pat => #v_idx }
		})
		.collect();

	// Tag column encode / len / decode / element-lookup code based on `variant_count`.
	let (
		tag_serialize,
		tag_len_expr,
		tag_read_and_tally,
		tag_at_and_tally,
		tag_elem_and_rank,
		tag_reconstruct_loop_head,
		tag_reconstruct_val,
	) = if variant_count == 1 {
		(
			quote! {
				__bin_counts[0] = __bin_count;
			},
			quote! { 0usize },
			quote! {
				let mut __bin_counts = [0usize; 1];
				__bin_counts[0] = count;
			},
			quote! {
				#crate_path::__private::ensure_len_at(bytes, offset, 0)?;
				let mut __bin_cursor = offset;
				let mut __bin_counts = [0usize; 1];
				__bin_counts[0] = count;
			},
			quote! {
				#crate_path::__private::ensure_len_at(bytes, offset, 0)?;
				let mut __bin_cursor = offset;
				let mut __bin_counts = [0usize; 1];
				__bin_counts[0] = count;
				let __bin_target_tag = 0usize;
				let __bin_target_rank = index;
			},
			quote! { for _ in 0..count },
			quote! { 0usize },
		)
	} else if variant_count == 2 {
		(
			quote! {
				let __bin_bitmap_start = buffer.len();
				#crate_path::__private::write_bitmask_iter(
					__bin_iter.clone().map(|__bin_item| {
						let __bin_idx = match __bin_item { #(#tag_index_arms,)* };
						__bin_idx == 1
					}),
					__bin_count,
					buffer,
				);
				let __bin_ones = #crate_path::__private::count_bitmap_ones(
					&buffer[__bin_bitmap_start..],
					__bin_count,
				);
				__bin_counts[0] = __bin_count - __bin_ones;
				__bin_counts[1] = __bin_ones;
			},
			quote! { __bin_count.div_ceil(8) },
			quote! {
				let __bin_tag_bytes = reader.read_exact(count.div_ceil(8))?;
				let __bin_ones = #crate_path::__private::count_bitmap_ones(__bin_tag_bytes, count);
				let __bin_counts = [count - __bin_ones, __bin_ones];
			},
			quote! {
				let __bin_tag_len = count.div_ceil(8);
				#crate_path::__private::ensure_len_at(bytes, offset, __bin_tag_len)?;
				let __bin_tag_bytes = &bytes[offset..offset + __bin_tag_len];
				let __bin_ones = #crate_path::__private::count_bitmap_ones(__bin_tag_bytes, count);
				let __bin_counts = [count - __bin_ones, __bin_ones];
				let mut __bin_cursor = offset
					.checked_add(__bin_tag_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
			},
			quote! {
				let __bin_tag_len = count.div_ceil(8);
				#crate_path::__private::ensure_len_at(bytes, offset, __bin_tag_len)?;
				let __bin_tag_bytes = &bytes[offset..offset + __bin_tag_len];
				let __bin_ones = #crate_path::__private::count_bitmap_ones(__bin_tag_bytes, count);
				let __bin_counts = [count - __bin_ones, __bin_ones];
				let __bin_is_one = #crate_path::__private::read_bit_at(__bin_tag_bytes, index);
				let __bin_ones_before = #crate_path::__private::count_bitmap_ones(__bin_tag_bytes, index);
				let __bin_target_tag = if __bin_is_one { 1usize } else { 0usize };
				let __bin_target_rank = if __bin_is_one { __bin_ones_before } else { index - __bin_ones_before };
				let mut __bin_cursor = offset
					.checked_add(__bin_tag_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
			},
			quote! { for __bin_i in 0..count },
			quote! {
				if #crate_path::__private::read_bit_at(__bin_tag_bytes, __bin_i) { 1usize } else { 0usize }
			},
		)
	} else if variant_count <= 256 {
		let max_v = variant_count;
		(
			quote! {
				buffer.reserve(__bin_count);
				for __bin_item in __bin_iter.clone() {
					let __bin_idx = match __bin_item { #(#tag_index_arms,)* };
					__bin_counts[__bin_idx] += 1;
					buffer.push(__bin_idx as u8);
				}
			},
			quote! { __bin_count },
			quote! {
				let __bin_tag_bytes = reader.read_exact(count)?;
				let mut __bin_counts = [0usize; #variant_count];
				for &__bin_t in __bin_tag_bytes {
					let __bin_idx = usize::from(__bin_t);
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: u32::from(__bin_t),
						});
					}
					__bin_counts[__bin_idx] += 1;
				}
			},
			quote! {
				#crate_path::__private::ensure_len_at(bytes, offset, count)?;
				let __bin_tag_bytes = &bytes[offset..offset + count];
				let mut __bin_counts = [0usize; #variant_count];
				for &__bin_t in __bin_tag_bytes {
					let __bin_idx = usize::from(__bin_t);
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: u32::from(__bin_t),
						});
					}
					__bin_counts[__bin_idx] += 1;
				}
				let mut __bin_cursor = offset
					.checked_add(count)
					.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
			},
			quote! {
				#crate_path::__private::ensure_len_at(bytes, offset, count)?;
				let __bin_tag_bytes = &bytes[offset..offset + count];
				let mut __bin_counts = [0usize; #variant_count];
				let mut __bin_target_tag = 0usize;
				let mut __bin_target_rank = 0usize;
				for (__bin_i, &__bin_t) in __bin_tag_bytes.iter().enumerate() {
					let __bin_idx = usize::from(__bin_t);
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: u32::from(__bin_t),
						});
					}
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
			quote! { for &__bin_t in __bin_tag_bytes },
			quote! { usize::from(__bin_t) },
		)
	} else if variant_count <= 65_536 {
		let max_v = variant_count;
		(
			quote! {
				let __bin_tag_len = __bin_count
					.checked_mul(2)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_count as u64))?;
				buffer.reserve(__bin_tag_len);
				for __bin_item in __bin_iter.clone() {
					let __bin_idx = match __bin_item { #(#tag_index_arms,)* };
					__bin_counts[__bin_idx] += 1;
					buffer.extend_from_slice(&(__bin_idx as u16).to_le_bytes());
				}
			},
			quote! {
				__bin_count
					.checked_mul(2)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_count as u64))?
			},
			quote! {
				let __bin_tag_len = count.checked_mul(2).ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
				let __bin_tag_bytes = reader.read_exact(__bin_tag_len)?;
				let mut __bin_counts = [0usize; #variant_count];
				for __bin_chunk in __bin_tag_bytes.chunks_exact(2) {
					let __bin_t = u16::from_le_bytes([__bin_chunk[0], __bin_chunk[1]]);
					let __bin_idx = usize::from(__bin_t);
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: u32::from(__bin_t),
						});
					}
					__bin_counts[__bin_idx] += 1;
				}
			},
			quote! {
				let __bin_tag_len = count.checked_mul(2).ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
				#crate_path::__private::ensure_len_at(bytes, offset, __bin_tag_len)?;
				let __bin_tag_bytes = &bytes[offset..offset + __bin_tag_len];
				let mut __bin_counts = [0usize; #variant_count];
				for __bin_chunk in __bin_tag_bytes.chunks_exact(2) {
					let __bin_t = u16::from_le_bytes([__bin_chunk[0], __bin_chunk[1]]);
					let __bin_idx = usize::from(__bin_t);
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: u32::from(__bin_t),
						});
					}
					__bin_counts[__bin_idx] += 1;
				}
				let mut __bin_cursor = offset
					.checked_add(__bin_tag_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
			},
			quote! {
				let __bin_tag_len = count.checked_mul(2).ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
				#crate_path::__private::ensure_len_at(bytes, offset, __bin_tag_len)?;
				let __bin_tag_bytes = &bytes[offset..offset + __bin_tag_len];
				let mut __bin_counts = [0usize; #variant_count];
				let mut __bin_target_tag = 0usize;
				let mut __bin_target_rank = 0usize;
				for (__bin_i, __bin_chunk) in __bin_tag_bytes.chunks_exact(2).enumerate() {
					let __bin_t = u16::from_le_bytes([__bin_chunk[0], __bin_chunk[1]]);
					let __bin_idx = usize::from(__bin_t);
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: u32::from(__bin_t),
						});
					}
					if __bin_i == index {
						__bin_target_tag = __bin_idx;
						__bin_target_rank = __bin_counts[__bin_idx];
					}
					__bin_counts[__bin_idx] += 1;
				}
				let mut __bin_cursor = offset
					.checked_add(__bin_tag_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
			},
			quote! { for __bin_chunk in __bin_tag_bytes.chunks_exact(2) },
			quote! { usize::from(u16::from_le_bytes([__bin_chunk[0], __bin_chunk[1]])) },
		)
	} else {
		let max_v = variant_count;
		(
			quote! {
				let __bin_tag_len = __bin_count
					.checked_mul(4)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_count as u64))?;
				buffer.reserve(__bin_tag_len);
				for __bin_item in __bin_iter.clone() {
					let __bin_idx = match __bin_item { #(#tag_index_arms,)* };
					__bin_counts[__bin_idx] += 1;
					buffer.extend_from_slice(&(__bin_idx as u32).to_le_bytes());
				}
			},
			quote! {
				__bin_count
					.checked_mul(4)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_count as u64))?
			},
			quote! {
				let __bin_tag_len = count.checked_mul(4).ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
				let __bin_tag_bytes = reader.read_exact(__bin_tag_len)?;
				let mut __bin_counts = [0usize; #variant_count];
				for __bin_chunk in __bin_tag_bytes.chunks_exact(4) {
					let __bin_t = u32::from_le_bytes([__bin_chunk[0], __bin_chunk[1], __bin_chunk[2], __bin_chunk[3]]);
					let __bin_idx = __bin_t as usize;
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: __bin_t,
						});
					}
					__bin_counts[__bin_idx] += 1;
				}
			},
			quote! {
				let __bin_tag_len = count.checked_mul(4).ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
				#crate_path::__private::ensure_len_at(bytes, offset, __bin_tag_len)?;
				let __bin_tag_bytes = &bytes[offset..offset + __bin_tag_len];
				let mut __bin_counts = [0usize; #variant_count];
				for __bin_chunk in __bin_tag_bytes.chunks_exact(4) {
					let __bin_t = u32::from_le_bytes([__bin_chunk[0], __bin_chunk[1], __bin_chunk[2], __bin_chunk[3]]);
					let __bin_idx = __bin_t as usize;
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: __bin_t,
						});
					}
					__bin_counts[__bin_idx] += 1;
				}
				let mut __bin_cursor = offset
					.checked_add(__bin_tag_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
			},
			quote! {
				let __bin_tag_len = count.checked_mul(4).ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
				#crate_path::__private::ensure_len_at(bytes, offset, __bin_tag_len)?;
				let __bin_tag_bytes = &bytes[offset..offset + __bin_tag_len];
				let mut __bin_counts = [0usize; #variant_count];
				let mut __bin_target_tag = 0usize;
				let mut __bin_target_rank = 0usize;
				for (__bin_i, __bin_chunk) in __bin_tag_bytes.chunks_exact(4).enumerate() {
					let __bin_t = u32::from_le_bytes([__bin_chunk[0], __bin_chunk[1], __bin_chunk[2], __bin_chunk[3]]);
					let __bin_idx = __bin_t as usize;
					if __bin_idx >= #max_v {
						return ::std::result::Result::Err(#crate_path::BinError::InvalidEnumTag {
							type_name: ::std::any::type_name::<Self>(),
							tag: __bin_t,
						});
					}
					if __bin_i == index {
						__bin_target_tag = __bin_idx;
						__bin_target_rank = __bin_counts[__bin_idx];
					}
					__bin_counts[__bin_idx] += 1;
				}
				let mut __bin_cursor = offset
					.checked_add(__bin_tag_len)
					.ok_or(#crate_path::BinError::LengthOverflow(__bin_tag_len as u64))?;
			},
			quote! { for __bin_chunk in __bin_tag_bytes.chunks_exact(4) },
			quote! {
				u32::from_le_bytes([__bin_chunk[0], __bin_chunk[1], __bin_chunk[2], __bin_chunk[3]]) as usize
			},
		)
	};

	let mut variant_ser_blocks = Vec::new();
	let mut variant_bucket_ser_blocks = Vec::new();
	let mut variant_bucket_hints = Vec::new();
	let mut variant_min_payload_terms = Vec::new();
	let mut variant_steps = Vec::new();
	let mut variant_len_blocks = Vec::new();
	let mut variant_len_at_blocks = Vec::new();
	let mut variant_deser_blocks = Vec::new();
	let mut variant_deser_par_blocks = Vec::new();
	let mut reconstruct_arms = Vec::new();
	let mut elem_blocks = Vec::new();

	// Zero-alloc direct-scatter pieces (used when every structural field is
	// `SUPPORTS_DIRECT_ENCODE && DIRECT_BYTE_ALIGNED`).
	let mut direct_field_checks = Vec::new();
	let mut direct_needs_measure_checks = Vec::new();
	let mut direct_measure_decls = Vec::new();
	let mut direct_measure_ifs = Vec::new();
	let mut direct_len_decls = Vec::new();
	let mut direct_writer_inits = Vec::new();
	let mut direct_scatter_arms_with_tag = Vec::new();
	let mut direct_scatter_arms_no_tag = Vec::new();
	let mut direct_writer_finishes = Vec::new();

	for (v_idx, variant) in data.variants.iter().enumerate() {
		let variant_ident = &variant.ident;
		let direct_write_tag = if variant_count == 1 || variant_count == 2 {
			quote! {}
		} else if variant_count <= 256 {
			let tag_u8 = v_idx as u8;
			quote! { __bin_tag_writer.write_u8(#tag_u8)?; }
		} else if variant_count <= 65_536 {
			let tag_u16 = v_idx as u16;
			quote! { __bin_tag_writer.write_fixed((#tag_u16).to_le_bytes())?; }
		} else {
			let tag_u32 = v_idx as u32;
			quote! { __bin_tag_writer.write_fixed((#tag_u32).to_le_bytes())?; }
		};
		match &variant.fields {
			Fields::Unit => {
				variant_steps.push(quote! { 0usize });
				direct_scatter_arms_with_tag.push(quote! {
					#type_ident::#variant_ident => {
						#direct_write_tag
					}
				});
				direct_scatter_arms_no_tag.push(quote! {
					#type_ident::#variant_ident => {}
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
			Fields::Named(named) => {
				variant_steps.push(quote! { 1usize });
				let mut field_ser = Vec::new();
				let mut field_bucket_ser = Vec::new();
				let mut field_bucket_hint = Vec::new();
				let mut field_min_payload = Vec::new();
				let mut field_len = Vec::new();
				let mut field_len_at = Vec::new();
				let mut field_deser = Vec::new();
				let mut field_deser_par = Vec::new();
				let mut field_reconstruct = Vec::new();
				let mut field_elem_decode = Vec::new();
				let mut direct_pat_fields = Vec::new();
				let mut direct_variant_needs_measure = Vec::new();
				let mut direct_measure_steps = Vec::new();
				let mut direct_write_steps = Vec::new();

				for (f_idx, field) in named.named.iter().enumerate() {
					let f_ident = field.ident.as_ref().expect("named field");
					let ty = &field.ty;
					let seq_alg = quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
					let pat = enum_variant_field_pattern(type_ident, variant, f_idx);
					let col_iter = format_ident!("__bin_v{v_idx}_f{f_idx}");
					let elem_var = format_ident!("__bin_elem_v{v_idx}_f{f_idx}");
					let f_bind = format_ident!("__bin_f{f_idx}");
					let m_ident = format_ident!("__bin_m_v{v_idx}_f{f_idx}");
					let dlen_ident = format_ident!("__bin_dlen_v{v_idx}_f{f_idx}");
					let w_ident = format_ident!("__bin_w_v{v_idx}_f{f_idx}");

					direct_field_checks.push(quote! {
						&& <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::SUPPORTS_DIRECT_ENCODE
						&& <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_BYTE_ALIGNED
					});
					direct_needs_measure_checks.push(quote! {
						|| <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE
					});
					direct_variant_needs_measure.push(quote! {
						|| <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE
					});
					direct_measure_decls.push(quote! {
						let mut #m_ident = #crate_path::__private::DirectColumnMeasure::default();
					});
					direct_pat_fields.push(quote! { #f_ident: #f_bind });
					direct_measure_steps.push(quote! {
						if <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE {
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_measure_one(
								#f_bind,
								&mut #m_ident,
							)?;
						}
					});
					direct_len_decls.push(quote! {
						let #dlen_ident = if __bin_counts[#v_idx] > 0 {
							let __bin_l = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_measured_len(
								__bin_counts[#v_idx],
								&#m_ident,
							)?;
							__bin_total = __bin_total
								.checked_add(__bin_l)
								.ok_or(#crate_path::BinError::LengthOverflow(__bin_l as u64))?;
							__bin_l
						} else {
							0usize
						};
					});
					direct_writer_inits.push(quote! {
						let mut #w_ident = if __bin_counts[#v_idx] > 0 {
							let __bin_rem = __bin_spare.len();
							let (__bin_col_dst, __bin_rest) =
								::std::mem::take(&mut __bin_spare)
									.split_at_mut_checked(#dlen_ident)
									.ok_or(#crate_path::BinError::InvalidRegionLength {
										expected: #dlen_ident,
										actual: __bin_rem,
									})?;
							__bin_spare = __bin_rest;
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_init_writer(
								__bin_col_dst,
								__bin_counts[#v_idx],
								&#m_ident,
							)?
						} else {
							#crate_path::__private::DirectColumnWriter::single(&mut [])
						};
					});
					direct_write_steps.push(quote! {
						<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_write_one(
							&mut #w_ident,
							#f_bind,
						)?;
					});
					direct_writer_finishes.push(quote! {
						#w_ident.finish()?;
					});

					field_ser.push(quote! {
						<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::serialize_column(
							__bin_iter.clone().filter_map(|__bin_item| match __bin_item {
								#pat => ::std::option::Option::Some(__bin_val),
								_ => ::std::option::Option::None,
							}),
							__bin_vcount,
							buffer,
						)?;
					});
					field_bucket_ser.push(quote! {
						<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::serialize_column(
							__bin_bucket.iter().filter_map(|__bin_item| match *__bin_item {
								#pat => ::std::option::Option::Some(__bin_val),
								_ => ::std::option::Option::None,
							}),
							__bin_vcount,
							buffer,
						)?;
					});
					field_bucket_hint.push(quote! {
						__bin_payload_hint = __bin_payload_hint.saturating_add(
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_size_hint(
								__bin_bucket.iter().filter_map(|__bin_item| match *__bin_item {
									#pat => ::std::option::Option::Some(__bin_val),
									_ => ::std::option::Option::None,
								}),
								__bin_vcount,
							),
						);
					});
					field_min_payload.push(quote! {
						__bin_min_payload = __bin_min_payload.saturating_add(
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::min_column_bytes(__bin_vcount)
								.unwrap_or(usize::MAX),
						);
					});
					field_len.push(quote! {
						let __bin_flen = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len(
							__bin_iter.clone().filter_map(|__bin_item| match __bin_item {
								#pat => ::std::option::Option::Some(__bin_val),
								_ => ::std::option::Option::None,
							}),
							__bin_vcount,
						)?;
						__bin_total = __bin_total
							.checked_add(__bin_flen)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_flen as u64))?;
					});
					field_len_at.push(quote! {
						let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len_at(
							bytes, __bin_cursor, __bin_vcount,
						)?;
						__bin_cursor = __bin_cursor
							.checked_add(__bin_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
					});
					field_deser.push(quote! {
						let mut #col_iter = if __bin_counts[#v_idx] > 0 {
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::deserialize_column(
								reader, __bin_counts[#v_idx],
							)?
						} else {
							::std::vec::Vec::new()
						}
						.into_iter();
					});
					field_deser_par.push(quote! {
						let mut #col_iter = if __bin_counts[#v_idx] > 0 {
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::deserialize_column_par(
								reader, __bin_counts[#v_idx],
							)?
						} else {
							::std::vec::Vec::new()
						}
						.into_iter();
					});
					field_reconstruct.push(quote! {
						#f_ident: #col_iter.next().ok_or(#crate_path::BinError::UnexpectedEof {
							needed: 1,
							remaining: 0,
						})?
					});
					field_elem_decode.push(quote! {
						let #elem_var = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::deserialize_column_element(
							bytes, __bin_cursor, __bin_vcount, __bin_target_rank,
						)?;
						let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len_at(
							bytes, __bin_cursor, __bin_vcount,
						)?;
						__bin_cursor = __bin_cursor
							.checked_add(__bin_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
					});
				}
				let elem_inits: Vec<_> = named
					.named
					.iter()
					.enumerate()
					.map(|(f_idx, field)| {
						let f_ident = field.ident.as_ref().expect("named field");
						let elem_var = format_ident!("__bin_elem_v{v_idx}_f{f_idx}");
						quote! { #f_ident: #elem_var }
					})
					.collect();

				direct_measure_ifs.push(quote! {
					if false #(#direct_variant_needs_measure)* {
						if let #type_ident::#variant_ident { #(#direct_pat_fields,)* } = __bin_item {
							#(#direct_measure_steps)*
						}
					}
				});
				direct_scatter_arms_with_tag.push(quote! {
					#type_ident::#variant_ident { #(#direct_pat_fields,)* } => {
						#direct_write_tag
						#(#direct_write_steps)*
					}
				});
				direct_scatter_arms_no_tag.push(quote! {
					#type_ident::#variant_ident { #(#direct_pat_fields,)* } => {
						#(#direct_write_steps)*
					}
				});

				variant_ser_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						#(#field_ser)*
					}
				});
				variant_bucket_ser_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						let __bin_start = __bin_offsets[#v_idx];
						let __bin_bucket = &__bin_buckets[__bin_start..__bin_start + __bin_vcount];
						#(#field_bucket_ser)*
					}
				});
				variant_bucket_hints.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						let __bin_start = __bin_offsets[#v_idx];
						let __bin_bucket = &__bin_buckets[__bin_start..__bin_start + __bin_vcount];
						#(#field_bucket_hint)*
					}
				});
				variant_min_payload_terms.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						#(#field_min_payload)*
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
				reconstruct_arms.push(quote! {
					#v_idx => #type_ident::#variant_ident { #(#field_reconstruct,)* }
				});
				elem_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_target_tag == #v_idx {
						#(#field_elem_decode)*
						return ::std::result::Result::Ok(#type_ident::#variant_ident { #(#elem_inits,)* });
					} else if __bin_vcount > 0 {
						#(#field_len_at)*
					}
				});
			}
			Fields::Unnamed(unnamed) => {
				variant_steps.push(quote! { 1usize });
				let mut field_ser = Vec::new();
				let mut field_bucket_ser = Vec::new();
				let mut field_bucket_hint = Vec::new();
				let mut field_min_payload = Vec::new();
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

				for (f_idx, field) in unnamed.unnamed.iter().enumerate() {
					let ty = &field.ty;
					let seq_alg = quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
					let pat = enum_variant_field_pattern(type_ident, variant, f_idx);
					let col_iter = format_ident!("__bin_v{v_idx}_f{f_idx}");
					let elem_var = format_ident!("__bin_elem_v{v_idx}_f{f_idx}");
					let f_bind = format_ident!("__bin_f{f_idx}");
					let m_ident = format_ident!("__bin_m_v{v_idx}_f{f_idx}");
					let dlen_ident = format_ident!("__bin_dlen_v{v_idx}_f{f_idx}");
					let w_ident = format_ident!("__bin_w_v{v_idx}_f{f_idx}");

					direct_field_checks.push(quote! {
						&& <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::SUPPORTS_DIRECT_ENCODE
						&& <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_BYTE_ALIGNED
					});
					direct_needs_measure_checks.push(quote! {
						|| <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE
					});
					direct_variant_needs_measure.push(quote! {
						|| <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE
					});
					direct_measure_decls.push(quote! {
						let mut #m_ident = #crate_path::__private::DirectColumnMeasure::default();
					});
					direct_pat_fields.push(quote! { #f_bind });
					direct_measure_steps.push(quote! {
						if <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::DIRECT_NEEDS_MEASURE {
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_measure_one(
								#f_bind,
								&mut #m_ident,
							)?;
						}
					});
					direct_len_decls.push(quote! {
						let #dlen_ident = if __bin_counts[#v_idx] > 0 {
							let __bin_l = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_measured_len(
								__bin_counts[#v_idx],
								&#m_ident,
							)?;
							__bin_total = __bin_total
								.checked_add(__bin_l)
								.ok_or(#crate_path::BinError::LengthOverflow(__bin_l as u64))?;
							__bin_l
						} else {
							0usize
						};
					});
					direct_writer_inits.push(quote! {
						let mut #w_ident = if __bin_counts[#v_idx] > 0 {
							let __bin_rem = __bin_spare.len();
							let (__bin_col_dst, __bin_rest) =
								::std::mem::take(&mut __bin_spare)
									.split_at_mut_checked(#dlen_ident)
									.ok_or(#crate_path::BinError::InvalidRegionLength {
										expected: #dlen_ident,
										actual: __bin_rem,
									})?;
							__bin_spare = __bin_rest;
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_init_writer(
								__bin_col_dst,
								__bin_counts[#v_idx],
								&#m_ident,
							)?
						} else {
							#crate_path::__private::DirectColumnWriter::single(&mut [])
						};
					});
					direct_write_steps.push(quote! {
						<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::direct_write_one(
							&mut #w_ident,
							#f_bind,
						)?;
					});
					direct_writer_finishes.push(quote! {
						#w_ident.finish()?;
					});

					field_ser.push(quote! {
						<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::serialize_column(
							__bin_iter.clone().filter_map(|__bin_item| match __bin_item {
								#pat => ::std::option::Option::Some(__bin_val),
								_ => ::std::option::Option::None,
							}),
							__bin_vcount,
							buffer,
						)?;
					});
					field_bucket_ser.push(quote! {
						<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::serialize_column(
							__bin_bucket.iter().filter_map(|__bin_item| match *__bin_item {
								#pat => ::std::option::Option::Some(__bin_val),
								_ => ::std::option::Option::None,
							}),
							__bin_vcount,
							buffer,
						)?;
					});
					field_bucket_hint.push(quote! {
						__bin_payload_hint = __bin_payload_hint.saturating_add(
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_size_hint(
								__bin_bucket.iter().filter_map(|__bin_item| match *__bin_item {
									#pat => ::std::option::Option::Some(__bin_val),
									_ => ::std::option::Option::None,
								}),
								__bin_vcount,
							),
						);
					});
					field_min_payload.push(quote! {
						__bin_min_payload = __bin_min_payload.saturating_add(
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::min_column_bytes(__bin_vcount)
								.unwrap_or(usize::MAX),
						);
					});
					field_len.push(quote! {
						let __bin_flen = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len(
							__bin_iter.clone().filter_map(|__bin_item| match __bin_item {
								#pat => ::std::option::Option::Some(__bin_val),
								_ => ::std::option::Option::None,
							}),
							__bin_vcount,
						)?;
						__bin_total = __bin_total
							.checked_add(__bin_flen)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_flen as u64))?;
					});
					field_len_at.push(quote! {
						let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len_at(
							bytes, __bin_cursor, __bin_vcount,
						)?;
						__bin_cursor = __bin_cursor
							.checked_add(__bin_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
					});
					field_deser.push(quote! {
						let mut #col_iter = if __bin_counts[#v_idx] > 0 {
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::deserialize_column(
								reader, __bin_counts[#v_idx],
							)?
						} else {
							::std::vec::Vec::new()
						}
						.into_iter();
					});
					field_deser_par.push(quote! {
						let mut #col_iter = if __bin_counts[#v_idx] > 0 {
							<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::deserialize_column_par(
								reader, __bin_counts[#v_idx],
							)?
						} else {
							::std::vec::Vec::new()
						}
						.into_iter();
					});
					field_reconstruct.push(quote! {
						#col_iter.next().ok_or(#crate_path::BinError::UnexpectedEof {
							needed: 1,
							remaining: 0,
						})?
					});
					field_elem_decode.push(quote! {
						let #elem_var = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::deserialize_column_element(
							bytes, __bin_cursor, __bin_vcount, __bin_target_rank,
						)?;
						let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::column_serialized_len_at(
							bytes, __bin_cursor, __bin_vcount,
						)?;
						__bin_cursor = __bin_cursor
							.checked_add(__bin_len)
							.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
					});
					elem_inits.push(quote! { #elem_var });
				}

				direct_measure_ifs.push(quote! {
					if false #(#direct_variant_needs_measure)* {
						if let #type_ident::#variant_ident(#(#direct_pat_fields,)*) = __bin_item {
							#(#direct_measure_steps)*
						}
					}
				});
				direct_scatter_arms_with_tag.push(quote! {
					#type_ident::#variant_ident(#(#direct_pat_fields,)*) => {
						#direct_write_tag
						#(#direct_write_steps)*
					}
				});
				direct_scatter_arms_no_tag.push(quote! {
					#type_ident::#variant_ident(#(#direct_pat_fields,)*) => {
						#(#direct_write_steps)*
					}
				});

				variant_ser_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						#(#field_ser)*
					}
				});
				variant_bucket_ser_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						let __bin_start = __bin_offsets[#v_idx];
						let __bin_bucket = &__bin_buckets[__bin_start..__bin_start + __bin_vcount];
						#(#field_bucket_ser)*
					}
				});
				variant_bucket_hints.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						let __bin_start = __bin_offsets[#v_idx];
						let __bin_bucket = &__bin_buckets[__bin_start..__bin_start + __bin_vcount];
						#(#field_bucket_hint)*
					}
				});
				variant_min_payload_terms.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_vcount > 0 {
						#(#field_min_payload)*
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
				reconstruct_arms.push(quote! {
					#v_idx => #type_ident::#variant_ident(#(#field_reconstruct,)*)
				});
				elem_blocks.push(quote! {
					let __bin_vcount = __bin_counts[#v_idx];
					if __bin_target_tag == #v_idx {
						#(#field_elem_decode)*
						return ::std::result::Result::Ok(#type_ident::#variant_ident(#(#elem_inits,)*));
					} else if __bin_vcount > 0 {
						#(#field_len_at)*
					}
				});
			}
		}
	}

	let scatter_read_tag = if variant_count == 2 {
		quote! { usize::from(#crate_path::__private::read_bit_at(__bin_tag_slice, __bin_i)) }
	} else if variant_count <= 256 {
		quote! { usize::from(__bin_tag_slice[__bin_i]) }
	} else if variant_count <= 65_536 {
		quote! {
			usize::from(u16::from_le_bytes([
				__bin_tag_slice[__bin_i * 2],
				__bin_tag_slice[__bin_i * 2 + 1],
			]))
		}
	} else {
		quote! {
			u32::from_le_bytes([
				__bin_tag_slice[__bin_i * 4],
				__bin_tag_slice[__bin_i * 4 + 1],
				__bin_tag_slice[__bin_i * 4 + 2],
				__bin_tag_slice[__bin_i * 4 + 3],
			]) as usize
		}
	};

	let enum_ser_body = if variant_count >= 2 && !all_unit {
		quote! {
			let __bin_tag_start = buffer.len();
			let mut __bin_counts = [0usize; #variant_count];
			#tag_serialize
			let __bin_any_full = __bin_counts.iter().any(|&__bin_c| __bin_c == __bin_count);
			if __bin_count >= 64 && !__bin_any_full {
				let __bin_steps: [usize; #variant_count] = [#(#variant_steps,)*];
				let mut __bin_offsets = [0usize; #variant_count];
				let mut __bin_cursors = [0usize; #variant_count];
				let mut __bin_struct_total = 0usize;
				for __bin_v in 0..#variant_count {
					if __bin_steps[__bin_v] != 0 {
						__bin_offsets[__bin_v] = __bin_struct_total;
						__bin_cursors[__bin_v] = __bin_struct_total;
						__bin_struct_total += __bin_counts[__bin_v];
					}
				}
				if __bin_struct_total > 0 {
					for __bin_v in 0..#variant_count {
						if __bin_steps[__bin_v] == 0 {
							__bin_cursors[__bin_v] = __bin_struct_total;
						}
					}
					let ::std::option::Option::Some(__bin_first) = __bin_iter.clone().next() else {
						return ::std::result::Result::Ok(());
					};
					let mut __bin_buckets = ::std::vec![__bin_first; __bin_struct_total + 1];
					{
						let __bin_tag_slice = &buffer[__bin_tag_start..];
						for (__bin_i, __bin_item) in __bin_iter.clone().enumerate() {
							let __bin_t = #scatter_read_tag;
							let __bin_pos = __bin_cursors[__bin_t];
							__bin_cursors[__bin_t] = __bin_pos + __bin_steps[__bin_t];
							__bin_buckets[__bin_pos] = __bin_item;
						}
					}
					let mut __bin_min_payload = 0usize;
					#(#variant_min_payload_terms)*
					if buffer.capacity() - buffer.len() < __bin_min_payload {
						let mut __bin_payload_hint = 0usize;
						#(#variant_bucket_hints)*
						buffer.reserve(__bin_payload_hint);
					}
					#(#variant_bucket_ser_blocks)*
				}
			} else {
				#(#variant_ser_blocks)*
			}
		}
	} else {
		quote! {
			let mut __bin_counts = [0usize; #variant_count];
			#tag_serialize
			#(#variant_ser_blocks)*
		}
	};

	let enum_min_bytes_body = if variant_count == 1 {
		let mut single_terms = Vec::new();
		if let Some(variant) = data.variants.first() {
			for field in &variant.fields {
				let ty = &field.ty;
				let seq_alg =
					quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
				single_terms.push(quote! {
					__bin_min = __bin_min.checked_add(
						<#seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::min_column_bytes(count)?,
					)?;
				});
			}
		}
		quote! {
			let mut __bin_min = 0usize;
			#(#single_terms)*
			::std::option::Option::Some(__bin_min)
		}
	} else if variant_count == 2 {
		quote! { ::std::option::Option::Some(count.div_ceil(8)) }
	} else if variant_count <= 256 {
		quote! { ::std::option::Option::Some(count) }
	} else if variant_count <= 65_536 {
		quote! { count.checked_mul(2) }
	} else {
		quote! { count.checked_mul(4) }
	};

	let len_tally = if variant_count == 1 {
		quote! {
			let mut __bin_counts = [0usize; 1];
			__bin_counts[0] = __bin_count;
		}
	} else {
		quote! {
			let mut __bin_counts = [0usize; #variant_count];
			for __bin_item in __bin_iter.clone() {
				let __bin_idx = match __bin_item { #(#tag_index_arms,)* };
				__bin_counts[__bin_idx] += 1;
			}
		}
	};

	let direct_pass1 = if variant_count == 1 {
		quote! {
			__bin_counts[0] = __bin_count;
			let __bin_needs_measure = false #(#direct_needs_measure_checks)*;
			if __bin_needs_measure {
				for __bin_item in __bin_iter.clone() {
					#(#direct_measure_ifs)*
				}
			}
		}
	} else {
		quote! {
			for __bin_item in __bin_iter.clone() {
				let __bin_idx = match __bin_item { #(#tag_index_arms,)* };
				__bin_counts[__bin_idx] += 1;
				#(#direct_measure_ifs)*
			}
		}
	};

	let make_direct_pass2 = |is_refs: bool| -> proc_macro2::TokenStream {
		if variant_count == 2 {
			let chunk_iter = if is_refs {
				quote! { __bin_chunk.iter().copied() }
			} else {
				quote! { __bin_chunk.iter() }
			};
			quote! {
				for __bin_chunk in values.chunks(64) {
					__bin_tag_writer.write_bitmask_tile(
						#chunk_iter.map(|__bin_item| {
							let __bin_idx = match __bin_item { #(#tag_index_arms,)* };
							__bin_idx == 1
						}),
						__bin_chunk.len(),
					)?;
					for __bin_item in #chunk_iter {
						match __bin_item {
							#(#direct_scatter_arms_no_tag,)*
						}
					}
				}
			}
		} else {
			quote! {
				for __bin_item in __bin_iter {
					match __bin_item {
						#(#direct_scatter_arms_with_tag,)*
					}
				}
			}
		}
	};

	let make_direct_block =
		|with_len_prefix: bool, is_refs: bool| -> proc_macro2::TokenStream {
			let reserve_and_prefix = if with_len_prefix {
				quote! {
					let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count)?;
					let __bin_reserve = __bin_prefix
						.checked_add(__bin_total)
						.ok_or(#crate_path::BinError::LengthOverflow(__bin_total as u64))?;
					buffer.reserve(__bin_reserve);
					#crate_path::__private::write_len(buffer, __bin_count)?;
				}
			} else {
				quote! {
					buffer.reserve(__bin_total);
				}
			};
			let pass2 = make_direct_pass2(is_refs);
			quote! {
				let __bin_all_direct = true #(#direct_field_checks)*;
				if __bin_all_direct {
					let mut __bin_counts = [0usize; #variant_count];
					#(#direct_measure_decls)*
					#direct_pass1
					let __bin_tag_len: usize = #tag_len_expr;
					let mut __bin_total: usize = __bin_tag_len;
					#(#direct_len_decls)*
					#reserve_and_prefix
					let __bin_start = buffer.len();
					let __bin_spare_all = buffer.spare_capacity_mut();
					let __bin_spare_len = __bin_spare_all.len();
					let mut __bin_spare = __bin_spare_all.get_mut(..__bin_total).ok_or(
						#crate_path::BinError::InvalidRegionLength {
							expected: __bin_total,
							actual: __bin_spare_len,
						},
					)?;
					let __bin_rem = __bin_spare.len();
					let (__bin_tag_dst, __bin_rest) = ::std::mem::take(&mut __bin_spare)
						.split_at_mut_checked(__bin_tag_len)
						.ok_or(#crate_path::BinError::InvalidRegionLength {
							expected: __bin_tag_len,
							actual: __bin_rem,
						})?;
					__bin_spare = __bin_rest;
					let mut __bin_tag_writer =
						#crate_path::__private::UninitSliceWriter::new(__bin_tag_dst);
					#(#direct_writer_inits)*
					let _ = __bin_spare;
					#pass2
					__bin_tag_writer.finish()?;
					#(#direct_writer_finishes)*
					unsafe {
						buffer.set_len(__bin_start + __bin_total);
					}
					return ::std::result::Result::Ok(());
				}
			}
		};

	let direct_slice_with_len = make_direct_block(true, false);
	let direct_slice_col = make_direct_block(false, false);
	let direct_refs_col = make_direct_block(false, true);

	quote! {
		#[allow(unused_variables, unused_mut, unreachable_patterns, unreachable_code, unsafe_code)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			const HAS_ZERO_WIRE_WIDTH: bool = #has_zero_wire_width;

			#[inline]
			fn min_column_bytes(count: usize) -> ::std::option::Option<usize> {
				#enum_min_bytes_body
			}

			fn serialize_slice_with_len(
				values: &[Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) -> #crate_path::BinResult<()> {
				let __bin_count = values.len();
				if __bin_count == 0 {
					return #crate_path::__private::write_len(buffer, 0);
				}
				let __bin_iter = values.iter();
				#direct_slice_with_len
				let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count)?;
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
				#crate_path::__private::write_len(buffer, __bin_count)?;
				<Self as #crate_path::__private::ColumnarSequence>::serialize_column_slice(values, buffer)
			}

			fn serialize_column_slice(
				values: &[Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) -> #crate_path::BinResult<()> {
				let __bin_iter = values.iter();
				let __bin_count = values.len();
				#direct_slice_col
				#enum_ser_body
				::std::result::Result::Ok(())
			}

			fn serialize_column_refs(
				values: &[&Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) -> #crate_path::BinResult<()> {
				let __bin_iter = values.iter().copied();
				let __bin_count = values.len();
				#direct_refs_col
				#enum_ser_body
				::std::result::Result::Ok(())
			}

			fn column_serialized_len_slice(values: &[Self]) -> #crate_path::BinResult<usize> {
				let __bin_iter = values.iter();
				let __bin_count = values.len();
				#len_tally
				let mut __bin_total: usize = #tag_len_expr;
				#(#variant_len_blocks)*
				::std::result::Result::Ok(__bin_total)
			}

			fn column_serialized_len_refs(values: &[&Self]) -> #crate_path::BinResult<usize> {
				let __bin_iter = values.iter().copied();
				let __bin_count = values.len();
				#len_tally
				let mut __bin_total: usize = #tag_len_expr;
				#(#variant_len_blocks)*
				::std::result::Result::Ok(__bin_total)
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
				#tag_read_and_tally
				#(#variant_deser_blocks)*
				let mut __bin_out = ::std::vec::Vec::with_capacity(count);
				#tag_reconstruct_loop_head {
					let __bin_tag = #tag_reconstruct_val;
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

			fn deserialize_column_par(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#tag_read_and_tally
				#(#variant_deser_par_blocks)*
				let mut __bin_out = ::std::vec::Vec::with_capacity(count);
				#tag_reconstruct_loop_head {
					let __bin_tag = #tag_reconstruct_val;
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

fn default_region_methods(crate_path: &Path) -> proc_macro2::TokenStream {
	quote! {
		fn encode_region(&self, bytes: &mut [u8]) -> #crate_path::BinResult<()> {
			#crate_path::__private::encode_region_via_serialize(self, bytes)
		}

		fn decode_region(bytes: &[u8]) -> #crate_path::BinResult<Self> {
			#crate_path::__private::decode_region_via_deserialize::<Self>(bytes)
		}
	}
}

fn fixed_size_of(crate_path: &Path, ty: &Type) -> proc_macro2::TokenStream {
	quote! {
		match <#ty as #crate_path::BinSerialize>::FIXED_WIDTH {
			::std::option::Option::Some(width) => width,
			::std::option::Option::None => panic!("fixed structure contains a variable-width field"),
		}
	}
}

fn field_is_fixed(crate_path: &Path, ty: &Type) -> proc_macro2::TokenStream {
	quote! {
		<#ty as #crate_path::BinSerialize>::FIXED_WIDTH.is_some()
	}
}

fn deserialize_field_expr(
	crate_path: &Path,
	type_ident: &syn::Ident,
	field_name: proc_macro2::TokenStream,
	ty: &Type,
	reader_expr: proc_macro2::TokenStream,
	use_par: bool,
	debug_print: bool,
) -> proc_macro2::TokenStream {
	let call = if use_par {
		quote! { <#ty as #crate_path::BinSerialize>::deserialize_par(#reader_expr)? }
	} else {
		quote! { <#ty as #crate_path::BinSerialize>::deserialize(#reader_expr)? }
	};
	if !debug_print {
		return call;
	}
	quote! {{
		let started = ::std::time::Instant::now();
		let value = #call;
		::std::eprintln!(
			"[bin_serialize] {}::{} deserialized in {:?}",
			::std::stringify!(#type_ident),
			#field_name,
			started.elapsed(),
		);
		value
	}}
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
			// Two pure `super::...` chains: fewer `super` segments is narrower.
			if s_segs.iter().all(|seg| seg == "super")
				&& f_segs.iter().all(|seg| seg == "super")
			{
				return if s_segs.len() <= f_segs.len() {
					struct_vis.clone()
				} else {
					field_vis.clone()
				};
			}
			// Two `crate::...` paths where one is a prefix of the other:
			// the deeper (longer) path is narrower.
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
			// Incomparable restricted paths cannot be ordered syntactically;
			// fall back to private visibility so we never widen access.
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
			let preceding_types: Vec<&Type> = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, f)| &f.ty)
				.collect();
			let preceding_sizes =
				preceding_types.iter().map(|t| fixed_size_of(crate_path, t));
			let target_size = fixed_size_of(crate_path, ty);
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
					<#ty as #crate_path::BinSerialize>::decode_region(&bytes[offset..offset + size])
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
			let col_method =
				format_ident!("deserialize_column_{clean_name}", span = name.span());
			let col_fixed_preceding = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, field)| {
					let preceding_ty = &field.ty;
					let preceding_fixed = field_is_fixed(crate_path, preceding_ty);
					let seq_alg = quote! { <#preceding_ty as #crate_path::BinSerialize>::SequenceAlgorithm };
					quote! {
						if #preceding_fixed {
							let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#preceding_ty>>::column_serialized_len_at(
								bytes, cursor, count,
							)?;
							cursor = cursor
								.checked_add(__bin_len)
								.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
						}
					}
				});
			let col_all_fixed = fields
				.named
				.iter()
				.enumerate()
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, field)| {
					let preceding_ty = &field.ty;
					let preceding_fixed = field_is_fixed(crate_path, preceding_ty);
					let seq_alg = quote! { <#preceding_ty as #crate_path::BinSerialize>::SequenceAlgorithm };
					quote! {
						if #preceding_fixed {
							let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#preceding_ty>>::column_serialized_len_at(
								bytes, cursor, count,
							)?;
							cursor = cursor
								.checked_add(__bin_len)
								.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
						}
					}
				});
			let col_variable_preceding = fields
				.named
				.iter()
				.enumerate()
				.take(index)
				.filter(|(i, _)| active_flags[*i])
				.map(|(_, field)| {
					let preceding_ty = &field.ty;
					let preceding_fixed = field_is_fixed(crate_path, preceding_ty);
					let seq_alg = quote! { <#preceding_ty as #crate_path::BinSerialize>::SequenceAlgorithm };
					quote! {
						if !#preceding_fixed {
							let __bin_len = <#seq_alg as #crate_path::BinarySequenceAlgorithm<#preceding_ty>>::column_serialized_len_at(
								bytes, cursor, count,
							)?;
							cursor = cursor
								.checked_add(__bin_len)
								.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
						}
					}
				});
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
					let mut cursor = prefix_len;
					if #target_fixed {
						#(#col_fixed_preceding)*
					} else {
						#(#col_all_fixed)*
						#(#col_variable_preceding)*
					}
					let mut reader = #crate_path::BinReader::new(bytes);
					reader.skip(cursor)?;
					<#target_seq_alg as #crate_path::BinarySequenceAlgorithm<#ty>>::deserialize_column(
						&mut reader,
						count,
					)
				}
			});
		}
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
