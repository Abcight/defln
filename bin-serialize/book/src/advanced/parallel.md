# Parallel & Asynchronous Decoding

> **TODO:** Expand this chapter with examples gated on `features = ["parallel"]`
> and guidance on payload size thresholds.

## Enabling `parallel` and `simd-utf8`

TODO: Describe how to turn these on and what default behaviors change with this
switched on

## Parallel Struct & Column Decoding (`#[bin_serialize(par)]`)

TODO: Go over
- Annotating structs with `#[bin_serialize(par)]`.
- Calling `from_bytes_par` / `from_bytes_par_with`.
- Shared `DecodeOptions` budgets across Rayon workers (and why parallel decoding
  can temporarily charge more storage than sequential decoding).

## Asynchronous Range Decoding

TODO: Go over
Decoding a slice of a serialized sequence on a background worker with
`spawn_deserialize_range`, `spawn_deserialize_range_with`, and
`BinDeserializePromise`.
