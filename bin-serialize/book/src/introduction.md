# Introduction

`bin-serialize` is a compact, schema-driven binary serialization library for Rust.

It features partial deserialization of fields and columns, opt-in parallel decoding,
runtime reflection, schema versioning, and built-in resource limits for untrusted input.

## Design Goals

- **Compact, schema-driven wire format:** No embedded field names or type tags.
- **Partial decoding:** Generated accessors let callers read a single field or column
  without decoding the rest of a message.
- **Safe by default:** `#![forbid(unsafe_code)]` across both `bin-serialize` and
  `bin-serialize-derive`, infallible serialization, and configurable recursion, memory,
  and zero-width limits on decode.
- **Opt-in parallelism:** When enabled, structs decode
  fields and columnar batches in parallel with Rayon when the `parallel`
  feature is enabled.

## How This Book Is Organized

- **Getting Started** covers adding the crate and your first round-trip.
- **Core Concepts** explains struct layouts, partial deserialization, and how standard
  types, enums, and collections are laid out.
- **Advanced Features** covers untrusted input budgets, schema evolution,
  reflection, parallel/async decoding, and manual implementations.
- **Reference** documents the byte-level wire format and benchmarking workflow.

For exact type signatures and trait contracts, see the API documentation generated
by `cargo doc --no-deps --open`.
