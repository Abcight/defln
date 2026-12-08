# bin-serialize-derive

Procedural derive macros for [`bin-serialize`](../bin-serialize).

This crate is re-exported directly by `bin-serialize`; most users should depend
on `bin-serialize` rather than importing `bin-serialize-derive` directly.

## Provided Derives

- `#[derive(BinSerialize)]` — implements `BinSerialize` for structs and enums
  and generates `Type::deserialize_<field>(&bytes)` accessors for named structs.
- `#[derive(BinReflect)]` — implements `BinReflect` for runtime field/variant
  metadata and serialized field access.
- `#[derive(BinFormat)]` — convenience derive expanding both `BinSerialize` and
  `BinReflect`.
- `#[derive(BinVersioned)]` — implements `BinVersioned` for versioned enums
  upgrading sequentially via `From`.

See [`bin-serialize/README.md`](../bin-serialize/README.md) and the crate
rustdoc for full attribute and wire-format documentation.

## Development

Requires Rust (2024 edition).

```sh
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

## Issues & Feedback

Please report any issues or feedback on the
[Issues](https://maws.gay/abcight/defln/issues) page.

## Contributing

See the repository-wide [contribution guidelines](../CONTRIBUTING). All
contributions require a signed-off commit (`git commit -s`) under the
repository [DCO](../DCO) and [CLA](../CLA).

## License

This project is licensed under the GNU Affero General Public License v3.0 only
(`AGPL-3.0-only`). See [LICENSE](LICENSE) for the full license text.
