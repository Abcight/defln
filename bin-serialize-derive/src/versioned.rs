use quote::quote;
use syn::{Data, DeriveInput};

use crate::attrs::{parse_versioned_options, single_unnamed_field_type};
use crate::bounds::add_version_bounds;

pub(crate) fn expand_bin_versioned(
	input: &DeriveInput,
) -> syn::Result<proc_macro2::TokenStream> {
	let ident = &input.ident;
	let options = parse_versioned_options(input)?;
	let crate_path = &options.crate_path;
	let data = match &input.data {
		Data::Enum(data) => data,
		_ => {
			return Err(syn::Error::new_spanned(
				input,
				"BinVersioned derive only supports enum version wrappers",
			));
		}
	};

	let generics = add_version_bounds(input, data, &options)?;
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

	let mut arms = Vec::new();
	let version_types = data
		.variants
		.iter()
		.map(single_unnamed_field_type)
		.collect::<syn::Result<Vec<_>>>()?;
	let Some(&last) = version_types.last() else {
		return Err(syn::Error::new_spanned(
			input,
			"BinVersioned requires at least one variant",
		));
	};
	let latest_ty = options.latest.as_ref().unwrap_or(last);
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
			#ident::#variant_ident(#bindings) => {
				#(#migration_steps)*
				value
			}
		});
	}

	Ok(quote! {
		impl #impl_generics #crate_path::BinVersioned for #ident #ty_generics #where_clause {
			type Latest = #latest_ty;

			fn latest(self) -> <Self as #crate_path::BinVersioned>::Latest {
				match self {
					#(#arms,)*
				}
			}
		}
	})
}
