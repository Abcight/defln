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
///   `FixedSequenceAlgorithm`.
/// - **Enums**: serialize a 4-byte little-endian `u32` tag (starting at `0` and
///   honoring explicit `u32` discriminants) followed by variant fields in
///   declaration order.
///
/// # Attributes
///
/// - `#[bin_serialize(fixed)]` — fixed-width struct layout in declaration order.
/// - `#[bin_serialize(par)]` — opt-in parallel field decoding inside
///   `deserialize_par` / `from_bytes_par` (structs only).
/// - `#[bin_serialize(skip)]` — omit a struct field from the wire format and
///   populate it with `Default::default()` on deserialization.
/// - `#[bin_serialize(no_accessor)]` — suppress generated `deserialize_<field>`
///   and `deserialize_column_<field>` accessors for a struct field.
/// - `#[bin_serialize(accessor = "name")]` — override the generated accessor
///   suffix (`deserialize_<name>` / `deserialize_column_<name>`) for a struct
///   field to avoid method-name collisions (e.g. fields `x` and `column_x`).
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
/// Requires `#[bin_versioned(latest = TargetType)]` and chains `From`
/// conversions sequentially from each earlier variant through later variants
/// into `TargetType`. Supports `#[bin_versioned(bound = "...")]` and
/// `#[bin_versioned(crate = path)]`.
///
/// # Batch / Sequence Versioning
///
/// Because `Vec<Enum>` uses a dense variant-index column whose tag width
/// depends on the enum's total variant count (0 bytes for 1 variant, bit-packed
/// for 2 variants, `u8` for `3..=256`, etc.), adding variants to a versioned
/// enum changes the wire layout of `Vec<VersionedEnum>`. For persistent
/// sequences, wrap the **entire batch** in a single versioned enum (e.g.
/// `enum Batch { V1(Vec<RowV1>), V2(Vec<RowV2>) }`) rather than storing
/// `Vec<VersionedRow>`.
#[proc_macro_derive(BinVersioned, attributes(bin_versioned))]
pub fn derive_bin_versioned(input: TokenStream) -> TokenStream {
	let input = parse_macro_input!(input as DeriveInput);
	match versioned::expand_bin_versioned(&input) {
		Ok(tokens) => tokens.into(),
		Err(err) => err.to_compile_error().into(),
	}
}
