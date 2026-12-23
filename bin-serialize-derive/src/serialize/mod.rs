mod accessors;
mod columnar_struct;
mod enums;
mod fixed_struct;
mod struct_layout;

use quote::quote;
use syn::{Data, DeriveInput, Fields, Path, Type};

use crate::attrs::{
	active_serialize_field_count, field_skip_serialize, serialize_type_options,
};
use crate::bounds::add_serialize_bounds;

#[cfg(test)]
pub(crate) use accessors::effective_accessor_vis;
pub(crate) use accessors::expand_field_accessors_impl;

pub(crate) struct SerializeMethods {
	pub(crate) sequence_algorithm: proc_macro2::TokenStream,
	pub(crate) wire_width: proc_macro2::TokenStream,
	pub(crate) serialize: proc_macro2::TokenStream,
	pub(crate) serialized_len: proc_macro2::TokenStream,
	pub(crate) serialized_len_at: proc_macro2::TokenStream,
	pub(crate) deserialize: proc_macro2::TokenStream,
	pub(crate) deserialize_par: proc_macro2::TokenStream,
	pub(crate) extra_impls: proc_macro2::TokenStream,
}

pub(crate) enum StructKind {
	Named,
	Unnamed,
	Unit,
}

pub(crate) struct StructField<'a> {
	pub(crate) index: usize,
	pub(crate) ident: Option<&'a syn::Ident>,
	pub(crate) ty: &'a Type,
	pub(crate) skipped: bool,
}

impl StructField<'_> {
	pub(crate) fn label(&self) -> String {
		match self.ident {
			Some(ident) => ident.to_string(),
			None => self.index.to_string(),
		}
	}

	pub(crate) fn access(
		&self,
		receiver: proc_macro2::TokenStream,
	) -> proc_macro2::TokenStream {
		match self.ident {
			Some(ident) => quote! { #receiver.#ident },
			None => {
				let index = syn::Index::from(self.index);
				quote! { #receiver.#index }
			}
		}
	}

	pub(crate) fn init(
		&self,
		expr: proc_macro2::TokenStream,
	) -> proc_macro2::TokenStream {
		match self.ident {
			Some(ident) => quote! { #ident: #expr },
			None => expr,
		}
	}
}

pub(crate) fn parse_struct_fields(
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

pub(crate) fn construct_self(
	kind: &StructKind,
	inits: &[proc_macro2::TokenStream],
) -> proc_macro2::TokenStream {
	match kind {
		StructKind::Named => quote! { Self { #(#inits,)* } },
		StructKind::Unnamed => quote! { Self(#(#inits,)*) },
		StructKind::Unit => quote! { Self },
	}
}

pub(crate) fn checked_advance_cursor(
	crate_path: &Path,
	ty: &Type,
) -> proc_macro2::TokenStream {
	quote! {
		let __bin_len = <#ty as #crate_path::BinSerialize>::serialized_len_at(bytes, cursor)?;
		cursor = cursor
			.checked_add(__bin_len)
			.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
	}
}

pub(crate) fn field_is_fixed(
	crate_path: &Path,
	ty: &Type,
) -> proc_macro2::TokenStream {
	quote! {
		<#ty as #crate_path::BinSerialize>::WIRE_WIDTH.is_fixed()
	}
}

pub(crate) fn deserialize_field_expr(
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
		Data::Struct(data) if options.fixed => fixed_struct::expand_fixed_struct(
			crate_path,
			ident,
			&generics,
			&data.fields,
			options.debug_print,
			parallel_struct_enabled,
		)?,
		Data::Struct(data) => struct_layout::expand_reordered_struct(
			crate_path,
			ident,
			&generics,
			&data.fields,
			options.debug_print,
			parallel_struct_enabled,
		)?,
		Data::Enum(data) => enums::expand_enum_serialize(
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
	let wire_width = methods.wire_width;
	let serialize_body = methods.serialize;
	let serialized_len_body = methods.serialized_len;
	let serialized_len_at_body = methods.serialized_len_at;
	let deserialize_body = methods.deserialize;
	let deserialize_par_body = methods.deserialize_par;
	let extra_impls = methods.extra_impls;

	Ok(quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::BinSerialize for #ident #ty_generics #where_clause {
			type DeserTarget = Self;
			type ArrayAlgorithm<const __BIN_ARRAY_LEN: usize> = #crate_path::StandardArrayAlgorithm;
			type SequenceAlgorithm = #sequence_algorithm;
			const WIRE_WIDTH: #crate_path::WireWidth = #wire_width;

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
		}

		#extra_impls
		#accessors_impl
	})
}
