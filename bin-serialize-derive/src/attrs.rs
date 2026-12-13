use syn::{DeriveInput, Fields, Meta, Type, parse_quote};

pub(crate) struct SerializeTypeOptions {
	pub(crate) debug_print: bool,
	pub(crate) fixed: bool,
	pub(crate) par: bool,
	pub(crate) custom_bounds: Option<Vec<syn::WherePredicate>>,
	pub(crate) crate_path: syn::Path,
}

pub(crate) struct ReflectTypeOptions {
	pub(crate) custom_bounds: Option<Vec<syn::WherePredicate>>,
	pub(crate) crate_path: syn::Path,
}

pub(crate) struct VersionedTypeOptions {
	pub(crate) latest: Type,
	pub(crate) custom_bounds: Option<Vec<syn::WherePredicate>>,
	pub(crate) crate_path: syn::Path,
}

fn default_crate_path() -> syn::Path {
	parse_quote!(::bin_serialize)
}

fn parse_crate_path(input: syn::parse::ParseStream<'_>) -> syn::Result<syn::Path> {
	if input.peek(syn::LitStr) {
		let lit: syn::LitStr = input.parse()?;
		lit.parse::<syn::Path>()
	} else {
		input.parse::<syn::Path>()
	}
}

pub(crate) fn reject_enum_field_attrs(
	variant: &syn::Variant,
	attr_name: &str,
) -> syn::Result<()> {
	for field in &variant.fields {
		for attr in &field.attrs {
			if attr.path().is_ident(attr_name) {
				return Err(syn::Error::new_spanned(
					attr,
					format!(
						"#[{attr_name}(...)] is not supported on enum variant fields"
					),
				));
			}
		}
	}
	Ok(())
}

fn field_skip_attr(field: &syn::Field, attr_name: &str) -> syn::Result<bool> {
	let expected_msg = format!("expected #[{attr_name}(skip)]");
	let unsupported_msg = format!("unsupported {attr_name} attribute");
	let mut skip = false;
	for attr in &field.attrs {
		if !attr.path().is_ident(attr_name) {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(attr, &expected_msg));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("skip") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error(&expected_msg));
				}
				skip = true;
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error(&unsupported_msg))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(attr, &expected_msg));
		}
	}
	Ok(skip)
}

pub(crate) struct SerializeFieldOptions {
	pub(crate) skip: bool,
	pub(crate) no_accessor: bool,
	pub(crate) accessor: Option<syn::Ident>,
}

pub(crate) fn field_skip_reflect(field: &syn::Field) -> syn::Result<bool> {
	field_skip_attr(field, "bin_reflect")
}

pub(crate) fn serialize_field_options(
	field: &syn::Field,
) -> syn::Result<SerializeFieldOptions> {
	let expected_msg =
		r#"expected #[bin_serialize(skip | no_accessor | accessor = "...")]"#;
	let mut options = SerializeFieldOptions {
		skip: false,
		no_accessor: false,
		accessor: None,
	};
	for attr in &field.attrs {
		if !attr.path().is_ident("bin_serialize") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(attr, expected_msg));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("skip") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(skip)]"));
				}
				options.skip = true;
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("no_accessor") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(no_accessor)]"));
				}
				options.no_accessor = true;
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("accessor") {
				let value = meta.value()?;
				let lit: syn::LitStr = value.parse()?;
				let ident =
					syn::parse_str::<syn::Ident>(&lit.value()).map_err(|_| {
						syn::Error::new(
							lit.span(),
							"expected valid Rust identifier for #[bin_serialize(accessor = \"...\")]",
						)
					})?;
				let ident = syn::Ident::new(&ident.to_string(), lit.span());
				if options.accessor.replace(ident).is_some() {
					return Err(
						meta.error("duplicate #[bin_serialize(accessor = ...)]")
					);
				}
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_serialize attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(attr, expected_msg));
		}
	}
	if options.no_accessor
		&& let Some(ref ident) = options.accessor
	{
		return Err(syn::Error::new(
			ident.span(),
			"#[bin_serialize(no_accessor)] and #[bin_serialize(accessor = \"...\")] cannot both be specified",
		));
	}
	Ok(options)
}

pub(crate) fn field_skip_serialize(field: &syn::Field) -> syn::Result<bool> {
	Ok(serialize_field_options(field)?.skip)
}

pub(crate) fn active_serialize_field_count(fields: &Fields) -> syn::Result<usize> {
	let mut count = 0usize;
	for field in fields {
		if !field_skip_serialize(field)? {
			count += 1;
		}
	}
	Ok(count)
}

pub(crate) fn parse_where_predicates_lit(
	lit: &syn::LitStr,
) -> syn::Result<Vec<syn::WherePredicate>> {
	let text = lit.value();
	if text.trim().is_empty() {
		return Ok(Vec::new());
	}
	let parsed = syn::parse::Parser::parse_str(
		syn::punctuated::Punctuated::<syn::WherePredicate, syn::Token![,]>::parse_terminated,
		&text,
	)
	.map_err(|err| syn::Error::new(lit.span(), format!("invalid bound predicate: {err}")))?;
	Ok(parsed.into_iter().collect())
}

pub(crate) fn serialize_type_options(
	input: &DeriveInput,
) -> syn::Result<SerializeTypeOptions> {
	let mut options = SerializeTypeOptions {
		debug_print: false,
		fixed: false,
		par: false,
		custom_bounds: None,
		crate_path: default_crate_path(),
	};
	let mut saw_crate = false;
	for attr in &input.attrs {
		if !attr.path().is_ident("bin_serialize") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(
				attr,
				r#"expected #[bin_serialize(debug_print | fixed | par | bound = "..." | crate = path)]"#,
			));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("debug_print") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(debug_print)]"));
				}
				options.debug_print = true;
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("fixed") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(fixed)]"));
				}
				options.fixed = true;
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("par") {
				if meta.input.peek(syn::Token![=])
					|| meta.input.peek(syn::token::Paren)
				{
					return Err(meta.error("expected #[bin_serialize(par)]"));
				}
				options.par = true;
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("bound") {
				let value = meta.value()?;
				let lit: syn::LitStr = value.parse()?;
				let preds = parse_where_predicates_lit(&lit)?;
				options
					.custom_bounds
					.get_or_insert_with(Vec::new)
					.extend(preds);
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("crate") {
				if saw_crate {
					return Err(meta.error("duplicate bin_serialize(crate = ...)"));
				}
				let value = meta.value()?;
				options.crate_path = parse_crate_path(value)?;
				saw_crate = true;
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_serialize attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(
				attr,
				r#"expected #[bin_serialize(debug_print | fixed | par | bound = "..." | crate = path)]"#,
			));
		}
	}
	Ok(options)
}

pub(crate) fn reflect_type_options(
	input: &DeriveInput,
) -> syn::Result<ReflectTypeOptions> {
	let mut options = ReflectTypeOptions {
		custom_bounds: None,
		crate_path: default_crate_path(),
	};
	let mut saw_crate = false;
	for attr in &input.attrs {
		if !attr.path().is_ident("bin_reflect") {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(
				attr,
				r#"expected #[bin_reflect(bound = "..." | crate = path)]"#,
			));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("bound") {
				let value = meta.value()?;
				let lit: syn::LitStr = value.parse()?;
				let preds = parse_where_predicates_lit(&lit)?;
				options
					.custom_bounds
					.get_or_insert_with(Vec::new)
					.extend(preds);
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("crate") {
				if saw_crate {
					return Err(meta.error("duplicate bin_reflect(crate = ...)"));
				}
				let value = meta.value()?;
				options.crate_path = parse_crate_path(value)?;
				saw_crate = true;
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_reflect attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(
				attr,
				r#"expected #[bin_reflect(bound = "..." | crate = path)]"#,
			));
		}
	}
	Ok(options)
}

pub(crate) fn parse_versioned_options(
	input: &DeriveInput,
) -> syn::Result<VersionedTypeOptions> {
	let mut latest: Option<Type> = None;
	let mut custom_bounds: Option<Vec<syn::WherePredicate>> = None;
	let mut crate_path = default_crate_path();
	let mut saw_crate = false;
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
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			if meta.path.is_ident("latest") {
				if latest.is_some() {
					return Err(meta.error("duplicate bin_versioned(latest = ...)"));
				}
				let value = meta.value()?;
				latest = Some(value.parse::<Type>()?);
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("bound") {
				let value = meta.value()?;
				let lit: syn::LitStr = value.parse()?;
				let preds = parse_where_predicates_lit(&lit)?;
				custom_bounds.get_or_insert_with(Vec::new).extend(preds);
				found_in_attr = true;
				Ok(())
			} else if meta.path.is_ident("crate") {
				if saw_crate {
					return Err(meta.error("duplicate bin_versioned(crate = ...)"));
				}
				let value = meta.value()?;
				crate_path = parse_crate_path(value)?;
				saw_crate = true;
				found_in_attr = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_versioned attribute"))
			}
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(
				attr,
				"expected #[bin_versioned(latest = Type)]",
			));
		}
	}
	let latest = latest.ok_or_else(|| {
		syn::Error::new_spanned(input, "missing #[bin_versioned(latest = Type)]")
	})?;
	Ok(VersionedTypeOptions {
		latest,
		custom_bounds,
		crate_path,
	})
}

pub(crate) fn single_unnamed_field_type(
	variant: &syn::Variant,
) -> syn::Result<&Type> {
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
