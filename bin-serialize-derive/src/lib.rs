#![forbid(unsafe_code)]

mod attrs;
mod bounds;
mod reflect;
mod serialize;
mod versioned;

#[cfg(test)]
mod tests;

use proc_macro::TokenStream;
use quote::quote;
use syn::{DeriveInput, parse_macro_input};

/// Derives `BinSerialize` for structs and enums, plus direct `deserialize_<field>`
/// accessors for named structs.
///
/// # Layout
///
/// - **Default structs**: serialize all fixed-width active fields first in
///   declaration order, followed by all variable-width active fields in
///   declaration order.
/// - **`#[bin_serialize(fixed)]` structs**: every active field must have a fixed
///   width; fields serialize strictly in declaration order and `Vec<Self>` uses
///   a row-major fixed-width layout.
/// - **Enums**: serialize a canonical QUIC varint discriminant tag (`1` byte
///   for tags `0..=63`, starting at `0` and honoring explicit `u32`
///   discriminants) followed by variant fields in declaration order.
///   Sequences group payload columns in variant declaration order. Preserve
///   that order as well as existing tags when evolving a schema.
///
/// # Attributes
///
/// - `#[bin_serialize(fixed)]` — fixed-width struct layout in declaration order.
/// - `#[bin_serialize(par)]` — opt-in parallel field decoding inside
///   `deserialize_par` / `from_bytes_par` (structs only).
/// - `#[bin_serialize(skip)]` — omit a struct field from the wire format and
///   populate it with `Default::default()` on deserialization. `Default` bounds
///   are inferred automatically for generic fields, standard conditional
///   wrappers (such as `Box<T>` or `HashMap<K, V, S>`), and wrappers visible at
///   the struct's visibility; for private conditional-`Default` wrappers inside a
///   more visible struct, use `#[bin_serialize(bound = "...")]`.
/// - `#[bin_serialize(no_accessor)]` — suppress generated `deserialize_<field>`
///   and `deserialize_column_<field>` accessors for a struct field.
/// - `#[bin_serialize(accessor = "name")]` — override the generated accessor
///   suffix (`deserialize_<name>` / `deserialize_column_<name>`) for a struct
///   field to avoid method-name collisions (e.g. fields `x` and `column_x`).
///   Raw identifiers such as `"r#type"` are accepted and normalized.
/// - `#[bin_serialize(bound = "...")]` — override automatically inferred `where`
///   bounds (`bound = ""` suppresses automatic bounds).
/// - `#[bin_serialize(crate = path)]` — override the path to the `bin_serialize`
///   crate (defaults to `::bin_serialize`).
/// - `#[bin_serialize(debug_print)]` — print per-field timing diagnostics during
///   deserialization.
#[proc_macro_derive(BinSerialize, attributes(bin_serialize))]
pub fn derive_bin_serialize(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match serialize::expand_bin_serialize(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}

/// Derives `BinReflect` for structs and enums.
///
/// # Attributes
///
/// - `#[bin_reflect(skip)]` — omit a struct field from reflected metadata and
///   field access.
/// - `#[bin_reflect(bound = "...")]` — override automatically inferred `where`
///   bounds (`bound = ""` suppresses automatic bounds).
/// - `#[bin_reflect(crate = path)]` — override the path to the `bin_serialize`
///   crate (defaults to `::bin_serialize`).
#[proc_macro_derive(BinReflect, attributes(bin_reflect))]
pub fn derive_bin_reflect(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match reflect::expand_bin_reflect(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}

/// Convenience derive that expands both `#[derive(BinSerialize)]` and
/// `#[derive(BinReflect)]`, satisfying the `BinFormat` blanket trait.
#[proc_macro_derive(BinFormat, attributes(bin_reflect, bin_serialize))]
pub fn derive_bin_format(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match (
		serialize::expand_bin_serialize(&input),
		reflect::expand_bin_reflect(&input),
	) {
		(Ok(serialize), Ok(reflect)) => quote! {
			#serialize
			#reflect
		}
		.into(),
		(Err(mut err), Err(other)) => {
			err.combine(other);
			err.to_compile_error().into()
		}
		(Err(err), _) | (_, Err(err)) => err.to_compile_error().into(),
	}
}

/// Derives `BinVersioned` for versioned single-field tuple enums.
///
/// The last variant's payload supplies the latest type. Each earlier payload
/// upgrades via sequential `From` conversions in declaration order. An explicit
/// `#[bin_versioned(latest = TargetType)]` remains supported.
/// Supports `#[bin_versioned(bound = "...")]` and
/// `#[bin_versioned(crate = path)]`.
///
/// # Batch / Sequence Versioning
///
/// Both single values and `Vec<Enum>` encode each variant's discriminant tag as
/// a canonical QUIC varint (`1` byte for tags `0..=63`), so appending new
/// variants preserves wire compatibility for both standalone enums and
/// `Vec<VersionedEnum>`. Wrapping an entire batch in a versioned enum
/// (e.g. `enum Batch { V1(Vec<RowV1>), V2(Vec<RowV2>) }`) is also supported
/// when a schema change affects batch-level framing.
#[proc_macro_derive(BinVersioned, attributes(bin_versioned))]
pub fn derive_bin_versioned(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match versioned::expand_bin_versioned(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}
