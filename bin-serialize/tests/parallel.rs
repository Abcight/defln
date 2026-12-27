//! Parallel struct/column decoding and async range decoding (`#[bin_serialize(par)]`,
//! `from_bytes_par`, and `spawn_deserialize_range`).

#![deny(warnings)]
#![forbid(unsafe_code)]

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU64;
use std::rc::Rc;

use bin_serialize::{
	BinError, BinReader, BinSerialize, DecodeOptions, deserialize_vec_element,
	from_bytes, from_bytes_par, from_bytes_par_with, to_bytes,
};

fn decode_with_2_threads<T: BinSerialize<DeserTarget = T> + Send>(
	bytes: &[u8],
) -> Vec<T> {
	let decode = || Vec::<T>::from_bytes_par(bytes).unwrap();
	#[cfg(feature = "parallel")]
	return rayon::ThreadPoolBuilder::new()
		.num_threads(2)
		.build()
		.unwrap()
		.install(decode);
	#[cfg(not(feature = "parallel"))]
	decode()
}

#[test]
fn par_structs_nested_reordered_tiny_fixed_and_error_propagation() {
	#[derive(Debug, Clone, PartialEq, Eq, Default)]
	struct NotSerializable(u32);

	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct ReorderedWithSkip {
		name: String,
		id: u32,
		#[bin_serialize(skip)]
		transient: Option<NotSerializable>,
		tag: u16,
		notes: Vec<String>,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct TupleReorderedWithSkip(
		String,
		u32,
		#[bin_serialize(skip)] Option<NotSerializable>,
		u16,
	);
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct InnerPar {
		a: Vec<String>,
		b: Result<u64, String>,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct OuterPar {
		id: NonZeroU64,
		inner: InnerPar,
		tags: Vec<String>,
		addr: SocketAddr,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(fixed, par)]
	struct AllTinyFixedPar {
		a: u32,
		b: u64,
		c: bool,
	}
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct GenericParRow<T> {
		head: u32,
		payload: T,
	}

	let reordered = ReorderedWithSkip {
		name: String::from("alpha"),
		id: 42,
		transient: Some(NotSerializable(1)),
		tag: 9,
		notes: vec![String::from("one"), String::from("two")],
	};
	let expected = ReorderedWithSkip {
		transient: None,
		..reordered.clone()
	};
	let rbytes = to_bytes(&reordered);
	assert_eq!(
		from_bytes::<ReorderedWithSkip>(&rbytes),
		Ok(expected.clone())
	);
	assert_eq!(from_bytes_par::<ReorderedWithSkip>(&rbytes), Ok(expected));
	assert_eq!(ReorderedWithSkip::deserialize_tag(&rbytes), Ok(9));

	let tup = TupleReorderedWithSkip(
		String::from("hello"),
		77,
		Some(NotSerializable(2)),
		12,
	);
	assert_eq!(
		from_bytes_par::<TupleReorderedWithSkip>(&to_bytes(&tup)),
		Ok(TupleReorderedWithSkip(String::from("hello"), 77, None, 12))
	);

	let outer = OuterPar {
		id: NonZeroU64::new(7).unwrap(),
		inner: InnerPar {
			a: vec![String::from("one"), String::from("two")],
			b: Ok(1234),
		},
		tags: vec![String::from("x"), String::from("y")],
		addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9000)),
	};
	let obytes = to_bytes(&outer);
	assert_eq!(from_bytes_par::<OuterPar>(&obytes), Ok(outer));
	let mut bad = obytes.clone();
	bad[..8].fill(0);
	assert!(matches!(
		from_bytes_par::<OuterPar>(&bad),
		Err(BinError::InvalidValue { type_name, .. })
			if type_name == std::any::type_name::<NonZeroU64>()
	));
	let mut trailing = obytes;
	trailing.push(0xff);
	assert_eq!(
		from_bytes_par::<OuterPar>(&trailing),
		Err(BinError::TrailingBytes(1))
	);

	let tiny = AllTinyFixedPar {
		a: 10,
		b: 20,
		c: true,
	};
	let mut tiny_bytes = to_bytes(&tiny);
	assert_eq!(from_bytes_par::<AllTinyFixedPar>(&tiny_bytes), Ok(tiny));
	*tiny_bytes.last_mut().unwrap() = 2;
	assert_eq!(
		from_bytes_par::<AllTinyFixedPar>(&tiny_bytes),
		Err(BinError::InvalidBool(2))
	);

	let grows = vec![
		GenericParRow {
			head: 1,
			payload: String::from("gen-a"),
		},
		GenericParRow {
			head: 2,
			payload: String::from("gen-b"),
		},
	];
	assert_eq!(
		from_bytes_par::<Vec<GenericParRow<String>>>(&to_bytes(&grows)),
		Ok(grows)
	);
}

#[test]
fn par_column_cursors_chunk_splitting_and_utf8_propagation() {
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum TwoWayUnit {
		Off,
		On,
	}
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	enum FiveWayUnit {
		A,
		B,
		C,
		D,
		E,
	}
	#[derive(Debug, Clone, Copy, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(fixed)]
	struct InnerFixed {
		a: u16,
		b: u8,
	}
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParFullCursorRow {
		id: u64,
		flag: bool,
		opt_bool: Option<bool>,
		opt_opt: Option<Option<u32>>,
		opt_text: Option<String>,
		text: String,
		bits: Vec<bool>,
		tags: Vec<String>,
		res: Result<String, u32>,
		two_way: TwoWayUnit,
		five_way: FiveWayUnit,
		nested: InnerFixed,
	}

	// >128 KiB payload with partial final chunk and unaligned nested bitmaps/length
	// tables.
	let rows: Vec<ParFullCursorRow> = (0..1_537usize)
		.map(|i| {
			let text = match i % 4 {
				0 => String::new(),
				1 => format!("short-{i}"),
				2 => format!("payload-{i:04}-{}", "x".repeat(64 + (i % 37))),
				_ => format!("utf8-{i:04}-{}", "🦀🚀".repeat(12 + (i % 5))),
			};
			ParFullCursorRow {
				id: i as u64 * 13 + 7,
				flag: i % 3 == 0,
				opt_bool: match i % 5 {
					0 => None,
					1 | 2 => Some(true),
					_ => Some(false),
				},
				opt_opt: match i % 7 {
					0 => None,
					1 | 2 => Some(None),
					_ => Some(Some(i as u32 * 11)),
				},
				opt_text: (i % 3 != 0)
					.then(|| format!("opt-text-{i:04}-{}", "a".repeat(20))),
				text,
				bits: (0..(i % 13)).map(|b| ((i + b) & 1) == 1).collect(),
				tags: match i {
					511 => vec![format!("left-{i}"); 32],
					512 => Vec::new(),
					513 => vec!["right".repeat(400)],
					_ => (0..(i % 4))
						.map(|t| format!("tag-{i}-{t}-{}", "z".repeat(8 + t * 5)))
						.collect(),
				},
				res: if i % 4 == 0 {
					Err(i as u32)
				} else {
					Ok(format!("ok-{i:04}-{}", "k".repeat(18)))
				},
				two_way: if (i & 1) == 0 {
					TwoWayUnit::Off
				} else {
					TwoWayUnit::On
				},
				five_way: match i % 5 {
					0 => FiveWayUnit::A,
					1 => FiveWayUnit::B,
					2 => FiveWayUnit::C,
					3 => FiveWayUnit::D,
					_ => FiveWayUnit::E,
				},
				nested: InnerFixed {
					a: (i * 3) as u16,
					b: (i % 251) as u8,
				},
			}
		})
		.collect();

	let encoded = to_bytes(&rows);
	assert!(encoded.len() > 128 * 1024);
	assert_eq!(decode_with_2_threads::<ParFullCursorRow>(&encoded), rows);
	for idx in [0, 7, 63, 511, 512, 513, 1_536] {
		assert_eq!(
			deserialize_vec_element::<ParFullCursorRow>(&encoded, idx).as_ref(),
			Ok(&rows[idx])
		);
	}

	// Corrupt UTF-8 in a later chunk propagates InvalidUtf8 in both seq and par
	// decode.
	let needle = b"payload-1202-";
	let pos = encoded
		.windows(needle.len())
		.position(|w| w == needle)
		.unwrap();
	let mut corrupt = encoded;
	corrupt[pos + needle.len()] = 0xFF;
	assert_eq!(
		from_bytes::<Vec<ParFullCursorRow>>(&corrupt),
		Err(BinError::InvalidUtf8)
	);
	assert_eq!(
		from_bytes_par::<Vec<ParFullCursorRow>>(&corrupt),
		Err(BinError::InvalidUtf8)
	);

	// Parallel rows with !Send skipped fields reconstruct safely on caller thread.
	#[derive(Debug, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParSkippedLargeRow {
		id: u64,
		body: String,
		#[bin_serialize(skip)]
		local: Rc<u32>,
	}
	let skipped_rows: Vec<_> = (0..1_200usize)
		.map(|i| ParSkippedLargeRow {
			id: i as u64,
			body: format!("body-{i:04}-{}", "m".repeat(120)),
			local: Rc::new(0),
		})
		.collect();
	let skipped_bytes = to_bytes(&skipped_rows);
	assert!(skipped_bytes.len() > 128 * 1024);
	assert_eq!(
		from_bytes_par::<Vec<ParSkippedLargeRow>>(&skipped_bytes),
		Ok(skipped_rows)
	);

	// Wrapped string columns (Option, Result, Vec) decode in parallel and propagate
	// UTF-8 errors.
	let opt: Vec<Option<String>> = (0..2_048)
		.map(|i| (i % 5 != 0).then(|| format!("opt-{i:04}-{}", "x".repeat(80))))
		.collect();
	let opt_bytes = opt.to_bytes();
	assert_eq!(from_bytes_par::<Vec<Option<String>>>(&opt_bytes), Ok(opt));
	let mut bad = opt_bytes;
	*bad.last_mut().unwrap() = 0xff;
	assert_eq!(
		from_bytes_par::<Vec<Option<String>>>(&bad),
		Err(BinError::InvalidUtf8)
	);

	let res: Vec<Result<String, String>> = (0..2_048)
		.map(|i| {
			if i % 3 == 0 {
				Err(format!("err-{i:04}-{}", "e".repeat(80)))
			} else {
				Ok(format!("ok-{i:04}-{}", "o".repeat(80)))
			}
		})
		.collect();
	assert_eq!(
		from_bytes_par::<Vec<Result<String, String>>>(&res.to_bytes()),
		Ok(res)
	);

	let nested: Vec<Vec<String>> = (0..1_024)
		.map(|i| {
			if i % 7 != 0 {
				vec![format!("a-{i:04}-{}", "a".repeat(120))]
			} else {
				Vec::new()
			}
		})
		.collect();
	assert_eq!(
		from_bytes_par::<Vec<Vec<String>>>(&nested.to_bytes()),
		Ok(nested)
	);
}

#[test]
fn shared_memory_budget_across_parallel_fields_chunks_and_repeated_reads() {
	#[derive(Debug, PartialEq, BinSerialize)]
	#[bin_serialize(par)]
	struct Record {
		first: String,
		second: Vec<u8>,
	}
	let budget = |n| DecodeOptions::DEFAULT.with_max_memory_bytes(n);
	let record = Record {
		first: "hello".into(),
		second: vec![0; 7],
	};
	let bytes = record.to_bytes();
	assert_eq!(
		from_bytes_par_with::<Record>(&bytes, budget(11)),
		Err(BinError::MemoryLimitExceeded)
	);
	assert_eq!(
		from_bytes_par_with::<Record>(&bytes, budget(12)),
		Ok(record)
	);

	// Reusing a BinReader accumulates charges across seq and par reads.
	let stream = [bytes.as_slice(), bytes.as_slice()].concat();
	let mut reader = BinReader::with_options(&stream, budget(23));
	reader.read::<Record>().unwrap();
	assert_eq!(
		reader.read_par::<Record>(),
		Err(BinError::MemoryLimitExceeded)
	);
	let mut reader = BinReader::with_options(&stream, budget(12));
	reader.read_par::<Record>().unwrap();
	assert_eq!(reader.read::<Record>(), Err(BinError::MemoryLimitExceeded));

	// Below the parallel threshold (or without `parallel`), a #[bin_serialize(par)]
	// struct with skipped fields uses a single output allocation.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct ParWithSkipBudget {
		a: u64,
		b: u64,
		#[bin_serialize(skip)]
		cached: u64,
	}
	let skip_rows: Vec<_> = (0..16u64)
		.map(|i| ParWithSkipBudget {
			a: i,
			b: i + 1,
			cached: 0,
		})
		.collect();
	let skip_wire = skip_rows.to_bytes();
	let exact_skip_budget =
		skip_rows.len() * std::mem::size_of::<ParWithSkipBudget>();
	assert_eq!(
		from_bytes_par_with::<Vec<ParWithSkipBudget>>(
			&skip_wire,
			budget(exact_skip_budget),
		),
		Ok(skip_rows)
	);

	// Single-field structs wrapping parallel-capable columns decode cleanly and
	// share the reader's memory budget.
	#[derive(Debug, Clone, PartialEq, Eq, BinSerialize)]
	#[bin_serialize(par)]
	struct SingleFieldParStrings {
		text: String,
	}
	let single_rows: Vec<_> = (0..1024)
		.map(|i| SingleFieldParStrings {
			text: format!("row-{i:04}-{}", "x".repeat(160)),
		})
		.collect();
	let single_wire = single_rows.to_bytes();
	assert_eq!(
		from_bytes_par::<Vec<SingleFieldParStrings>>(&single_wire),
		Ok(single_rows)
	);
	assert_eq!(
		from_bytes_par_with::<Vec<SingleFieldParStrings>>(&single_wire, budget(64)),
		Err(BinError::MemoryLimitExceeded)
	);

	#[cfg(feature = "parallel")]
	{
		let pool = rayon::ThreadPoolBuilder::new()
			.num_threads(2)
			.build()
			.unwrap();
		let str_rows = vec!["a".repeat(256); 1024];
		let str_wire = str_rows.to_bytes();
		let tight = budget(str_rows.len() * 256);
		pool.install(|| {
			assert_eq!(
				Vec::<String>::from_bytes_par_with(&str_wire, tight),
				Err(BinError::MemoryLimitExceeded)
			);
			assert_eq!(Vec::<String>::from_bytes_par(&str_wire).unwrap(), str_rows);
		});

		let rec_rows: Vec<_> = (0..1024)
			.map(|i| Record {
				first: String::new(),
				second: vec![i as u8; 256],
			})
			.collect();
		let rec_wire = rec_rows.to_bytes();
		let half_plus = budget(rec_rows.len() * 256 - 1);
		pool.install(|| {
			assert_eq!(
				Vec::<Record>::from_bytes_par_with(&rec_wire, half_plus),
				Err(BinError::MemoryLimitExceeded)
			);
			assert_eq!(Vec::<Record>::from_bytes_par(&rec_wire).unwrap(), rec_rows);
		});
	}
}

#[cfg(feature = "parallel")]
#[test]
fn spawn_deserialize_range_wait_try_take_options_errors_and_no_deadlock() {
	use std::sync::{Arc, mpsc};
	use std::time::Duration;

	use bin_serialize::{spawn_deserialize_range, spawn_deserialize_range_with};

	let payload = vec![
		String::from("alpha"),
		String::from("beta"),
		String::from("gamma"),
	];
	let encoded = payload.to_bytes();
	let mut framed = vec![0xAA; 5];
	framed.extend_from_slice(&encoded);
	framed.extend_from_slice(&[0xBB; 3]);
	let arc_bytes: Arc<[u8]> = Arc::from(framed.into_boxed_slice());

	// Happy path: wait(), try_take(), and DecodeOptions enforcement.
	assert_eq!(
		spawn_deserialize_range::<Vec<String>>(
			Arc::clone(&arc_bytes),
			5..5 + encoded.len(),
		)
		.wait(),
		Ok(payload.clone())
	);
	let mut promise = spawn_deserialize_range::<Vec<String>>(
		Arc::clone(&arc_bytes),
		5..5 + encoded.len(),
	);
	let result = loop {
		match promise.try_take() {
			Ok(res) => break res,
			Err(pending) => {
				promise = pending;
				std::thread::yield_now();
			}
		}
	};
	assert_eq!(result, Ok(payload));

	let tight = DecodeOptions::DEFAULT.with_max_memory_bytes(4);
	assert_eq!(
		spawn_deserialize_range_with::<Vec<String>>(
			Arc::clone(&arc_bytes),
			5..5 + encoded.len(),
			tight,
		)
		.wait(),
		Err(BinError::MemoryLimitExceeded)
	);

	// Invalid ranges fail without panicking.
	let u32_arc: Arc<[u8]> = Arc::from(to_bytes(&0x1234_5678u32));
	assert_eq!(
		spawn_deserialize_range::<u32>(
			Arc::clone(&u32_arc),
			std::ops::Range { start: 4, end: 2 },
		)
		.wait(),
		Err(BinError::IndexOutOfBounds { index: 4, len: 2 })
	);
	assert_eq!(
		spawn_deserialize_range::<u32>(Arc::clone(&u32_arc), 2..10).wait(),
		Err(BinError::UnexpectedEof {
			needed: 8,
			remaining: 2,
		})
	);
	assert_eq!(
		spawn_deserialize_range::<()>(u32_arc, 10..10).wait(),
		Err(BinError::UnexpectedEof {
			needed: 10,
			remaining: 4,
		})
	);

	// Spawning and waiting from inside 1-worker and saturated 2-worker Rayon pools
	// must not deadlock.
	let byte_arc: Arc<[u8]> = Arc::from(to_bytes(&42u8));
	let (tx, rx) = mpsc::channel();
	let b1 = Arc::clone(&byte_arc);
	std::thread::spawn(move || {
		let pool = rayon::ThreadPoolBuilder::new()
			.num_threads(1)
			.build()
			.unwrap();
		let _ =
			tx.send(pool.install(|| spawn_deserialize_range::<u8>(b1, 0..1).wait()));
	});
	assert_eq!(
		rx.recv_timeout(Duration::from_secs(2))
			.expect("1-worker Rayon pool deadlocked"),
		Ok(42u8)
	);

	let (tx2, rx2) = mpsc::channel();
	let b2 = Arc::clone(&byte_arc);
	std::thread::spawn(move || {
		let pool = rayon::ThreadPoolBuilder::new()
			.num_threads(2)
			.build()
			.unwrap();
		let res = pool.install(|| {
			let (mut r0, mut r1) = (None, None);
			rayon::scope(|s| {
				let a0 = Arc::clone(&b2);
				let a1 = Arc::clone(&b2);
				let r0_ref = &mut r0;
				let r1_ref = &mut r1;
				s.spawn(move |_| {
					*r0_ref = Some(spawn_deserialize_range::<u8>(a0, 0..1).wait());
				});
				s.spawn(move |_| {
					*r1_ref = Some(spawn_deserialize_range::<u8>(a1, 0..1).wait());
				});
			});
			(r0.unwrap(), r1.unwrap())
		});
		let _ = tx2.send(res);
	});
	assert_eq!(
		rx2.recv_timeout(Duration::from_secs(2))
			.expect("2-worker Rayon pool deadlocked"),
		(Ok(42u8), Ok(42u8))
	);
}
