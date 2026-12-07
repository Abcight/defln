use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Type};

use crate::attrs::{
	field_skip_reflect, reflect_type_options, reject_enum_field_attrs,
};
use crate::bounds::add_reflect_bounds;

struct ReflectArms {
	field_name: Vec<proc_macro2::TokenStream>,
	field_type: Vec<proc_macro2::TokenStream>,
	get: Vec<proc_macro2::TokenStream>,
	set: Vec<proc_macro2::TokenStream>,
}

impl ReflectArms {
	fn new() -> Self {
		Self {
			field_name: Vec::new(),
			field_type: Vec::new(),
			get: Vec::new(),
			set: Vec::new(),
		}
	}

	fn push_struct_field(
		&mut self,
		field_index: usize,
		field_name: proc_macro2::TokenStream,
		field_type_name: proc_macro2::TokenStream,
		access: proc_macro2::TokenStream,
		ty: &Type,
	) {
		self.field_name.push(quote! {
			#field_index => ::std::option::Option::Some(#field_name)
		});
		self.field_type.push(quote! {
			#field_index => ::std::option::Option::Some(#field_type_name)
		});
		self.get.push(quote! {
			#field_index => {
				::bin_serialize::BinSerialize::serialize(&#access, buffer);
				::std::result::Result::Ok(())
			}
		});
		self.set.push(quote! {
			#field_index => {
				#access = ::bin_serialize::from_bytes::<#ty>(data)?;
				::std::result::Result::Ok(())
			}
		});
	}
}

pub(crate) fn expand_bin_reflect(
	input: &DeriveInput,
) -> syn::Result<proc_macro2::TokenStream> {
	let ident = &input.ident;
	let options = reflect_type_options(input)?;
	let generics = add_reflect_bounds(input, &options)?;
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

	let (field_count, arms, active_variant) = match &input.data {
		Data::Struct(data) => {
			let arms = expand_struct_reflect(&data.fields)?;
			let count = arms.field_name.len();
			(count, arms, quote! { ::std::option::Option::None })
		}
		Data::Enum(data) => expand_enum_reflect(ident, data)?,
		Data::Union(_) => {
			return Err(syn::Error::new_spanned(
				input,
				"BinReflect derive does not support unions",
			));
		}
	};

	let field_name_arms = arms.field_name;
	let field_type_arms = arms.field_type;
	let get_arms = arms.get;
	let set_arms = arms.set;

	Ok(quote! {
		#[allow(unused_variables, unused_mut)]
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

fn expand_struct_reflect(fields: &Fields) -> syn::Result<ReflectArms> {
	let mut arms = ReflectArms::new();
	match fields {
		Fields::Named(fields) => {
			for field in &fields.named {
				if field_skip_reflect(field)? {
					continue;
				}
				let field_index = arms.field_name.len();
				let name = field.ident.as_ref().expect("named field");
				let name_text = name.to_string();
				let ty = &field.ty;
				arms.push_struct_field(
					field_index,
					quote! { #name_text },
					quote! { ::std::stringify!(#ty) },
					quote! { self.#name },
					ty,
				);
			}
		}
		Fields::Unnamed(fields) => {
			for (tuple_field_index, field) in fields.unnamed.iter().enumerate() {
				if field_skip_reflect(field)? {
					continue;
				}
				let field_index = arms.field_name.len();
				let tuple_index = syn::Index::from(tuple_field_index);
				let name_text = tuple_field_index.to_string();
				let ty = &field.ty;
				arms.push_struct_field(
					field_index,
					quote! { #name_text },
					quote! { ::std::stringify!(#ty) },
					quote! { self.#tuple_index },
					ty,
				);
			}
		}
		Fields::Unit => {}
	}
	Ok(arms)
}

fn expand_enum_reflect(
	ident: &syn::Ident,
	data: &syn::DataEnum,
) -> syn::Result<(usize, ReflectArms, proc_macro2::TokenStream)> {
	let mut arms = ReflectArms::new();
	let mut active_variant_arms = Vec::new();

	for (index, variant) in data.variants.iter().enumerate() {
		reject_enum_field_attrs(variant, "bin_reflect")?;
		let variant_ident = &variant.ident;
		let variant_name = variant_ident.to_string();

		arms.field_name.push(quote! {
			#index => ::std::option::Option::Some(#variant_name)
		});
		arms.field_type.push(quote! {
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
				let bindings = (0..fields.named.len())
					.map(|field_index| format_ident!("__bin_field_{field_index}"))
					.collect::<Vec<_>>();
				let field_types = fields
					.named
					.iter()
					.map(|field| &field.ty)
					.collect::<Vec<_>>();

				active_variant_arms.push(quote! {
					#ident::#variant_ident { .. } => ::std::option::Option::Some(#index)
				});
				arms.get.push(quote! {
					#index => match self {
						#ident::#variant_ident { #(#field_idents: #bindings),* } => {
							#(::bin_serialize::BinSerialize::serialize(#bindings, buffer);)*
							::std::result::Result::Ok(())
						}
						_ => ::std::result::Result::Err(
							::bin_serialize::BinReflectError::InactiveVariant { index: #index },
						),
					}
				});
				arms.set.push(quote! {
					#index => {
						let mut __bin_reader = ::bin_serialize::BinReader::new(data);
						#(
							let #bindings = <#field_types as ::bin_serialize::BinSerialize>::deserialize(&mut __bin_reader)?;
						)*
						if !__bin_reader.is_empty() {
							return ::std::result::Result::Err(
								::bin_serialize::BinReflectError::Deserialize(
									::bin_serialize::BinError::TrailingBytes(__bin_reader.remaining()),
								),
							);
						}
						*self = #ident::#variant_ident { #(#field_idents: #bindings),* };
						::std::result::Result::Ok(())
					}
				});
			}
			Fields::Unnamed(fields) => {
				let bindings = (0..fields.unnamed.len())
					.map(|field_index| format_ident!("__bin_field_{field_index}"))
					.collect::<Vec<_>>();
				let field_types = fields
					.unnamed
					.iter()
					.map(|field| &field.ty)
					.collect::<Vec<_>>();

				active_variant_arms.push(quote! {
					#ident::#variant_ident(..) => ::std::option::Option::Some(#index)
				});
				arms.get.push(quote! {
					#index => match self {
						#ident::#variant_ident(#(#bindings),*) => {
							#(::bin_serialize::BinSerialize::serialize(#bindings, buffer);)*
							::std::result::Result::Ok(())
						}
						_ => ::std::result::Result::Err(
							::bin_serialize::BinReflectError::InactiveVariant { index: #index },
						),
					}
				});
				arms.set.push(quote! {
					#index => {
						let mut __bin_reader = ::bin_serialize::BinReader::new(data);
						#(
							let #bindings = <#field_types as ::bin_serialize::BinSerialize>::deserialize(&mut __bin_reader)?;
						)*
						if !__bin_reader.is_empty() {
							return ::std::result::Result::Err(
								::bin_serialize::BinReflectError::Deserialize(
									::bin_serialize::BinError::TrailingBytes(__bin_reader.remaining()),
								),
							);
						}
						*self = #ident::#variant_ident(#(#bindings),*);
						::std::result::Result::Ok(())
					}
				});
			}
			Fields::Unit => {
				active_variant_arms.push(quote! {
					#ident::#variant_ident => ::std::option::Option::Some(#index)
				});
				arms.get.push(quote! {
					#index => match self {
						#ident::#variant_ident => ::std::result::Result::Ok(()),
						_ => ::std::result::Result::Err(
							::bin_serialize::BinReflectError::InactiveVariant { index: #index },
						),
					}
				});
				arms.set.push(quote! {
					#index => {
						if data.is_empty() {
							*self = #ident::#variant_ident;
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

	Ok((
		data.variants.len(),
		arms,
		quote! {
			match self {
				#(#active_variant_arms),*
			}
		},
	))
}
