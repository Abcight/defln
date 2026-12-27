use std::collections::HashSet;

use quote::{ToTokens, quote};
use syn::{
	Data, DeriveInput, GenericArgument, PathArguments, ReturnType, Type,
	TypeParamBound,
};

use crate::attrs::{
	ReflectTypeOptions, SerializeTypeOptions, VersionedTypeOptions,
	field_skip_reflect, single_unnamed_field_type,
};
use crate::serialize::StructField;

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

enum VisitAction {
	Descend,
	SkipChildren,
	Stop,
}

fn walk_bound_types<'a>(
	bound: &'a TypeParamBound,
	visit: &mut impl FnMut(&'a Type) -> VisitAction,
) -> bool {
	if let TypeParamBound::Trait(trait_bound) = bound {
		for segment in &trait_bound.path.segments {
			if !walk_path_args(&segment.arguments, visit) {
				return false;
			}
		}
	}
	true
}

fn walk_path_args<'a>(
	args: &'a PathArguments,
	visit: &mut impl FnMut(&'a Type) -> VisitAction,
) -> bool {
	match args {
		PathArguments::None => true,
		PathArguments::AngleBracketed(angle) => {
			for arg in &angle.args {
				let keep_going = match arg {
					GenericArgument::Type(ty) => walk_type(ty, visit),
					GenericArgument::AssocType(assoc) => {
						walk_type(&assoc.ty, visit)
							&& assoc.generics.as_ref().is_none_or(|generics| {
								generics.args.iter().all(|inner| match inner {
									GenericArgument::Type(ty) => walk_type(ty, visit),
									_ => true,
								})
							})
					}
					GenericArgument::Constraint(constraint) => constraint
						.bounds
						.iter()
						.all(|bound| walk_bound_types(bound, visit)),
					_ => true,
				};
				if !keep_going {
					return false;
				}
			}
			true
		}
		PathArguments::Parenthesized(paren) => {
			paren.inputs.iter().all(|ty| walk_type(ty, visit))
				&& match &paren.output {
					ReturnType::Type(_, ret_ty) => walk_type(ret_ty, visit),
					ReturnType::Default => true,
				}
		}
	}
}

fn walk_type<'a>(
	ty: &'a Type,
	visit: &mut impl FnMut(&'a Type) -> VisitAction,
) -> bool {
	match visit(ty) {
		VisitAction::Descend => {}
		VisitAction::SkipChildren => return true,
		VisitAction::Stop => return false,
	}
	match ty {
		Type::Path(type_path) => {
			type_path
				.qself
				.as_ref()
				.is_none_or(|qself| walk_type(&qself.ty, visit))
				&& type_path
					.path
					.segments
					.iter()
					.all(|seg| walk_path_args(&seg.arguments, visit))
		}
		Type::Array(array) => walk_type(&array.elem, visit),
		Type::Group(group) => walk_type(&group.elem, visit),
		Type::Paren(paren) => walk_type(&paren.elem, visit),
		Type::Ptr(ptr) => walk_type(&ptr.elem, visit),
		Type::Reference(reference) => walk_type(&reference.elem, visit),
		Type::Slice(slice) => walk_type(&slice.elem, visit),
		Type::Tuple(tuple) => tuple.elems.iter().all(|elem| walk_type(elem, visit)),
		Type::BareFn(bare_fn) => {
			bare_fn.inputs.iter().all(|arg| walk_type(&arg.ty, visit))
				&& match &bare_fn.output {
					ReturnType::Type(_, ret_ty) => walk_type(ret_ty, visit),
					ReturnType::Default => true,
				}
		}
		Type::TraitObject(trait_obj) => trait_obj
			.bounds
			.iter()
			.all(|bound| walk_bound_types(bound, visit)),
		Type::ImplTrait(impl_trait) => impl_trait
			.bounds
			.iter()
			.all(|bound| walk_bound_types(bound, visit)),
		_ => true,
	}
}

fn type_mentions_ident(
	root: &Type,
	mut pred: impl FnMut(&syn::Ident) -> bool,
) -> bool {
	let mut found = false;
	walk_type(root, &mut |ty| {
		if let Type::Path(type_path) = ty
			&& type_path.qself.is_none()
			&& type_path.path.leading_colon.is_none()
			&& let Some(first) = type_path.path.segments.first()
			&& pred(&first.ident)
		{
			found = true;
			return VisitAction::Stop;
		}
		VisitAction::Descend
	});
	found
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
	walk_type(root, &mut |ty| {
		if let Type::Path(type_path) = ty {
			if type_path.qself.is_some() {
				if type_mentions_param(ty, params) && !type_contains_self_keyword(ty)
				{
					out.push(ty.clone());
				}
				return VisitAction::SkipChildren;
			}
			if type_path.path.leading_colon.is_none()
				&& let Some(first) = type_path.path.segments.first()
				&& params.contains(&first.ident.to_string())
			{
				if !type_contains_self_keyword(ty) {
					out.push(ty.clone());
				}
				return VisitAction::SkipChildren;
			}
		}
		VisitAction::Descend
	});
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

fn is_std_type_path(path: &syn::Path) -> bool {
	let Some(first) = path.segments.first() else {
		return false;
	};
	let first_name = first.ident.to_string();
	if is_std_root(&first_name) {
		return true;
	}
	if path.leading_colon.is_some() {
		return false;
	}
	match path.segments.len() {
		1 => is_known_std_type_name(&first_name),
		2 => {
			let last_name = path.segments[1].ident.to_string();
			is_known_std_submod(&first_name) && is_known_std_type_name(&last_name)
		}
		_ => false,
	}
}

fn is_unconditional_std_default(ty: &Type) -> bool {
	let Type::Path(type_path) = ty else {
		return false;
	};
	if type_path.qself.is_some() || !is_std_type_path(&type_path.path) {
		return false;
	}
	let Some(last) = type_path.path.segments.last() else {
		return false;
	};
	let name = last.ident.to_string();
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
	walk_type(root, &mut |ty| {
		let Type::Path(type_path) = ty else {
			return VisitAction::Descend;
		};
		let allowed = type_path.qself.is_none()
			&& (is_std_type_path(&type_path.path)
				|| (type_path.path.leading_colon.is_none()
					&& type_path.path.segments.first().is_some_and(|first| {
						params.contains(&first.ident.to_string())
					})));
		if allowed {
			VisitAction::Descend
		} else {
			VisitAction::Stop
		}
	})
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

fn serialize_field_types(
	input: &DeriveInput,
	struct_fields: Option<&[StructField<'_>]>,
) -> FieldTypes {
	let mut active = Vec::new();
	let mut skipped = Vec::new();
	if let Some(fields) = struct_fields {
		for field in fields {
			let info = FieldInfo {
				ty: field.ty.clone(),
				vis_covers: vis_covers_struct(field.vis, &input.vis),
			};
			if field.is_skipped() {
				skipped.push(info);
			} else {
				active.push(info);
			}
		}
	} else if let Data::Enum(data) = &input.data {
		active.extend(data.variants.iter().flat_map(|v| {
			v.fields.iter().map(|f| FieldInfo {
				ty: f.ty.clone(),
				vis_covers: true,
			})
		}));
	}
	FieldTypes { active, skipped }
}

fn reflect_field_types(input: &DeriveInput) -> syn::Result<Vec<FieldInfo>> {
	let mut active = Vec::new();
	match &input.data {
		Data::Struct(data) => {
			for field in &data.fields {
				if !field_skip_reflect(field)? {
					active.push(FieldInfo {
						ty: field.ty.clone(),
						vis_covers: vis_covers_struct(&field.vis, &input.vis),
					});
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
	Ok(active)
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
	struct_fields: Option<&[StructField<'_>]>,
) -> syn::Generics {
	let fields = if options.custom_bounds.is_some() {
		FieldTypes {
			active: Vec::new(),
			skipped: Vec::new(),
		}
	} else {
		serialize_field_types(input, struct_fields)
	};
	apply_bounds(
		input,
		&options.crate_path,
		&options.custom_bounds,
		&fields.active,
		&fields.skipped,
		options.fixed,
		parallel_struct_enabled,
	)
}

pub(crate) fn add_accessor_bounds(
	input: &DeriveInput,
	options: &SerializeTypeOptions,
	parallel_struct_enabled: bool,
	struct_fields: &[StructField<'_>],
) -> syn::Generics {
	if let Some(custom) = &options.custom_bounds {
		return apply_custom_bounds(input.generics.clone(), custom);
	}
	let fields = serialize_field_types(input, Some(struct_fields));
	if fields
		.active
		.iter()
		.any(|field| type_references_self_type(&field.ty, &input.ident))
	{
		// Accessors invoke `<FieldTy as BinSerialize>::skip`, which for
		// self-referential fields depends on `Self: BinSerialize` and its full bounds.
		return add_serialize_bounds(
			input,
			options,
			parallel_struct_enabled,
			Some(struct_fields),
		);
	}
	apply_bounds(
		input,
		&options.crate_path,
		&None,
		&fields.active,
		&[],
		false,
		false,
	)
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
		reflect_field_types(input)?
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
