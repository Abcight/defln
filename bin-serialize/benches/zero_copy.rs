//! Selective reads, zero-copy access, random collection indexing, map lookups
//! without full deserialization, and borrowed `&str`/`&[u8]` decoding.
//!
//! Designed to test both `bin-serialize`'s fixed-field direct accessor strength
//! AND its structural weaknesses against `rkyv` (zero-copy relative pointers)
//! and `postcard` (zero-alloc borrowed deserialization).

mod common;

use std::collections::{BTreeMap, HashMap};

use bin_serialize::{deserialize_vec_element, from_bytes, to_bytes};
use common::*;
use divan::{Bencher, black_box};

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
	let complex = complex_message();
	let late = late_tail_message();
	let wide = wide_struct();
	let frame = owned_log_frame();
	let hmap = string_map(4_096);
	let bmap = btree_map(4_096);

	verify_all_round_trip(&complex);
	verify_all_round_trip(&late);
	verify_all_round_trip(&wide);
	verify_all_round_trip(&frame);

	// Verify selective-read invariants before timing.
	let bs_late = to_bytes(&late);
	assert_eq!(
		LateTailMessage::deserialize_tail_tag(&bs_late).expect("tail_tag"),
		late.tail_tag
	);
	assert_eq!(
		LateTailMessage::deserialize_tail_checksum(&bs_late).expect("tail_checksum"),
		late.tail_checksum
	);
	let rk_late = rkyv_to_bytes(&late);
	assert_eq!(
		rkyv_access::<LateTailMessage>(&rk_late).tail_tag.as_str(),
		late.tail_tag
	);

	let rk_hmap = rkyv_to_bytes(&hmap);
	assert_eq!(
		rkyv_access::<HashMap<String, SparseRecord>>(&rk_hmap)
			.get("key-002048")
			.expect("key")
			.id
			.to_native(),
		2048
	);
	let rk_bmap = rkyv_to_bytes(&bmap);
	let target_bkey = rkyv::rend::u64_le::from_native(2048 * 7 + 3);
	assert_eq!(
		rkyv_access::<BTreeMap<u64, SparseRecord>>(&rk_bmap)
			.get(&target_bkey)
			.expect("bkey")
			.id
			.to_native(),
		2048
	);

	print_wire_sizes(
		"LateTailMessage (2048 SparseRecords + 256-entry HashMap)",
		&[
			("bin-serialize", bs_late.len()),
			("bitcode", bitcode::encode(&late).len()),
			(
				"bincode (fixed)",
				bincode::encode_to_vec(&late, BINCODE_FIXED)
					.expect("encode")
					.len(),
			),
			(
				"postcard",
				postcard::to_stdvec(&late).expect("encode").len(),
			),
			("rkyv", rk_late.len()),
		],
	);
	print_wire_sizes(
		"HashMap<String, SparseRecord> (4096 entries)",
		&[
			("bin-serialize", to_bytes(&hmap).len()),
			("bitcode", bitcode::encode(&hmap).len()),
			(
				"bincode (fixed)",
				bincode::encode_to_vec(&hmap, BINCODE_FIXED)
					.expect("encode")
					.len(),
			),
			(
				"postcard",
				postcard::to_stdvec(&hmap).expect("encode").len(),
			),
			("rkyv", rk_hmap.len()),
		],
	);

	divan::main();
}

// ---------------------------------------------------------------------------
// 1a. Top-level fixed field read (bin-serialize home turf, now fairly vs rkyv)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "selective_fixed_field")]
mod selective_fixed_field {
	use super::*;

	#[divan::bench]
	fn bin_serialize_accessor(bencher: Bencher) {
		let bytes = to_bytes(&complex_message());
		bencher.bench_local(|| {
			ComplexMessage::deserialize_interesting_value(black_box(&bytes))
				.expect("decode")
		});
	}

	#[divan::bench]
	fn rkyv_access_unchecked(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&complex_message());
		bencher.bench_local(|| {
			common::rkyv_access_unchecked::<ComplexMessage>(black_box(&bytes))
				.interesting_value
				.to_native()
		});
	}

	#[divan::bench]
	fn rkyv_access_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&complex_message());
		bencher.bench_local(|| {
			rkyv_access::<ComplexMessage>(black_box(&bytes))
				.interesting_value
				.to_native()
		});
	}

	#[divan::bench]
	fn bitcode_full_decode_buf(bencher: Bencher) {
		let bytes = bitcode::encode(&complex_message());
		let mut buf = bitcode::Buffer::new();
		bencher.bench_local(|| {
			buf.decode::<ComplexMessage>(black_box(&bytes))
				.expect("decode")
				.interesting_value
		});
	}

	#[divan::bench]
	fn bincode_fixed_full_decode(bencher: Bencher) {
		let bytes =
			bincode::encode_to_vec(complex_message(), BINCODE_FIXED).expect("encode");
		bencher.bench_local(|| {
			bincode::decode_from_slice::<ComplexMessage, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
			.interesting_value
		});
	}

	#[divan::bench]
	fn postcard_full_decode(bencher: Bencher) {
		let bytes = postcard::to_stdvec(&complex_message()).expect("encode");
		bencher.bench_local(|| {
			postcard::from_bytes::<ComplexMessage>(black_box(&bytes))
				.expect("decode")
				.interesting_value
		});
	}
}

// ---------------------------------------------------------------------------
// 1b. Late variable-width field read (Adversarial to bin-serialize!)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "selective_late_variable_field")]
mod selective_late_variable_field {
	use super::*;

	/// Fixed field declared AFTER huge variable fields: bin-serialize reorders
	/// it upfront, so this stays O(1).
	#[divan::bench]
	fn bin_serialize_reordered_fixed_tail_checksum(bencher: Bencher) {
		let bytes = to_bytes(&late_tail_message());
		bencher.bench_local(|| {
			LateTailMessage::deserialize_tail_checksum(black_box(&bytes))
				.expect("decode")
		});
	}

	/// Variable-width field declared AFTER `Vec<SparseRecord>` + `HashMap`:
	/// `bin-serialize` must scan all preceding variable fields via
	/// `skip` in O(N) AND heap-allocate the `String`.
	#[divan::bench]
	fn bin_serialize_accessor_tail_tag(bencher: Bencher) {
		let bytes = to_bytes(&late_tail_message());
		bencher.bench_local(|| {
			LateTailMessage::deserialize_tail_tag(black_box(&bytes)).expect("decode")
		});
	}

	/// Zero-copy trusted O(1) read of `&str` (0 allocs).
	#[divan::bench]
	fn rkyv_access_unchecked_tail_tag(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&late_tail_message());
		bencher.bench_local(|| {
			let tag = rkyv_access_unchecked::<LateTailMessage>(black_box(&bytes))
				.tail_tag
				.as_str();
			black_box(tag.len())
		});
	}

	/// Validated zero-copy read of `&str` (validates archive, 0 allocs).
	#[divan::bench]
	fn rkyv_access_validated_tail_tag(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&late_tail_message());
		bencher.bench_local(|| {
			let tag = rkyv_access::<LateTailMessage>(black_box(&bytes))
				.tail_tag
				.as_str();
			black_box(tag.len())
		});
	}

	#[divan::bench]
	fn bitcode_full_decode_buf(bencher: Bencher) {
		let bytes = bitcode::encode(&late_tail_message());
		let mut buf = bitcode::Buffer::new();
		bencher.bench_local(|| {
			buf.decode::<LateTailMessage>(black_box(&bytes))
				.expect("decode")
				.tail_tag
		});
	}

	#[divan::bench]
	fn bincode_fixed_full_decode(bencher: Bencher) {
		let bytes = bincode::encode_to_vec(late_tail_message(), BINCODE_FIXED)
			.expect("encode");
		bencher.bench_local(|| {
			bincode::decode_from_slice::<LateTailMessage, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
			.tail_tag
		});
	}
}

// ---------------------------------------------------------------------------
// 1c. Multi-field partial read (5 fields out of a 20-field struct)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "selective_multi_field_5_of_20")]
mod selective_multi_field {
	use super::*;

	#[divan::bench]
	fn bin_serialize_5_accessors(bencher: Bencher) {
		let bytes = to_bytes(&wide_struct());
		bencher.bench_local(|| {
			let f0 = WideStruct::deserialize_f0(black_box(&bytes)).expect("f0");
			let f9 = WideStruct::deserialize_f9(black_box(&bytes)).expect("f9");
			let s1 = WideStruct::deserialize_s1(black_box(&bytes)).expect("s1");
			let tail_a =
				WideStruct::deserialize_tail_a(black_box(&bytes)).expect("tail_a");
			let tail_b =
				WideStruct::deserialize_tail_b(black_box(&bytes)).expect("tail_b");
			(f0, f9, s1, tail_a, tail_b)
		});
	}

	#[divan::bench]
	fn bin_serialize_full_decode(bencher: Bencher) {
		let bytes = to_bytes(&wide_struct());
		bencher.bench_local(|| {
			let w = from_bytes::<WideStruct>(black_box(&bytes)).expect("decode");
			(w.f0, w.f9, w.s1, w.tail_a, w.tail_b)
		});
	}

	#[divan::bench]
	fn rkyv_access_validated_5_fields(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&wide_struct());
		bencher.bench_local(|| {
			let w = rkyv_access::<WideStruct>(black_box(&bytes));
			black_box((
				w.f0.to_native(),
				w.f9,
				w.s1.as_str().len(),
				w.tail_a.as_str().len(),
				w.tail_b.as_str().len(),
			))
		});
	}

	#[divan::bench]
	fn rkyv_access_unchecked_5_fields(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&wide_struct());
		bencher.bench_local(|| {
			let w = rkyv_access_unchecked::<WideStruct>(black_box(&bytes));
			black_box((
				w.f0.to_native(),
				w.f9,
				w.s1.as_str().len(),
				w.tail_a.as_str().len(),
				w.tail_b.as_str().len(),
			))
		});
	}
}

#[divan::bench(args = [0, 4096, 8191])]
fn scanning_boxed_u32_index(bencher: Bencher, index: usize) {
	let values: Vec<_> = (0..8192u32).map(Box::new).collect();
	let bytes = to_bytes(&values);
	bencher.bench_local(|| {
		deserialize_vec_element::<Box<u32>>(black_box(&bytes), index).expect("elem")
	});
}

// ---------------------------------------------------------------------------
// 1d. Random Vec element indexing (index N - 1)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "random_vec_index_last_of_4096")]
mod random_vec_index {
	use super::*;

	const LAST: usize = 4_095;

	#[divan::bench]
	fn fixed_struct_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&fixed_messages(4_096));
		bencher.bench_local(|| {
			deserialize_vec_element::<FixedMessage>(black_box(&bytes), LAST)
				.expect("elem")
		});
	}

	#[divan::bench]
	fn fixed_struct_rkyv_unchecked(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&fixed_messages(4_096));
		bencher.bench_local(|| {
			let elem =
				&rkyv_access_unchecked::<Vec<FixedMessage>>(black_box(&bytes))[LAST];
			black_box((elem.id.to_native(), elem.timestamp.to_native()))
		});
	}

	#[divan::bench]
	fn fixed_struct_rkyv_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&fixed_messages(4_096));
		bencher.bench_local(|| {
			let elem = &rkyv_access::<Vec<FixedMessage>>(black_box(&bytes))[LAST];
			black_box((elem.id.to_native(), elem.timestamp.to_native()))
		});
	}

	#[divan::bench]
	fn variable_struct_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&sparse_records(4_096));
		bencher.bench_local(|| {
			deserialize_vec_element::<SparseRecord>(black_box(&bytes), LAST)
				.expect("elem")
		});
	}

	#[divan::bench]
	fn variable_struct_rkyv_unchecked(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&sparse_records(4_096));
		bencher.bench_local(|| {
			let elem =
				&rkyv_access_unchecked::<Vec<SparseRecord>>(black_box(&bytes))[LAST];
			black_box(elem.id.to_native())
		});
	}

	#[divan::bench]
	fn variable_struct_rkyv_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&sparse_records(4_096));
		bencher.bench_local(|| {
			let elem = &rkyv_access::<Vec<SparseRecord>>(black_box(&bytes))[LAST];
			black_box(elem.id.to_native())
		});
	}

	#[divan::bench]
	fn vec_string_bin_serialize(bencher: Bencher) {
		let bytes = to_bytes(&short_strings(4_096));
		bencher.bench_local(|| {
			deserialize_vec_element::<String>(black_box(&bytes), LAST).expect("elem")
		});
	}

	#[divan::bench]
	fn vec_string_rkyv_unchecked(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&short_strings(4_096));
		bencher.bench_local(|| {
			let s = rkyv_access_unchecked::<Vec<String>>(black_box(&bytes))[LAST]
				.as_str();
			black_box(s.len())
		});
	}

	#[divan::bench]
	fn vec_string_rkyv_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&short_strings(4_096));
		bencher.bench_local(|| {
			let s = rkyv_access::<Vec<String>>(black_box(&bytes))[LAST].as_str();
			black_box(s.len())
		});
	}
}

// ---------------------------------------------------------------------------
// 1e. Map key lookup without full deserialization (rkyv killer feature!)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "map_lookup_1_key_of_4096")]
mod map_lookup {
	use super::*;

	#[divan::bench]
	fn hashmap_rkyv_unchecked_lookup(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&string_map(4_096));
		bencher.bench_local(|| {
			let map = rkyv_access_unchecked::<HashMap<String, SparseRecord>>(
				black_box(&bytes),
			);
			map.get(black_box("key-002048"))
				.expect("present")
				.id
				.to_native()
		});
	}

	#[divan::bench]
	fn hashmap_rkyv_validated_lookup(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&string_map(4_096));
		bencher.bench_local(|| {
			let map = rkyv_access::<HashMap<String, SparseRecord>>(black_box(&bytes));
			map.get(black_box("key-002048"))
				.expect("present")
				.id
				.to_native()
		});
	}

	#[divan::bench]
	fn hashmap_bin_serialize_full_decode_lookup(bencher: Bencher) {
		let bytes = to_bytes(&string_map(4_096));
		bencher.bench_local(|| {
			let map = from_bytes::<HashMap<String, SparseRecord>>(black_box(&bytes))
				.expect("decode");
			map.get(black_box("key-002048")).expect("present").id
		});
	}

	#[divan::bench]
	fn hashmap_bitcode_full_decode_lookup(bencher: Bencher) {
		let bytes = bitcode::encode(&string_map(4_096));
		let mut buf = bitcode::Buffer::new();
		bencher.bench_local(|| {
			let map = buf
				.decode::<HashMap<String, SparseRecord>>(black_box(&bytes))
				.expect("decode");
			map.get(black_box("key-002048")).expect("present").id
		});
	}

	#[divan::bench]
	fn hashmap_bincode_fixed_full_decode_lookup(bencher: Bencher) {
		let bytes =
			bincode::encode_to_vec(string_map(4_096), BINCODE_FIXED).expect("encode");
		bencher.bench_local(|| {
			let map = bincode::decode_from_slice::<HashMap<String, SparseRecord>, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0;
			map.get(black_box("key-002048")).expect("present").id
		});
	}

	#[divan::bench]
	fn btreemap_rkyv_unchecked_lookup(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&btree_map(4_096));
		let key = rkyv::rend::u64_le::from_native(2048 * 7 + 3);
		bencher.bench_local(|| {
			let map = rkyv_access_unchecked::<BTreeMap<u64, SparseRecord>>(
				black_box(&bytes),
			);
			map.get(black_box(&key)).expect("present").id.to_native()
		});
	}

	#[divan::bench]
	fn btreemap_rkyv_validated_lookup(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&btree_map(4_096));
		let key = rkyv::rend::u64_le::from_native(2048 * 7 + 3);
		bencher.bench_local(|| {
			let map = rkyv_access::<BTreeMap<u64, SparseRecord>>(black_box(&bytes));
			map.get(black_box(&key)).expect("present").id.to_native()
		});
	}

	#[divan::bench]
	fn btreemap_bin_serialize_full_decode_lookup(bencher: Bencher) {
		let bytes = to_bytes(&btree_map(4_096));
		let key = 2048 * 7 + 3;
		bencher.bench_local(|| {
			let map = from_bytes::<BTreeMap<u64, SparseRecord>>(black_box(&bytes))
				.expect("decode");
			map.get(black_box(&key)).expect("present").id
		});
	}
}

// ---------------------------------------------------------------------------
// 1f. Borrowed `&'de str` / `&'de [u8]` decode (postcard & rkyv 0-alloc)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "borrowed_log_frame_decode")]
mod borrowed_decode {
	use super::*;

	#[divan::bench]
	fn postcard_borrowed_zero_alloc(bencher: Bencher) {
		let owned = owned_log_frame();
		let borrowed = BorrowedLogFrame {
			timestamp_ns: owned.timestamp_ns,
			status: owned.status,
			method: &owned.method,
			path: &owned.path,
			user_agent: &owned.user_agent,
			body: &owned.body,
		};
		let bytes = postcard::to_stdvec(&borrowed).expect("encode");
		bencher.bench_local(|| {
			let decoded =
				postcard::from_bytes::<BorrowedLogFrame<'_>>(black_box(&bytes))
					.expect("decode");
			black_box((decoded.path.len(), decoded.body.len()))
		});
	}

	#[divan::bench]
	fn rkyv_access_unchecked_zero_alloc(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&owned_log_frame());
		bencher.bench_local(|| {
			let f = rkyv_access_unchecked::<OwnedLogFrame>(black_box(&bytes));
			black_box((f.path.as_str().len(), f.body.len()))
		});
	}

	#[divan::bench]
	fn rkyv_access_validated_zero_alloc(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&owned_log_frame());
		bencher.bench_local(|| {
			let f = rkyv_access::<OwnedLogFrame>(black_box(&bytes));
			black_box((f.path.as_str().len(), f.body.len()))
		});
	}

	#[divan::bench]
	fn bin_serialize_owned(bencher: Bencher) {
		let bytes = to_bytes(&owned_log_frame());
		bencher.bench_local(|| {
			from_bytes::<OwnedLogFrame>(black_box(&bytes)).expect("decode")
		});
	}

	/// `Cow<'a, str>` / `Cow<'a, [u8]>` in `bin-serialize` always returns
	/// `Cow::Owned`, allocating all 4 buffers anyway.
	#[divan::bench]
	fn bin_serialize_cow_still_allocates(bencher: Bencher) {
		let owned = owned_log_frame();
		let cow = CowLogFrame {
			timestamp_ns: owned.timestamp_ns,
			status: owned.status,
			method: std::borrow::Cow::Borrowed(&owned.method),
			path: std::borrow::Cow::Borrowed(&owned.path),
			user_agent: std::borrow::Cow::Borrowed(&owned.user_agent),
			body: std::borrow::Cow::Borrowed(&owned.body),
		};
		let bytes = to_bytes(&cow);
		bencher.bench_local(|| {
			from_bytes::<CowLogFrame<'static>>(black_box(&bytes)).expect("decode")
		});
	}

	#[divan::bench]
	fn bincode_fixed_owned(bencher: Bencher) {
		let bytes =
			bincode::encode_to_vec(owned_log_frame(), BINCODE_FIXED).expect("encode");
		bencher.bench_local(|| {
			bincode::decode_from_slice::<OwnedLogFrame, _>(
				black_box(&bytes),
				BINCODE_FIXED,
			)
			.expect("decode")
			.0
		});
	}
}

// ---------------------------------------------------------------------------
// 1g. Column partial deserialization (pro-columnar) vs single-row random access
//     (anti-columnar) on `Vec<WideStruct>` (1,024 rows x 20 fields)
// ---------------------------------------------------------------------------

#[divan::bench_group(name = "column_scan_vs_row_index_wide_1024")]
mod column_scan_vs_row_index {
	use super::*;

	/// Columnar partial deserialization: `WideStruct::deserialize_column_f0` reads only the
	/// contiguous `f0` column (8 KiB) without decoding the other 19 fields.
	#[divan::bench]
	fn sum_f0_bin_serialize_column_partial_deser(bencher: Bencher) {
		let bytes = to_bytes(&wide_structs(1_024));
		bencher.bench_local(|| {
			WideStruct::deserialize_column_f0(black_box(&bytes))
				.expect("column")
				.iter()
				.copied()
				.sum::<u64>()
		});
	}

	/// Baseline: summing `row.f0` via full decode.
	#[divan::bench]
	fn sum_f0_bin_serialize_full_decode(bencher: Bencher) {
		let bytes = to_bytes(&wide_structs(1_024));
		bencher.bench_local(|| {
			from_bytes::<Vec<WideStruct>>(black_box(&bytes))
				.expect("decode")
				.iter()
				.map(|row| row.f0)
				.sum::<u64>()
		});
	}

	#[divan::bench]
	fn sum_f0_rkyv_unchecked_aos_scan(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&wide_structs(1_024));
		bencher.bench_local(|| {
			common::rkyv_access_unchecked::<Vec<WideStruct>>(black_box(&bytes))
				.iter()
				.map(|row| row.f0.to_native())
				.sum::<u64>()
		});
	}

	#[divan::bench]
	fn sum_f0_rkyv_validated_aos_scan(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&wide_structs(1_024));
		bencher.bench_local(|| {
			rkyv_access::<Vec<WideStruct>>(black_box(&bytes))
				.iter()
				.map(|row| row.f0.to_native())
				.sum::<u64>()
		});
	}

	#[divan::bench]
	fn sum_f0_bitcode_full_decode_buf(bencher: Bencher) {
		let bytes = bitcode::encode(&wide_structs(1_024));
		let mut buf = bitcode::Buffer::new();
		let _ = buf.decode::<Vec<WideStruct>>(&bytes).expect("decode");
		bencher.bench_local(|| {
			buf.decode::<Vec<WideStruct>>(black_box(&bytes))
				.expect("decode")
				.iter()
				.map(|row| row.f0)
				.sum::<u64>()
		});
	}

	/// Single-row random access (index 512 of 1,024) on a 20-field struct:
	/// row-oriented `rkyv` hits 1 contiguous struct, while columnar scatters
	/// across 20 distant columns.
	#[divan::bench]
	fn row_512_bin_serialize_vec_element(bencher: Bencher) {
		let bytes = to_bytes(&wide_structs(1_024));
		bencher.bench_local(|| {
			deserialize_vec_element::<WideStruct>(black_box(&bytes), 512)
				.expect("elem")
		});
	}

	#[divan::bench]
	fn row_512_rkyv_unchecked(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&wide_structs(1_024));
		bencher.bench_local(|| {
			let row =
				&common::rkyv_access_unchecked::<Vec<WideStruct>>(black_box(&bytes))
					[512];
			black_box((row.f0.to_native(), row.tail_b.as_str().len()))
		});
	}

	#[divan::bench]
	fn row_512_rkyv_validated(bencher: Bencher) {
		let bytes = rkyv_to_bytes(&wide_structs(1_024));
		bencher.bench_local(|| {
			let row = &rkyv_access::<Vec<WideStruct>>(black_box(&bytes))[512];
			black_box((row.f0.to_native(), row.tail_b.as_str().len()))
		});
	}
}
