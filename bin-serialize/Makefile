.PHONY: perf perf-cache bench perf-setup release

bench:
	cargo bench

release:
	cargo build --release

perf-setup:
	sudo sysctl -w kernel.perf_event_paranoid=-1
	sudo sysctl -w kernel.kptr_restrict=0

perf:
	RUSTFLAGS='-C force-frame-pointers=y' cargo build --example profile --release
	perf record --call-graph dwarf -g target/release/examples/profile
	hotspot perf.data

perf-cache:
	RUSTFLAGS='-C force-frame-pointers=y' cargo build --example profile --release
	perf record --call-graph dwarf -e cycles,instructions,cache-misses,cache-references target/release/examples/profile
	hotspot perf.data

