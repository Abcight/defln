use bin_serialize::{
	BinError, BinFormat, BinReflect, BinReflectError, from_bytes, to_bytes,
};

#[derive(Debug, Clone, PartialEq, BinFormat)]
struct ReflectSample {
	id: u32,
	name: String,
}

#[test]
fn bin_format_derives_serialize_and_reflect() {
	let mut sample = ReflectSample {
		id: 7,
		name: String::from("alpha"),
	};

	assert_eq!(ReflectSample::field_count(), 2);
	assert_eq!(ReflectSample::field_name(0), Some("id"));
	assert_eq!(ReflectSample::field_type_name(1), Some("String"));

	let mut field = Vec::new();
	sample.get_field(0, &mut field).expect("get id field");
	assert_eq!(from_bytes::<u32>(&field), Ok(7));

	let replacement = to_bytes(&42u32).expect("serialize");
	sample.set_field(0, &replacement).expect("set id field");
	assert_eq!(sample.id, 42);
	assert_eq!(
		from_bytes::<ReflectSample>(&to_bytes(&sample).expect("serialize")),
		Ok(sample)
	);
}

#[derive(Debug, Clone, PartialEq, BinFormat)]
enum SimpleEnum {
	First,
	Second,
}

#[test]
fn reflected_enum_reports_variants() {
	assert_eq!(SimpleEnum::field_count(), 2);
	assert_eq!(SimpleEnum::field_name(0), Some("First"));
	assert_eq!(SimpleEnum::field_name(1), Some("Second"));
	assert_eq!(SimpleEnum::field_name(2), None);

	let first_type = SimpleEnum::field_type_name(0).expect("first variant type");
	assert!(
		first_type.ends_with("SimpleEnum::First"),
		"unexpected type name: {first_type}"
	);
	assert!(
		first_type.contains("::"),
		"expected a fully qualified path: {first_type}"
	);

	let mut value = SimpleEnum::First;
	assert_eq!(value.active_variant(), Some(0));

	let mut payload = Vec::new();
	value
		.get_field(0, &mut payload)
		.expect("active unit variant");
	assert!(payload.is_empty());
	assert!(matches!(
		value.get_field(1, &mut payload),
		Err(BinReflectError::InactiveVariant { index: 1 })
	));

	value.set_field(1, &[]).expect("switch to second");
	assert_eq!(value, SimpleEnum::Second);
	assert_eq!(value.active_variant(), Some(1));
	assert!(matches!(
		value.get_field(0, &mut payload),
		Err(BinReflectError::InactiveVariant { index: 0 })
	));
	assert!(matches!(
		value.set_field(0, &[1]),
		Err(BinReflectError::Deserialize(BinError::TrailingBytes(1)))
	));
}

#[derive(Debug, Clone, PartialEq, BinFormat)]
enum PayloadEnum {
	Empty,
	Number(u32),
	Pair { left: u32, right: String },
}

#[test]
fn reflected_enum_payloads_round_trip() {
	let mut value = PayloadEnum::Empty;
	assert_eq!(value.active_variant(), Some(0));

	let mut payload = Vec::new();
	assert!(matches!(
		value.get_field(1, &mut payload),
		Err(BinReflectError::InactiveVariant { index: 1 })
	));

	value
		.set_field(1, &to_bytes(&7u32).expect("serialize"))
		.expect("number variant");
	assert_eq!(value, PayloadEnum::Number(7));
	assert_eq!(value.active_variant(), Some(1));

	let mut payload = Vec::new();
	value.get_field(1, &mut payload).expect("number payload");
	assert_eq!(from_bytes::<u32>(&payload), Ok(7));
	assert!(matches!(
		value.get_field(2, &mut payload),
		Err(BinReflectError::InactiveVariant { index: 2 })
	));

	let mut pair = to_bytes(&5u32).expect("serialize");
	pair.extend_from_slice(&to_bytes(&String::from("hi")).expect("serialize"));
	value.set_field(2, &pair).expect("pair variant");
	assert_eq!(
		value,
		PayloadEnum::Pair {
			left: 5,
			right: String::from("hi")
		}
	);
	assert_eq!(value.active_variant(), Some(2));

	let mut payload = Vec::new();
	value.get_field(2, &mut payload).expect("pair payload");
	assert_eq!(payload, pair);

	let mut trailing = pair.clone();
	trailing.push(0);
	assert!(matches!(
		value.set_field(2, &trailing),
		Err(BinReflectError::Deserialize(BinError::TrailingBytes(1)))
	));

	value.set_field(0, &[]).expect("empty variant");
	assert_eq!(value, PayloadEnum::Empty);
}
