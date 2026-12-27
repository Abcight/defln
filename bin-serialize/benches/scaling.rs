//! Working-set scaling, cache-hierarchy effects, bulk primitive throughput,
//! `zerocopy` POD speed-of-light ceilings, `MAX_PREALLOC_BYTES` (>1 MiB)
//! reallocation cliffs, and single small-packet latency.

mod common;

use bin_serialize::{BinSerialize, FixedWidth, from_bytes, to_bytes};
use common::*;
use divan::counter::{BytesCount, ItemsCount};
use divan::{Bencher, black_box};
use zerocopy::{FromBytes, IntoBytes};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
	let pkt = small_packet();
	let fixed_msg = fixed_messages(1).pop().expect("fixed message");
	verify_all_round_trip(&pkt);
	verify_all_round_trip(&fixed_msg);
	verify_all_round_trip(&pod_messages(64));
	verify_all_round_trip(&fixed_messages(64));

	print_wire_sizes(
		"Single SmallPacket (RPC / game frame)",
		&[
			("bin-serialize", to_bytes(&pkt).len()),
			("bitcode", bitcode::encode(&pkt).len()),
			(
				"bincode (fixed)",
				bincode::encode_to_vec(&pkt, BINCODE_FIXED)
					.expect("encode")
					.len(),
			),
			(
				"bincode (varint)",
				bincode::encode_to_vec(&pkt, BINCODE_VARINT)
					.expect("encode")
					.len(),
			),
			("postcard", postcard::to_stdvec(&pkt).expect("encode").len()),
			("rkyv", rkyv_to_bytes(&pkt).len()),
		],
	);

	print_wire_sizes(
		"Single FixedMessage (fixed-width)",
		&[
			("bin-serialize", to_bytes(&fixed_msg).len()),
			("bitcode", bitcode::encode(&fixed_msg).len()),
			(
				"bincode (fixed)",
				bincode::encode_to_vec(&fixed_msg, BINCODE_FIXED)
					.expect("encode")
					.len(),
			),
			(
				"bincode (varint)",
				bincode::encode_to_vec(&fixed_msg, BINCODE_VARINT)
					.expect("encode")
					.len(),
			),
			(
				"postcard",
				postcard::to_stdvec(&fixed_msg).expect("encode").len(),
			),
			("rkyv", rkyv_to_bytes(&fixed_msg).len()),
		],
	);

	let pod_large = pod_messages(524_288);
	print_wire_sizes(
		"524,288 PodMessage (~8 MiB logical POD)",
		&[
			("zerocopy raw", pod_large.as_slice().as_bytes().len()),
			("bin-serialize", to_bytes(&pod_large).len()),
			("bitcode", bitcode::encode(&pod_large).len()),
			(
				"bincode (fixed)",
				bincode::encode_to_vec(&pod_large, BINCODE_FIXED)
					.expect("encode")
					.len(),
			),
			("rkyv", rkyv_to_bytes(&pod_large).len()),
		],
	);

	divan::main();
}

// ---------------------------------------------------------------------------
// 2a. Single small packet (variable-width): reused buffer / stack-slice vs to_bytes
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "single_small_packet")]
mod single_small_packet {
	use super::*;

	#[divan::bench]
	fn encode_bin_serialize_to_bytes(bencher: Bencher) {
		let pkt = small_packet();
		bencher.bench_local(|| to_bytes(black_box(&pkt)));
	}

	#[divan::bench]
	fn encode_bin_serialize_reused_vec(bencher: Bencher) {
		let pkt = small_packet();
		let mut buf = Vec::with_capacity(256);
		bencher.bench_local(|| {
			pkt.serialize_into(&mut buf);
			black_box(buf.len())
		});
	}

	#[divan::bench]
	fn encode_bincode_fixed_stack_slice(bencher: Bencher) {
		let pkt = small_packet();
		let mut stack = [0u8; 256];
		bencher.bench_local(|| {
			let n = bincode::encode_into_slice(
				black_box(&pkt),
				&mut stack,
				BINCODE_FIXED,
			)
			.expect("encode");
			black_box(n)
		});
	}

	#[divan::bench]
	fn encode_postcard_stack_slice(bencher: Bencher) {
		let pkt = small_packet();
		let mut stack = [0u8; 256];
		bencher.bench_local(|| {
			let used =
				postcard::to_slice(black_box(&pkt), &mut stack).expect("encode");
			black_box(used.len())
		});
	}

	#[divan::bench]
	fn encode_bitcode_buffer(bencher: Bencher) {
		let pkt = small_packet();
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&pkt);
		bencher.bench_local(|| black_box(buf.encode(black_box(&pkt)).len()));
	}

	#[divan::bench]
	fn encode_rkyv_reused(bencher: Bencher) {
		let pkt = small_packet();
		let mut buf = rkyv::util::AlignedVec::with_capacity(256);
		let mut arena = rkyv::ser::allocator::Arena::new();
		rkyv_to_bytes_in(&pkt, &mut buf, &mut arena);
		bencher.bench_local(|| {
			rkyv_to_bytes_in(black_box(&pkt), &mut buf, &mut arena);
			black_box(buf.len())
		});
	}

	#[divan::bench]
	fn decode_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&small_packet());
		bencher.bench_local(|| {
			from_bytes::<SmallPacket>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench]
	fn decode_bincode_fixed(bencher: Bencher) {
		let bytes =
			bincode::encode_to_vec(small_packet(), BINCODE_FIXED).expect("encode");
		bencher.bench_local(|| {
			bincode::decode_from_slice::<SmallPacket, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
		});
	}

	#[divan::bench]
	fn decode_postcard(bencher: Bencher) {
		let bytes = postcard::to_stdvec(&small_packet()).expect("encode");
		bencher.bench_local(|| {
			postcard::from_bytes::<SmallPacket>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench]
	fn decode_bitcode_buffer(bencher: Bencher) {
		let bytes = bitcode::encode(&small_packet());
		let mut buf = bitcode::Buffer::new();
		bencher.bench_local(|| {
			buf.decode::<SmallPacket>(black_box(&bytes))
				.expect("decode")
		});
	}

	#[divan::bench]
	fn access_rkyv_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&small_packet());
		bencher.bench_local(|| {
			let p = rkyv_access::<SmallPacket>(black_box(&bytes));
			black_box((p.session_id.to_native(), p.topic.as_str().len()))
		});
	}

	#[divan::bench]
	fn access_rkyv_unchecked(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&small_packet());
		bencher.bench_local(|| {
			let p = rkyv_access_unchecked::<SmallPacket>(black_box(&bytes));
			black_box((p.session_id.to_native(), p.topic.as_str().len()))
		});
	}
}

// ---------------------------------------------------------------------------
// Single fixed-width message (17 B): FixedWidth::encode_region vs stack-slice
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "single_fixed_message")]
mod single_fixed_message {
	use super::*;

	fn fixed_message() -> FixedMessage {
		fixed_messages(1).pop().expect("fixed message")
	}

	#[divan::bench]
	fn encode_bin_serialize_to_bytes(bencher: Bencher) {
		let msg = fixed_message();
		bencher.bench_local(|| to_bytes(black_box(&msg)));
	}

	#[divan::bench]
	fn encode_bin_serialize_reused_vec(bencher: Bencher) {
		let msg = fixed_message();
		let mut buf = Vec::with_capacity(64);
		bencher.bench_local(|| {
			msg.serialize_into(&mut buf);
			black_box(buf.len())
		});
	}

	/// `FixedWidth::encode_region` writes fixed-width types directly into a stack
	/// slice with zero heap allocations.
	#[divan::bench]
	fn encode_bin_serialize_stack_region(bencher: Bencher) {
		let msg = fixed_message();
		let mut stack = [0u8; FixedMessage::WIRE_WIDTH.as_fixed().unwrap()];
		bencher.bench_local(|| {
			black_box(&msg)
				.encode_region(&mut stack)
				.expect("encode_region");
			black_box(stack[0])
		});
	}

	#[divan::bench]
	fn encode_bincode_fixed_stack_slice(bencher: Bencher) {
		let msg = fixed_message();
		let mut stack = [0u8; 64];
		bencher.bench_local(|| {
			let n = bincode::encode_into_slice(
				black_box(&msg),
				&mut stack,
				BINCODE_FIXED,
			)
			.expect("encode");
			black_box(n)
		});
	}

	#[divan::bench]
	fn encode_postcard_stack_slice(bencher: Bencher) {
		let msg = fixed_message();
		let mut stack = [0u8; 64];
		bencher.bench_local(|| {
			let used =
				postcard::to_slice(black_box(&msg), &mut stack).expect("encode");
			black_box(used.len())
		});
	}

	#[divan::bench]
	fn encode_bitcode_buffer(bencher: Bencher) {
		let msg = fixed_message();
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&msg);
		bencher.bench_local(|| black_box(buf.encode(black_box(&msg)).len()));
	}

	#[divan::bench]
	fn encode_rkyv_reused(bencher: Bencher) {
		let msg = fixed_message();
		let mut buf = rkyv::util::AlignedVec::with_capacity(64);
		let mut arena = rkyv::ser::allocator::Arena::new();
		rkyv_to_bytes_in(&msg, &mut buf, &mut arena);
		bencher.bench_local(|| {
			rkyv_to_bytes_in(black_box(&msg), &mut buf, &mut arena);
			black_box(buf.len())
		});
	}

	#[divan::bench]
	fn decode_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&fixed_message());
		bencher.bench_local(|| {
			from_bytes::<FixedMessage>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench]
	fn decode_bin_serialize_region(bencher: Bencher) {
		let bytes = to_bytes(&fixed_message());
		bencher.bench_local(|| {
			FixedMessage::decode_region(black_box(&bytes)).expect("decode_region")
		});
	}

	#[divan::bench]
	fn decode_bincode_fixed(bencher: Bencher) {
		let bytes =
			bincode::encode_to_vec(fixed_message(), BINCODE_FIXED).expect("encode");
		bencher.bench_local(|| {
			bincode::decode_from_slice::<FixedMessage, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
		});
	}

	#[divan::bench]
	fn decode_postcard(bencher: Bencher) {
		let bytes = postcard::to_stdvec(&fixed_message()).expect("encode");
		bencher.bench_local(|| {
			postcard::from_bytes::<FixedMessage>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench]
	fn decode_bitcode_buffer(bencher: Bencher) {
		let bytes = bitcode::encode(&fixed_message());
		let mut buf = bitcode::Buffer::new();
		bencher.bench_local(|| {
			buf.decode::<FixedMessage>(black_box(&bytes))
				.expect("decode")
		});
	}

	#[divan::bench]
	fn access_rkyv_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&fixed_message());
		bencher.bench_local(|| {
			let m = rkyv_access::<FixedMessage>(black_box(&bytes));
			black_box((m.id.to_native(), m.timestamp.to_native()))
		});
	}

	#[divan::bench]
	fn access_rkyv_unchecked(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&fixed_message());
		bencher.bench_local(|| {
			let m = rkyv_access_unchecked::<FixedMessage>(black_box(&bytes));
			black_box((m.id.to_native(), m.timestamp.to_native()))
		});
	}
}

// ---------------------------------------------------------------------------
// 2b. Cache-hierarchy scaling: L1 (4 KB) -> L2 (128 KB) -> DRAM (8 MiB)
//     Exposes ValidateFirst 2-pass decode AND FixedSequenceAlgorithm resize(0)
//     double-write vs Infallible POD & zerocopy ceiling!
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "cache_scaling_validate_first_fixed_message")]
mod cache_scaling_fixed_message {
	use super::*;

	const SIZES: [usize; 3] = [256, 8_192, 524_288];

	#[divan::bench(args = SIZES)]
	fn encode_bin_serialize_reused(bencher: Bencher, count: usize) {
		let data = fixed_messages(count);
		let logical_bytes = count * 17;
		let mut buf = Vec::with_capacity(to_bytes(&data).len());
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				data.serialize_into(&mut buf);
				black_box(buf.len())
			});
	}

	#[divan::bench(args = SIZES)]
	fn encode_bincode_fixed_slice(bencher: Bencher, count: usize) {
		let data = fixed_messages(count);
		let logical_bytes = count * 17;
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_FIXED)
				.expect("encode")
				.len()
		];
		bencher
			.counter(BytesCount::new(logical_bytes))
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

	#[divan::bench(args = SIZES)]
	fn encode_bitcode_buffer(bencher: Bencher, count: usize) {
		let data = fixed_messages(count);
		let logical_bytes = count * 17;
		let mut buf = bitcode::Buffer::new();
		let _ = buf.encode(&data);
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| black_box(buf.encode(black_box(&data)).len()));
	}

	#[divan::bench(args = SIZES)]
	fn encode_rkyv_reused(bencher: Bencher, count: usize) {
		let data = fixed_messages(count);
		let logical_bytes = count * 17;
		let mut buf =
			rkyv::util::AlignedVec::with_capacity(rkyv_to_bytes(&data).len());
		let mut arena = rkyv::ser::allocator::Arena::new();
		rkyv_to_bytes_in(&data, &mut buf, &mut arena);
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				rkyv_to_bytes_in(black_box(&data), &mut buf, &mut arena);
				black_box(buf.len())
			});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bin_serialize_two_pass(bencher: Bencher, count: usize) {
		let data = fixed_messages(count);
		let logical_bytes = count * 17;
		let bytes = to_bytes(&data);
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				from_bytes::<Vec<FixedMessage>>(black_box(&bytes)).expect("decode")
			});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bincode_fixed(bencher: Bencher, count: usize) {
		let data = fixed_messages(count);
		let logical_bytes = count * 17;
		let bytes = bincode::encode_to_vec(&data, BINCODE_FIXED).expect("encode");
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				bincode::decode_from_slice::<Vec<FixedMessage>, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.expect("decode")
				.0
			});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bitcode_buffer(bencher: Bencher, count: usize) {
		let data = fixed_messages(count);
		let logical_bytes = count * 17;
		let bytes = bitcode::encode(&data);
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<Vec<FixedMessage>>(&bytes).expect("decode");
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				buf.decode::<Vec<FixedMessage>>(black_box(&bytes))
					.expect("decode")
			});
	}

	#[divan::bench(args = SIZES)]
	fn access_rkyv_validated(bencher: Bencher, count: usize) {
		let data = fixed_messages(count);
		let logical_bytes = count * 17;
		let bytes = rkyv_to_bytes(&data);
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				black_box(rkyv_access::<Vec<FixedMessage>>(black_box(&bytes)).len())
			});
	}
}

#[divan::bench_group(name = "cache_scaling_infallible_pod_vs_zerocopy")]
mod cache_scaling_pod {
	use super::*;

	const SIZES: [usize; 3] = [256, 8_192, 524_288];

	#[divan::bench(args = SIZES)]
	fn encode_zerocopy_memcpy_ceiling(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let raw = data.as_slice().as_bytes();
		let mut buf = vec![0u8; raw.len()];
		bencher.counter(BytesCount::of_slice(raw)).bench_local(|| {
			buf.copy_from_slice(black_box(data.as_slice().as_bytes()));
			black_box(buf.len())
		});
	}

	#[divan::bench(args = SIZES)]
	fn encode_bin_serialize_reused(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let logical_bytes = count * std::mem::size_of::<PodMessage>();
		let mut buf = Vec::with_capacity(to_bytes(&data).len());
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				data.serialize_into(&mut buf);
				black_box(buf.len())
			});
	}

	#[divan::bench(args = SIZES)]
	fn encode_bincode_fixed_slice(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let logical_bytes = count * std::mem::size_of::<PodMessage>();
		let mut buf = vec![
			0u8;
			bincode::encode_to_vec(&data, BINCODE_FIXED)
				.expect("encode")
				.len()
		];
		bencher
			.counter(BytesCount::new(logical_bytes))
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

	#[divan::bench(args = SIZES)]
	fn encode_rkyv_reused(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let logical_bytes = count * std::mem::size_of::<PodMessage>();
		let mut buf =
			rkyv::util::AlignedVec::with_capacity(rkyv_to_bytes(&data).len());
		let mut arena = rkyv::ser::allocator::Arena::new();
		rkyv_to_bytes_in(&data, &mut buf, &mut arena);
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				rkyv_to_bytes_in(black_box(&data), &mut buf, &mut arena);
				black_box(buf.len())
			});
	}

	#[divan::bench(args = SIZES)]
	fn decode_zerocopy_view_zero_copy(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let bytes = data.as_slice().as_bytes().to_vec();
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				let view =
					<[PodMessage]>::ref_from_bytes(black_box(&bytes)).expect("pod");
				black_box(view.len())
			});
	}

	#[divan::bench(args = SIZES)]
	fn decode_zerocopy_to_vec_ceiling(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let bytes = data.as_slice().as_bytes().to_vec();
		bencher
			.counter(BytesCount::of_slice(&bytes))
			.bench_local(|| {
				<[PodMessage]>::ref_from_bytes(black_box(&bytes))
					.expect("pod")
					.to_vec()
			});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bin_serialize_infallible(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let logical_bytes = count * std::mem::size_of::<PodMessage>();
		let bytes = to_bytes(&data);
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				from_bytes::<Vec<PodMessage>>(black_box(&bytes)).expect("decode")
			});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bincode_fixed(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let logical_bytes = count * std::mem::size_of::<PodMessage>();
		let bytes = bincode::encode_to_vec(&data, BINCODE_FIXED).expect("encode");
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				bincode::decode_from_slice::<Vec<PodMessage>, _>(
					black_box(&bytes),
					BINCODE_FIXED,
				)
				.expect("decode")
				.0
			});
	}

	#[divan::bench(args = SIZES)]
	fn access_rkyv_validated(bencher: Bencher, count: usize) {
		let data = pod_messages(count);
		let logical_bytes = count * std::mem::size_of::<PodMessage>();
		let bytes = rkyv_to_bytes(&data);
		bencher
			.counter(BytesCount::new(logical_bytes))
			.bench_local(|| {
				black_box(rkyv_access::<Vec<PodMessage>>(black_box(&bytes)).len())
			});
	}
}

// ---------------------------------------------------------------------------
// 2c. > 1 MiB ScanningSequenceAlgorithm decode (`MAX_PREALLOC_BYTES` cliff)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "prealloc_1mib_cap_sparse_records")]
mod prealloc_cap {
	use super::*;

	// 4,096 SparseRecords ≈ 192 KB in memory (under 1 MiB cap -> 1 Vec alloc).
	// 65,536 SparseRecords ≈ 3.1 MiB in memory (exceeds 1 MiB cap -> reallocs).
	const SIZES: [usize; 2] = [4_096, 65_536];

	#[divan::bench(args = SIZES)]
	fn decode_bin_serialize(bencher: Bencher, count: usize) {
		let bytes = to_bytes(&sparse_records(count));
		bencher.counter(ItemsCount::new(count)).bench_local(|| {
			from_bytes::<Vec<SparseRecord>>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bincode_fixed(bencher: Bencher, count: usize) {
		let bytes = bincode::encode_to_vec(sparse_records(count), BINCODE_FIXED)
			.expect("encode");
		bencher.counter(ItemsCount::new(count)).bench_local(|| {
			bincode::decode_from_slice::<Vec<SparseRecord>, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
		});
	}

	#[divan::bench(args = SIZES)]
	fn decode_bitcode_buffer(bencher: Bencher, count: usize) {
		let bytes = bitcode::encode(&sparse_records(count));
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<Vec<SparseRecord>>(&bytes).expect("decode");
		bencher.counter(ItemsCount::new(count)).bench_local(|| {
			buf.decode::<Vec<SparseRecord>>(black_box(&bytes))
				.expect("decode")
		});
	}

	#[divan::bench(args = SIZES)]
	fn access_rkyv_validated(bencher: Bencher, count: usize) {
		let bytes = rkyv_to_bytes(&sparse_records(count));
		bencher.counter(ItemsCount::new(count)).bench_local(|| {
			black_box(rkyv_access::<Vec<SparseRecord>>(black_box(&bytes)).len())
		});
	}
}

// ---------------------------------------------------------------------------
// 2d. Raw primitive bulk arrays (tests PrimitiveSequenceAlgorithm flat_map
//     vs zerocopy memcpy, bincode, rkyv)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "bulk_primitive_arrays")]
mod bulk_primitives {
	use super::*;

	// Byte sizes: 4 KiB, 64 KiB, 4 MiB
	const BYTE_SIZES: [usize; 3] = [4_096, 65_536, 4_194_304];

	#[divan::bench(args = BYTE_SIZES)]
	fn u64_encode_bin_serialize(bencher: Bencher, byte_len: usize) {
		let data: Vec<u64> = (0..(byte_len / 8) as u64)
			.map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
			.collect();
		let mut buf = Vec::with_capacity(byte_len + 16);
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			data.serialize_into(&mut buf);
			black_box(buf.len())
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn u64_encode_bincode_fixed(bencher: Bencher, byte_len: usize) {
		let data: Vec<u64> = (0..(byte_len / 8) as u64)
			.map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
			.collect();
		let mut buf = vec![0u8; byte_len + 16];
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			black_box(
				bincode::encode_into_slice(black_box(&data), &mut buf, BINCODE_FIXED)
					.expect("encode"),
			)
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn u64_encode_zerocopy_memcpy(bencher: Bencher, byte_len: usize) {
		let data: Vec<u64> = (0..(byte_len / 8) as u64)
			.map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
			.collect();
		let mut buf = vec![0u8; byte_len];
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			buf.copy_from_slice(black_box(data.as_slice().as_bytes()));
			black_box(buf.len())
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn u64_decode_bin_serialize(bencher: Bencher, byte_len: usize) {
		let data: Vec<u64> = (0..(byte_len / 8) as u64)
			.map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
			.collect();
		let bytes = to_bytes(&data);
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			from_bytes::<Vec<u64>>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn u64_decode_bincode_fixed(bencher: Bencher, byte_len: usize) {
		let data: Vec<u64> = (0..(byte_len / 8) as u64)
			.map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
			.collect();
		let bytes = bincode::encode_to_vec(&data, BINCODE_FIXED).expect("encode");
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			bincode::decode_from_slice::<Vec<u64>, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn u64_access_rkyv_validated(bencher: Bencher, byte_len: usize) {
		let data: Vec<u64> = (0..(byte_len / 8) as u64)
			.map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
			.collect();
		let bytes = rkyv_to_bytes(&data);
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			black_box(rkyv_access::<Vec<u64>>(black_box(&bytes)).len())
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn f32_encode_bin_serialize(bencher: Bencher, byte_len: usize) {
		let mut rng = SplitMix64::new(0x0f32_0f32);
		let data: Vec<f32> = (0..(byte_len / 4)).map(|_| rng.next_f32()).collect();
		let mut buf = Vec::with_capacity(byte_len + 16);
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			data.serialize_into(&mut buf);
			black_box(buf.len())
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn f32_decode_bin_serialize(bencher: Bencher, byte_len: usize) {
		let mut rng = SplitMix64::new(0x0f32_0f32);
		let data: Vec<f32> = (0..(byte_len / 4)).map(|_| rng.next_f32()).collect();
		let bytes = to_bytes(&data);
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			from_bytes::<Vec<f32>>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn f32_decode_zerocopy_to_vec(bencher: Bencher, byte_len: usize) {
		let mut rng = SplitMix64::new(0x0f32_0f32);
		let data: Vec<f32> = (0..(byte_len / 4)).map(|_| rng.next_f32()).collect();
		let bytes = data.as_slice().as_bytes().to_vec();
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			<[f32]>::ref_from_bytes(black_box(&bytes))
				.expect("pod")
				.to_vec()
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn u8_decode_bin_serialize(bencher: Bencher, byte_len: usize) {
		let data: Vec<u8> = (0..byte_len).map(|i| (i & 0xff) as u8).collect();
		let bytes = to_bytes(&data);
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			from_bytes::<Vec<u8>>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench(args = BYTE_SIZES)]
	fn u8_access_rkyv_validated(bencher: Bencher, byte_len: usize) {
		let data: Vec<u8> = (0..byte_len).map(|i| (i & 0xff) as u8).collect();
		let bytes = rkyv_to_bytes(&data);
		bencher.counter(BytesCount::new(byte_len)).bench_local(|| {
			black_box(rkyv_access::<Vec<u8>>(black_box(&bytes)).len())
		});
	}
}
