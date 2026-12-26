# Partial Deserialization

> **TODO:** Expand this chapter with projection examples for single values,
> columnar vectors, and indexed element reads.

## Field Accessors

By default, `#[derive(BinSerialize)]` generates `deserialize_<field>` accessors.

Example:
TODO

Fixed-width field reads are O(1) in terms of bytestream traversaln and O(n) in terms of
byte consumption. This makes reading them particularly efficient. Concretely:

EXAMPLE

In both cases, the field is read in approximately the same wall-clock time, despite
the latter stream being much bigger. Variable width fields do *not* share this property.

## Column Accessors (`deserialize_column_<field>`)

For structs that support columnar encoding, `#[derive(BinSerialize)]` generates
`deserialize_column_<field>` accessors, which allow the reading of one field across an entire
serialized `Vec<T>` without decoding the remaining columns.

EXAMPLE

## Indexing into Sequences

Random-access element decoding is possible via `deserialize_vec_element`.

EXAMPLE

## Customizing Generated Accessors

- `#[bin_serialize(accessor = "name")]` — rename accessors by supplying a different name.
- `#[bin_serialize(no_accessor)]` — suppress generated accessors for a field.

EXAMPLE

## Partial Validation Caveat

Partial reads validate only the bytes they read. When full-message integrity is
required on untrusted input, deserialize the full stream.
