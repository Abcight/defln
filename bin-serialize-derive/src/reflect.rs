use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Path, Type};

use crate::attrs::{
	field_skip_reflect, reflect_type_options, reject_enum_field_attrs,
};
use crate::bounds::add_reflect_bounds;

fn strip_raw_ident(ident: &syn::Ident) -> String {
	let raw = ident.to_string();
	raw.strip_prefix("r#").unwrap_or(&raw).to_owned()
}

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
		crate_path: &Path,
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
				#crate_path::BinSerialize::serialize(&#access, buffer);
				::std::result::Result::Ok(())
			}
		});
		self.set.push(quote! {
			#field_index => {
				#access = #crate_path::from_bytes_with::<#ty>(data, options)?;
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
	let crate_path = &options.crate_path;
	let generics = add_reflect_bounds(input, &options)?;
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

	let (field_count, arms, active_variant) = match &input.data {
		Data::Struct(data) => {
			let arms = expand_struct_reflect(&data.fields, crate_path)?;
			let count = arms.field_name.len();
			(count, arms, quote! { ::std::option::Option::None })
		}
		Data::Enum(data) => expand_enum_reflect(ident, data, crate_path)?,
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
		impl #impl_generics #crate_path::BinReflect for #ident #ty_generics #where_clause {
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
			) -> ::std::result::Result<(), #crate_path::BinReflectError> {
				match index {
					#(#get_arms,)*
					_ => ::std::result::Result::Err(#crate_path::BinReflectError::InvalidField { index }),
				}
			}

			fn set_field_with(
				&mut self,
				index: usize,
				data: &[u8],
				options: #crate_path::DecodeOptions,
			) -> ::std::result::Result<(), #crate_path::BinReflectError> {
				match index {
					#(#set_arms,)*
					_ => ::std::result::Result::Err(#crate_path::BinReflectError::InvalidField { index }),
				}
			}
		}
	})
}

fn expand_struct_reflect(
	fields: &Fields,
	crate_path: &Path,
) -> syn::Result<ReflectArms> {
	let mut arms = ReflectArms::new();
	for (raw_idx, field) in fields.iter().enumerate() {
		if field_skip_reflect(field)? {
			continue;
		}
		let field_index = arms.field_name.len();
		let ty = &field.ty;
		let (name_text, access) = if let Some(name) = &field.ident {
			(strip_raw_ident(name), quote! { self.#name })
		} else {
			let tuple_index = syn::Index::from(raw_idx);
			(raw_idx.to_string(), quote! { self.#tuple_index })
		};
		arms.push_struct_field(
			crate_path,
			field_index,
			quote! { #name_text },
			quote! { ::std::stringify!(#ty) },
			access,
			ty,
		);
	}
	Ok(arms)
}

fn expand_enum_reflect(
	ident: &syn::Ident,
	data: &syn::DataEnum,
	crate_path: &Path,
) -> syn::Result<(usize, ReflectArms, proc_macro2::TokenStream)> {
	let mut arms = ReflectArms::new();
	let mut active_variant_arms = Vec::new();
	let clean_enum_name = strip_raw_ident(ident);

	for (index, variant) in data.variants.iter().enumerate() {
		reject_enum_field_attrs(variant, "bin_reflect")?;
		let variant_ident = &variant.ident;
		let variant_name = strip_raw_ident(variant_ident);

		arms.field_name.push(quote! {
			#index => ::std::option::Option::Some(#variant_name)
		});
		arms.field_type.push(quote! {
			#index => ::std::option::Option::Some(::std::concat!(
				::std::module_path!(),
				"::",
				#clean_enum_name,
				"::",
				#variant_name,
			))
		});

		let bindings: Vec<_> = (0..variant.fields.len())
			.map(|i| format_ident!("__bin_field_{i}"))
			.collect();
		let field_types: Vec<_> = variant.fields.iter().map(|f| &f.ty).collect();
		let (wild_pat, bound_pat) = match &variant.fields {
			Fields::Named(fields) => {
				let idents: Vec<_> = fields
					.named
					.iter()
					.map(|f| f.ident.as_ref().expect("named field"))
					.collect();
				(
					quote! { #ident::#variant_ident { .. } },
					quote! { #ident::#variant_ident { #(#idents: #bindings),* } },
				)
			}
			Fields::Unnamed(_) => (
				quote! { #ident::#variant_ident(..) },
				quote! { #ident::#variant_ident(#(#bindings),*) },
			),
			Fields::Unit => (
				quote! { #ident::#variant_ident },
				quote! { #ident::#variant_ident },
			),
		};

		active_variant_arms.push(quote! {
			#wild_pat => ::std::option::Option::Some(#index)
		});
		arms.get.push(quote! {
			#index => match self {
				#bound_pat => {
					#(#crate_path::BinSerialize::serialize(#bindings, buffer);)*
					::std::result::Result::Ok(())
				}
				_ => ::std::result::Result::Err(
					#crate_path::BinReflectError::InactiveVariant { index: #index },
				),
			}
		});
		arms.set.push(quote! {
			#index => {
				let mut __bin_reader = #crate_path::BinReader::with_options(data, options);
				#(
					let #bindings = <#field_types as #crate_path::BinSerialize>::deserialize(&mut __bin_reader)?;
				)*
				if !__bin_reader.is_empty() {
					return ::std::result::Result::Err(
						#crate_path::BinReflectError::Deserialize(
							#crate_path::BinError::TrailingBytes(__bin_reader.remaining()),
						),
					);
				}
				*self = #bound_pat;
				::std::result::Result::Ok(())
			}
		});
	}

	let active_variant = if active_variant_arms.is_empty() {
		quote! { match *self {} }
	} else {
		quote! {
			match self {
				#(#active_variant_arms),*
			}
		}
	};

	Ok((data.variants.len(), arms, active_variant))
}
