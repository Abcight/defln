# Struct Layouts & Attributes

> **TODO:** Expand this chapter with worked examples and byte-offset walkthroughs.

## Default Struct Partitioning

By default, `#[derive(BinSerialize)]` serializes all active fixed-width fields
first in declaration order, followed by all active variable-width fields in
declaration order.

TODO: Example here

## Fixed-Width Structs (`#[bin_serialize(fixed)]`)

- Requires every active field to implement `FixedWidth`.
- Preserves declaration order on the wire.
- Uses a row-major algorithm for `Vec<Self>` instead of columnar
  storage, generating scalar accessors only.

## Attribute Reference

- `#[bin_serialize(fixed)]` — fixed-width struct layout in declaration order.
- `#[bin_serialize(par)]` — opt-in parallel field/column decoding.
- `#[bin_serialize(skip)]` — omit field from the wire and restore via
  `Default::default()`.
- `#[bin_serialize(bound = "...")]` — replace automatically inferred `where`
  bounds.
- `#[bin_serialize(crate = path)]` — override the path to `bin_serialize`.
- `#[bin_serialize(debug_print)]` — print per-field deserialization timing.
