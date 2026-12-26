# Untrusted Input & Resource Budgets

> **TODO:** Expand this chapter with threat-model walkthroughs and custom budget
> configuration examples.

## Limit Evaluation

TODO: Walk through how these limits are counted, and establish a clear contract
on what we provide and what the users can expect.

Go over what the Memory Budget Measures (and Excludes), explain the whole algorithm
in high-level terms for the user to draw conclusions

## Default Limits (`DecodeOptions::DEFAULT`)

- **Recursion depth:** 128 levels.
- **Cumulative storage budget:** 256 MiB.
- **Zero-width work limit:** MAX_ZERO_WIDTH_ELEMENTS. TODO: Add the actual number I forgot it

## Configuring Budgets

Any API that exists for deserialization has a matching `_with` suffixed API.

For example, `from_bytes` and `from_bytes_with`. The latter API allows supplying a
custom deserialization budget.

The full list of these supported APIs:
- `from_bytes_with`
- TODO: Add all of them

EXAMPLE: Instantiating custom DecodeOptions, prevents OOM

## Trusted Deserialization

When the source bytestream is trusted, for example, it comes from a vetted source (like your own application),
has been externally verified or you otherwise don't care about budgeting, you can use `DecodeOptions::Trusted`
to effectively disable budgeting.

EXAMPLE (should show an OOM-ing struct from before, this time, an OOM occurs because Trusted was chosen)
