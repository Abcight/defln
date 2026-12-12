use std::hint::black_box;

use bin_serialize::{BinSerialize, from_bytes, to_bytes};

const ENCODE_ITERATIONS: usize = 1_000_000;
const DECODE_ITERATIONS: usize = 500_000;
const PARTIAL_ITERATIONS: usize = 1_000_000;
const PARTIAL_BATCH_SIZE: usize = 128;

#[derive(BinSerialize)]
#[bin_serialize(fixed)]
struct FixedMessage {
	id: u32,
	timestamp: u64,
	value: f32,
	enabled: bool,
}

#[derive(BinSerialize)]
#[bin_serialize(fixed)]
struct BoolFlags {
	flags: [bool; 16],
}

#[derive(BinSerialize)]
#[bin_serialize(fixed)]
struct SmallCounters {
	user_id: u32,
	sequence: u64,
	retries: u16,
	status: u8,
}

#[derive(BinSerialize)]
struct SparseRecord {
	id: u32,
	owner: Option<u32>,
	note: Option<String>,
	checksum: Option<u64>,
}

#[derive(BinSerialize)]
struct RepeatedStrings {
	region: String,
	kind: String,
	value: u32,
}

fn fixed_messages() -> Vec<FixedMessage> {
	(0..256)
		.map(|index| FixedMessage {
			id: index,
			timestamp: 1_700_000_000 + u64::from(index),
			value: index as f32 * 0.5,
			enabled: index % 2 == 0,
		})
		.collect()
}

fn bool_flags() -> Vec<BoolFlags> {
	(0..4_096)
		.map(|index| BoolFlags {
			flags: std::array::from_fn(|bit| (index >> (bit % 8)) & 1 == 1),
		})
		.collect()
}

fn small_counters() -> Vec<SmallCounters> {
	(0..4_096)
		.map(|index| SmallCounters {
			user_id: index % 127,
			sequence: 1_000 + u64::from(index % 64),
			retries: (index % 4) as u16,
			status: (index % 3) as u8,
		})
		.collect()
}

fn sparse_records() -> Vec<SparseRecord> {
	(0..4_096)
		.map(|index| SparseRecord {
			id: index,
			owner: (index % 16 == 0).then_some(index % 127),
			note: (index % 64 == 0).then(|| format!("event-{index}")),
			checksum: (index % 32 == 0).then_some(u64::from(index) * 17),
		})
		.collect()
}

fn repeated_strings() -> Vec<RepeatedStrings> {
	(0..4_096)
		.map(|index| RepeatedStrings {
			region: String::from(
				["eu-west", "us-east", "ap-south"][index as usize % 3],
			),
			kind: String::from(
				["combat", "trade", "crafting", "travel"][index as usize % 4],
			),
			value: index % 31,
		})
		.collect()
}

fn profile_encode<T: BinSerialize>(values: &Vec<T>, iterations: usize) {
	let mut buffer = Vec::new();
	for _ in 0..iterations {
		values.serialize_into(&mut buffer).expect("encode");
		black_box(buffer.as_slice());
	}
}

fn profile_decode<T: BinSerialize<DeserTarget = T>>(
	values: &Vec<T>,
	iterations: usize,
) {
	let bytes = to_bytes(values).expect("encode");
	for _ in 0..iterations {
		black_box(from_bytes::<Vec<T>>(&bytes).expect("decode"));
	}
}

fn main() {
	let workload = std::env::args()
		.nth(1)
		.unwrap_or_else(|| String::from("encode"));
	let messages = fixed_messages();

	match workload.as_str() {
		"encode" => {
			let mut buffer = Vec::new();
			for _ in 0..ENCODE_ITERATIONS {
				messages.serialize_into(&mut buffer).expect("encode");
				black_box(buffer.as_slice());
			}
		}
		"decode" => {
			let bytes = to_bytes(&messages).expect("encode");
			for _ in 0..DECODE_ITERATIONS {
				black_box(from_bytes::<Vec<FixedMessage>>(&bytes).expect("decode"));
			}
		}
		"partial" => {
			let bytes = black_box(to_bytes(&messages[0]).expect("encode"));
			let mut values = 0;
			for _ in 0..PARTIAL_ITERATIONS {
				for _ in 0..PARTIAL_BATCH_SIZE {
					values ^= FixedMessage::deserialize_value(&bytes)
						.expect("decode")
						.to_bits();
				}
			}
			black_box(values);
		}
		"bool-encode" => profile_encode(&bool_flags(), 100_000),
		"bool-decode" => profile_decode(&bool_flags(), 100_000),
		"small-encode" => profile_encode(&small_counters(), 100_000),
		"small-decode" => profile_decode(&small_counters(), 100_000),
		"sparse-encode" => profile_encode(&sparse_records(), 100_000),
		"sparse-decode" => profile_decode(&sparse_records(), 100_000),
		"strings-encode" => profile_encode(&repeated_strings(), 10_000),
		"strings-decode" => profile_decode(&repeated_strings(), 10_000),
		_ => panic!(
			"expected encode, decode, partial, bool-encode, bool-decode, small-encode, \
			small-decode, sparse-encode, sparse-decode, strings-encode, or strings-decode"
		),
	}
}
