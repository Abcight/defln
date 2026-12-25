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

fn parse_flag(
	meta: &syn::meta::ParseNestedMeta<'_>,
	expected: &str,
) -> syn::Result<()> {
	if meta.input.peek(syn::Token![=]) || meta.input.peek(syn::token::Paren) {
		return Err(meta.error(expected));
	}
	Ok(())
}

fn parse_attr_lists(
	attrs: &[syn::Attribute],
	attr_name: &str,
	expected_msg: &str,
	mut on_meta: impl FnMut(&syn::meta::ParseNestedMeta<'_>) -> syn::Result<()>,
) -> syn::Result<()> {
	for attr in attrs {
		if !attr.path().is_ident(attr_name) {
			continue;
		}
		let Meta::List(list) = &attr.meta else {
			return Err(syn::Error::new_spanned(attr, expected_msg));
		};
		let mut found_in_attr = false;
		list.parse_nested_meta(|meta| {
			on_meta(&meta)?;
			found_in_attr = true;
			Ok(())
		})?;
		if !found_in_attr {
			return Err(syn::Error::new_spanned(attr, expected_msg));
		}
	}
	Ok(())
}

fn parse_bound_or_crate(
	meta: &syn::meta::ParseNestedMeta<'_>,
	attr_name: &str,
	custom_bounds: &mut Option<Vec<syn::WherePredicate>>,
	crate_path: &mut syn::Path,
	saw_crate: &mut bool,
) -> syn::Result<bool> {
	if meta.path.is_ident("bound") {
		let lit: syn::LitStr = meta.value()?.parse()?;
		custom_bounds
			.get_or_insert_with(Vec::new)
			.extend(parse_where_predicates_lit(&lit)?);
		return Ok(true);
	}
	if meta.path.is_ident("crate") {
		if *saw_crate {
			return Err(meta.error(format!("duplicate {attr_name}(crate = ...)")));
		}
		*crate_path = parse_crate_path(meta.value()?)?;
		*saw_crate = true;
		return Ok(true);
	}
	Ok(false)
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

pub(crate) struct SerializeFieldOptions {
	pub(crate) skip: bool,
	pub(crate) no_accessor: Option<proc_macro2::Span>,
	pub(crate) accessor: Option<syn::Ident>,
}

pub(crate) fn field_skip_reflect(field: &syn::Field) -> syn::Result<bool> {
	let mut skip = false;
	parse_attr_lists(
		&field.attrs,
		"bin_reflect",
		"expected #[bin_reflect(skip)]",
		|meta| {
			if meta.path.is_ident("skip") {
				parse_flag(meta, "expected #[bin_reflect(skip)]")?;
				skip = true;
				Ok(())
			} else {
				Err(meta.error("unsupported bin_reflect attribute"))
			}
		},
	)?;
	Ok(skip)
}

pub(crate) fn serialize_field_options(
	field: &syn::Field,
) -> syn::Result<SerializeFieldOptions> {
	let mut options = SerializeFieldOptions {
		skip: false,
		no_accessor: None,
		accessor: None,
	};
	parse_attr_lists(
		&field.attrs,
		"bin_serialize",
		r#"expected #[bin_serialize(skip | no_accessor | accessor = "...")]"#,
		|meta| {
			if meta.path.is_ident("skip") {
				parse_flag(meta, "expected #[bin_serialize(skip)]")?;
				options.skip = true;
				Ok(())
			} else if meta.path.is_ident("no_accessor") {
				parse_flag(meta, "expected #[bin_serialize(no_accessor)]")?;
				options.no_accessor = Some(
					meta.path
						.get_ident()
						.map_or_else(proc_macro2::Span::call_site, syn::Ident::span),
				);
				Ok(())
			} else if meta.path.is_ident("accessor") {
				let lit: syn::LitStr = meta.value()?.parse()?;
				let mut ident =
					syn::parse_str::<syn::Ident>(&lit.value()).map_err(|_| {
						syn::Error::new(
							lit.span(),
							"expected valid Rust identifier for #[bin_serialize(accessor = \"...\")]",
						)
					})?;
				ident.set_span(lit.span());
				if options.accessor.replace(ident).is_some() {
					return Err(
						meta.error("duplicate #[bin_serialize(accessor = ...)]")
					);
				}
				Ok(())
			} else {
				Err(meta.error("unsupported bin_serialize attribute"))
			}
		},
	)?;
	if options.no_accessor.is_some()
		&& let Some(ref ident) = options.accessor
	{
		return Err(syn::Error::new(
			ident.span(),
			"#[bin_serialize(no_accessor)] and #[bin_serialize(accessor = \"...\")] cannot both be specified",
		));
	}
	if let Some(span) = options
		.accessor
		.as_ref()
		.map(syn::Ident::span)
		.or(options.no_accessor)
	{
		if field.ident.is_none() {
			return Err(syn::Error::new(
				span,
				"#[bin_serialize(accessor = \"...\")] and #[bin_serialize(no_accessor)] are only supported on named struct fields",
			));
		}
		if options.skip {
			return Err(syn::Error::new(
				span,
				"#[bin_serialize(accessor = \"...\")] and #[bin_serialize(no_accessor)] cannot be combined with #[bin_serialize(skip)]",
			));
		}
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
	parse_attr_lists(
		&input.attrs,
		"bin_serialize",
		r#"expected #[bin_serialize(debug_print | fixed | par | bound = "..." | crate = path)]"#,
		|meta| {
			if meta.path.is_ident("debug_print") {
				parse_flag(meta, "expected #[bin_serialize(debug_print)]")?;
				options.debug_print = true;
				Ok(())
			} else if meta.path.is_ident("fixed") {
				parse_flag(meta, "expected #[bin_serialize(fixed)]")?;
				options.fixed = true;
				Ok(())
			} else if meta.path.is_ident("par") {
				parse_flag(meta, "expected #[bin_serialize(par)]")?;
				options.par = true;
				Ok(())
			} else if parse_bound_or_crate(
				meta,
				"bin_serialize",
				&mut options.custom_bounds,
				&mut options.crate_path,
				&mut saw_crate,
			)? {
				Ok(())
			} else {
				Err(meta.error("unsupported bin_serialize attribute"))
			}
		},
	)?;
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
	parse_attr_lists(
		&input.attrs,
		"bin_reflect",
		r#"expected #[bin_reflect(bound = "..." | crate = path)]"#,
		|meta| {
			if parse_bound_or_crate(
				meta,
				"bin_reflect",
				&mut options.custom_bounds,
				&mut options.crate_path,
				&mut saw_crate,
			)? {
				Ok(())
			} else {
				Err(meta.error("unsupported bin_reflect attribute"))
			}
		},
	)?;
	Ok(options)
}

pub(crate) fn parse_versioned_options(
	input: &DeriveInput,
) -> syn::Result<VersionedTypeOptions> {
	let mut latest: Option<Type> = None;
	let mut custom_bounds: Option<Vec<syn::WherePredicate>> = None;
	let mut crate_path = default_crate_path();
	let mut saw_crate = false;
	parse_attr_lists(
		&input.attrs,
		"bin_versioned",
		"expected #[bin_versioned(latest = Type)]",
		|meta| {
			if meta.path.is_ident("latest") {
				if latest.is_some() {
					return Err(meta.error("duplicate bin_versioned(latest = ...)"));
				}
				latest = Some(meta.value()?.parse::<Type>()?);
				Ok(())
			} else if parse_bound_or_crate(
				meta,
				"bin_versioned",
				&mut custom_bounds,
				&mut crate_path,
				&mut saw_crate,
			)? {
				Ok(())
			} else {
				Err(meta.error("unsupported bin_versioned attribute"))
			}
		},
	)?;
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
