//! Core encode/decode benchmark suite comparing `bin-serialize` against
//! `bitcode`, `bincode` (native fixed-int, native varint, and serde),
//! `postcard`, and `rkyv` (fresh + reused buffers, full decode + zero-copy).

mod common;

use bin_serialize::{BinSerialize, from_bytes, to_bytes};
use common::*;
use divan::counter::ItemsCount;
use divan::{Bencher, black_box};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
	let fixed = fixed_messages(256);
	let flags = bool_flags(4_096);
	let counters = small_counters(4_096);
	let sparse = sparse_records(4_096);
	let repeated = repeated_strings(4_096);
	let short = short_strings(4_096);
	let long_ascii = long_ascii_strings(256);
	let long_utf8 = long_utf8_strings(256);

	verify_all_round_trip(&fixed);
	verify_all_round_trip(&flags);
	verify_all_round_trip(&counters);
	verify_all_round_trip(&sparse);
	verify_all_round_trip(&repeated);
	verify_all_round_trip(&short);
	verify_all_round_trip(&long_ascii);
	verify_all_round_trip(&long_utf8);

	report_sizes("256 FixedMessage", &fixed);
	report_sizes("4096 BoolFlags ([bool; 16])", &flags);
	report_sizes("4096 SmallCounters", &counters);
	report_sizes("4096 SparseRecord", &sparse);
	report_sizes("4096 RepeatedStrings", &repeated);
	report_sizes("4096 short Vec<String>", &short);
	report_sizes("256 long ASCII Vec<String>", &long_ascii);
	report_sizes("256 long UTF-8 Vec<String>", &long_utf8);

	divan::main();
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

// ---------------------------------------------------------------------------
// 256 FixedMessage: fresh encode, reused-buffer encode, and decode
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "fixed_256_encode_fresh")]
mod fixed_256_encode_fresh {
	use super::*;

	#[divan::bench]
	fn bin_serialize(bencher: Bencher) {
		let data = fixed_messages(256);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| to_bytes(black_box(&data)).expect("encode"));
	}

	#[divan::bench]
	fn bitcode(bencher: Bencher) {
		let data = fixed_messages(256);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| bitcode::encode(black_box(&data)));
	}

	#[divan::bench]
	fn bincode_fixed(bencher: Bencher) {
		let data = fixed_messages(256);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::encode_to_vec(black_box(&data), BINCODE_FIXED)
					.expect("encode")
			});
	}

	#[divan::bench]
	fn bincode_varint(bencher: Bencher) {
		let data = fixed_messages(256);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::encode_to_vec(black_box(&data), BINCODE_VARINT)
					.expect("encode")
			});
	}

	#[divan::bench]
	fn bincode_serde_varint(bencher: Bencher) {
		let data = fixed_messages(256);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::serde::encode_to_vec(black_box(&data), BINCODE_VARINT)
					.expect("encode")
			});
	}

	#[divan::bench]
	fn postcard(bencher: Bencher) {
		let data = fixed_messages(256);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| postcard::to_stdvec(black_box(&data)).expect("encode"));
	}

	#[divan::bench]
	fn rkyv(bencher: Bencher) {
		let data = fixed_messages(256);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| rkyv_to_bytes(black_box(&data)));
	}
}

#[divan::bench_group(name = "fixed_256_encode_reused")]
mod fixed_256_encode_reused {
	use super::*;

	#[divan::bench]
	fn bin_serialize(bencher: Bencher) {
		let data = fixed_messages(256);
		let mut buf = Vec::with_capacity(to_bytes(&data).expect("encode").len());
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				data.serialize_into(&mut buf).expect("encode");
				black_box(buf.as_slice().len())
			});
	}

	#[divan::bench]
	fn bitcode_buffer(bencher: Bencher) {
		let data = fixed_messages(256);
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&data);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
	}

	#[divan::bench]
	fn bincode_fixed_slice(bencher: Bencher) {
		let data = fixed_messages(256);
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_FIXED)
				.expect("encode")
				.len()
		];
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				let n = bincode::encode_into_slice(
					black_box(&data),
					&mut buf,
					BINCODE_FIXED,
				)
				.expect("encode");
				black_box(n)
			});
	}

	#[divan::bench]
	fn bincode_varint_slice(bencher: Bencher) {
		let data = fixed_messages(256);
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_VARINT)
				.expect("encode")
				.len()
		];
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				let n = bincode::encode_into_slice(
					black_box(&data),
					&mut buf,
					BINCODE_VARINT,
				)
				.expect("encode");
				black_box(n)
			});
	}

	#[divan::bench]
	fn postcard_slice(bencher: Bencher) {
		let data = fixed_messages(256);
		let mut buf = vec![0u8; postcard::to_stdvec(&data).expect("encode").len()];
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				let used =
					postcard::to_slice(black_box(&data), &mut buf).expect("encode");
				black_box(used.len())
			});
	}

	#[divan::bench]
	fn rkyv_reused_arena(bencher: Bencher) {
		let data = fixed_messages(256);
		let mut buf =
			rkyv::util::AlignedVec::with_capacity(rkyv_to_bytes(&data).len());
		let mut arena = rkyv::ser::allocator::Arena::new();
		rkyv_to_bytes_in(&data, &mut buf, &mut arena);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				rkyv_to_bytes_in(black_box(&data), &mut buf, &mut arena);
				black_box(buf.len())
			});
	}
}

#[divan::bench_group(name = "fixed_256_decode")]
mod fixed_256_decode {
	use super::*;

	#[divan::bench]
	fn bin_serialize(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = to_bytes(&data).expect("encode");
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				from_bytes::<Vec<FixedMessage>>(black_box(&bytes)).expect("decode")
			});
	}

	#[divan::bench]
	fn bitcode_fresh(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = bitcode::encode(&data);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bitcode::decode::<Vec<FixedMessage>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn bitcode_buffer(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = bitcode::encode(&data);
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<Vec<FixedMessage>>(&bytes).expect("decode");
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				buf.decode::<Vec<FixedMessage>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn bincode_fixed(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = bincode::encode_to_vec(&data, BINCODE_FIXED).expect("encode");
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::decode_from_slice::<Vec<FixedMessage>, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.expect("decode")
				.0
			});
	}

	#[divan::bench]
	fn bincode_varint(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = bincode::encode_to_vec(&data, BINCODE_VARINT).expect("encode");
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::decode_from_slice::<Vec<FixedMessage>, _>(
					black_box(&bytes),
					BINCODE_VARINT,
				)
				.expect("decode")
				.0
			});
	}

	#[divan::bench]
	fn bincode_serde_varint(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes =
			bincode::serde::encode_to_vec(&data, BINCODE_VARINT).expect("encode");
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				bincode::serde::decode_from_slice::<Vec<FixedMessage>, _>(
					black_box(&bytes),
					BINCODE_VARINT,
				)
				.expect("decode")
				.0
			});
	}

	#[divan::bench]
	fn postcard(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = postcard::to_stdvec(&data).expect("encode");
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				postcard::from_bytes::<Vec<FixedMessage>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench]
	fn rkyv_from_bytes_owned(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = rkyv_to_bytes(&data);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| rkyv_from_bytes::<Vec<FixedMessage>>(black_box(&bytes)));
	}

	#[divan::bench]
	fn rkyv_access_validated(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = rkyv_to_bytes(&data);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				let archived = rkyv_access::<Vec<FixedMessage>>(black_box(&bytes));
				black_box(archived.len())
			});
	}

	#[divan::bench]
	fn rkyv_access_unchecked(bencher: Bencher) {
		let data = fixed_messages(256);
		let bytes = rkyv_to_bytes(&data);
		bencher
			.counter(ItemsCount::new(data.len()))
			.bench_local(|| {
				let archived = common::rkyv_access_unchecked::<Vec<FixedMessage>>(
					black_box(&bytes),
				);
				black_box(archived.len())
			});
	}
}

// ---------------------------------------------------------------------------
// All-library matrix across the 7 core collection workloads
// ---------------------------------------------------------------------------

macro_rules! bench_collection_matrix {
	($mod_name:ident, $ty:ty, $build:expr) => {
		#[divan::bench_group]
		mod $mod_name {
			use super::*;

			#[divan::bench]
			fn encode_bin_serialize_reused(bencher: Bencher) {
				let data: Vec<$ty> = $build;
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
			fn encode_bitcode_buffer(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let mut buf = bitcode::Buffer::new();
				let _ = buf.encode(&data);
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
			}

			#[divan::bench]
			fn encode_bincode_fixed_slice(bencher: Bencher) {
				let data: Vec<$ty> = $build;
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

			#[divan::bench]
			fn encode_bincode_varint_slice(bencher: Bencher) {
				let data: Vec<$ty> = $build;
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
			fn encode_postcard_slice(bencher: Bencher) {
				let data: Vec<$ty> = $build;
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
			fn encode_rkyv_reused(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let mut buf =
					rkyv::util::AlignedVec::with_capacity(rkyv_to_bytes(&data).len());
				let mut arena = rkyv::ser::allocator::Arena::new();
				rkyv_to_bytes_in(&data, &mut buf, &mut arena);
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						rkyv_to_bytes_in(black_box(&data), &mut buf, &mut arena);
						black_box(buf.len())
					});
			}

			#[divan::bench]
			fn decode_bin_serialize(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let bytes = to_bytes(&data).expect("encode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						from_bytes::<Vec<$ty>>(black_box(&bytes)).expect("decode")
					});
			}

			#[divan::bench]
			fn decode_bitcode_buffer(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let bytes = bitcode::encode(&data);
				let mut buf = bitcode::Buffer::new();
				let _ = buf.decode::<Vec<$ty>>(&bytes).expect("decode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						buf.decode::<Vec<$ty>>(black_box(&bytes)).expect("decode")
					});
			}

			#[divan::bench]
			fn decode_bincode_fixed(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let bytes =
					bincode::encode_to_vec(&data, BINCODE_FIXED).expect("encode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						bincode::decode_from_slice::<Vec<$ty>, _>(
							black_box(&bytes),
							BINCODE_FIXED,
						)
						.expect("decode")
						.0
					});
			}

			#[divan::bench]
			fn decode_bincode_varint(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let bytes =
					bincode::encode_to_vec(&data, BINCODE_VARINT).expect("encode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						bincode::decode_from_slice::<Vec<$ty>, _>(
							black_box(&bytes),
							BINCODE_VARINT,
						)
						.expect("decode")
						.0
					});
			}

			#[divan::bench]
			fn decode_postcard(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let bytes = postcard::to_stdvec(&data).expect("encode");
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						postcard::from_bytes::<Vec<$ty>>(black_box(&bytes))
							.expect("decode")
					});
			}

			#[divan::bench]
			fn decode_rkyv_owned(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let bytes = rkyv_to_bytes(&data);
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| rkyv_from_bytes::<Vec<$ty>>(black_box(&bytes)));
			}

			#[divan::bench]
			fn access_rkyv_validated(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let bytes = rkyv_to_bytes(&data);
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						let archived = rkyv_access::<Vec<$ty>>(black_box(&bytes));
						black_box(archived.len())
					});
			}

			#[divan::bench]
			fn access_rkyv_unchecked(bencher: Bencher) {
				let data: Vec<$ty> = $build;
				let bytes = rkyv_to_bytes(&data);
				bencher
					.counter(ItemsCount::new(data.len()))
					.bench_local(|| {
						let archived =
							rkyv_access_unchecked::<Vec<$ty>>(black_box(&bytes));
						black_box(archived.len())
					});
			}
		}
	};
}

bench_collection_matrix!(bool_flags_4096, BoolFlags, bool_flags(4_096));
bench_collection_matrix!(small_counters_4096, SmallCounters, small_counters(4_096));
bench_collection_matrix!(sparse_records_4096, SparseRecord, sparse_records(4_096));
bench_collection_matrix!(
	repeated_strings_4096,
	RepeatedStrings,
	repeated_strings(4_096)
);
bench_collection_matrix!(short_strings_4096, String, short_strings(4_096));
bench_collection_matrix!(long_ascii_strings_256, String, long_ascii_strings(256));
bench_collection_matrix!(long_utf8_strings_256, String, long_utf8_strings(256));
