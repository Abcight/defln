# Code Style & Guidelines

These rules are deliberately opinionated, and some depart from conventional Rust idioms by design. These may change, but a convincing argument must be had with me first.

## 1. Formatting

**Must** run `cargo fmt` before submitting changes for review. Formatting individual commits is encouraged but optional. Formatting corrections may be amended into an existing commit or submitted separately.

- **Must** use tabs for indentation and spaces for alignment.
- **Must** keep lines within 86 columns. rustfmt counts a tab as 4 columns by default. It can't always split string literals, comments or macro bodies, so reviewers check those.
- **Prefer** splitting long signatures, one parameter per line:

```rust
fn reconcile_parsing_error(
	error: &ParseError,
	ctx: &mut Context,
) -> Result<(), ReconcileError> {
	// ...
}
```

## 2. Naming

- **Must** use `snake_case` for functions, variables and modules, `UpperCamelCase` for types and traits, and `SCREAMING_SNAKE_CASE` for constants, statics.
- **Must** use descriptive names. A reader should not have to inspect types to learn what a function does.

```rust
// Bad: resolve what? What is `e`? What 'err' are we resolving?
fn resolve_err(e: &ParseError, ctx: &mut Context)

// Good
fn reconcile_parsing_error(error: &ParseError, ctx: &mut Context)
```

- Abbreviations are allowed only when well established and unambiguous: `ctx`, `err`.
- **Must not** use single-letter value names, except where established mathematical or domain-specific notation makes their meaning unambiguous.
- **Prefer** names that read as a question for booleans: `is_empty`, `has_children`.

## 3. Trait Bounds

- **Prefer** `where` clauses over inline bounds, even for a single bound.

```rust
// Bad
fn write_report<W: Write, R: Display>(writer: &mut W, report: &R) -> io::Result<()>

// Good
fn write_report<W, R>(writer: &mut W, report: &R) -> io::Result<()>
where
	W: Write,
	R: Display,
```

Prefer named generic parameters over argument-position `impl Trait`.

## 4. Function Decomposition and Locality

**Prefer** keeping short, single-use logic inline. Extract a helper when it introduces a meaningful abstraction, eliminates nontrivial duplication, or materially improves readability.

**Prefer** a longer, cohesive function that can be read from top to bottom over a collection of short functions that require the reader to repeatedly jump between definitions.

Function length alone is insufficient justification for extraction. Consider the cognitive cost of indirection when introducing a helper.

## 5. Errors

In order of preference:

1. Make the invalid state unrepresentable with types.
2. Reject it at compile time.
3. Return an error.

- **Must** enforce invariants at compile time whenever they can be expressed through the type system or constant evaluation. Use const assertions for invariants involving const generic parameters that cannot otherwise be expressed.

```rust
struct RingBuffer<const CAPACITY: usize> {
	// ...
}

impl<const CAPACITY: usize> RingBuffer<CAPACITY> {
	fn new() -> Self {
		const {
			assert!(CAPACITY > 0, "capacity must be non-zero");
		}
		// ...
	}
}
```

**Must** return a typed error that callers can match on. Avoid `String` and `Box<dyn Error>` in public APIs.

## 6. Panics

The rules around panicking code are simple, but stringent:

- **Must not** panic at run time in library code. This includes `panic!`, `unwrap`, `expect`, `assert!`, `unreachable!`, `todo!` and `unimplemented!`.
- Watch for implicit panics: slice indexing, division by zero and `RefCell::borrow_mut`. Prefer `get`, `checked_div` and `try_borrow_mut`.
- Application code decides whether to panic.
- Demonstrably infallible uses of panicking functions, like unwrap and runtime debug_assert! are allowed, but must be exercised with caution.
- Tests may panic freely.

If you think you found a "valid panic path" in library code, it usually means the code / architecture / API is incorrect and needs to be re-worked.

These rules also apply to panicking paths in dependencies, i.e. these are to be avoided in library code. It is fine to allow panics in user-provided callbacks, given we don't control these and it's not our responsibility.

## 7. Review checklist

- [ ] `cargo fmt --check` passes.
- [ ] Lines do not exceed 86 columns.
- [ ] Names are descriptive and follow naming conventions.
- [ ] Generic signatures follow the trait bound conventions.
- [ ] Helper functions justify their introduction.
- [ ] Control flow is easy to follow from top to bottom.
- [ ] Invariants are enforced at compile time where possible.
- [ ] Public APIs expose concrete error types.
- [ ] Library code contains no prohibited panic constructs.
- [ ] Implicit panic paths have been accounted for.
- [ ] Dependency preconditions are satisfied.
- [ ] Deviations from preferred practices have been approved.