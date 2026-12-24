//! Feature-specific benchmarks (`#[bin_serialize(par)]`, `spawn_deserialize_range`,
//! `BinReflect`, `from_bytes_prefix`) and realistic composite macro-datasets
//! (3D Mesh, HTTP Access Logs, Game World Snapshot, Recursive JSON-like AST).

mod common;

use std::collections::HashMap;
#[cfg(feature = "parallel")]
use std::sync::Arc;

use bin_serialize::{
	BinReflect, BinSerialize, from_bytes, from_bytes_par, from_bytes_prefix, to_bytes,
};
use common::*;
use divan::counter::{BytesCount, ItemsCount};
use divan::{Bencher, black_box};
use serde::{Deserialize, Serialize};
use zerocopy::{FromBytes, IntoBytes};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

// ---------------------------------------------------------------------------
// Parallel benchmark schemas
// ---------------------------------------------------------------------------

/// Ideal `#[bin_serialize(par)]` workload: 4 independent, heavy fields whose
/// boundaries are cheap to locate (fixed-width sequences & columnar strings).
#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
#[bin_serialize(par)]
struct ParHeavyBundle {
	chunk_a: Vec<FixedMessage>,
	chunk_b: Vec<FixedMessage>,
	labels_a: Vec<String>,
	labels_b: Vec<String>,
}

/// Adversarial `#[bin_serialize(par)]` workload: 4 heavy `HashMap` fields where
/// `deserialize_par` must sequentially scan every entry via `serialized_len_at`
/// BEFORE spawning any parallel work!
#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	bincode::Encode,
	bincode::Decode,
	bitcode::Encode,
	bitcode::Decode,
	Serialize,
	Deserialize,
	rkyv::Archive,
	rkyv::Serialize,
	rkyv::Deserialize,
)]
#[bin_serialize(par)]
struct ParPrescanHeavyBundle {
	map_a: HashMap<String, SparseRecord>,
	map_b: HashMap<String, SparseRecord>,
	map_c: HashMap<String, SparseRecord>,
	map_d: HashMap<String, SparseRecord>,
}

/// Adversarial `#[bin_serialize(par)]` workload: tiny struct with variable
/// fields (not skipped by the `WIRE_WIDTH <= 64` inline fast path) placed
/// inside a `Vec<ParSmallRecord>` -> spawns a Rayon scope per element!
#[derive(Debug, Clone, PartialEq, BinSerialize)]
#[bin_serialize(par)]
struct ParSmallRecord {
	a: Vec<u32>,
	b: Vec<u32>,
}

/// Reflection benchmark schema.
#[derive(Debug, Clone, PartialEq, BinSerialize, BinReflect)]
struct ReflectedPacket {
	id: u64,
	seq: u32,
	label: String,
	samples: Vec<u16>,
	enabled: bool,
}

fn par_heavy_bundle() -> ParHeavyBundle {
	ParHeavyBundle {
		chunk_a: fixed_messages(65_536),
		chunk_b: fixed_messages(65_536),
		labels_a: long_utf8_strings(512),
		labels_b: long_utf8_strings(512),
	}
}

fn par_prescan_heavy_bundle() -> ParPrescanHeavyBundle {
	ParPrescanHeavyBundle {
		map_a: string_map(1_024),
		map_b: string_map(1_024),
		map_c: string_map(1_024),
		map_d: string_map(1_024),
	}
}

fn par_small_records(count: usize) -> Vec<ParSmallRecord> {
	(0..count as u32)
		.map(|i| ParSmallRecord {
			a: vec![i, i + 1, i + 2, i + 3],
			b: vec![i + 4, i + 5, i + 6, i + 7],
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
			("bin-serialize", to_bytes(value).len()),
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
	let mesh = mesh_triangles(16_384);
	let logs = access_logs(2_048);
	let world = game_world_snapshot(256);
	let ast = json_ast(4, 4);

	verify_all_round_trip(&mesh);
	verify_all_round_trip(&logs);
	verify_all_round_trip(&world);
	verify_recursive_round_trip(&ast);

	let par_bundle = par_heavy_bundle();
	let par_bytes = to_bytes(&par_bundle);
	assert_eq!(
		from_bytes_par::<ParHeavyBundle>(&par_bytes).expect("par decode"),
		par_bundle
	);

	report_sizes("Macro: 16,384 MeshTriangle (~1.5 MiB POD f32)", &mesh);
	report_sizes("Macro: 2,048 AccessLogEntry", &logs);
	report_sizes("Macro: GameWorldSnapshot (256 entities)", &world);
	print_wire_sizes(
		"Macro: Recursive JsonValue AST (depth=4, breadth=4; bitcode unsupported)",
		&[
			("bin-serialize", to_bytes(&ast).len()),
			(
				"bincode (fixed)",
				bincode::encode_to_vec(&ast, BINCODE_FIXED)
					.expect("encode")
					.len(),
			),
			(
				"bincode (varint)",
				bincode::encode_to_vec(&ast, BINCODE_VARINT)
					.expect("encode")
					.len(),
			),
			("postcard", postcard::to_stdvec(&ast).expect("encode").len()),
			("rkyv", rkyv_to_bytes(&ast).len()),
		],
	);

	divan::main();
}

// ---------------------------------------------------------------------------
// 5a. #[bin_serialize(par)] crossover: best case vs adversarial cases
// ---------------------------------------------------------------------------

#[derive(BinSerialize)]
#[bin_serialize(par)]
struct LabelRow {
	labels: Vec<String>,
}

#[divan::bench]
fn nested_labels_bin_serialize_par(bencher: Bencher) {
	let rows: Vec<_> = (0..4096)
		.map(|i| LabelRow {
			labels: match i % 16 {
				0 => Vec::new(),
				1 => vec!["tag".into(); 64],
				_ => vec![format!("row-{i}"), "x".repeat(80)],
			},
		})
		.collect();
	let bytes = to_bytes(&rows);
	bencher
		.counter(ItemsCount::new(rows.len()))
		.bench_local(|| {
			from_bytes_par::<Vec<LabelRow>>(black_box(&bytes)).expect("decode")
		});
}

#[divan::bench_group(name = "par_best_case_4_heavy_fields")]
mod par_best_case {
	use super::*;

	#[divan::bench]
	fn bin_serialize_par(bencher: Bencher) {
		let bytes = to_bytes(&par_heavy_bundle());
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				from_bytes_par::<ParHeavyBundle>(black_box(&bytes)).expect("decode")
			});
	}

	#[divan::bench]
	fn bin_serialize_seq(bencher: Bencher) {
		let bytes = to_bytes(&par_heavy_bundle());
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				from_bytes::<ParHeavyBundle>(black_box(&bytes)).expect("decode")
			});
	}

	#[divan::bench]
	fn bincode_fixed(bencher: Bencher) {
		let bytes = bincode::encode_to_vec(par_heavy_bundle(), BINCODE_FIXED)
			.expect("encode");
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				bincode::decode_from_slice::<ParHeavyBundle, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.expect("decode")
				.0
			});
	}

	#[divan::bench]
	fn bitcode_buffer(bencher: Bencher) {
		let bytes = bitcode::encode(&par_heavy_bundle());
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<ParHeavyBundle>(&bytes).expect("decode");
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				buf.decode::<ParHeavyBundle>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn rkyv_from_bytes_owned(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&par_heavy_bundle());
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| rkyv_from_bytes::<ParHeavyBundle>(black_box(&bytes)));
	}

	#[divan::bench]
	fn rkyv_access_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&par_heavy_bundle());
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				let a = rkyv_access::<ParHeavyBundle>(black_box(&bytes));
				black_box(a.chunk_a.len() + a.labels_b.len())
			});
	}
}

#[divan::bench_group(name = "par_adversarial_prescan_and_vec")]
mod par_adversarial {
	use super::*;

	/// 4 heavy HashMap fields: sequential `serialized_len_at` pre-scan eats
	/// into parallel speedup.
	#[divan::bench]
	fn prescan_maps_bin_serialize_par(bencher: Bencher) {
		let bytes = to_bytes(&par_prescan_heavy_bundle());
		bencher.bench_local(|| {
			from_bytes_par::<ParPrescanHeavyBundle>(black_box(&bytes))
				.expect("decode")
		});
	}

	#[divan::bench]
	fn prescan_maps_bin_serialize_seq(bencher: Bencher) {
		let bytes = to_bytes(&par_prescan_heavy_bundle());
		bencher.bench_local(|| {
			from_bytes::<ParPrescanHeavyBundle>(black_box(&bytes)).expect("decode")
		});
	}

	/// `Vec<ParSmallRecord>` (1,024 items): `Vec::deserialize_par` iterates
	/// sequentially and spawns a Rayon scope *inside each element*!
	#[divan::bench]
	fn vec_of_par_structs_1024_par(bencher: Bencher) {
		let bytes = to_bytes(&par_small_records(1_024));
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				from_bytes_par::<Vec<ParSmallRecord>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn vec_of_par_structs_1024_seq(bencher: Bencher) {
		let bytes = to_bytes(&par_small_records(1_024));
		bencher
			.counter(ItemsCount::new(1_024usize))
			.bench_local(|| {
				from_bytes::<Vec<ParSmallRecord>>(black_box(&bytes)).expect("decode")
			});
	}

	#[cfg(feature = "parallel")]
	#[divan::bench]
	fn spawn_4_ranges_parallel(bencher: Bencher) {
		let chunk = to_bytes(&long_utf8_strings(512));
		let len = chunk.len();
		let mut joined = Vec::with_capacity(len * 4);
		for _ in 0..4 {
			joined.extend_from_slice(&chunk);
		}
		let arc: Arc<[u8]> = Arc::from(joined);
		bencher.bench_local(|| {
			let p0 = bin_serialize::spawn_deserialize_range::<Vec<String>>(
				Arc::clone(&arc),
				0..len,
			);
			let p1 = bin_serialize::spawn_deserialize_range::<Vec<String>>(
				Arc::clone(&arc),
				len..len * 2,
			);
			let p2 = bin_serialize::spawn_deserialize_range::<Vec<String>>(
				Arc::clone(&arc),
				len * 2..len * 3,
			);
			let p3 = bin_serialize::spawn_deserialize_range::<Vec<String>>(
				Arc::clone(&arc),
				len * 3..len * 4,
			);
			(
				p0.wait().expect("p0"),
				p1.wait().expect("p1"),
				p2.wait().expect("p2"),
				p3.wait().expect("p3"),
			)
		});
	}

	#[cfg(feature = "parallel")]
	#[divan::bench]
	fn spawn_4_ranges_sequential_baseline(bencher: Bencher) {
		let chunk = to_bytes(&long_utf8_strings(512));
		let len = chunk.len();
		let mut joined = Vec::with_capacity(len * 4);
		for _ in 0..4 {
			joined.extend_from_slice(&chunk);
		}
		bencher.bench_local(|| {
			(
				from_bytes::<Vec<String>>(black_box(&joined[0..len])).expect("p0"),
				from_bytes::<Vec<String>>(black_box(&joined[len..len * 2]))
					.expect("p1"),
				from_bytes::<Vec<String>>(black_box(&joined[len * 2..len * 3]))
					.expect("p2"),
				from_bytes::<Vec<String>>(black_box(&joined[len * 3..len * 4]))
					.expect("p3"),
			)
		});
	}
}

// ---------------------------------------------------------------------------
// 5b. Streaming `from_bytes_prefix` & `BinReflect` overhead
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "streaming_prefix_1000_packets")]
mod streaming_prefix {
	use super::*;

	#[divan::bench]
	fn bin_serialize_from_bytes_prefix(bencher: Bencher) {
		let pkt = small_packet();
		let mut stream = Vec::new();
		for _ in 0..1_000 {
			BinSerialize::serialize(&pkt, &mut stream);
		}
		bencher
			.counter(ItemsCount::new(1_000usize))
			.bench_local(|| {
				let mut slice = black_box(stream.as_slice());
				let mut sum = 0u64;
				while !slice.is_empty() {
					let (p, used) =
						from_bytes_prefix::<SmallPacket>(slice).expect("decode");
					sum = sum.wrapping_add(p.session_id);
					slice = &slice[used..];
				}
				sum
			});
	}

	#[divan::bench]
	fn bincode_fixed_stream(bencher: Bencher) {
		let pkt = small_packet();
		let mut stream = Vec::new();
		for _ in 0..1_000 {
			stream.extend_from_slice(
				&bincode::encode_to_vec(&pkt, BINCODE_FIXED).expect("encode"),
			);
		}
		bencher
			.counter(ItemsCount::new(1_000usize))
			.bench_local(|| {
				let mut slice = black_box(stream.as_slice());
				let mut sum = 0u64;
				while !slice.is_empty() {
					let (p, used) = bincode::decode_from_slice::<SmallPacket, _>(
						slice,
						BINCODE_FIXED,
					)
					.expect("decode");
					sum = sum.wrapping_add(p.session_id);
					slice = &slice[used..];
				}
				sum
			});
	}

	#[divan::bench]
	fn postcard_take_from_bytes_stream(bencher: Bencher) {
		let pkt = small_packet();
		let mut stream = Vec::new();
		for _ in 0..1_000 {
			stream.extend_from_slice(&postcard::to_stdvec(&pkt).expect("encode"));
		}
		bencher
			.counter(ItemsCount::new(1_000usize))
			.bench_local(|| {
				let mut slice = black_box(stream.as_slice());
				let mut sum = 0u64;
				while !slice.is_empty() {
					let (p, rest) = postcard::take_from_bytes::<SmallPacket>(slice)
						.expect("decode");
					sum = sum.wrapping_add(p.session_id);
					slice = rest;
				}
				sum
			});
	}
}

#[divan::bench_group(name = "reflect_field_roundtrip")]
mod reflect_bench {
	use super::*;

	#[divan::bench]
	fn get_and_set_field_via_reflect(bencher: Bencher) {
		let mut pkt = ReflectedPacket {
			id: 7,
			seq: 42,
			label: String::from("reflected-label"),
			samples: (0..64).collect(),
			enabled: true,
		};
		let mut scratch = Vec::with_capacity(256);
		bencher.bench_local(|| {
			scratch.clear();
			pkt.get_field(2, &mut scratch).expect("get");
			pkt.set_field(2, black_box(&scratch)).expect("set");
			black_box(pkt.label.len())
		});
	}

	#[divan::bench]
	fn direct_serialize_deserialize_same_field(bencher: Bencher) {
		let mut pkt = ReflectedPacket {
			id: 7,
			seq: 42,
			label: String::from("reflected-label"),
			samples: (0..64).collect(),
			enabled: true,
		};
		let mut scratch = Vec::with_capacity(256);
		bencher.bench_local(|| {
			pkt.label.serialize_into(&mut scratch);
			pkt.label = from_bytes::<String>(black_box(&scratch)).expect("decode");
			black_box(pkt.label.len())
		});
	}
}

// ---------------------------------------------------------------------------
// 6. Realistic Macro-Datasets
// ---------------------------------------------------------------------------

macro_rules! bench_macro_dataset {
	($mod_name:ident, $ty:ty, $build:expr) => {
		#[divan::bench_group]
		mod $mod_name {
			use super::*;

			#[divan::bench]
			fn encode_bin_serialize_reused(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf = Vec::with_capacity(to_bytes(&data).len());
				bencher.bench_local(|| {
					data.serialize_into(&mut buf);
					black_box(buf.len())
				});
			}

			#[divan::bench]
			fn encode_bitcode_buf(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf = bitcode::Buffer::new();
				let _ = buf.encode(&data);
				bencher.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
			}

			#[divan::bench]
			fn encode_bincode_fixed(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf = vec![
					0u8;
					bincode::encode_to_vec(&data, BINCODE_FIXED)
						.expect("encode")
						.len()
				];
				bencher.bench_local(|| {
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
			fn encode_postcard(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf =
					vec![0u8; postcard::to_stdvec(&data).expect("encode").len()];
				bencher.bench_local(|| {
					black_box(
						postcard::to_slice(black_box(&data), &mut buf)
							.expect("encode")
							.len(),
					)
				});
			}

			#[divan::bench]
			fn encode_rkyv_reused(bencher: Bencher) {
				let data: $ty = $build;
				let mut buf =
					rkyv::util::AlignedVec::with_capacity(rkyv_to_bytes(&data).len());
				let mut arena = rkyv::ser::allocator::Arena::new();
				rkyv_to_bytes_in(&data, &mut buf, &mut arena);
				bencher.bench_local(|| {
					rkyv_to_bytes_in(black_box(&data), &mut buf, &mut arena);
					black_box(buf.len())
				});
			}

			#[divan::bench]
			fn decode_bin_serialize(bencher: Bencher) {
				let bytes = to_bytes(&$build);
				bencher.bench_local(|| {
					from_bytes::<$ty>(black_box(&bytes)).expect("decode")
				});
			}

			#[divan::bench]
			fn decode_bitcode_buf(bencher: Bencher) {
				let bytes = bitcode::encode(&$build);
				let mut buf = bitcode::Buffer::new();
				let _ = buf.decode::<$ty>(&bytes).expect("decode");
				bencher.bench_local(|| {
					buf.decode::<$ty>(black_box(&bytes)).expect("decode")
				});
			}

			#[divan::bench]
			fn decode_bincode_fixed(bencher: Bencher) {
				let bytes =
					bincode::encode_to_vec(&$build, BINCODE_FIXED).expect("encode");
				bencher.bench_local(|| {
					bincode::decode_from_slice::<$ty, _>(
						black_box(&bytes),
						BINCODE_FIXED,
					)
					.expect("decode")
					.0
				});
			}

			#[divan::bench]
			fn decode_postcard(bencher: Bencher) {
				let bytes = postcard::to_stdvec(&$build).expect("encode");
				bencher.bench_local(|| {
					postcard::from_bytes::<$ty>(black_box(&bytes)).expect("decode")
				});
			}

			#[divan::bench]
			fn decode_rkyv_owned(bencher: Bencher) {
				let bytes = rkyv_to_bytes(&$build);
				bencher.bench_local(|| rkyv_from_bytes::<$ty>(black_box(&bytes)));
			}

			#[divan::bench]
			fn access_rkyv_validated(bencher: Bencher) {
				let bytes = rkyv_to_bytes(&$build);
				bencher
					.bench_local(|| black_box(rkyv_access::<$ty>(black_box(&bytes))));
			}

			#[divan::bench]
			fn access_rkyv_unchecked(bencher: Bencher) {
				let bytes = rkyv_to_bytes(&$build);
				bencher.bench_local(|| {
					black_box(rkyv_access_unchecked::<$ty>(black_box(&bytes)))
				});
			}
		}
	};
}

bench_macro_dataset!(
	macro_access_logs_2048,
	Vec<AccessLogEntry>,
	access_logs(2_048)
);
bench_macro_dataset!(
	macro_game_world_256,
	GameWorldSnapshot,
	game_world_snapshot(256)
);

#[divan::bench_group(name = "macro_json_ast_d4_b4")]
mod macro_json_ast {
	use super::*;

	#[divan::bench]
	fn encode_bin_serialize_reused(bencher: Bencher) {
		let data = json_ast(4, 4);
		let mut buf = Vec::with_capacity(to_bytes(&data).len());
		bencher.bench_local(|| {
			data.serialize_into(&mut buf);
			black_box(buf.len())
		});
	}

	#[divan::bench]
	fn encode_bincode_fixed(bencher: Bencher) {
		let data = json_ast(4, 4);
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_FIXED)
				.expect("encode")
				.len()
		];
		bencher.bench_local(|| {
			black_box(
				bincode::encode_into_slice(black_box(&data), &mut buf, BINCODE_FIXED)
					.expect("encode"),
			)
		});
	}

	#[divan::bench]
	fn encode_postcard(bencher: Bencher) {
		let data = json_ast(4, 4);
		let mut buf = vec![0u8; postcard::to_stdvec(&data).expect("encode").len()];
		bencher.bench_local(|| {
			black_box(
				postcard::to_slice(black_box(&data), &mut buf)
					.expect("encode")
					.len(),
			)
		});
	}

	#[divan::bench]
	fn encode_rkyv_reused(bencher: Bencher) {
		let data = json_ast(4, 4);
		let mut buf =
			rkyv::util::AlignedVec::with_capacity(rkyv_to_bytes(&data).len());
		let mut arena = rkyv::ser::allocator::Arena::new();
		rkyv_to_bytes_in(&data, &mut buf, &mut arena);
		bencher.bench_local(|| {
			rkyv_to_bytes_in(black_box(&data), &mut buf, &mut arena);
			black_box(buf.len())
		});
	}

	#[divan::bench]
	fn decode_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&json_ast(4, 4));
		bencher.bench_local(|| {
			from_bytes::<JsonValue>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench]
	fn decode_bincode_fixed(bencher: Bencher) {
		let bytes =
			bincode::encode_to_vec(json_ast(4, 4), BINCODE_FIXED).expect("encode");
		bencher.bench_local(|| {
			bincode::decode_from_slice::<JsonValue, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
		});
	}

	#[divan::bench]
	fn decode_postcard(bencher: Bencher) {
		let bytes = postcard::to_stdvec(&json_ast(4, 4)).expect("encode");
		bencher.bench_local(|| {
			postcard::from_bytes::<JsonValue>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench]
	fn decode_rkyv_owned(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&json_ast(4, 4));
		bencher.bench_local(|| rkyv_from_bytes::<JsonValue>(black_box(&bytes)));
	}

	#[divan::bench]
	fn access_rkyv_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&json_ast(4, 4));
		bencher
			.bench_local(|| black_box(rkyv_access::<JsonValue>(black_box(&bytes))));
	}

	#[divan::bench]
	fn access_rkyv_unchecked(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&json_ast(4, 4));
		bencher.bench_local(|| {
			black_box(common::rkyv_access_unchecked::<JsonValue>(black_box(
				&bytes,
			)))
		});
	}
}

#[divan::bench_group(name = "macro_mesh_16384_triangles")]
mod macro_mesh {
	use super::*;

	#[divan::bench]
	fn encode_zerocopy_memcpy(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw = data.as_slice().as_bytes();
		let mut buf = vec![0u8; raw.len()];
		bencher.counter(BytesCount::of_slice(raw)).bench_local(|| {
			buf.copy_from_slice(black_box(data.as_slice().as_bytes()));
			black_box(buf.len())
		});
	}

	#[divan::bench]
	fn encode_bin_serialize(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw_len = data.as_slice().as_bytes().len();
		let mut buf = Vec::with_capacity(to_bytes(&data).len());
		bencher.counter(BytesCount::new(raw_len)).bench_local(|| {
			data.serialize_into(&mut buf);
			black_box(buf.len())
		});
	}

	#[divan::bench]
	fn encode_bincode_fixed(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw_len = data.as_slice().as_bytes().len();
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_FIXED)
				.expect("encode")
				.len()
		];
		bencher.counter(BytesCount::new(raw_len)).bench_local(|| {
			black_box(
				bincode::encode_into_slice(black_box(&data), &mut buf, BINCODE_FIXED)
					.expect("encode"),
			)
		});
	}

	#[divan::bench]
	fn encode_bitcode_buf(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw_len = data.as_slice().as_bytes().len();
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&data);
		bencher
			.counter(BytesCount::new(raw_len))
			.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
	}

	#[divan::bench]
	fn encode_rkyv_reused(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw_len = data.as_slice().as_bytes().len();
		let mut buf =
			rkyv::util::AlignedVec::with_capacity(rkyv_to_bytes(&data).len());
		let mut arena = rkyv::ser::allocator::Arena::new();
		rkyv_to_bytes_in(&data, &mut buf, &mut arena);
		bencher.counter(BytesCount::new(raw_len)).bench_local(|| {
			rkyv_to_bytes_in(black_box(&data), &mut buf, &mut arena);
			black_box(buf.len())
		});
	}

	#[divan::bench]
	fn decode_zerocopy_view(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let bytes = data.as_slice().as_bytes().to_vec();
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				black_box(
					<[MeshTriangle]>::ref_from_bytes(black_box(&bytes))
						.expect("pod")
						.len(),
				)
			});
	}

	#[divan::bench]
	fn decode_zerocopy_to_vec(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let bytes = data.as_slice().as_bytes().to_vec();
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				<[MeshTriangle]>::ref_from_bytes(black_box(&bytes))
					.expect("pod")
					.to_vec()
			});
	}

	#[divan::bench]
	fn decode_bin_serialize(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw_len = data.as_slice().as_bytes().len();
		let bytes = to_bytes(&data);
		bencher.counter(BytesCount::new(raw_len)).bench_local(|| {
			from_bytes::<Vec<MeshTriangle>>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench]
	fn decode_bincode_fixed(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw_len = data.as_slice().as_bytes().len();
		let bytes = bincode::encode_to_vec(&data, BINCODE_FIXED).expect("encode");
		bencher.counter(BytesCount::new(raw_len)).bench_local(|| {
			bincode::decode_from_slice::<Vec<MeshTriangle>, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
		});
	}

	#[divan::bench]
	fn decode_bitcode_buf(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw_len = data.as_slice().as_bytes().len();
		let bytes = bitcode::encode(&data);
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<Vec<MeshTriangle>>(&bytes).expect("decode");
		bencher.counter(BytesCount::new(raw_len)).bench_local(|| {
			buf.decode::<Vec<MeshTriangle>>(black_box(&bytes))
				.expect("decode")
		});
	}

	#[divan::bench]
	fn access_rkyv_validated(bencher: Bencher) {
		let data = mesh_triangles(16_384);
		let raw_len = data.as_slice().as_bytes().len();
		let bytes = rkyv_to_bytes(&data);
		bencher.counter(BytesCount::new(raw_len)).bench_local(|| {
			black_box(rkyv_access::<Vec<MeshTriangle>>(black_box(&bytes)).len())
		});
	}
}
