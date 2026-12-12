use bin_serialize::{BinFormat, from_bytes, to_bytes};

#[derive(Debug, Clone, PartialEq, BinFormat)]
struct SkipSample {
	id: u32,
	name: String,
	#[bin_serialize(skip)]
	#[bin_reflect(skip)]
	transient: Option<String>,
}

#[test]
fn skipped_fields_default_on_deserialize() {
	let value = SkipSample {
		id: 7,
		name: String::from("alpha"),
		transient: Some(String::from("runtime only")),
	};

	let bytes = to_bytes(&value).expect("serialize");
	let restored = from_bytes::<SkipSample>(&bytes).expect("deserialize");
	assert_eq!(restored.id, 7);
	assert_eq!(restored.name, "alpha");
	assert_eq!(restored.transient, None);
}

#[derive(Debug, Clone, PartialEq)]
struct NotSerializable;

#[derive(Debug, Clone, PartialEq, BinFormat)]
struct SkipNonSerialize {
	id: u32,
	#[bin_serialize(skip)]
	#[bin_reflect(skip)]
	cache: Option<NotSerializable>,
}

#[test]
fn skipped_non_serializable_fields_compile_and_round_trip() {
	let value = SkipNonSerialize {
		id: 7,
		cache: Some(NotSerializable),
	};

	let bytes = to_bytes(&value).expect("serialize");
	let restored = from_bytes::<SkipNonSerialize>(&bytes).expect("deserialize");
	assert_eq!(restored.id, 7);
	assert!(restored.cache.is_none());
}

#[derive(Debug, Clone, PartialEq, BinFormat)]
struct TupleSkip(
	u32,
	#[bin_serialize(skip)]
	#[bin_reflect(skip)]
	String,
	bool,
);

#[test]
fn skipped_fields_do_not_count_toward_reflection() {
	use bin_serialize::BinReflect;

	assert_eq!(SkipSample::field_count(), 2);
	assert_eq!(SkipSample::field_name(0), Some("id"));
	assert_eq!(SkipSample::field_name(1), Some("name"));
	assert_eq!(SkipSample::field_name(2), None);

	assert_eq!(TupleSkip::field_count(), 2);
	assert_eq!(TupleSkip::field_name(0), Some("0"));
	assert_eq!(TupleSkip::field_name(1), Some("2"));
	assert_eq!(TupleSkip::field_name(2), None);
}
