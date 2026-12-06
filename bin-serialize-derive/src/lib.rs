use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{
	Data, DeriveInput, Fields, Meta, Path, Type, parse_macro_input, spanned::Spanned,
};

#[proc_macro_derive(BinSerialize, attributes(bin_serialize, debug_print))]
pub fn derive_bin_serialize(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match expand_bin_serialize(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}

#[proc_macro_derive(BinReflect, attributes(bin_reflect))]
pub fn derive_bin_reflect(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match expand_bin_reflect(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}

#[proc_macro_derive(BinFormat, attributes(bin_reflect, bin_serialize, debug_print))]
pub fn derive_bin_format(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match (expand_bin_serialize(&input), expand_bin_reflect(&input)) {
		(Ok(serialize), Ok(reflect)) => quote! {
			#serialize
			#reflect
		}
		.into(),
		(Err(err), _) | (_, Err(err)) => err.to_compile_error().into(),
	}
}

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
	let (debug_print, fixed) = type_options(input)?;
	let generics = add_serialize_bounds(input)?;
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	if fixed && !matches!(input.data, Data::Struct(_)) {
		return Err(syn::Error::new_spanned(
			input,
			"#[bin_serialize(fixed)] only supports structs",
		));
	}

	let (
		general_serialize_body,
		serialized_len_body,
		serialized_len_at_body,
		deserialize_body,
		deserialize_par_body,
	) = match &input.data {
		Data::Struct(data) => {
			expand_struct_serialize(ident, &data.fields, debug_print)
		}
		Data::Enum(data) => expand_enum_serialize(ident, data, debug_print)?,
		Data::Union(_) => {
			return Err(syn::Error::new_spanned(
				input,
				"BinSerialize derive does not support unions",
			));
		}
	};
	let general_serialize_body = if fixed {
		general_serialize_body
	} else if let Data::Struct(data) = &input.data {
		expand_reordered_struct_serialize(&data.fields)
	} else {
		general_serialize_body
	};
	let deserialize_body = if fixed {
		deserialize_body
	} else if let Data::Struct(data) = &input.data {
		expand_reordered_struct_deserialize(&data.fields)
	} else {
		deserialize_body
	};
	let serialized_len_at_body = if !fixed {
		if let Data::Struct(data) = &input.data {
			expand_reordered_struct_len_at(&data.fields)
		} else {
			serialized_len_at_body
		}
	} else {
		serialized_len_at_body
	};
	let fixed_fields = match &input.data {
		Data::Struct(data) => data
			.fields
			.iter()
			.map(|field| &field.ty)
			.collect::<Vec<_>>(),
		Data::Enum(_) | Data::Union(_) => Vec::new(),
	};
	let fixed_size = quote! {
		0usize #(+ match <#fixed_fields as ::bin_serialize::BinSerialize>::FIXED_WIDTH {
			::std::option::Option::Some(width) => width,
			::std::option::Option::None => panic!("fixed struct contains a variable-width field"),
		})*
	};
	let sequence_algorithm = if fixed {
		quote! { ::bin_serialize::FixedSequenceAlgorithm }
	} else {
		quote! { ::bin_serialize::ScanningSequenceAlgorithm }
	};
	let (fixed_width, region_methods) = if fixed {
		let fixed_serialize_body = expand_fixed_struct_serialize(&input.data);
		let fixed_deserialize_body = expand_fixed_struct_deserialize(&input.data);
		(
			quote! { ::std::option::Option::Some(#fixed_size) },
			quote! {
				fn encode_region(&self, bytes: &mut [u8]) -> ::bin_serialize::BinResult<()> {
					let value = self;
					#fixed_serialize_body
				}

				fn decode_region(bytes: &[u8]) -> ::bin_serialize::BinResult<Self> {
					#fixed_deserialize_body
				}
			},
		)
	} else {
		(
			quote! { ::std::option::Option::None },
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
	let serialize_body = if fixed {
		quote! {
			let start = buffer.len();
			let size = #fixed_size;
			let end = start.checked_add(size).expect("fixed binary size overflows buffer length");
			buffer.resize(end, 0);
			<Self as ::bin_serialize::BinSerialize>::encode_region(self, &mut buffer[start..end])
				.expect("fixed encoder produced the wrong size");
		}
	} else {
		general_serialize_body
	};
	let accessors = match &input.data {
		Data::Struct(data) => expand_field_accessors(&data.fields),
		Data::Enum(_) | Data::Union(_) => quote! {},
	};
	Ok(quote! {
		impl #impl_generics ::bin_serialize::BinSerialize for #ident #ty_generics #where_clause {
			type DeserTarget = Self;
			type ArrayAlgorithm<const N: usize> = ::bin_serialize::StandardArrayAlgorithm;
			type SequenceAlgorithm = #sequence_algorithm;
			const FIXED_WIDTH: ::std::option::Option<usize> = #fixed_width;

			fn serialize(&self, buffer: &mut ::std::vec::Vec<u8>) {
				#serialize_body
			}

			fn serialized_len(&self) -> usize {
				#serialized_len_body
			}

			fn serialized_len_at(
				bytes: &[u8],
				offset: usize,
			) -> ::bin_serialize::BinResult<usize> {
				#serialized_len_at_body
			}

			fn deserialize(
				reader: &mut ::bin_serialize::BinReader<'_>
			) -> ::bin_serialize::BinResult<Self::DeserTarget> {
				#deserialize_body
			}

			fn deserialize_par(
				reader: &mut ::bin_serialize::BinReader<'_>
			) -> ::bin_serialize::BinResult<Self::DeserTarget> {
				#deserialize_par_body
			}

			#region_methods
		}

		impl #impl_generics #ident #ty_generics #where_clause {
			#accessors
		}
	})
}

fn expand_fixed_struct_serialize(data: &Data) -> proc_macro2::TokenStream {
	let Data::Struct(data) = data else {
		return quote! {};
	};
	let fields = data.fields.iter().collect::<Vec<_>>();
	let sizes = fields
		.iter()
		.map(|field| fixed_size_of(&field.ty))
		.collect::<Vec<_>>();
	let expected = quote! { 0usize #(+ #sizes)* };
	let mut start = quote! { 0usize };
	let writes = fields
		.iter()
		.enumerate()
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
					let index = syn::Index::from(index);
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
	quote! {
		if bytes.len() != #expected {
			return Err(::bin_serialize::BinError::InvalidRegionLength { expected: #expected, actual: bytes.len() });
		}
		#(#writes)*
		Ok(())
	}
}

fn expand_fixed_struct_deserialize(data: &Data) -> proc_macro2::TokenStream {
	let Data::Struct(data) = data else {
		return quote! {};
	};
	let fields = data.fields.iter().collect::<Vec<_>>();
	let sizes = fields
		.iter()
		.map(|field| fixed_size_of(&field.ty))
		.collect::<Vec<_>>();
	let expected = quote! { 0usize #(+ #sizes)* };
	let mut start = quote! { 0usize };
	let values = fields.iter().map(|field| {
		let ty = &field.ty;
		let size = fixed_size_of(ty);
		let end = quote! { #start + #size };
		let value = quote! { <#ty as ::bin_serialize::BinSerialize>::decode_region(&bytes[#start..#end])? };
		start = end;
		value
	}).collect::<Vec<_>>();
	let check = quote! {
		if bytes.len() != #expected {
			return Err(::bin_serialize::BinError::InvalidRegionLength { expected: #expected, actual: bytes.len() });
		}
	};
	match &data.fields {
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
			quote! { #check Ok(Self { #(#fields,)* }) }
		}
		Fields::Unnamed(fields) => {
			let fields = fields
				.unnamed
				.iter()
				.zip(values.iter())
				.map(|(_, value)| value);
			quote! { #check Ok(Self(#(#fields,)*)) }
		}
		Fields::Unit => quote! { #check Ok(Self) },
	}
}

fn fixed_size_of(ty: &Type) -> proc_macro2::TokenStream {
	quote! {
		match <#ty as ::bin_serialize::BinSerialize>::FIXED_WIDTH {
			::std::option::Option::Some(width) => width,
			::std::option::Option::None => panic!("fixed structure contains a variable-width field"),
		}
	}
}

fn expand_field_accessors(fields: &Fields) -> proc_macro2::TokenStream {
	let Fields::Named(fields) = fields else {
		return quote! {};
	};

	let mut accessors = Vec::new();
	for (index, field) in fields.named.iter().enumerate() {
		if field_skip_serialize(field) {
			continue;
		}
		let name = field.ident.as_ref().expect("named field");
		let method = format_ident!("deserialize_{name}");
		let ty = &field.ty;
		let target_fixed = field_is_fixed(ty);
		let fixed_preceding = fields
			.named
			.iter()
			.take(index)
			.filter(|field| !field_skip_serialize(field))
			.map(|field| {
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
			.filter(|field| !field_skip_serialize(field))
			.map(|field| {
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
			.take(index)
			.filter(|field| !field_skip_serialize(field))
			.map(|field| {
				let preceding_ty = &field.ty;
				let preceding_fixed = field_is_fixed(preceding_ty);
				quote! {
					if !#preceding_fixed {
						cursor += <#preceding_ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
					}
				}
			});
		accessors.push(quote! {
			pub fn #method(bytes: &[u8]) -> ::bin_serialize::BinResult<#ty> {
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
	quote! { #(#accessors)* }
}

fn expand_bin_reflect(input: &DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
	let ident = &input.ident;
	let generics = add_reflect_bounds(input);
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
			let (count, names, types, get, set) = expand_struct_reflect(&data.fields);
			let active = quote! {
				::std::option::Option::None
			};
			(count, names, types, get, set, active)
		}
		Data::Enum(data) => expand_enum_reflect(ident, data),
		Data::Union(_) => {
			return Err(syn::Error::new_spanned(
				input,
				"BinReflect derive does not support unions",
			));
		}
	};

	Ok(quote! {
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

fn expand_struct_reflect(
	fields: &Fields,
) -> (
	usize,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
) {
	let mut field_name_arms = Vec::new();
	let mut field_type_arms = Vec::new();
	let mut get_arms = Vec::new();
	let mut set_arms = Vec::new();

	match fields {
		Fields::Named(fields) => {
			for field in fields.named.iter() {
				if field_skip_reflect(field) {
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
			(
				field_name_arms.len(),
				field_name_arms,
				field_type_arms,
				get_arms,
				set_arms,
			)
		}
		Fields::Unnamed(fields) => {
			for (tuple_field_index, field) in fields.unnamed.iter().enumerate() {
				if field_skip_reflect(field) {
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
			(
				field_name_arms.len(),
				field_name_arms,
				field_type_arms,
				get_arms,
				set_arms,
			)
		}
		Fields::Unit => (0, field_name_arms, field_type_arms, get_arms, set_arms),
	}
}

fn expand_enum_reflect(
	ident: &syn::Ident,
	data: &syn::DataEnum,
) -> (
	usize,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	Vec<proc_macro2::TokenStream>,
	proc_macro2::TokenStream,
) {
	let mut field_name_arms = Vec::new();
	let mut field_type_arms = Vec::new();
	let mut get_arms = Vec::new();
	let mut set_arms = Vec::new();
	let mut active_variant_arms = Vec::new();

	for (index, variant) in data.variants.iter().enumerate() {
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
				let field_types = fields
					.named
					.iter()
					.map(|field| &field.ty)
					.collect::<Vec<_>>();

				active_variant_arms.push(quote! {
					Self::#variant_ident { .. } => ::std::option::Option::Some(#index)
				});
				get_arms.push(quote! {
					#index => match self {
						Self::#variant_ident { #(#field_idents),* } => {
							#(::bin_serialize::BinSerialize::serialize(#field_idents, buffer);)*
							::std::result::Result::Ok(())
						}
						_ => ::std::result::Result::Err(
							::bin_serialize::BinReflectError::InactiveVariant { index: #index },
						),
					}
				});
				set_arms.push(quote! {
					#index => {
						let mut reader = ::bin_serialize::BinReader::new(data);
						#(
							let #field_idents = <#field_types as ::bin_serialize::BinSerialize>::deserialize(&mut reader)?;
						)*
						if !reader.is_empty() {
							return ::std::result::Result::Err(
								::bin_serialize::BinReflectError::Deserialize(
									::bin_serialize::BinError::TrailingBytes(reader.remaining()),
								),
							);
						}
						*self = Self::#variant_ident { #(#field_idents),* };
						::std::result::Result::Ok(())
					}
				});
			}
			Fields::Unnamed(fields) => {
				let bindings = fields
					.unnamed
					.iter()
					.enumerate()
					.map(|(field_index, _)| format_ident!("field_{field_index}"))
					.collect::<Vec<_>>();
				let field_types = fields
					.unnamed
					.iter()
					.map(|field| &field.ty)
					.collect::<Vec<_>>();

				active_variant_arms.push(quote! {
					Self::#variant_ident(..) => ::std::option::Option::Some(#index)
				});
				get_arms.push(quote! {
					#index => match self {
						Self::#variant_ident(#(#bindings),*) => {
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
						let mut reader = ::bin_serialize::BinReader::new(data);
						#(
							let #bindings = <#field_types as ::bin_serialize::BinSerialize>::deserialize(&mut reader)?;
						)*
						if !reader.is_empty() {
							return ::std::result::Result::Err(
								::bin_serialize::BinReflectError::Deserialize(
									::bin_serialize::BinError::TrailingBytes(reader.remaining()),
								),
							);
						}
						*self = Self::#variant_ident(#(#bindings),*);
						::std::result::Result::Ok(())
					}
				});
			}
			Fields::Unit => {
				active_variant_arms.push(quote! {
					Self::#variant_ident => ::std::option::Option::Some(#index)
				});
				get_arms.push(quote! {
					#index => match self {
						Self::#variant_ident => ::std::result::Result::Ok(()),
						_ => ::std::result::Result::Err(
							::bin_serialize::BinReflectError::InactiveVariant { index: #index },
						),
					}
				});
				set_arms.push(quote! {
					#index => {
						if data.is_empty() {
							*self = Self::#variant_ident;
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

	(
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
	)
}

fn field_skip_reflect(field: &syn::Field) -> bool {
	field.attrs.iter().any(|attr| {
		if !attr.path().is_ident("bin_reflect") {
			return false;
		}
		let Meta::List(list) = &attr.meta else {
			return false;
		};
		let mut skip = false;
		let _ = list.parse_nested_meta(|meta| {
			if meta.path.is_ident("skip") {
				skip = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_reflect attribute"))
			}
		});
		skip
	})
}

fn field_skip_serialize(field: &syn::Field) -> bool {
	field.attrs.iter().any(|attr| {
		if !attr.path().is_ident("bin_serialize") {
			return false;
		}
		let Meta::List(list) = &attr.meta else {
			return false;
		};
		let mut skip = false;
		let _ = list.parse_nested_meta(|meta| {
			if meta.path.is_ident("skip") {
				skip = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_serialize attribute"))
			}
		});
		skip
	})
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

fn expand_reordered_struct_serialize(fields: &Fields) -> proc_macro2::TokenStream {
	let fixed_fields = match fields {
		Fields::Named(fields) => fields
			.named
			.iter()
			.filter(|field| !field_skip_serialize(field))
			.map(|field| {
				let name = field.ident.as_ref().expect("named field");
				let ty = &field.ty;
				let fixed = field_is_fixed(ty);
				quote! {
					if #fixed {
						::bin_serialize::BinSerialize::serialize(&self.#name, buffer);
					}
				}
			})
			.collect::<Vec<_>>(),
		Fields::Unnamed(fields) => fields
			.unnamed
			.iter()
			.enumerate()
			.filter(|(_, field)| !field_skip_serialize(field))
			.map(|(index, field)| {
				let index = syn::Index::from(index);
				let ty = &field.ty;
				let fixed = field_is_fixed(ty);
				quote! {
					if #fixed {
						::bin_serialize::BinSerialize::serialize(&self.#index, buffer);
					}
				}
			})
			.collect::<Vec<_>>(),
		Fields::Unit => Vec::new(),
	};
	let variable_fields = match fields {
		Fields::Named(fields) => fields
			.named
			.iter()
			.filter(|field| !field_skip_serialize(field))
			.map(|field| {
				let name = field.ident.as_ref().expect("named field");
				let ty = &field.ty;
				let fixed = field_is_fixed(ty);
				quote! {
					if !#fixed {
						::bin_serialize::BinSerialize::serialize(&self.#name, buffer);
					}
				}
			})
			.collect::<Vec<_>>(),
		Fields::Unnamed(fields) => fields
			.unnamed
			.iter()
			.enumerate()
			.filter(|(_, field)| !field_skip_serialize(field))
			.map(|(index, field)| {
				let index = syn::Index::from(index);
				let ty = &field.ty;
				let fixed = field_is_fixed(ty);
				quote! {
					if !#fixed {
						::bin_serialize::BinSerialize::serialize(&self.#index, buffer);
					}
				}
			})
			.collect::<Vec<_>>(),
		Fields::Unit => Vec::new(),
	};
	quote! { #(#fixed_fields)* #(#variable_fields)* }
}

fn expand_reordered_struct_deserialize(fields: &Fields) -> proc_macro2::TokenStream {
	match fields {
		Fields::Named(fields) => {
			let slots = fields
				.named
				.iter()
				.enumerate()
				.filter(|(_, field)| !field_skip_serialize(field))
				.map(|(index, field)| {
					let slot = format_ident!("__bin_field_{index}");
					let ty = &field.ty;
					quote! { let mut #slot: ::std::option::Option<#ty> = None; }
				});
			let pass = |want_fixed: bool| {
				fields
					.named
					.iter()
					.enumerate()
					.filter(|(_, field)| !field_skip_serialize(field))
					.map(move |(index, field)| {
						let slot = format_ident!("__bin_field_{index}");
						let ty = &field.ty;
						let fixed = field_is_fixed(ty);
						let condition = if want_fixed { quote! { #fixed } } else { quote! { !#fixed } };
						quote! { if #condition { #slot = Some(<#ty as ::bin_serialize::BinSerialize>::deserialize(reader)?); } }
					})
			};
			let fixed_pass = pass(true).collect::<Vec<_>>();
			let variable_pass = pass(false).collect::<Vec<_>>();
			let build = fields.named.iter().enumerate().map(|(index, field)| {
				let name = field.ident.as_ref().expect("named field");
				if field_skip_serialize(field) {
					quote! { #name: ::std::default::Default::default() }
				} else {
					let slot = format_ident!("__bin_field_{index}");
					quote! { #name: #slot.expect("generated field decode was skipped") }
				}
			});
			quote! { #(#slots)* #(#fixed_pass)* #(#variable_pass)* Ok(Self { #(#build,)* }) }
		}
		Fields::Unnamed(fields) => {
			let slots = fields
				.unnamed
				.iter()
				.enumerate()
				.filter(|(_, field)| !field_skip_serialize(field))
				.map(|(index, field)| {
					let slot = format_ident!("__bin_field_{index}");
					let ty = &field.ty;
					quote! { let mut #slot: ::std::option::Option<#ty> = None; }
				});
			let pass = |want_fixed: bool| {
				fields
					.unnamed
					.iter()
					.enumerate()
					.filter(|(_, field)| !field_skip_serialize(field))
					.map(move |(index, field)| {
						let slot = format_ident!("__bin_field_{index}");
						let ty = &field.ty;
						let fixed = field_is_fixed(ty);
						let condition = if want_fixed { quote! { #fixed } } else { quote! { !#fixed } };
						quote! { if #condition { #slot = Some(<#ty as ::bin_serialize::BinSerialize>::deserialize(reader)?); } }
					})
			};
			let fixed_pass = pass(true).collect::<Vec<_>>();
			let variable_pass = pass(false).collect::<Vec<_>>();
			let build = fields.unnamed.iter().enumerate().map(|(index, field)| {
				if field_skip_serialize(field) {
					quote! { ::std::default::Default::default() }
				} else {
					let slot = format_ident!("__bin_field_{index}");
					quote! { #slot.expect("generated field decode was skipped") }
				}
			});
			quote! { #(#slots)* #(#fixed_pass)* #(#variable_pass)* Ok(Self(#(#build,)*)) }
		}
		Fields::Unit => quote! { Ok(Self) },
	}
}

fn expand_reordered_struct_len_at(fields: &Fields) -> proc_macro2::TokenStream {
	let fields = match fields {
		Fields::Named(fields) => fields
			.named
			.iter()
			.filter(|field| !field_skip_serialize(field))
			.collect::<Vec<_>>(),
		Fields::Unnamed(fields) => fields
			.unnamed
			.iter()
			.filter(|field| !field_skip_serialize(field))
			.collect::<Vec<_>>(),
		Fields::Unit => return quote! { Ok(0usize) },
	};
	let fixed_fields = fields.iter().map(|field| {
		let ty = &field.ty;
		let fixed = field_is_fixed(ty);
		quote! {
			if #fixed {
				cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
			}
		}
	});
	let variable_fields = fields.iter().map(|field| {
		let ty = &field.ty;
		let fixed = field_is_fixed(ty);
		quote! {
			if !#fixed {
				cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
			}
		}
	});
	quote! {
		let mut cursor = offset;
		#(#fixed_fields)*
		#(#variable_fields)*
		Ok(cursor - offset)
	}
}

fn expand_struct_serialize(
	type_ident: &syn::Ident,
	fields: &Fields,
	debug_print: bool,
) -> (
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
) {
	match fields {
		Fields::Named(fields) => {
			let serialize_fields = fields
				.named
				.iter()
				.filter(|field| !field_skip_serialize(field))
				.map(|field| {
					let name = field.ident.as_ref().expect("named field");
					quote! {
						::bin_serialize::BinSerialize::serialize(&self.#name, buffer);
					}
				});
			let len_fields = fields
				.named
				.iter()
				.filter(|field| !field_skip_serialize(field))
				.map(|field| {
					let name = field.ident.as_ref().expect("named field");
					quote! {
						+ ::bin_serialize::BinSerialize::serialized_len(&self.#name)
					}
				});
			let len_at_fields = fields
				.named
				.iter()
				.filter(|field| !field_skip_serialize(field))
				.map(|field| {
					let ty = &field.ty;
					quote! {
						cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
					}
				});
			let deserialize_fields = fields
				.named
				.iter()
				.map(|field| {
					let name = field.ident.as_ref().expect("named field");
					if field_skip_serialize(field) {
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

			let deserialize_par = if fields.named.iter().any(field_skip_serialize) {
				quote! { Ok(Self { #(#deserialize_fields,)* }) }
			} else {
				parallel_struct_deserialize(
					type_ident,
					fields
						.named
						.iter()
						.map(|field| {
							let name = field.ident.as_ref().expect("named field");
							(name.to_string(), &field.ty)
						})
						.collect(),
					|values| {
						let names = fields
							.named
							.iter()
							.map(|field| field.ident.as_ref().expect("named field"));
						quote! { Ok(Self { #(#names: #values,)* }) }
					},
					debug_print,
				)
			};
			(
				quote! { #(#serialize_fields)* },
				quote! { 0usize #(#len_fields)* },
				quote! {
					let mut cursor = offset;
					#(#len_at_fields)*
					Ok(cursor - offset)
				},
				quote! { Ok(Self { #(#deserialize_fields,)* }) },
				deserialize_par,
			)
		}
		Fields::Unnamed(fields) => {
			let serialize_fields = fields
				.unnamed
				.iter()
				.enumerate()
				.filter(|(_, field)| !field_skip_serialize(field))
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
				.filter(|(_, field)| !field_skip_serialize(field))
				.map(|(index, _)| {
					let index = syn::Index::from(index);
					quote! {
						+ ::bin_serialize::BinSerialize::serialized_len(&self.#index)
					}
				});
			let len_at_fields = fields
				.unnamed
				.iter()
				.filter(|field| !field_skip_serialize(field))
				.map(|field| {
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
					if field_skip_serialize(field) {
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

			let deserialize_par = if fields.unnamed.iter().any(field_skip_serialize) {
				quote! { Ok(Self(#(#deserialize_fields,)*)) }
			} else {
				parallel_struct_deserialize(
					type_ident,
					fields
						.unnamed
						.iter()
						.enumerate()
						.map(|(index, field)| (index.to_string(), &field.ty))
						.collect(),
					|values| quote! { Ok(Self(#(#values,)*)) },
					debug_print,
				)
			};
			(
				quote! { #(#serialize_fields)* },
				quote! { 0usize #(#len_fields)* },
				quote! {
					let mut cursor = offset;
					#(#len_at_fields)*
					Ok(cursor - offset)
				},
				quote! { Ok(Self(#(#deserialize_fields,)*)) },
				deserialize_par,
			)
		}
		Fields::Unit => (
			quote! {},
			quote! { 0usize },
			quote! { Ok(0usize) },
			quote! { Ok(Self) },
			quote! { Ok(Self) },
		),
	}
}

fn expand_enum_serialize(
	type_ident: &syn::Ident,
	data: &syn::DataEnum,
	debug_print: bool,
) -> syn::Result<(
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
	proc_macro2::TokenStream,
)> {
	let mut serialize_arms = Vec::new();
	let mut len_arms = Vec::new();
	let mut len_at_arms = Vec::new();
	let mut deserialize_arms = Vec::new();
	let mut deserialize_par_arms = Vec::new();

	for (index, variant) in data.variants.iter().enumerate() {
		let variant_ident = &variant.ident;
		let tag = variant_tag(index, &variant.discriminant)?;

		match &variant.fields {
			Fields::Named(fields) => {
				let names = fields
					.named
					.iter()
					.map(|field| field.ident.as_ref().expect("named field"))
					.collect::<Vec<_>>();
				let serialize_fields = names.iter().map(|name| {
					quote! {
						::bin_serialize::BinSerialize::serialize(#name, buffer);
					}
				});
				let len_fields = names.iter().map(|name| {
					quote! {
						+ ::bin_serialize::BinSerialize::serialized_len(#name)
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
					Self::#variant_ident { #(#names,)* } => {
							::bin_serialize::BinSerialize::serialize(&#tag, buffer);
						#(#serialize_fields)*
					}
				});
				len_arms.push(quote! {
					Self::#variant_ident { #(#names,)* } => {
						::bin_serialize::BinSerialize::serialized_len(&#tag) #(#len_fields)*
					}
				});
				len_at_arms.push(quote! {
					#tag => {
						let mut cursor = offset
							+ <u32 as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, offset)?;
						#(#len_at_fields)*
						Ok(cursor - offset)
					}
				});
				deserialize_arms.push(quote! {
					#tag => Ok(Self::#variant_ident { #(#deserialize_fields,)* })
				});
				deserialize_par_arms.push(quote! {
					#tag => Ok(Self::#variant_ident { #(#deserialize_par_fields,)* })
				});
			}
			Fields::Unnamed(fields) => {
				let bindings = fields
					.unnamed
					.iter()
					.enumerate()
					.map(|(field_index, _)| {
						syn::Ident::new(
							&format!("field_{field_index}"),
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
					Self::#variant_ident(#(#bindings,)*) => {
						::bin_serialize::BinSerialize::serialize(&#tag, buffer);
						#(#serialize_fields)*
					}
				});
				len_arms.push(quote! {
					Self::#variant_ident(#(#bindings,)*) => {
						::bin_serialize::BinSerialize::serialized_len(&#tag) #(#len_fields)*
					}
				});
				len_at_arms.push(quote! {
					#tag => {
						let mut cursor = offset
							+ <u32 as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, offset)?;
						#(#len_at_fields)*
						Ok(cursor - offset)
					}
				});
				deserialize_arms.push(quote! {
					#tag => Ok(Self::#variant_ident(#(#deserialize_fields,)*))
				});
				deserialize_par_arms.push(quote! {
					#tag => Ok(Self::#variant_ident(#(#deserialize_par_fields,)*))
				});
			}
			Fields::Unit => {
				serialize_arms.push(quote! {
					Self::#variant_ident => {
						::bin_serialize::BinSerialize::serialize(&#tag, buffer);
					}
				});
				len_arms.push(quote! {
					Self::#variant_ident => ::bin_serialize::BinSerialize::serialized_len(&#tag)
				});
				len_at_arms.push(quote! {
					#tag => <u32 as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, offset)
				});
				deserialize_arms.push(quote! {
					#tag => Ok(Self::#variant_ident)
				});
				deserialize_par_arms.push(quote! {
					#tag => Ok(Self::#variant_ident)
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
			let mut tag_reader = ::bin_serialize::BinReader::new(&bytes[offset..]);
			let tag = <u32 as ::bin_serialize::BinSerialize>::deserialize(&mut tag_reader)?;
			match tag {
				#(#len_at_arms,)*
				other => Err(::bin_serialize::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		quote! {
			let tag = <u32 as ::bin_serialize::BinSerialize>::deserialize(reader)?;
			match tag {
				#(#deserialize_arms,)*
				other => Err(::bin_serialize::BinError::InvalidEnumTag {
					type_name: ::std::any::type_name::<Self>(),
					tag: other,
				}),
			}
		},
		quote! {
			let tag = <u32 as ::bin_serialize::BinSerialize>::deserialize(reader)?;
			match tag {
				#(#deserialize_par_arms,)*
				other => Err(::bin_serialize::BinError::InvalidEnumTag {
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
	let mut mutex_decls = Vec::new();
	let mut spawn_fields = Vec::new();
	let mut take_fields = Vec::new();
	let mut values = Vec::new();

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
				#start = cursor;
				cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
				#end = cursor;
			}
		});
		scan_variable_fields.push(quote! {
			if !#fixed {
				#start = cursor;
				cursor += <#ty as ::bin_serialize::BinSerialize>::serialized_len_at(bytes, cursor)?;
				#end = cursor;
			}
		});
		mutex_decls.push(quote! {
			let #result: ::std::sync::Mutex<
				::std::option::Option<::bin_serialize::BinResult<#ty>>
			> = ::std::sync::Mutex::new(::std::option::Option::None);
		});
		spawn_fields.push(quote! {
			scope.spawn(|_| {
				let value = (|| -> ::bin_serialize::BinResult<#ty> {
					let mut __bin_field_reader =
						::bin_serialize::BinReader::new(&bytes[#start..#end]);
					let value = #deserialize;
					if !__bin_field_reader.is_empty() {
						return Err(::bin_serialize::BinError::TrailingBytes(
							__bin_field_reader.remaining(),
						));
					}
					Ok(value)
				})();
				*#result.lock().expect("bin field result lock poisoned") =
					::std::option::Option::Some(value);
			});
		});
		take_fields.push(quote! {
			let #value = #result
				.into_inner()
				.expect("bin field result lock poisoned")
				.expect("bin field worker did not write result")?;
		});
		values.push(quote! { #value });
	}

	let build_value = build(values);
	quote! {
		let bytes = reader.bytes();
		let base = reader.position();
		let mut cursor = base;
		#(#scan_decls)*
		#(#scan_fixed_fields)*
		#(#scan_variable_fields)*
		#(#mutex_decls)*
		::bin_serialize::__private::rayon::scope(|scope| {
			#(#spawn_fields)*
		});
		reader.skip(cursor - base)?;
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
			<#ty as ::bin_serialize::BinSerialize>::deserialize(&mut #reader)?
		};
	}
	quote! {{
		let started = ::std::time::Instant::now();
		let value = <#ty as ::bin_serialize::BinSerialize>::deserialize(&mut #reader)?;
		::std::eprintln!(
			"[bin_serialize] {}::{} deserialized in {:?}",
			::std::stringify!(#type_ident),
			#field_name,
			started.elapsed(),
		);
		value
	}}
}

fn type_options(input: &DeriveInput) -> syn::Result<(bool, bool)> {
	let mut debug_print = false;
	let mut fixed = false;
	for attr in &input.attrs {
		if attr.path().is_ident("debug_print") {
			debug_print = true;
			continue;
		}
		if !attr.path().is_ident("bin_serialize") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(
				attr,
				"expected #[bin_serialize(debug_print)] or #[bin_serialize(fixed)]",
			));
		};
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("debug_print") {
				debug_print = true;
				Ok(())
			} else if meta.path.is_ident("fixed") {
				fixed = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_serialize attribute"))
			}
		})?;
	}
	Ok((debug_print, fixed))
}

fn expand_bin_versioned(
	input: &DeriveInput,
) -> syn::Result<proc_macro2::TokenStream> {
	let ident = &input.ident;
	let latest_ty = parse_latest_type(input)?;
	let data = match &input.data {
		Data::Enum(data) => data,
		_ => {
			return Err(syn::Error::new_spanned(
				input,
				"BinVersioned derive only supports enum version wrappers",
			));
		}
	};

	let generics = add_version_bounds(input, data)?;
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
			Self::#variant_ident(#bindings) => {
				#(#migration_steps)*
				value
			}
		});
	}

	Ok(quote! {
		impl #impl_generics ::bin_serialize::BinVersioned for #ident #ty_generics #where_clause {
			type Latest = #latest_ty;

			fn latest(self) -> Self::Latest {
				match self {
					#(#arms,)*
				}
			}
		}
	})
}

fn add_serialize_bounds(input: &DeriveInput) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	for ty in field_types(input) {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#ty: ::bin_serialize::BinSerialize<DeserTarget = #ty>
		};
		generics.make_where_clause().predicates.push(predicate);
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#ty: ::std::marker::Send
		};
		generics.make_where_clause().predicates.push(predicate);
	}
	Ok(generics)
}

fn add_reflect_bounds(input: &DeriveInput) -> syn::Generics {
	let mut generics = input.generics.clone();
	for ty in reflect_field_types(input) {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#ty: ::bin_serialize::BinSerialize<DeserTarget = #ty>
		};
		generics.make_where_clause().predicates.push(predicate);
	}
	generics
}

fn add_version_bounds(
	input: &DeriveInput,
	data: &syn::DataEnum,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	for window in data.variants.iter().collect::<Vec<_>>().windows(2) {
		let from_ty = single_unnamed_field_type(window[0])?;
		let to_ty = single_unnamed_field_type(window[1])?;
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#to_ty: ::std::convert::From<#from_ty>
		};
		generics.make_where_clause().predicates.push(predicate);
	}
	Ok(generics)
}

fn reflect_field_types(input: &DeriveInput) -> Vec<Type> {
	match &input.data {
		Data::Struct(data) => data
			.fields
			.iter()
			.filter(|field| !field_skip_reflect(field))
			.map(|field| field.ty.clone())
			.collect(),
		Data::Enum(data) => data
			.variants
			.iter()
			.flat_map(|variant| variant.fields.iter().map(|field| field.ty.clone()))
			.collect(),
		Data::Union(_) => Vec::new(),
	}
}

fn field_types(input: &DeriveInput) -> Vec<Type> {
	match &input.data {
		Data::Struct(data) => data
			.fields
			.iter()
			.filter(|field| !field_skip_serialize(field))
			.map(|field| field.ty.clone())
			.collect(),
		Data::Enum(data) => data
			.variants
			.iter()
			.flat_map(|variant| variant.fields.iter().map(|field| field.ty.clone()))
			.collect(),
		Data::Union(_) => Vec::new(),
	}
}

fn variant_tag(
	index: usize,
	discriminant: &Option<(syn::token::Eq, syn::Expr)>,
) -> syn::Result<u32> {
	if let Some((_, expr)) = discriminant {
		if let syn::Expr::Lit(expr_lit) = expr
			&& let syn::Lit::Int(value) = &expr_lit.lit
		{
			return value.base10_parse::<u32>();
		}
		return Err(syn::Error::new_spanned(
			expr,
			"BinSerialize enum discriminants must be u32 integer literals",
		));
	}
	u32::try_from(index).map_err(|_| {
		syn::Error::new(
			proc_macro2::Span::call_site(),
			"BinSerialize supports at most u32::MAX enum variants",
		)
	})
}

fn parse_latest_type(input: &DeriveInput) -> syn::Result<Path> {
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
		let mut latest = None;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("latest") {
				let value = meta.value()?;
				latest = Some(value.parse::<Path>()?);
				Ok(())
			} else {
				Err(meta.error("unsupported bin_versioned attribute"))
			}
		})?;
		if let Some(latest) = latest {
			return Ok(latest);
		}
	}
	Err(syn::Error::new_spanned(
		input,
		"missing #[bin_versioned(latest = Type)]",
	))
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
