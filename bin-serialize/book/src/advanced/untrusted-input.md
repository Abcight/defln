# Untrusted Input & Resource Budgets

Serialization in `bin-serialize` is infallible and unbounded: if your process already
holds a value in memory, `to_bytes` will encode it. Deserialization faces the opposite
threat model: a few hostile bytes on the wire can claim an enormous collection length,
deep recursion, or millions of zero-byte elements.

To defend against denial-of-service inputs without requiring special call sites, every
default decode entry point enforces resource limits via `DecodeOptions::DEFAULT`.

## Limit Evaluation

A `BinReader` tracks three independent quotas for the lifetime of a decode:

1. **Recursion depth (`max_recursion_depth`):** Decremented whenever decoding enters
   a nested container or heap indirection (`Vec`, `VecDeque`, `LinkedList`, `HashSet`,
   `BTreeSet`, `HashMap`, `BTreeMap`, `Box`, `Arc`, `Rc`, columnar `Option`/`Result`
   payloads, and custom `reader.enter_nested()` scopes) and automatically restored
   when the `DepthGuard` drops. Scalar `Option` and `Result` tags, derived enum
   dispatch, and struct fields consume no depth of their own.
   Structural `O(1)` skips of fixed-width regions do not recurse into elements.
2. **Cumulative memory budget (`max_memory_bytes`):** A monotonically decreasing
   atomic byte counter checked **before** allocations occur. Charges accumulate
   across the entire decode and are **never refunded**, even after temporary buffers
   are dropped. A rejected charge never modifies or wraps the remaining budget.
3. **Zero-width work limit (`max_zero_width_elements`):** A monotonically decreasing
   atomic element counter charged whenever decoding or skipping sequences of
   zero-wire-width elements (such as `Vec<()>`, `Vec<PhantomData<T>>`, or
   zero-width structs) or fixed arrays `[Z; N]` with `N > 1`. Without this limit, a
   1-byte varint could force millions of loop iterations.

In addition, before pre-allocating any collection, the crate validates that enough
minimum wire bytes remain for the declared element count and
caps initial vector pre-allocation at `1 MiB`, growing
geometrically only as real elements are decoded. A forged length prefix on a small
input therefore fails immediately with `BinError::UnexpectedEof` instead of attempting
a giant allocation.

Policy rejections return dedicated error variants: `BinError::MaxDepthExceeded`,
`BinError::MemoryLimitExceeded`, and `BinError::ZeroWidthLimitExceeded`, distinct from
wire corruption errors like `UnexpectedEof`, `InvalidUtf8`, or `NonCanonicalLength`.

### Shared Budgets Across Readers & Parallel Workers

Child readers (used by nested fixed regions, `#[bin_serialize(par)]` field tasks, and
parallel column chunks) borrow the parent reader's atomic counters, so every worker
draws from the same budget. Reusing a single `BinReader` across sequential reads
likewise shares one cumulative budget.

> **Manual decoder rule:** Always read nested values through the supplied
> `&mut BinReader<'_>` (for example `reader.read::<T>()`). Calling
> `from_bytes_prefix(reader.rest())` starts a brand-new budget and bypasses the
> caller's limits.

### What the Memory Budget Measures and Excludes

The memory budget models **decoder charges**, not exact allocator telemetry:

**Included (charged before allocation):**

- Element storage for vectors, deques, and slices (`size_of::<T>() * count`, including
  growth increments in scanning decoders).
- Owned UTF-8 byte payloads (`String`, `Box<str>`, `Arc<str>`, `Rc<str>`).
- Smart-pointer allocations (`size_of::<T>()` for `Box<T>`, plus `2 * size_of::<usize>()`
  for `Arc` and `Rc` reference-count headers).
- Cost-modeled container bookkeeping for standard collections:
  - `HashMap` / `HashSet`: power-of-two hashbrown table capacity (~7/8 load factor)
    times `size_of::<Entry>() + 1` control byte.
  - `BTreeMap` / `BTreeSet`: B=6 leaf nodes (11 entries + 2-word header) plus
    estimated internal-node child pointers.
  - `LinkedList`: `size_of::<T>() + 2 * size_of::<usize>()` per node. If the
    element decoder materializes a temporary column, its storage is charged
    separately.
- Temporary column and parallel chunk buffers (for example, per-chunk `Vec<T>` buffers
  during parallel column decoding, which means parallel decoding can temporarily
  charge more storage than sequential decoding).

**Excluded:**

- The input `&[u8]` buffer itself.
- Call-stack frames. The depth limit counts nested decoding scopes, so a single
  scope can span multiple stack frames.
- Allocator fragmentation, alignment rounding, and exact standard-library internal
  layout variations.
- Allocations made by user code outside `BinReader`, such as `Default::default()` on
  `#[bin_serialize(skip)]` fields.

## Default Limits (`DecodeOptions::DEFAULT`)

- **Recursion depth (`DEFAULT_MAX_DEPTH`):** `128` levels.
- **Cumulative storage budget (`DEFAULT_MAX_MEMORY_BYTES`):** `256 MiB`
  (`256 * 1024 * 1024` bytes).
- **Zero-width work limit (`MAX_ZERO_WIDTH_ELEMENTS`):** `1_048_576` elements.

## Configuring Budgets

Every deserialization or length-inspection API has a matching `*_with` variant (or
`with_options` constructor) accepting a `DecodeOptions`:

- `from_bytes_with` / `BinSerialize::from_bytes_with`
- `from_bytes_prefix_with` / `BinSerialize::from_bytes_prefix_with`
- `from_bytes_par_with` / `BinSerialize::from_bytes_par_with`
- `wire_len_with` / `BinSerialize::wire_len_with`
- `deserialize_vec_element_with` / `BinarySequenceAlgorithm::deserialize_element_with`
- `FixedWidth::decode_region_with` / `BinaryArrayAlgorithm::decode_region_with`
- Generated struct accessors: `T::deserialize_<field>_with` and
  `T::deserialize_column_<field>_with`
- Reflection: `BinReflect::set_field_with`
- Async range decoding (`parallel` feature): `spawn_deserialize_range_with`
- Low-level reader: `BinReader::with_options` (and `BinReader::with_max_depth`)

Use the `const` builder methods on `DecodeOptions` to tighten or relax individual
quotas:

```rust
use bin_serialize::{
	BinError, BinSerialize, DecodeOptions, from_bytes_with, to_bytes,
};

#[derive(Debug, PartialEq, BinSerialize)]
struct Payload {
	title: String,
	samples: Vec<u64>,
}

// 1024 u64 samples need 8,192 bytes of Vec<u64> storage plus 6 bytes for `title`.
let payload = Payload {
	title: String::from("sensor"),
	samples: vec![42; 1024],
};
let wire = to_bytes(&payload);

// A strict 4 KiB budget rejects the payload before allocating the full Vec.
let tight = DecodeOptions::DEFAULT
	.with_max_memory_bytes(4 * 1024)
	.with_max_recursion_depth(16)
	.with_max_zero_width_elements(1024);

assert_eq!(
	from_bytes_with::<Payload>(&wire, tight),
	Err(BinError::MemoryLimitExceeded),
);

// Raising the budget above the required storage succeeds.
let enough = tight.with_max_memory_bytes(16 * 1024);
assert_eq!(from_bytes_with::<Payload>(&wire, enough), Ok(payload));

// Zero-width work limits protect against tiny inputs claiming huge counts.
let unit_flood = to_bytes(&vec![(); 2_000]);
assert_eq!(
	from_bytes_with::<Vec<()>>(&unit_flood, tight),
	Err(BinError::ZeroWidthLimitExceeded),
);
```

## Trusted Deserialization

When input comes from a vetted source (such as an internal piece of infrastructure or a locally
generated checkpoint) and legitimately exceeds the default 256 MiB / 128-level / 1M
zero-width limits, pass `DecodeOptions::Trusted` to lift all three resource quotas.

`DecodeOptions::Trusted` still performs **full wire validation and checked
arithmetic**, so invalid booleans, invalid UTF-8, non-canonical varints, trailing bytes,
and overflowing element counts are still rejected cleanly. Only the policy limits are
lifted.

```rust
use bin_serialize::{
	BinError, BinSerialize, DecodeOptions, from_bytes_with, to_bytes,
};

#[derive(Debug, PartialEq, BinSerialize)]
struct Payload {
	title: String,
	samples: Vec<u64>,
}

let payload = Payload {
	title: String::from("sensor"),
	samples: vec![42; 1024],
};
let wire = to_bytes(&payload);

// Rejected under a tight custom budget:
let tight = DecodeOptions::DEFAULT.with_max_memory_bytes(4 * 1024);
assert_eq!(
	from_bytes_with::<Payload>(&wire, tight),
	Err(BinError::MemoryLimitExceeded),
);

// Allowed under DecodeOptions::Trusted (no memory, depth, or zero-width cap):
assert_eq!(
	from_bytes_with::<Payload>(&wire, DecodeOptions::Trusted),
	Ok(payload),
);

// Wire validation still applies even in Trusted mode:
assert_eq!(
	from_bytes_with::<bool>(&[2], DecodeOptions::Trusted),
	Err(BinError::InvalidBool(2)),
);

// You can also start from Trusted and cap only one dimension (e.g., depth):
let depth_only = DecodeOptions::Trusted.with_max_recursion_depth(64);
assert!(from_bytes_with::<Payload>(&wire, depth_only).is_ok());
```

> **Caution:** Only use `DecodeOptions::Trusted` when the input is known to fit
> available heap and stack space. Under `Trusted`, a malicious or unexpectedly huge
> payload will attempt allocation without a budget check (risking OOM), and a deeply
> recursive structure can overflow the call stack.
