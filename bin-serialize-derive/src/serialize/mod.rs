mod accessors;
mod columnar_struct;
mod enums;
mod struct_layout;

use quote::quote;
use syn::{Data, DeriveInput, Fields, Path, Type};

use crate::attrs::{
	SerializeFieldOptions, serialize_field_options, serialize_type_options,
};
use crate::bounds::add_serialize_bounds;

use accessors::expand_field_accessors_impl;

pub(crate) struct SerializeMethods {
	pub(crate) sequence_algorithm: proc_macro2::TokenStream,
	pub(crate) wire_width: proc_macro2::TokenStream,
	pub(crate) serialize: proc_macro2::TokenStream,
	pub(crate) serialized_len: proc_macro2::TokenStream,
	pub(crate) skip: proc_macro2::TokenStream,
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
	pub(crate) vis: &'a syn::Visibility,
	pub(crate) ty: &'a Type,
	pub(crate) options: SerializeFieldOptions,
}

impl StructField<'_> {
	pub(crate) fn is_skipped(&self) -> bool {
		self.options.skip
	}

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

pub(crate) struct ParsedStruct<'a> {
	pub(crate) kind: StructKind,
	pub(crate) fields: Vec<StructField<'a>>,
}

impl<'a> ParsedStruct<'a> {
	fn parse(fields: &'a Fields) -> syn::Result<Self> {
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
				vis: &field.vis,
				ty: &field.ty,
				options: serialize_field_options(field)?,
			});
		}
		Ok(Self {
			kind,
			fields: parsed,
		})
	}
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

pub(crate) fn skip_field_stmt(
	crate_path: &Path,
	ty: &Type,
) -> proc_macro2::TokenStream {
	quote! {
		<#ty as #crate_path::BinSerialize>::skip(reader)?;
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

pub(crate) fn fixed_width_expr(
	crate_path: &Path,
	ty: proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
	quote! {
		<#ty as #crate_path::BinSerialize>::WIRE_WIDTH
			.as_fixed()
			.expect("FixedWidth types must set BinSerialize::WIRE_WIDTH to WireWidth::fixed(...)")
	}
}

/// Emits per-field steps in canonical reordered wire order:
/// all fixed-width fields first, then all variable-width fields.
pub(crate) fn emit_wire_order<T>(
	items: &[T],
	mut is_fixed: impl FnMut(&T) -> proc_macro2::TokenStream,
	mut step: impl FnMut(&T) -> proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
	let mut fixed = Vec::with_capacity(items.len());
	let mut var = Vec::with_capacity(items.len());
	for item in items {
		let cond = is_fixed(item);
		let body = step(item);
		fixed.push(quote! { if #cond { #body } });
		var.push(quote! { if !#cond { #body } });
	}
	quote! { #(#fixed)* #(#var)* }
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
	let parsed_struct = match &input.data {
		Data::Struct(data) => Some(ParsedStruct::parse(&data.fields)?),
		Data::Enum(_) | Data::Union(_) => None,
	};
	let parallel_struct_enabled = options.par
		&& parsed_struct.as_ref().is_some_and(|parsed| {
			parsed.fields.iter().filter(|f| !f.is_skipped()).count() >= 2
		});
	let generics = add_serialize_bounds(
		input,
		&options,
		parallel_struct_enabled,
		parsed_struct
			.as_ref()
			.map(|parsed| parsed.fields.as_slice()),
	);
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

	let methods = match (&input.data, parsed_struct.as_ref()) {
		(Data::Struct(_), Some(parsed)) if options.fixed => {
			struct_layout::expand_fixed_struct(
				crate_path,
				ident,
				&generics,
				parsed,
				options.debug_print,
				parallel_struct_enabled,
			)
		}
		(Data::Struct(_), Some(parsed)) => struct_layout::expand_reordered_struct(
			crate_path,
			ident,
			&generics,
			parsed,
			options.debug_print,
			parallel_struct_enabled,
		),
		(Data::Enum(data), None) => enums::expand_enum_serialize(
			crate_path,
			ident,
			&generics,
			data,
			options.debug_print,
		)?,
		(Data::Union(_), _) | (Data::Struct(_), None) | (Data::Enum(_), Some(_)) => {
			return Err(syn::Error::new_spanned(
				input,
				"BinSerialize derive does not support unions",
			));
		}
	};

	let accessors_impl = match parsed_struct.as_ref() {
		Some(parsed) => expand_field_accessors_impl(
			input,
			&options,
			parsed,
			parallel_struct_enabled,
		)?,
		None => quote! {},
	};
	let sequence_algorithm = methods.sequence_algorithm;
	let wire_width = methods.wire_width;
	let serialize_body = methods.serialize;
	let serialized_len_body = methods.serialized_len;
	let skip_body = methods.skip;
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
			fn skip(
				reader: &mut #crate_path::BinReader<'_>,
			) -> #crate_path::BinResult<()> {
				#skip_body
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
