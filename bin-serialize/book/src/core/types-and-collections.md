# Enums, Collections & Standard Types

> **TODO:** Expand this chapter with examples and layout notes for each category.

## Primitives, Fixed-Width Types & Arrays

TODO: include a list of all the supported types in the category,
along with an example of their wire representation

## Enums

- Canonical QUIC varint discriminant tags (`1` byte for tags `0..=63`).
- Variant-grouped payload columns in `Vec<Enum>`.

## Columnar Sequences

Out of the box, `Vec<String>`, `Vec<Option<T>>`, `Vec<Result<T, E>>`, `Vec<Vec<T>>`, and
derived non-fixed struct/enum/tuple sequences store fields in contiguous columns,
and trailing bitmap padding bits are used for validation.

TODO: Expand

## Collections & Determinism

- `HashMap` and `HashSet` serialize in iteration order (non-deterministic under
  randomized hashers); use `BTreeMap` / `BTreeSet` when byte-for-byte
  reproducibility is required.
- Duplicate keys use last-wins semantics on decode.
