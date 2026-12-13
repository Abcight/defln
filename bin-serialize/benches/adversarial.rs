//! Adversarial benchmarks targeting `bin-serialize`'s wire-format
//! trade-offs, internal heuristics, cliff boundaries etc.

mod common;

use std::collections::HashMap;

use bin_serialize::{BinSerialize, from_bytes, to_bytes};
use common::*;
use divan::counter::{BytesCount, ItemsCount};
use divan::{Bencher, black_box};
use zerocopy::{FromBytes, IntoBytes};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn vec_bool_data(count: usize) -> Vec<bool> {
	(0..count).map(|i| (i * 7 + 3) % 5 == 0).collect()
}

fn small_enums(count: usize) -> Vec<SmallEnum> {
	const ALL: [SmallEnum; 8] = [
		SmallEnum::Idle,
		SmallEnum::Move,
		SmallEnum::Jump,
		SmallEnum::Attack,
		SmallEnum::Defend,
		SmallEnum::Cast,
		SmallEnum::Interact,
		SmallEnum::Die,
	];
	(0..count).map(|i| ALL[(i * 3 + 1) % ALL.len()]).collect()
}

fn event_stream(count: usize) -> Vec<EventItem> {
	(0..count as u32)
		.map(|i| match i % 5 {
			0 => EventItem::Heartbeat(i),
			1 => EventItem::Move {
				entity: i,
				x: i as f32 * 0.25,
				y: i as f32 * -0.5,
			},
			2 => EventItem::Damage {
				src: i,
				dst: i + 1,
				amount: (i % 100) as u16,
			},
			3 => EventItem::Chat {
				sender: i,
				text: format!("gg-{i}"),
			},
			_ => EventItem::Disconnect,
		})
		.collect()
}

fn signed_deltas(count: usize) -> Vec<i64> {
	let mut rng = SplitMix64::new(0xde17_a001);
	(0..count)
		.map(|_| ((rng.next_u64() % 101) as i64) - 50)
		.collect()
}

fn high_entropy_u64s(count: usize) -> Vec<u64> {
	let mut rng = SplitMix64::new(0xbeef_1234);
	(0..count).map(|_| rng.next_u64()).collect()
}

fn sparse_option_u64s(count: usize) -> Vec<Option<u64>> {
	(0..count as u64)
		.map(|i| (i % 20 == 0).then_some(i * 13))
		.collect()
}

fn tuple_rows(count: usize) -> Vec<(u32, u64, f32, bool)> {
	(0..count as u32)
		.map(|i| (i, 1_700_000_000 + u64::from(i), i as f32 * 0.5, i % 2 == 0))
		.collect()
}

fn outlier_at_zero_blobs() -> Vec<BlobRecord> {
	let mut rows = Vec::with_capacity(4_096);
	rows.push(BlobRecord {
		id: 0,
		data: vec![0xab; 512 * 1024],
	});
	for i in 1..4_096u32 {
		rows.push(BlobRecord {
			id: i,
			data: vec![(i & 0xff) as u8; 8],
		});
	}
	rows
}

fn tiny_vec_huge_blobs() -> Vec<BlobRecord> {
	(0..10u32)
		.map(|i| BlobRecord {
			id: i,
			data: vec![(i & 0xff) as u8; 32 * 1024],
		})
		.collect()
}

fn bimodal_tail_blobs() -> Vec<BlobRecord> {
	(0..4_096u32)
		.map(|i| BlobRecord {
			id: i,
			data: if i < 3_800 {
				vec![1u8; 8]
			} else {
				vec![2u8; 4_096]
			},
		})
		.collect()
}

fn string_string_map(count: usize) -> HashMap<String, String> {
	let mut map = HashMap::with_capacity(count);
	for i in 0..count {
		map.insert(
			format!("header-key-{i:05}"),
			format!("value-payload-{i:05}-region-eu-west"),
		);
	}
	map
}

fn one_bad_apple_strings(count: usize) -> Vec<String> {
	let mut v = short_strings(count);
	if let Some(last) = v.last_mut() {
		*last = "a".repeat(64);
	}
	v
}

fn single_string_rows(count: usize, str_len: usize) -> Vec<SingleStringRow> {
	let mut rng = SplitMix64::new(0x5712_0000 ^ (str_len as u64));
	(0..count as u32)
		.map(|id| SingleStringRow {
			id,
			text: rng.next_ascii_string(str_len),
		})
		.collect()
}

fn report_sizes<T>(title: &str, value: &T)
where
	T: BinSerialize
		+ bincode::Encode
		+ bitcode::Encode
		+ serde::Serialize
		+ rkyv::Archive
		+ for<'a> rkyv::Serialize<
			rkyv::api::high::HighSerializer<
				rkyv::util::AlignedVec,
				rkyv::ser::allocator::ArenaHandle<'a>,
				rkyv::rancor::Error,
			>,
		>,
{
	print_wire_sizes(
		title,
		&[
			("bin-serialize", to_bytes(value).expect("encode").len()),
			("bitcode", bitcode::encode(value).len()),
			(
				"bincode (fixed)",
				bincode::encode_to_vec(value, BINCODE_FIXED)
					.expect("encode")
					.len(),
			),
			(
				"bincode (varint)",
				bincode::encode_to_vec(value, BINCODE_VARINT)
					.expect("encode")
					.len(),
			),
			(
				"postcard",
				postcard::to_stdvec(value).expect("encode").len(),
			),
			("rkyv", rkyv_to_bytes(value).len()),
		],
	);
}

fn main() {
	let bools = vec_bool_data(16_384);
	let enums = small_enums(10_000);
	let events = event_stream(4_096);
	let deltas = signed_deltas(16_384);
	let random_u64s = high_entropy_u64s(16_384);
	let sparse_opts = sparse_option_u64s(16_384);
	let smap = string_string_map(2_048);
	let wide20 = wide_fixed_20(256);
	let tiny_nested_1 = nested_tiny_vecs(4_096, 1);
	let tiny_nested_2 = nested_tiny_vecs(4_096, 2);
	let deep_str = deep_nested_strings(16, 8, 8);
	let rand_events = random_event_stream(4_096);

	verify_all_round_trip(&bools);
	verify_all_round_trip(&enums);
	verify_all_round_trip(&events);
	verify_all_round_trip(&deltas);
	verify_all_round_trip(&random_u64s);
	verify_all_round_trip(&sparse_opts);
	verify_all_round_trip(&smap);
	verify_all_round_trip(&wide20);
	verify_all_round_trip(&tiny_nested_2);
	verify_all_round_trip(&deep_str);
	verify_all_round_trip(&rand_events);

	report_sizes(
		"16,384 Vec<bool> (NOT bit-packed in bin-serialize!)",
		&bools,
	);
	report_sizes(
		"10,000 Vec<SmallEnum> (4-byte tag in bin-serialize!)",
		&enums,
	);
	report_sizes("4,096 Vec<EventItem> (tagged enum stream)", &events);
	report_sizes("16,384 Vec<i64> small signed deltas (-50..=50)", &deltas);
	report_sizes(
		"16,384 Vec<u64> high-entropy random (control)",
		&random_u64s,
	);
	report_sizes("16,384 Vec<Option<u64>> (95% None)", &sparse_opts);
	report_sizes("2,048 HashMap<String, String>", &smap);
	report_sizes(
		"4,096 x 1 nested Vec<Vec<TinyRow>> (tiny-vec framing test)",
		&tiny_nested_1,
	);
	report_sizes(
		"16x8x8 deep Vec<Vec<Vec<String>>> (1,024 leaf strings)",
		&deep_str,
	);
	report_sizes(
		"4,096 randomized Vec<EventItem> (high-entropy enum stream)",
		&rand_events,
	);

	divan::main();
}

// ---------------------------------------------------------------------------
// 3. Wire-size & compression traps (bitcode / postcard / bincode shine)
// ---------------------------------------------------------------------------

macro_rules! bench_wire_trap {
	($mod_name:ident, $ty:ty, $build:expr) => {
		#[divan::bench_group]
		mod $mod_name {
			use super::*;

			#[divan::bench]
			fn encode_bin_serialize(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf =
					Vec::with_capacity(to_bytes(&data).expect("encode").len());
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						data.serialize_into(&mut buf).expect("encode");
						black_box(buf.len())
					});
			}

			#[divan::bench]
			fn encode_bitcode_buf(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf = bitcode::Buffer::new();
				let _ = buf.encode(&data);
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
			}

			#[divan::bench]
			fn encode_bincode_varint(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf = vec![
					0u8;
					bincode::encode_to_vec(&data, BINCODE_VARINT)
						.expect("encode")
						.len()
				];
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						black_box(
							bincode::encode_into_slice(
								black_box(&data),
								&mut buf,
								BINCODE_VARINT,
							)
							.expect("encode"),
						)
					});
			}

			#[divan::bench]
			fn encode_postcard(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf =
					vec![0u8; postcard::to_stdvec(&data).expect("encode").len()];
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						black_box(
							postcard::to_slice(black_box(&data), &mut buf)
								.expect("encode")
								.len(),
						)
					});
			}

			#[divan::bench]
			fn decode_bin_serialize(bencher: Bencher) {
				let data: $ty = $build;
				let bytes = to_bytes(&data).expect("encode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						from_bytes::<$ty>(black_box(&bytes)).expect("decode")
					});
			}

			#[divan::bench]
			fn decode_bitcode_buf(bencher: Bencher) {
				let data: $ty = $build;
				let bytes = bitcode::encode(&data);
				let mut buf = bitcode::Buffer::new();
				let _ = buf.decode::<$ty>(&bytes).expect("decode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						buf.decode::<$ty>(black_box(&bytes)).expect("decode")
					});
			}

			#[divan::bench]
			fn decode_bincode_varint(bencher: Bencher) {
				let data: $ty = $build;
				let bytes =
					bincode::encode_to_vec(&data, BINCODE_VARINT).expect("encode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						bincode::decode_from_slice::<$ty, _>(
							black_box(&bytes),
							BINCODE_VARINT,
						)
						.expect("decode")
						.0
					});
			}

			#[divan::bench]
			fn decode_postcard(bencher: Bencher) {
				let data: $ty = $build;
				let bytes = postcard::to_stdvec(&data).expect("encode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						postcard::from_bytes::<$ty>(black_box(&bytes))
							.expect("decode")
					});
			}

			#[divan::bench]
			fn access_rkyv_validated(bencher: Bencher) {
				let data: $ty = $build;
				let bytes = rkyv_to_bytes(&data);
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						black_box(rkyv_access::<$ty>(black_box(&bytes)).len())
					});
			}
		}
	};
}

bench_wire_trap!(trap_vec_bool_16384, Vec<bool>, vec_bool_data(16_384));
bench_wire_trap!(trap_small_enum_10000, Vec<SmallEnum>, small_enums(10_000));
bench_wire_trap!(trap_event_stream_4096, Vec<EventItem>, event_stream(4_096));
bench_wire_trap!(trap_signed_deltas_16384, Vec<i64>, signed_deltas(16_384));
bench_wire_trap!(
	control_high_entropy_u64_16384,
	Vec<u64>,
	high_entropy_u64s(16_384)
);
bench_wire_trap!(
	trap_sparse_option_u64_16384,
	Vec<Option<u64>>,
	sparse_option_u64s(16_384)
);

#[divan::bench(args = [0, 1, 4, 8])]
fn encode_zero_width_options_4096(bencher: Bencher, present_per_byte: usize) {
	let values: Vec<_> = (0..4096)
		.map(|i| (i % 8 < present_per_byte).then_some(()))
		.collect();
	let mut buf = to_bytes(&values).expect("encode");
	bencher.bench_local(|| {
		black_box(&values).serialize_into(&mut buf).expect("encode");
		black_box(&buf);
	});
}

// ---------------------------------------------------------------------------
// 4a. Hidden FIXED_WIDTH = None traps (forgot #[bin_serialize(fixed)] & tuples)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "trap_missing_fixed_attr_and_tuples_4096")]
mod missing_fixed_and_tuples {
	use super::*;

	#[divan::bench]
	fn encode_marked_fixed_bin_serialize(bencher: Bencher) {
		let data = fixed_messages(4_096);
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				data.serialize_into(&mut buf).expect("encode");
				black_box(buf.len())
			});
	}

	/// Exact same fields as `FixedMessage`, without `#[bin_serialize(fixed)]`.
	#[divan::bench]
	fn encode_unmarked_struct_bin_serialize(bencher: Bencher) {
		let data = unmarked_fixed_messages(4_096);
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				data.serialize_into(&mut buf).expect("encode");
				black_box(buf.len())
			});
	}

	/// Tuples always have `FIXED_WIDTH = None` in `bin-serialize`.
	#[divan::bench]
	fn encode_tuple_bin_serialize(bencher: Bencher) {
		let data = tuple_rows(4_096);
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				data.serialize_into(&mut buf).expect("encode");
				black_box(buf.len())
			});
	}

	#[divan::bench]
	fn decode_marked_fixed_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&fixed_messages(4_096)).expect("encode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				from_bytes::<Vec<FixedMessage>>(black_box(&bytes)).expect("decode")
			});
	}

	#[divan::bench]
	fn decode_unmarked_struct_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&unmarked_fixed_messages(4_096)).expect("encode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				from_bytes::<Vec<UnmarkedFixedMessage>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn decode_tuple_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&tuple_rows(4_096)).expect("encode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				from_bytes::<Vec<(u32, u64, f32, bool)>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn decode_tuple_bincode_fixed(bencher: Bencher) {
		let bytes = bincode::encode_to_vec(&tuple_rows(4_096), BINCODE_FIXED)
			.expect("encode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				bincode::decode_from_slice::<Vec<(u32, u64, f32, bool)>, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.expect("decode")
				.0
			});
	}
}

// ---------------------------------------------------------------------------
// 4b. ScanningSequenceAlgorithm::serialize sampling pathologies (fresh encode)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "trap_sampling_pathologies_fresh_encode")]
mod sampling_pathologies {
	use super::*;

	/// `values[0]` is 512 KiB while `values[1..4096]` are 8 B each.
	/// `ScanningSequenceAlgorithm` samples index 0 -> average ~64 KiB ->
	/// `buffer.reserve(4096 * 72 KiB)` ≈ 290 MiB allocated for a ~550 KiB payload!
	#[divan::bench(sample_count = 10)]
	fn outlier_at_0_bin_serialize(bencher: Bencher) {
		let data = outlier_at_zero_blobs();
		bencher.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench(sample_count = 10)]
	fn outlier_at_0_bincode_fixed(bencher: Bencher) {
		let data = outlier_at_zero_blobs();
		bencher.bench_local(|| {
			bincode::encode_to_vec(black_box(&data), BINCODE_FIXED).expect("encode")
		});
	}

	#[divan::bench(sample_count = 10)]
	fn outlier_at_0_rkyv(bencher: Bencher) {
		let data = outlier_at_zero_blobs();
		bencher.bench_local(|| rkyv_to_bytes(black_box(&data)));
	}

	/// `len = 10 < 16` skips sampling and reserves at most 80 bytes for 320 KiB.
	#[divan::bench]
	fn tiny_vec_huge_items_bin_serialize(bencher: Bencher) {
		let data = tiny_vec_huge_blobs();
		bencher.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench]
	fn tiny_vec_huge_items_bincode_fixed(bencher: Bencher) {
		let data = tiny_vec_huge_blobs();
		bencher.bench_local(|| {
			bincode::encode_to_vec(black_box(&data), BINCODE_FIXED).expect("encode")
		});
	}

	#[divan::bench]
	fn tiny_vec_huge_items_rkyv(bencher: Bencher) {
		let data = tiny_vec_huge_blobs();
		bencher.bench_local(|| rkyv_to_bytes(black_box(&data)));
	}

	/// First 3,800 rows are 8 B, last 296 rows are 4 KiB -> under-estimates.
	#[divan::bench]
	fn bimodal_tail_bin_serialize(bencher: Bencher) {
		let data = bimodal_tail_blobs();
		bencher.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench]
	fn bimodal_tail_bincode_fixed(bencher: Bencher) {
		let data = bimodal_tail_blobs();
		bencher.bench_local(|| {
			bincode::encode_to_vec(black_box(&data), BINCODE_FIXED).expect("encode")
		});
	}

	#[divan::bench]
	fn bimodal_tail_rkyv(bencher: Bencher) {
		let data = bimodal_tail_blobs();
		bencher.bench_local(|| rkyv_to_bytes(black_box(&data)));
	}
}

// ---------------------------------------------------------------------------
// 4c. String cliffs & non-columnar string containers
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "trap_string_cliffs")]
mod string_cliffs {
	use super::*;

	/// Compare clean 4,096 short strings (`All1Byte` fast path) vs 4,095 short
	/// strings + ONE 64-byte string (`Mixed` fallback on both encode & decode!).
	#[divan::bench]
	fn vec_string_all_short_encode(bencher: Bencher) {
		let data = short_strings(4_096);
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				data.serialize_into(&mut buf).expect("encode");
				black_box(buf.len())
			});
	}

	#[divan::bench]
	fn vec_string_one_64b_outlier_encode(bencher: Bencher) {
		let data = one_bad_apple_strings(4_096);
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				data.serialize_into(&mut buf).expect("encode");
				black_box(buf.len())
			});
	}

	#[divan::bench]
	fn vec_string_all_short_decode(bencher: Bencher) {
		let bytes = to_bytes(&short_strings(4_096)).expect("encode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				from_bytes::<Vec<String>>(black_box(&bytes)).expect("decode")
			});
	}

	#[divan::bench]
	fn vec_string_one_64b_outlier_decode(bencher: Bencher) {
		let bytes = to_bytes(&one_bad_apple_strings(4_096)).expect("encode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				from_bytes::<Vec<String>>(black_box(&bytes)).expect("decode")
			});
	}

	/// Sweeps string lengths inside a struct (`SingleStringRow`, NOT columnar)
	/// across the `<= 16` NUL-pad fast path and `>= 32` `simd-utf8` threshold.
	#[divan::bench(args = [0, 8, 16, 17, 31, 32, 64, 512])]
	fn struct_string_decode_len_sweep(bencher: Bencher, str_len: usize) {
		let bytes = to_bytes(&single_string_rows(1_024, str_len)).expect("encode");
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				from_bytes::<Vec<SingleStringRow>>(black_box(&bytes)).expect("decode")
			});
	}

	/// `HashMap<String, String>` gets no `StringCollectionAlgorithm` and does
	/// zero `buffer.reserve` on serialize.
	#[divan::bench]
	fn hashmap_string_encode_bin_serialize_fresh(bencher: Bencher) {
		let data = string_string_map(2_048);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench]
	fn hashmap_string_encode_bitcode_buf(bencher: Bencher) {
		let data = string_string_map(2_048);
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&data);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
	}

	#[divan::bench]
	fn hashmap_string_encode_bincode_fixed(bencher: Bencher) {
		let data = string_string_map(2_048);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::encode_to_vec(black_box(&data), BINCODE_FIXED)
					.expect("encode")
			});
	}

	#[divan::bench]
	fn hashmap_string_decode_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&string_string_map(2_048)).expect("encode");
		bencher
			.counter(ItemsCount::new(2_048usize))
			.bench_local(|| {
				from_bytes::<HashMap<String, String>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn hashmap_string_decode_bitcode_buf(bencher: Bencher) {
		let bytes = bitcode::encode(&string_string_map(2_048));
		let mut buf = bitcode::Buffer::new();
		let _ = buf
			.decode::<HashMap<String, String>>(&bytes)
			.expect("decode");
		bencher
			.counter(ItemsCount::new(2_048usize))
			.bench_local(|| {
				buf.decode::<HashMap<String, String>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn hashmap_string_decode_bincode_fixed(bencher: Bencher) {
		let bytes = bincode::encode_to_vec(&string_string_map(2_048), BINCODE_FIXED)
			.expect("encode");
		bencher
			.counter(ItemsCount::new(2_048usize))
			.bench_local(|| {
				bincode::decode_from_slice::<HashMap<String, String>, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.expect("decode")
				.0
			});
	}
}

// ---------------------------------------------------------------------------
// 5d. Untrusted / malformed input rejection (DoS resistance)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "untrusted_malformed_rejection")]
mod malformed_rejection {
	use super::*;

	/// Tiny 16-byte buffer claiming maximum possible Vec<u64> length.
	#[divan::bench]
	fn huge_len_prefix_bin_serialize(bencher: Bencher) {
		let bad = [0xffu8; 16];
		assert!(from_bytes::<Vec<u64>>(&bad).is_err());
		bencher.bench_local(|| {
			black_box(from_bytes::<Vec<u64>>(black_box(&bad)).is_err())
		});
	}

	/// `bincode` requires an explicit `.with_limit::<N>()` for untrusted inputs
	/// (without it, `[0xff; 16]` panics on `Vec::with_capacity` overflow).
	#[divan::bench]
	fn huge_len_prefix_bincode_fixed_limited(bencher: Bencher) {
		let bad = [0xffu8; 16];
		let cfg = BINCODE_FIXED.with_limit::<{ 16 * 1024 * 1024 }>();
		assert!(bincode::decode_from_slice::<Vec<u64>, _>(&bad, cfg).is_err());
		bencher.bench_local(|| {
			black_box(
				bincode::decode_from_slice::<Vec<u64>, _>(black_box(&bad), cfg)
					.is_err(),
			)
		});
	}

	#[divan::bench]
	fn huge_len_prefix_postcard(bencher: Bencher) {
		let bad = [0xffu8; 16];
		assert!(postcard::from_bytes::<Vec<u64>>(&bad).is_err());
		bencher.bench_local(|| {
			black_box(postcard::from_bytes::<Vec<u64>>(black_box(&bad)).is_err())
		});
	}

	#[divan::bench]
	fn huge_len_prefix_rkyv_bytecheck(bencher: Bencher) {
		let mut bad = rkyv::util::AlignedVec::<16>::new();
		bad.extend_from_slice(&[0xffu8; 16]);
		assert!(rkyv_try_access::<Vec<u64>>(&bad).is_err());
		bencher.bench_local(|| {
			black_box(rkyv_try_access::<Vec<u64>>(black_box(&bad)).is_err())
		});
	}

	/// 65,536 `FixedMessage`s with a corrupt `bool` (`2`) in the VERY LAST
	/// element — forces `bin-serialize` through full `ValidateFirst` scan +
	/// `find_first_invalid_region` rescan!
	#[divan::bench]
	fn invalid_bool_at_end_bin_serialize(bencher: Bencher) {
		let mut bytes = to_bytes(&fixed_messages(65_536)).expect("encode");
		let last = bytes.len() - 1;
		bytes[last] = 2;
		assert!(from_bytes::<Vec<FixedMessage>>(&bytes).is_err());
		bencher.bench_local(|| {
			black_box(from_bytes::<Vec<FixedMessage>>(black_box(&bytes)).is_err())
		});
	}

	#[divan::bench]
	fn invalid_bool_at_end_bincode_fixed(bencher: Bencher) {
		let mut bytes =
			bincode::encode_to_vec(&fixed_messages(65_536), BINCODE_FIXED)
				.expect("encode");
		let last = bytes.len() - 1;
		bytes[last] = 2;
		assert!(
			bincode::decode_from_slice::<Vec<FixedMessage>, _>(&bytes, BINCODE_FIXED)
				.is_err()
		);
		bencher.bench_local(|| {
			black_box(
				bincode::decode_from_slice::<Vec<FixedMessage>, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.is_err(),
			)
		});
	}

	#[divan::bench]
	fn invalid_bool_at_end_rkyv_bytecheck(bencher: Bencher) {
		let mut bytes = rkyv_to_bytes(&fixed_messages(65_536));
		// Corrupt the bool byte of the last archived element (find a 0 or 1 byte
		// inside the last element's payload; rkyv puts Vec header at end).
		let data = fixed_messages(65_536);
		let elem_size = std::mem::size_of::<rkyv::Archived<FixedMessage>>();
		let last_elem_start = (data.len() - 1) * elem_size;
		// Overwrite the entire last element with 0x02 so its bool field is invalid.
		for b in &mut bytes[last_elem_start..last_elem_start + elem_size] {
			*b = 2;
		}
		assert!(rkyv_try_access::<Vec<FixedMessage>>(&bytes).is_err());
		bencher.bench_local(|| {
			black_box(
				rkyv_try_access::<Vec<FixedMessage>>(black_box(&bytes)).is_err(),
			)
		});
	}

	/// 1 MiB String with invalid UTF-8 byte at the very end.
	#[divan::bench]
	fn invalid_utf8_at_end_1mib_bin_serialize(bencher: Bencher) {
		let s = "a".repeat(1024 * 1024);
		let mut bytes = to_bytes(&s).expect("encode");
		let last = bytes.len() - 1;
		bytes[last] = 0xff;
		assert!(from_bytes::<String>(&bytes).is_err());
		bencher.bench_local(|| {
			black_box(from_bytes::<String>(black_box(&bytes)).is_err())
		});
	}

	#[divan::bench]
	fn invalid_utf8_at_end_1mib_bincode_fixed(bencher: Bencher) {
		let s = "a".repeat(1024 * 1024);
		let mut bytes = bincode::encode_to_vec(&s, BINCODE_FIXED).expect("encode");
		let last = bytes.len() - 1;
		bytes[last] = 0xff;
		assert!(
			bincode::decode_from_slice::<String, _>(&bytes, BINCODE_FIXED).is_err()
		);
		bencher.bench_local(|| {
			black_box(
				bincode::decode_from_slice::<String, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.is_err(),
			)
		});
	}

	#[divan::bench]
	fn invalid_utf8_at_end_1mib_rkyv_bytecheck(bencher: Bencher) {
		let s = "a".repeat(1024 * 1024);
		let mut bytes = rkyv_to_bytes(&s);
		// String data is stored before the 8-byte ArchivedString root at the end.
		bytes[1024 * 1024 - 1] = 0xff;
		assert!(rkyv_try_access::<String>(&bytes).is_err());
		bencher.bench_local(|| {
			black_box(rkyv_try_access::<String>(black_box(&bytes)).is_err())
		});
	}
}

// ---------------------------------------------------------------------------
// 6. Columnar `Vec<T>` stress tests (baseline for AoS <-> SoA trade-offs)
// ---------------------------------------------------------------------------

/// 20-field fixed POD struct (`WideFixed20`, 112 B/row) at 4, 256, and 32,768
/// rows (~448 B, ~28 KB, ~3.5 MiB). Directly exposes AoS<->SoA transpose cost,
/// multi-pass DRAM reads, and TLB/prefetcher pressure vs `zerocopy` & `bincode`.
#[divan::bench_group(name = "columnar_wide_fixed_20_transpose")]
mod columnar_wide_fixed_20 {
	use super::*;

	const SIZES: [usize; 3] = [4, 256, 32_768];

	#[divan::bench(args = SIZES)]
	fn encode_zerocopy_memcpy(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let raw = data.as_slice().as_bytes();
		let mut buf = vec![0u8; raw.len()];
		bencher.counter(BytesCount::of_slice(raw)).bench_local(|| {
			buf.copy_from_slice(black_box(data.as_slice().as_bytes()));
			black_box(buf.len())
		});
	}

	#[divan::bench(args = SIZES)]
	fn encode_bin_serialize_reused(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let logical = count * std::mem::size_of::<WideFixed20>();
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher.counter(BytesCount::new(logical)).bench_local(|| {
			data.serialize_into(&mut buf).expect("encode");
			black_box(buf.len())
		});
	}

	#[divan::bench(args = SIZES)]
	fn encode_bincode_fixed_slice(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let logical = count * std::mem::size_of::<WideFixed20>();
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_FIXED)
				.expect("encode")
				.len()
		];
		bencher.counter(BytesCount::new(logical)).bench_local(|| {
			black_box(
				bincode::encode_into_slice(black_box(&data), &mut buf, BINCODE_FIXED)
					.expect("encode"),
			)
		});
	}

	#[divan::bench(args = SIZES)]
	fn encode_bitcode_buf(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let logical = count * std::mem::size_of::<WideFixed20>();
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&data);
		bencher
			.counter(BytesCount::new(logical))
			.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
	}

	#[divan::bench(args = SIZES)]
	fn encode_rkyv_reused(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let logical = count * std::mem::size_of::<WideFixed20>();
		let mut buf =
			rkyv::util::AlignedVec::with_capacity(rkyv_to_bytes(&data).len());
		let mut arena = rkyv::ser::allocator::Arena::new();
		rkyv_to_bytes_in(&data, &mut buf, &mut arena);
		bencher.counter(BytesCount::new(logical)).bench_local(|| {
			rkyv_to_bytes_in(black_box(&data), &mut buf, &mut arena);
			black_box(buf.len())
		});
	}

	#[divan::bench(args = SIZES)]
	fn decode_zerocopy_to_vec(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let bytes = data.as_slice().as_bytes().to_vec();
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				<[WideFixed20]>::ref_from_bytes(black_box(&bytes))
					.expect("pod")
					.to_vec()
			});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bin_serialize(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let logical = count * std::mem::size_of::<WideFixed20>();
		let bytes = to_bytes(&data).expect("encode");
		bencher.counter(BytesCount::new(logical)).bench_local(|| {
			from_bytes::<Vec<WideFixed20>>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bincode_fixed(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let logical = count * std::mem::size_of::<WideFixed20>();
		let bytes = bincode::encode_to_vec(&data, BINCODE_FIXED).expect("encode");
		bencher.counter(BytesCount::new(logical)).bench_local(|| {
			bincode::decode_from_slice::<Vec<WideFixed20>, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
		});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bitcode_buf(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let logical = count * std::mem::size_of::<WideFixed20>();
		let bytes = bitcode::encode(&data);
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<Vec<WideFixed20>>(&bytes).expect("decode");
		bencher.counter(BytesCount::new(logical)).bench_local(|| {
			buf.decode::<Vec<WideFixed20>>(black_box(&bytes))
				.expect("decode")
		});
	}

	#[divan::bench(args = SIZES)]
	fn access_rkyv_validated(bencher: Bencher, count: usize) {
		let data = wide_fixed_20(count);
		let logical = count * std::mem::size_of::<WideFixed20>();
		let bytes = rkyv_to_bytes(&data);
		bencher.counter(BytesCount::new(logical)).bench_local(|| {
			black_box(rkyv_access::<Vec<WideFixed20>>(black_box(&bytes)).len())
		});
	}
}

/// 4,096 outer Vecs with tiny inner lengths (0, 1, 2, 4). Exposes per-Vec
/// columnar framing bloat and per-Vec setup/scratch-allocation overhead.
#[divan::bench_group(name = "columnar_tiny_nested_vecs")]
mod columnar_tiny_nested {
	use super::*;

	const INNER_LENS: [usize; 4] = [0, 1, 2, 4];

	#[divan::bench(args = INNER_LENS)]
	fn encode_bin_serialize_fresh(bencher: Bencher, inner: usize) {
		let data = nested_tiny_vecs(4_096, inner);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench(args = INNER_LENS)]
	fn encode_bin_serialize_reused(bencher: Bencher, inner: usize) {
		let data = nested_tiny_vecs(4_096, inner);
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				data.serialize_into(&mut buf).expect("encode");
				black_box(buf.len())
			});
	}

	#[divan::bench(args = INNER_LENS)]
	fn encode_bitcode_buf(bencher: Bencher, inner: usize) {
		let data = nested_tiny_vecs(4_096, inner);
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&data);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
	}

	#[divan::bench(args = INNER_LENS)]
	fn encode_bincode_fixed(bencher: Bencher, inner: usize) {
		let data = nested_tiny_vecs(4_096, inner);
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_FIXED)
				.expect("encode")
				.len()
		];
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				black_box(
					bincode::encode_into_slice(
						black_box(&data),
						&mut buf,
						BINCODE_FIXED,
					)
					.expect("encode"),
				)
			});
	}

	#[divan::bench(args = INNER_LENS)]
	fn decode_bin_serialize(bencher: Bencher, inner: usize) {
		let bytes = to_bytes(&nested_tiny_vecs(4_096, inner)).expect("encode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				from_bytes::<Vec<Vec<TinyRow>>>(black_box(&bytes)).expect("decode")
			});
	}

	#[divan::bench(args = INNER_LENS)]
	fn decode_bitcode_buf(bencher: Bencher, inner: usize) {
		let bytes = bitcode::encode(&nested_tiny_vecs(4_096, inner));
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<Vec<Vec<TinyRow>>>(&bytes).expect("decode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				buf.decode::<Vec<Vec<TinyRow>>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench(args = INNER_LENS)]
	fn decode_bincode_fixed(bencher: Bencher, inner: usize) {
		let bytes =
			bincode::encode_to_vec(&nested_tiny_vecs(4_096, inner), BINCODE_FIXED)
				.expect("encode");
		bencher
			.counter(ItemsCount::new(4_096usize))
			.bench_local(|| {
				bincode::decode_from_slice::<Vec<Vec<TinyRow>>, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.expect("decode")
				.0
			});
	}
}

/// Deeply nested `Vec<Vec<Vec<String>>>` (`16 x 8 x 8 = 1,024` leaf strings).
/// Catches `O(depth * N)` pre-sizing passes or per-level scratch allocations
/// vs single-pass flattened columnar encoding.
#[divan::bench_group(name = "columnar_deep_nested_vec3_string")]
mod columnar_deep_nested {
	use super::*;

	#[divan::bench]
	fn encode_bin_serialize_fresh(bencher: Bencher) {
		let data = deep_nested_strings(16, 8, 8);
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench]
	fn encode_bin_serialize_reused(bencher: Bencher) {
		let data = deep_nested_strings(16, 8, 8);
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				data.serialize_into(&mut buf).expect("encode");
				black_box(buf.len())
			});
	}

	#[divan::bench]
	fn encode_bitcode_buf(bencher: Bencher) {
		let data = deep_nested_strings(16, 8, 8);
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&data);
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
	}

	#[divan::bench]
	fn encode_bincode_fixed(bencher: Bencher) {
		let data = deep_nested_strings(16, 8, 8);
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_FIXED)
				.expect("encode")
				.len()
		];
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				black_box(
					bincode::encode_into_slice(
						black_box(&data),
						&mut buf,
						BINCODE_FIXED,
					)
					.expect("encode"),
				)
			});
	}

	#[divan::bench]
	fn decode_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&deep_nested_strings(16, 8, 8)).expect("encode");
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				from_bytes::<Vec<Vec<Vec<String>>>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn decode_bitcode_buf(bencher: Bencher) {
		let bytes = bitcode::encode(&deep_nested_strings(16, 8, 8));
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<Vec<Vec<Vec<String>>>>(&bytes).expect("decode");
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				buf.decode::<Vec<Vec<Vec<String>>>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn decode_bincode_fixed(bencher: Bencher) {
		let bytes =
			bincode::encode_to_vec(&deep_nested_strings(16, 8, 8), BINCODE_FIXED)
				.expect("encode");
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				bincode::decode_from_slice::<Vec<Vec<Vec<String>>>, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.expect("decode")
				.0
			});
	}

	#[divan::bench]
	fn access_rkyv_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&deep_nested_strings(16, 8, 8));
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				black_box(
					rkyv_access::<Vec<Vec<Vec<String>>>>(black_box(&bytes)).len(),
				)
			});
	}
}

// High-entropy randomized `Vec<EventItem>` (4,096 items): stresses branch
// misprediction and multi-cursor bucket pulling on columnarized enums.
bench_wire_trap!(
	columnar_random_enum_stream_4096,
	Vec<EventItem>,
	random_event_stream(4_096)
);

/// Fresh `to_bytes` allocation check on multi-column structs (`SparseRecord`
/// and `WideStruct`). `divan::AllocProfiler` immediately exposes if columnar
/// encode leaks `K` temporary scratch `Vec`s per call.
#[divan::bench_group(name = "columnar_fresh_encode_alloc_check")]
mod columnar_fresh_alloc_check {
	use super::*;

	#[divan::bench]
	fn sparse_4096_bin_serialize_fresh(bencher: Bencher) {
		let data = sparse_records(4_096);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench]
	fn sparse_4096_bitcode_fresh(bencher: Bencher) {
		let data = sparse_records(4_096);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| bitcode::encode(black_box(&data)));
	}

	#[divan::bench]
	fn sparse_4096_bincode_fixed_fresh(bencher: Bencher) {
		let data = sparse_records(4_096);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::encode_to_vec(black_box(&data), BINCODE_FIXED)
					.expect("encode")
			});
	}

	#[divan::bench]
	fn wide_512_bin_serialize_fresh(bencher: Bencher) {
		let data = wide_structs(512);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench]
	fn wide_512_bitcode_fresh(bencher: Bencher) {
		let data = wide_structs(512);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| bitcode::encode(black_box(&data)));
	}

	#[divan::bench]
	fn wide_512_bincode_fixed_fresh(bencher: Bencher) {
		let data = wide_structs(512);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::encode_to_vec(black_box(&data), BINCODE_FIXED)
					.expect("encode")
			});
	}

	#[divan::bench]
	fn wide_512_rkyv_fresh(bencher: Bencher) {
		let data = wide_structs(512);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| rkyv_to_bytes(black_box(&data)));
	}
}
