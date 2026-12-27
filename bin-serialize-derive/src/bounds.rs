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

fn push_child_types<'a>(
	ty: &'a Type,
	children: &mut Vec<&'a Type>,
	stack: &mut Vec<&'a Type>,
) {
	children.clear();
	match ty {
		Type::Path(type_path) => {
			if let Some(qself) = &type_path.qself {
				children.push(&qself.ty);
			}
			let segment_args: Vec<&PathArguments> = type_path
				.path
				.segments
				.iter()
				.map(|segment| &segment.arguments)
				.collect();
			push_path_arg_list(segment_args, children);
		}
		_ => push_non_path_child_types(ty, children),
	}
	stack.extend(children.drain(..).rev());
}

fn type_mentions_ident(
	root: &Type,
	mut pred: impl FnMut(&syn::Ident) -> bool,
) -> bool {
	let mut stack = vec![root];
	let mut children = Vec::new();
	while let Some(ty) = stack.pop() {
		if let Type::Path(type_path) = ty
			&& type_path.qself.is_none()
			&& type_path.path.leading_colon.is_none()
			&& let Some(first) = type_path.path.segments.first()
			&& pred(&first.ident)
		{
			return true;
		}
		push_child_types(ty, &mut children, &mut stack);
	}
	false
}

pub(crate) fn type_mentions_param(root: &Type, params: &HashSet<String>) -> bool {
	type_mentions_ident(root, |ident| params.contains(&ident.to_string()))
}

fn type_contains_self_keyword(ty: &Type) -> bool {
	type_mentions_ident(ty, |ident| ident == "Self")
}

fn type_references_self_type(ty: &Type, self_ident: &syn::Ident) -> bool {
	type_mentions_ident(ty, |ident| ident == "Self" || ident == self_ident)
}

fn collect_bound_targets(root: &Type, params: &HashSet<String>, out: &mut Vec<Type>) {
	let mut stack = vec![root];
	let mut children = Vec::new();
	while let Some(ty) = stack.pop() {
		if let Type::Path(type_path) = ty {
			if type_path.qself.is_some() {
				if type_mentions_param(ty, params) && !type_contains_self_keyword(ty)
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
		}
		push_child_types(ty, &mut children, &mut stack);
	}
}

fn vis_covers_struct(
	field_vis: &syn::Visibility,
	struct_vis: &syn::Visibility,
) -> bool {
	match (struct_vis, field_vis) {
		(syn::Visibility::Inherited, _) | (_, syn::Visibility::Public(_)) => true,
		(syn::Visibility::Restricted(s), syn::Visibility::Restricted(f)) => {
			s.path.to_token_stream().to_string()
				== f.path.to_token_stream().to_string()
		}
		_ => false,
	}
}

fn is_std_root(ident: &str) -> bool {
	matches!(ident, "std" | "core" | "alloc")
}

fn is_known_std_submod(ident: &str) -> bool {
	matches!(
		ident,
		"sync"
			| "cell"
			| "collections"
			| "num"
			| "ops"
			| "rc"
			| "marker"
			| "boxed"
			| "vec"
			| "string"
			| "borrow"
			| "mem"
			| "cmp"
			| "task"
			| "pin"
			| "net"
			| "time"
	)
}

fn is_zero_len_expr(expr: &syn::Expr) -> bool {
	matches!(
		expr,
		syn::Expr::Lit(syn::ExprLit {
			lit: syn::Lit::Int(lit),
			..
		}) if lit.base10_parse::<usize>().ok() == Some(0)
	)
}

fn is_known_std_type_name(name: &str) -> bool {
	const STD_NAMES: &[&str] = &[
		"bool",
		"char",
		"str",
		"u8",
		"u16",
		"u32",
		"u64",
		"u128",
		"usize",
		"i8",
		"i16",
		"i32",
		"i64",
		"i128",
		"isize",
		"f32",
		"f64",
		"Option",
		"Result",
		"Box",
		"Rc",
		"Arc",
		"Weak",
		"Cow",
		"Pin",
		"Cell",
		"RefCell",
		"UnsafeCell",
		"OnceCell",
		"OnceLock",
		"Mutex",
		"RwLock",
		"ManuallyDrop",
		"Wrapping",
		"Saturating",
		"Reverse",
		"ControlFlow",
		"Poll",
		"PhantomData",
		"String",
		"Vec",
		"VecDeque",
		"LinkedList",
		"BinaryHeap",
		"BTreeMap",
		"BTreeSet",
		"HashMap",
		"HashSet",
		"Range",
		"RangeFrom",
		"RangeTo",
		"RangeInclusive",
		"RangeToInclusive",
		"Duration",
		"IpAddr",
		"Ipv4Addr",
		"Ipv6Addr",
		"SocketAddr",
		"SocketAddrV4",
		"SocketAddrV6",
	];
	STD_NAMES.contains(&name)
}

fn is_unconditional_std_default(ty: &Type) -> bool {
	let Type::Path(type_path) = ty else {
		return false;
	};
	if type_path.qself.is_some() {
		return false;
	}
	let Some(first) = type_path.path.segments.first() else {
		return false;
	};
	let Some(last) = type_path.path.segments.last() else {
		return false;
	};
	let name = last.ident.to_string();
	let is_std_path = type_path.path.segments.len() == 1
		|| is_std_root(&first.ident.to_string())
		|| (type_path.path.segments.len() == 2
			&& type_path.path.leading_colon.is_none()
			&& is_known_std_submod(&first.ident.to_string())
			&& is_known_std_type_name(&name));
	if !is_std_path {
		return false;
	}
	if matches!(
		name.as_str(),
		"Option"
			| "Vec"
			| "VecDeque"
			| "LinkedList"
			| "BinaryHeap"
			| "BTreeMap"
			| "BTreeSet"
			| "PhantomData"
			| "Weak"
			| "OnceCell"
			| "OnceLock"
	) {
		return true;
	}
	// HashMap<K, V> and HashSet<T> without a custom hasher S use RandomState: Default.
	let type_arg_count = match &last.arguments {
		PathArguments::AngleBracketed(angle) => angle
			.args
			.iter()
			.filter(|arg| matches!(arg, GenericArgument::Type(_)))
			.count(),
		_ => 0,
	};
	(name == "HashMap" && type_arg_count == 2)
		|| (name == "HashSet" && type_arg_count == 1)
}

fn type_uses_only_std_or_param_paths(root: &Type, params: &HashSet<String>) -> bool {
	let mut stack = vec![root];
	let mut children = Vec::new();
	while let Some(ty) = stack.pop() {
		if let Type::Path(type_path) = ty {
			if type_path.qself.is_some() {
				return false;
			}
			let Some(first) = type_path.path.segments.first() else {
				return false;
			};
			let first_name = first.ident.to_string();
			let last_name = type_path
				.path
				.segments
				.last()
				.map(|seg| seg.ident.to_string());
			let allowed = if type_path.path.segments.len() == 1
				&& type_path.path.leading_colon.is_none()
			{
				params.contains(&first_name) || is_known_std_type_name(&first_name)
			} else if is_std_root(&first_name)
				|| (type_path.path.segments.len() == 2
					&& type_path.path.leading_colon.is_none()
					&& is_known_std_submod(&first_name)
					&& last_name.as_deref().is_some_and(is_known_std_type_name))
			{
				true
			} else {
				type_path.path.leading_colon.is_none() && params.contains(&first_name)
			};
			if !allowed {
				return false;
			}
		}
		push_child_types(ty, &mut children, &mut stack);
	}
	true
}

/// Collects `Default` bound targets for `#[bin_serialize(skip)]` fields.
///
/// Unconditional `std` defaults (`Option<T>`, `Vec<T>`, `PhantomData<T>`, etc.)
/// are left unbounded. Conditional generic wrappers (`Box<T>`, `Arc<Mutex<T>>`,
/// `Box<[T]>`, `HashMap<K, V, S>`, or user wrappers visible at the struct's
/// visibility) receive a direct `FieldTy: Default` bound so they neither fail
/// with `E0277`, over-constrain inner parameters, nor leak private types into
/// public `where` clauses.
fn collect_skipped_default_targets(
	root: &Type,
	vis_covers: bool,
	self_ident: &syn::Ident,
	params: &HashSet<String>,
	out: &mut Vec<Type>,
) {
	let mut stack = vec![root];
	while let Some(ty) = stack.pop() {
		match ty {
			Type::Group(group) => stack.push(&group.elem),
			Type::Paren(paren) => stack.push(&paren.elem),
			Type::Tuple(tuple) => stack.extend(tuple.elems.iter().rev()),
			Type::Array(array) => {
				if !is_zero_len_expr(&array.len) {
					stack.push(&array.elem);
				}
			}
			Type::Path(type_path) => {
				if !type_mentions_param(ty, params)
					|| type_references_self_type(ty, self_ident)
					|| is_unconditional_std_default(ty)
				{
					continue;
				}
				if type_path.qself.is_some()
					|| (type_path.path.leading_colon.is_none()
						&& type_path.path.segments.first().is_some_and(|first| {
							params.contains(&first.ident.to_string())
						}))
					|| vis_covers
					|| type_uses_only_std_or_param_paths(ty, params)
				{
					out.push(ty.clone());
				}
			}
			_ => {}
		}
	}
}

struct FieldInfo {
	ty: Type,
	vis_covers: bool,
}

struct FieldTypes {
	active: Vec<FieldInfo>,
	skipped: Vec<FieldInfo>,
}

fn split_field_types(
	input: &DeriveInput,
	is_skipped: fn(&syn::Field) -> syn::Result<bool>,
) -> syn::Result<FieldTypes> {
	let mut active = Vec::new();
	let mut skipped = Vec::new();
	match &input.data {
		Data::Struct(data) => {
			for field in &data.fields {
				let info = FieldInfo {
					ty: field.ty.clone(),
					vis_covers: vis_covers_struct(&field.vis, &input.vis),
				};
				if is_skipped(field)? {
					skipped.push(info);
				} else {
					active.push(info);
				}
			}
		}
		Data::Enum(data) => {
			active.extend(data.variants.iter().flat_map(|v| {
				v.fields.iter().map(|f| FieldInfo {
					ty: f.ty.clone(),
					vis_covers: true,
				})
			}));
		}
		Data::Union(_) => {}
	}
	Ok(FieldTypes { active, skipped })
}

fn apply_bounds(
	input: &DeriveInput,
	crate_path: &syn::Path,
	custom_bounds: &Option<Vec<syn::WherePredicate>>,
	field_types: &[FieldInfo],
	skipped_types: &[FieldInfo],
	add_fixed: bool,
	add_send: bool,
) -> syn::Generics {
	let mut generics = input.generics.clone();
	if let Some(custom) = custom_bounds {
		return apply_custom_bounds(generics, custom);
	}
	let type_params = type_param_names(&generics);
	if type_params.is_empty() {
		return generics;
	}
	let mut targets = Vec::new();
	let mut send_targets = Vec::new();
	for field in field_types {
		let start = targets.len();
		collect_bound_targets(&field.ty, &type_params, &mut targets);
		if add_send && type_mentions_param(&field.ty, &type_params) {
			if !type_references_self_type(&field.ty, &input.ident)
				&& (field.vis_covers
					|| type_uses_only_std_or_param_paths(&field.ty, &type_params))
			{
				send_targets.push(field.ty.clone());
			} else {
				send_targets.extend(targets[start..].iter().cloned());
			}
		}
	}
	let mut skipped_targets = Vec::new();
	for skipped in skipped_types {
		collect_skipped_default_targets(
			&skipped.ty,
			skipped.vis_covers,
			&input.ident,
			&type_params,
			&mut skipped_targets,
		);
	}
	if targets.is_empty() && send_targets.is_empty() && skipped_targets.is_empty() {
		return generics;
	}
	let mut seen = existing_where_keys(&generics);
	let predicates = &mut generics.make_where_clause().predicates;
	for target in &targets {
		push_unique_predicate(
			predicates,
			&mut seen,
			syn::parse_quote! { #target: #crate_path::BinSerialize<DeserTarget = #target> },
		);
		if add_fixed {
			push_unique_predicate(
				predicates,
				&mut seen,
				syn::parse_quote! { #target: #crate_path::FixedWidth },
			);
		}
	}
	for target in &send_targets {
		push_unique_predicate(
			predicates,
			&mut seen,
			syn::parse_quote! { #target: ::std::marker::Send },
		);
	}
	for target in &skipped_targets {
		push_unique_predicate(
			predicates,
			&mut seen,
			syn::parse_quote! { #target: ::std::default::Default },
		);
	}
	generics
}

pub(crate) fn add_serialize_bounds(
	input: &DeriveInput,
	options: &SerializeTypeOptions,
	parallel_struct_enabled: bool,
) -> syn::Result<syn::Generics> {
	let fields = if options.custom_bounds.is_some() {
		FieldTypes {
			active: Vec::new(),
			skipped: Vec::new(),
		}
	} else {
		split_field_types(input, field_skip_serialize)?
	};
	Ok(apply_bounds(
		input,
		&options.crate_path,
		&options.custom_bounds,
		&fields.active,
		&fields.skipped,
		options.fixed,
		parallel_struct_enabled,
	))
}

pub(crate) fn add_accessor_bounds(
	input: &DeriveInput,
	options: &SerializeTypeOptions,
	parallel_struct_enabled: bool,
) -> syn::Result<syn::Generics> {
	if let Some(custom) = &options.custom_bounds {
		return Ok(apply_custom_bounds(input.generics.clone(), custom));
	}
	let fields = split_field_types(input, field_skip_serialize)?;
	if fields
		.active
		.iter()
		.any(|field| type_references_self_type(&field.ty, &input.ident))
	{
		// Accessors invoke `<FieldTy as BinSerialize>::skip`, which for
		// self-referential fields depends on `Self: BinSerialize` and its full bounds.
		return add_serialize_bounds(input, options, parallel_struct_enabled);
	}
	Ok(apply_bounds(
		input,
		&options.crate_path,
		&None,
		&fields.active,
		&[],
		false,
		false,
	))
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
	let fields = if options.custom_bounds.is_some() {
		Vec::new()
	} else {
		split_field_types(input, field_skip_reflect)?.active
	};
	Ok(apply_bounds(
		input,
		&options.crate_path,
		&options.custom_bounds,
		&fields,
		&[],
		false,
		false,
	))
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
