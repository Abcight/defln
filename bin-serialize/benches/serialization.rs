use std::hint::black_box;
use std::time::Instant;

use bin_serialize::{BinSerialize, from_bytes, to_bytes};
use serde::{Deserialize, Serialize};

const BINC_CONFIG: bincode::config::Configuration = bincode::config::standard();
const FULL_ITERATIONS: usize = 100_000;
const SELECTIVE_ITERATIONS: usize = 10_000_000;

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	Serialize,
	Deserialize,
	bitcode::Encode,
	bitcode::Decode,
)]
#[bin_serialize(fixed)]
struct FixedMessage {
	id: u32,
	timestamp: u64,
	value: f32,
	enabled: bool,
}

#[derive(
	Debug,
	Clone,
	PartialEq,
	BinSerialize,
	Serialize,
	Deserialize,
	bitcode::Encode,
	bitcode::Decode,
)]
struct ComplexMessage {
	id: u64,
	name: String,
	samples: Vec<u16>,
	interesting_value: u32,
	enabled: bool,
}

#[derive(Debug, Clone, PartialEq, BinSerialize, bitcode::Encode, bitcode::Decode)]
#[bin_serialize(fixed)]
struct BoolFlags {
	flags: [bool; 16],
}

#[derive(Debug, Clone, PartialEq, BinSerialize, bitcode::Encode, bitcode::Decode)]
#[bin_serialize(fixed)]
struct SmallCounters {
	user_id: u32,
	sequence: u64,
	retries: u16,
	status: u8,
}

#[derive(Debug, Clone, PartialEq, BinSerialize, bitcode::Encode, bitcode::Decode)]
struct SparseRecord {
	id: u32,
	owner: Option<u32>,
	note: Option<String>,
	checksum: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, BinSerialize, bitcode::Encode, bitcode::Decode)]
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

fn complex_message() -> ComplexMessage {
	ComplexMessage {
		id: 7,
		name: String::from("terrain-chunk-17"),
		samples: (0..1_024).map(|value| value % 251).collect(),
		interesting_value: 42,
		enabled: true,
	}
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

fn long_ascii_strings() -> Vec<String> {
	let payload = "abcdefghijklmnopqrstuvwxyz0123456789".repeat(16);
	(0..256)
		.map(|index| format!("{index:04}-{payload}"))
		.collect()
}

fn short_strings() -> Vec<String> {
	(0..4_096)
		.map(|index| {
			String::from(["eu-west", "us-east", "ap-south"][index as usize % 3])
		})
		.collect()
}

fn long_utf8_strings() -> Vec<String> {
	let payload = "Zażółć gęślą jaźń — Καλημέρα κόσμε — こんにちは世界".repeat(8);
	(0..256)
		.map(|index| format!("{index:04}-{payload}"))
		.collect()
}

fn is_bench_mode() -> bool {
	std::env::args().any(|arg| arg == "--bench")
}

fn measure<T>(name: &str, iterations: usize, mut operation: impl FnMut() -> T) {
	let iterations = if is_bench_mode() { iterations } else { 1 };
	let started = Instant::now();
	for _ in 0..iterations {
		black_box(operation());
	}
	let nanoseconds_per_operation =
		started.elapsed().as_nanos() as f64 / iterations as f64;
	println!("{name:<42} {nanoseconds_per_operation:>10.2} ns/op");
}

fn compare_bitcode<T>(name: &str, values: &Vec<T>, iterations: usize)
where
	Vec<T>: BinSerialize<DeserTarget = Vec<T>> + bitcode::Encode,
	for<'a> Vec<T>: bitcode::Decode<'a>,
{
	let bin_serialize = to_bytes(values);
	let bitcode = bitcode::encode(values);
	println!(
		"\n{name}: bin-serialize={} bytes, bitcode={} bytes",
		bin_serialize.len(),
		bitcode.len(),
	);
	measure("bin-serialize encode", iterations, || {
		to_bytes(black_box(values))
	});
	measure("bitcode encode", iterations, || {
		bitcode::encode(black_box(values))
	});
	measure("bin-serialize decode", iterations, || {
		from_bytes::<Vec<T>>(black_box(&bin_serialize)).expect("decode")
	});
	measure("bitcode decode", iterations, || {
		bitcode::decode::<Vec<T>>(black_box(&bitcode)).expect("decode")
	});
}

fn main() {
	let fixed_messages = fixed_messages();
	let bin_serialize_fixed = to_bytes(&fixed_messages);
	let bitcode_fixed = bitcode::encode(&fixed_messages);
	let bincode_fixed =
		bincode::serde::encode_to_vec(&fixed_messages, BINC_CONFIG).expect("encode");

	println!("full encode/decode: 256 fixed messages");
	println!(
		"encoded bytes: bin-serialize={}, bitcode={}, serde+bincode={}",
		bin_serialize_fixed.len(),
		bitcode_fixed.len(),
		bincode_fixed.len(),
	);
	measure("bin-serialize encode", FULL_ITERATIONS, || {
		to_bytes(black_box(&fixed_messages))
	});
	measure("bitcode encode", FULL_ITERATIONS, || {
		bitcode::encode(black_box(&fixed_messages))
	});
	measure("serde+bincode encode", FULL_ITERATIONS, || {
		bincode::serde::encode_to_vec(black_box(&fixed_messages), BINC_CONFIG)
			.expect("encode")
	});

	let mut bin_serialize_buffer = Vec::new();
	let mut bitcode_buffer = bitcode::Buffer::new();
	let mut bincode_buffer = Vec::new();
	fixed_messages.serialize_into(&mut bin_serialize_buffer);
	bitcode_buffer.encode(&fixed_messages);
	bincode::serde::encode_into_std_write(
		&fixed_messages,
		&mut bincode_buffer,
		BINC_CONFIG,
	)
	.expect("encode");

	println!("\nreused output buffer: 256 fixed messages");
	measure("bin-serialize encode", FULL_ITERATIONS, || {
		fixed_messages.serialize_into(&mut bin_serialize_buffer);
		black_box(bin_serialize_buffer.as_slice());
	});
	measure("bitcode encode", FULL_ITERATIONS, || {
		black_box(bitcode_buffer.encode(&fixed_messages));
	});
	measure("serde+bincode encode", FULL_ITERATIONS, || {
		bincode_buffer.clear();
		bincode::serde::encode_into_std_write(
			&fixed_messages,
			&mut bincode_buffer,
			BINC_CONFIG,
		)
		.expect("encode");
		black_box(bincode_buffer.as_slice());
	});
	measure("bin-serialize decode", FULL_ITERATIONS, || {
		from_bytes::<Vec<FixedMessage>>(black_box(&bin_serialize_fixed))
			.expect("decode")
	});
	measure("bitcode decode", FULL_ITERATIONS, || {
		bitcode::decode::<Vec<FixedMessage>>(black_box(&bitcode_fixed))
			.expect("decode")
	});
	measure("serde+bincode decode", FULL_ITERATIONS, || {
		bincode::serde::decode_from_slice::<Vec<FixedMessage>, _>(
			black_box(&bincode_fixed),
			BINC_CONFIG,
		)
		.expect("decode")
		.0
	});

	let complex_message = complex_message();
	let bin_serialize_complex = to_bytes(&complex_message);
	let bitcode_complex = bitcode::encode(&complex_message);
	let bincode_complex =
		bincode::serde::encode_to_vec(&complex_message, BINC_CONFIG).expect("encode");

	println!("\nselective read: ComplexMessage::interesting_value");
	measure("bin-serialize direct field", SELECTIVE_ITERATIONS, || {
		ComplexMessage::deserialize_interesting_value(black_box(
			&bin_serialize_complex,
		))
		.expect("decode")
	});
	measure("bitcode full decode", SELECTIVE_ITERATIONS, || {
		bitcode::decode::<ComplexMessage>(black_box(&bitcode_complex))
			.expect("decode")
			.interesting_value
	});
	measure("serde+bincode full decode", SELECTIVE_ITERATIONS, || {
		bincode::serde::decode_from_slice::<ComplexMessage, _>(
			black_box(&bincode_complex),
			BINC_CONFIG,
		)
		.expect("decode")
		.0
		.interesting_value
	});

	compare_bitcode("boolean-heavy rows", &bool_flags(), 5_000);
	compare_bitcode("small integer counters", &small_counters(), 5_000);
	compare_bitcode("sparse optional fields", &sparse_records(), 5_000);
	compare_bitcode("repeated strings", &repeated_strings(), 5_000);
	compare_bitcode("short string vector", &short_strings(), 5_000);
	compare_bitcode("long ASCII strings", &long_ascii_strings(), 2_000);
	compare_bitcode("long UTF-8 strings", &long_utf8_strings(), 2_000);
}
