.PHONY: bench release perf perf-cache

bench:
	cargo bench

release:
	cargo build --release

# Local Linux profiling helpers (require `perf` and `hotspot`).
perf:
	RUSTFLAGS='-C force-frame-pointers=y' cargo build --example profile --release
	perf record --call-graph dwarf -g target/release/examples/profile
	hotspot perf.data

perf-cache:
	RUSTFLAGS='-C force-frame-pointers=y' cargo build --example profile --release
	perf record --call-graph dwarf -e cycles,instructions,cache-misses,cache-references target/release/examples/profile
	hotspot perf.data
