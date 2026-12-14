use std::collections::HashSet;

use quote::{ToTokens, quote};
use syn::{
	Data, DeriveInput, GenericArgument, PathArguments, ReturnType, Type,
	TypeParamBound,
};

use crate::attrs::{
	ReflectTypeOptions, SerializeTypeOptions, VersionedTypeOptions,
	field_skip_reflect, field_skip_serialize, single_unnamed_field_type,
};

fn type_param_names(generics: &syn::Generics) -> HashSet<String> {
	generics
		.type_params()
		.map(|param| param.ident.to_string())
		.collect()
}

fn existing_where_keys(generics: &syn::Generics) -> HashSet<String> {
	generics
		.where_clause
		.iter()
		.flat_map(|clause| clause.predicates.iter())
		.map(|pred| pred.to_token_stream().to_string())
		.collect()
}

fn push_unique_predicate(
	predicates: &mut syn::punctuated::Punctuated<syn::WherePredicate, syn::Token![,]>,
	seen: &mut HashSet<String>,
	predicate: syn::WherePredicate,
) {
	let key = predicate.to_token_stream().to_string();
	if seen.insert(key) {
		predicates.push(predicate);
	}
}

fn apply_custom_bounds(
	mut generics: syn::Generics,
	custom_bounds: &[syn::WherePredicate],
) -> syn::Generics {
	if custom_bounds.is_empty() {
		return generics;
	}
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for predicate in custom_bounds {
		push_unique_predicate(predicates, &mut seen, predicate.clone());
	}
	generics
}

fn push_bound_types<'a>(bound: &'a TypeParamBound, out: &mut Vec<&'a Type>) {
	let mut arg_stack: Vec<&'a PathArguments> = Vec::new();
	if let TypeParamBound::Trait(trait_bound) = bound {
		for segment in &trait_bound.path.segments {
			arg_stack.push(&segment.arguments);
		}
	}
	push_path_arg_list(arg_stack, out);
}

fn push_path_arg_list<'a>(
	mut arg_stack: Vec<&'a PathArguments>,
	out: &mut Vec<&'a Type>,
) {
	// Reverse so LIFO popping preserves source left-to-right order.
	arg_stack.reverse();
	while let Some(args) = arg_stack.pop() {
		match args {
			PathArguments::None => {}
			PathArguments::AngleBracketed(angle) => {
				for arg in &angle.args {
					match arg {
						GenericArgument::Type(ty) => out.push(ty),
						GenericArgument::AssocType(assoc) => {
							out.push(&assoc.ty);
							if let Some(generics) = &assoc.generics {
								for inner in &generics.args {
									if let GenericArgument::Type(ty) = inner {
										out.push(ty);
									}
								}
							}
						}
						GenericArgument::Constraint(constraint) => {
							let mut nested = Vec::new();
							for bound in &constraint.bounds {
								if let TypeParamBound::Trait(trait_bound) = bound {
									for segment in &trait_bound.path.segments {
										nested.push(&segment.arguments);
									}
								}
							}
							arg_stack.extend(nested.into_iter().rev());
						}
						_ => {}
					}
				}
			}
			PathArguments::Parenthesized(paren) => {
				for ty in &paren.inputs {
					out.push(ty);
				}
				if let ReturnType::Type(_, ret_ty) = &paren.output {
					out.push(ret_ty);
				}
			}
		}
	}
}

fn push_non_path_child_types<'a>(ty: &'a Type, out: &mut Vec<&'a Type>) {
	match ty {
		Type::Array(array) => out.push(&array.elem),
		Type::Group(group) => out.push(&group.elem),
		Type::Paren(paren) => out.push(&paren.elem),
		Type::Ptr(ptr) => out.push(&ptr.elem),
		Type::Reference(reference) => out.push(&reference.elem),
		Type::Slice(slice) => out.push(&slice.elem),
		Type::Tuple(tuple) => out.extend(tuple.elems.iter()),
		Type::BareFn(bare_fn) => {
			out.extend(bare_fn.inputs.iter().map(|arg| &arg.ty));
			if let ReturnType::Type(_, ret_ty) = &bare_fn.output {
				out.push(ret_ty);
			}
		}
		Type::TraitObject(trait_obj) => {
			for bound in &trait_obj.bounds {
				push_bound_types(bound, out);
			}
		}
		Type::ImplTrait(impl_trait) => {
			for bound in &impl_trait.bounds {
				push_bound_types(bound, out);
			}
		}
		_ => {}
	}
}

pub(crate) fn type_mentions_param(root: &Type, params: &HashSet<String>) -> bool {
	let mut stack = vec![root];
	let mut children = Vec::new();
	while let Some(ty) = stack.pop() {
		match ty {
			Type::Path(type_path) => {
				if type_path.qself.is_none()
					&& type_path.path.leading_colon.is_none()
					&& let Some(first) = type_path.path.segments.first()
					&& params.contains(&first.ident.to_string())
				{
					return true;
				}
				if let Some(qself) = &type_path.qself {
					stack.push(&qself.ty);
				}
				let segment_args: Vec<&PathArguments> = type_path
					.path
					.segments
					.iter()
					.map(|segment| &segment.arguments)
					.collect();
				children.clear();
				push_path_arg_list(segment_args, &mut children);
				stack.extend(children.drain(..).rev());
			}
			_ => {
				children.clear();
				push_non_path_child_types(ty, &mut children);
				stack.extend(children.drain(..).rev());
			}
		}
	}
	false
}

fn type_contains_self_keyword(ty: &Type) -> bool {
	let targets: HashSet<String> = [String::from("Self")].into_iter().collect();
	type_mentions_param(ty, &targets)
}

fn type_references_self_type(ty: &Type, self_ident: &syn::Ident) -> bool {
	let targets: HashSet<String> = [String::from("Self"), self_ident.to_string()]
		.into_iter()
		.collect();
	type_mentions_param(ty, &targets)
}

fn collect_bound_targets(root: &Type, params: &HashSet<String>, out: &mut Vec<Type>) {
	let mut stack = vec![root];
	let mut children = Vec::new();
	while let Some(ty) = stack.pop() {
		match ty {
			Type::Path(type_path) => {
				if type_path.qself.is_some() {
					if type_mentions_param(ty, params)
						&& !type_contains_self_keyword(ty)
					{
						out.push(ty.clone());
					}
					continue;
				}
				if type_path.path.leading_colon.is_none()
					&& let Some(first) = type_path.path.segments.first()
					&& params.contains(&first.ident.to_string())
				{
					if !type_contains_self_keyword(ty) {
						out.push(ty.clone());
					}
					continue;
				}
				let segment_args: Vec<&PathArguments> = type_path
					.path
					.segments
					.iter()
					.map(|segment| &segment.arguments)
					.collect();
				children.clear();
				push_path_arg_list(segment_args, &mut children);
				stack.extend(children.drain(..).rev());
			}
			_ => {
				children.clear();
				push_non_path_child_types(ty, &mut children);
				stack.extend(children.drain(..).rev());
			}
		}
	}
}

/// Collects `Default` bound targets for `#[bin_serialize(skip)]` fields.
///
/// Only bare type parameters (`U`), associated types (`T::Cache`, `<T as Trait>::Cache`),
/// and their direct appearances inside tuples/arrays are bounded automatically. Composite
/// container paths (`Option<T>`, `PhantomData<T>`, `Vec<T>`, `PrivateCache<T>`) are left
/// unbounded so they neither over-constrain unconditional `Default` containers nor leak
/// private types into public `where` clauses.
fn collect_skipped_default_targets(
	root: &Type,
	params: &HashSet<String>,
	out: &mut Vec<Type>,
) {
	let mut stack = vec![root];
	while let Some(ty) = stack.pop() {
		match ty {
			Type::Group(group) => stack.push(&group.elem),
			Type::Paren(paren) => stack.push(&paren.elem),
			Type::Tuple(tuple) => stack.extend(tuple.elems.iter().rev()),
			Type::Array(array) => stack.push(&array.elem),
			Type::Path(type_path) => {
				if type_path.qself.is_some() {
					if type_mentions_param(ty, params)
						&& !type_contains_self_keyword(ty)
					{
						out.push(ty.clone());
					}
					continue;
				}
				if type_path.path.leading_colon.is_none()
					&& let Some(first) = type_path.path.segments.first()
					&& params.contains(&first.ident.to_string())
					&& !type_contains_self_keyword(ty)
				{
					out.push(ty.clone());
				}
			}
			_ => {}
		}
	}
}

fn reflect_field_types(input: &DeriveInput) -> syn::Result<Vec<Type>> {
	match &input.data {
		Data::Struct(data) => {
			let mut types = Vec::new();
			for field in &data.fields {
				if !field_skip_reflect(field)? {
					types.push(field.ty.clone());
				}
			}
			Ok(types)
		}
		Data::Enum(data) => Ok(data
			.variants
			.iter()
			.flat_map(|variant| variant.fields.iter().map(|field| field.ty.clone()))
			.collect()),
		Data::Union(_) => Ok(Vec::new()),
	}
}

fn split_serialize_field_types(
	input: &DeriveInput,
) -> syn::Result<(Vec<Type>, Vec<Type>)> {
	match &input.data {
		Data::Struct(data) => {
			let mut serialized = Vec::new();
			let mut skipped = Vec::new();
			for field in &data.fields {
				if field_skip_serialize(field)? {
					skipped.push(field.ty.clone());
				} else {
					serialized.push(field.ty.clone());
				}
			}
			Ok((serialized, skipped))
		}
		Data::Enum(data) => Ok((
			data.variants
				.iter()
				.flat_map(|variant| {
					variant.fields.iter().map(|field| field.ty.clone())
				})
				.collect(),
			Vec::new(),
		)),
		Data::Union(_) => Ok((Vec::new(), Vec::new())),
	}
}

pub(crate) fn add_serialize_bounds(
	input: &DeriveInput,
	options: &SerializeTypeOptions,
	parallel_struct_enabled: bool,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	if let Some(custom_bounds) = &options.custom_bounds {
		return Ok(apply_custom_bounds(generics, custom_bounds));
	}
	let type_params = type_param_names(&input.generics);
	if type_params.is_empty() {
		return Ok(generics);
	}
	let (serialized, skipped) = split_serialize_field_types(input)?;
	let mut serialized_targets = Vec::new();
	for ty in &serialized {
		collect_bound_targets(ty, &type_params, &mut serialized_targets);
	}
	let mut skipped_targets = Vec::new();
	for ty in &skipped {
		collect_skipped_default_targets(ty, &type_params, &mut skipped_targets);
	}
	if serialized_targets.is_empty() && skipped_targets.is_empty() {
		return Ok(generics);
	}
	let crate_path = &options.crate_path;
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for target in &serialized_targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: #crate_path::BinSerialize<DeserTarget = #target>
		};
		push_unique_predicate(predicates, &mut seen, predicate);
		if options.fixed {
			let predicate: syn::WherePredicate = syn::parse_quote! {
				#target: #crate_path::FixedWidth
			};
			push_unique_predicate(predicates, &mut seen, predicate);
		}
		if parallel_struct_enabled {
			let predicate: syn::WherePredicate = syn::parse_quote! {
				#target: ::std::marker::Send
			};
			push_unique_predicate(predicates, &mut seen, predicate);
		}
	}
	for target in &skipped_targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: ::std::default::Default
		};
		push_unique_predicate(predicates, &mut seen, predicate);
	}
	Ok(generics)
}

pub(crate) fn add_accessor_bounds(
	input: &DeriveInput,
	options: &SerializeTypeOptions,
	parallel_struct_enabled: bool,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	if let Some(custom_bounds) = &options.custom_bounds {
		return Ok(apply_custom_bounds(generics, custom_bounds));
	}
	let type_params = type_param_names(&input.generics);
	if type_params.is_empty() {
		return Ok(generics);
	}
	let (serialized, _) = split_serialize_field_types(input)?;
	if serialized
		.iter()
		.any(|ty| type_references_self_type(ty, &input.ident))
	{
		// Accessors invoke `<FieldTy as BinSerialize>::serialized_len_at`, which for
		// self-referential fields depends on `Self: BinSerialize` and its full bounds.
		return add_serialize_bounds(input, options, parallel_struct_enabled);
	}
	let mut targets = Vec::new();
	for ty in &serialized {
		collect_bound_targets(ty, &type_params, &mut targets);
	}
	if targets.is_empty() {
		return Ok(generics);
	}
	let crate_path = &options.crate_path;
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for target in &targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: #crate_path::BinSerialize<DeserTarget = #target>
		};
		push_unique_predicate(predicates, &mut seen, predicate);
	}
	Ok(generics)
}

/// Builds a per-method `where` clause for a `#[bin_serialize(fixed)]` field accessor,
/// bounding only the generic targets referenced by preceding active fields and the target field.
pub(crate) fn fixed_accessor_method_where(
	generics: &syn::Generics,
	options: &SerializeTypeOptions,
	field_types: &[&Type],
) -> proc_macro2::TokenStream {
	if options.custom_bounds.is_some() {
		return quote! {};
	}
	let type_params = type_param_names(generics);
	if type_params.is_empty() {
		return quote! {};
	}
	let mut targets = Vec::new();
	for ty in field_types {
		collect_bound_targets(ty, &type_params, &mut targets);
	}
	let crate_path = &options.crate_path;
	let mut seen = existing_where_keys(generics);
	let mut predicates =
		syn::punctuated::Punctuated::<syn::WherePredicate, syn::Token![,]>::new();
	for target in targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: #crate_path::BinSerialize<DeserTarget = #target> + #crate_path::FixedWidth
		};
		push_unique_predicate(&mut predicates, &mut seen, predicate);
	}
	if predicates.is_empty() {
		quote! {}
	} else {
		quote! { where #predicates }
	}
}

pub(crate) fn add_reflect_bounds(
	input: &DeriveInput,
	options: &ReflectTypeOptions,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	if let Some(custom_bounds) = &options.custom_bounds {
		return Ok(apply_custom_bounds(generics, custom_bounds));
	}
	let type_params = type_param_names(&input.generics);
	if type_params.is_empty() {
		return Ok(generics);
	}
	let mut targets = Vec::new();
	for ty in reflect_field_types(input)? {
		collect_bound_targets(&ty, &type_params, &mut targets);
	}
	if targets.is_empty() {
		return Ok(generics);
	}
	let crate_path = &options.crate_path;
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for target in &targets {
		let predicate: syn::WherePredicate = syn::parse_quote! {
			#target: #crate_path::BinSerialize<DeserTarget = #target>
		};
		push_unique_predicate(predicates, &mut seen, predicate);
	}
	Ok(generics)
}

pub(crate) fn add_version_bounds(
	input: &DeriveInput,
	data: &syn::DataEnum,
	options: &VersionedTypeOptions,
) -> syn::Result<syn::Generics> {
	let mut generics = input.generics.clone();
	if let Some(custom_bounds) = &options.custom_bounds {
		return Ok(apply_custom_bounds(generics, custom_bounds));
	}
	let type_params = type_param_names(&input.generics);
	if type_params.is_empty() {
		return Ok(generics);
	}
	let mut seen = existing_where_keys(&generics);
	for window in data.variants.iter().collect::<Vec<_>>().windows(2) {
		let from_ty = single_unnamed_field_type(window[0])?;
		let to_ty = single_unnamed_field_type(window[1])?;
		let needs_bound = (type_mentions_param(from_ty, &type_params)
			|| type_mentions_param(to_ty, &type_params))
			&& !type_contains_self_keyword(from_ty)
			&& !type_contains_self_keyword(to_ty);
		if needs_bound {
			let predicate: syn::WherePredicate = syn::parse_quote! {
				#to_ty: ::std::convert::From<#from_ty>
			};
			push_unique_predicate(
				&mut generics.make_where_clause().predicates,
				&mut seen,
				predicate,
			);
		}
	}
	Ok(generics)
}
