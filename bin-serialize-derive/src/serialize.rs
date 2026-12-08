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
			&data.fields,
			options.debug_print,
			parallel_struct_enabled,
		)?,
		Data::Enum(data) => {
			expand_enum_serialize(crate_path, ident, data, options.debug_print)?
		}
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

	Ok(quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::BinSerialize for #ident #ty_generics #where_clause {
			type DeserTarget = Self;
			type ArrayAlgorithm<const __BIN_ARRAY_LEN: usize> = #crate_path::StandardArrayAlgorithm;
			type SequenceAlgorithm = #sequence_algorithm;
			const FIXED_WIDTH: ::std::option::Option<usize> = #fixed_width;
			const VALIDATED_REGION_MODE: #crate_path::__private::ValidatedRegionMode = #validated_region_mode;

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

		let advance = quote! {
			let __bin_start = __bin_offset;
			__bin_offset = __bin_offset
				.checked_add(#size)
				.expect("fixed binary offset overflows usize");
		};

		encode_steps.push(quote! {
			#advance
			<#ty as #crate_path::BinSerialize>::encode_region(&#access, &mut bytes[__bin_start..__bin_offset])?;
		});

		decode_steps.push(quote! {
			#advance
			let #slot = <#ty as #crate_path::BinSerialize>::decode_region(&bytes[__bin_start..__bin_offset])?;
		});
		decode_inits.push(field.init(quote! { #slot }));

		validate_steps.push(quote! {
			#advance
			if !matches!(
				<#ty as #crate_path::BinSerialize>::VALIDATED_REGION_MODE,
				#crate_path::__private::ValidatedRegionMode::Infallible
			) {
				<#ty as #crate_path::BinSerialize>::validate_region(&bytes[__bin_start..__bin_offset])?;
			}
		});

		is_valid_steps.push(quote! {
			#advance
			ok &= matches!(
				<#ty as #crate_path::BinSerialize>::VALIDATED_REGION_MODE,
				#crate_path::__private::ValidatedRegionMode::Infallible
			) || <#ty as #crate_path::BinSerialize>::is_valid_region(&bytes[__bin_start..__bin_offset]);
		});

		decode_validated_steps.push(quote! {
			#advance
			let #slot = <#ty as #crate_path::BinSerialize>::decode_validated_region(&bytes[__bin_start..__bin_offset]);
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
			let mut __bin_offset = 0usize;
			#(#encode_steps)*
			::std::result::Result::Ok(())
		}

		#[inline]
		fn decode_region(bytes: &[u8]) -> #crate_path::BinResult<Self> {
			#check_len_result
			let mut __bin_offset = 0usize;
			#(#decode_steps)*
			::std::result::Result::Ok(#decode_self)
		}

		#[inline]
		fn validate_region(bytes: &[u8]) -> #crate_path::BinResult<()> {
			#check_len_result
			let mut __bin_offset = 0usize;
			#(#validate_steps)*
			::std::result::Result::Ok(())
		}

		#[inline]
		fn is_valid_region(bytes: &[u8]) -> bool {
			if bytes.len() != #fixed_total {
				return false;
			}
			let mut __bin_offset = 0usize;
			let mut ok = true;
			#(#is_valid_steps)*
			ok
		}

		#[inline]
		fn decode_validated_region(bytes: &[u8]) -> Self {
			assert_eq!(bytes.len(), #fixed_total, "validated fixed struct region length");
			let mut __bin_offset = 0usize;
			#(#decode_validated_steps)*
			#decode_validated_self
		}
	}
}

fn expand_reordered_struct(
	crate_path: &Path,
	type_ident: &syn::Ident,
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

	Ok(SerializeMethods {
		sequence_algorithm: quote! { #crate_path::ScanningSequenceAlgorithm },
		fixed_width: quote! { ::std::option::Option::None },
		validated_region_mode: quote! { #crate_path::__private::ValidatedRegionMode::Unsupported },
		serialize,
		serialized_len,
		serialized_len_at,
		deserialize,
		deserialize_par,
		region_methods: default_region_methods(crate_path),
	})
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
			#slot.expect("generated field decode was skipped")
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
				let __bin_len = #size;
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
				.expect("bin field worker did not write result")?;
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
					quote! { #crate_path::BinSerialize::serialize(#binding, buffer); }
				});
				let len_fields = bindings.iter().map(|binding| {
					quote! { + #crate_path::BinSerialize::serialized_len(#binding) }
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
						#crate_path::BinSerialize::serialize(&#tag, buffer);
						#(#serialize_fields)*
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident { #(#names: #bindings,)* } => {
						#crate_path::BinSerialize::serialized_len(&#tag) #(#len_fields)*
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
					quote! { #crate_path::BinSerialize::serialize(#binding, buffer); }
				});
				let len_fields = bindings.iter().map(|binding| {
					quote! { + #crate_path::BinSerialize::serialized_len(#binding) }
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
						#crate_path::BinSerialize::serialize(&#tag, buffer);
						#(#serialize_fields)*
					}
				});
				len_arms.push(quote! {
					#type_ident::#variant_ident(#(#bindings,)*) => {
						#crate_path::BinSerialize::serialized_len(&#tag) #(#len_fields)*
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
						#crate_path::BinSerialize::serialize(&#tag, buffer);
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

	Ok(SerializeMethods {
		sequence_algorithm: quote! { #crate_path::ScanningSequenceAlgorithm },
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
	})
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
