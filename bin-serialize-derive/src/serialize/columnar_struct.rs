use std::collections::HashSet;

use quote::{format_ident, quote};
use syn::Path;

use crate::bounds::type_mentions_param;

use super::{StructField, StructKind, construct_self, field_is_fixed};

pub(crate) fn expand_reordered_struct_columnar(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	kind: &StructKind,
	fields: &[StructField<'_>],
	parallel_struct_enabled: bool,
) -> proc_macro2::TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let active: Vec<&StructField<'_>> =
		fields.iter().filter(|f| !f.skipped).collect();

	if active.is_empty() {
		return expand_empty_struct_columnar(
			crate_path,
			type_ident,
			generics,
			kind,
			fields,
		);
	}

	let has_skipped = fields.iter().any(|f| f.skipped);
	let type_param_names: HashSet<String> = generics
		.type_params()
		.map(|p| p.ident.to_string())
		.collect();

	let mut min_bytes_terms = Vec::new();
	let mut all_hints = Vec::new();
	let mut all_direct_checks = Vec::new();
	let mut needs_measure_checks = Vec::new();
	let mut measure_decls = Vec::new();
	let mut measure_steps = Vec::new();
	let mut measured_len_decls = Vec::new();
	let mut writer_decls = Vec::new();
	let mut fixed_writer_inits = Vec::new();
	let mut var_writer_inits = Vec::new();
	let mut all_tile_writes_slice = Vec::new();
	let mut all_tile_writes_refs = Vec::new();
	let mut all_writer_finishes = Vec::new();
	let mut fixed_ser = Vec::new();
	let mut var_ser = Vec::new();
	let mut fixed_len = Vec::new();
	let mut var_len = Vec::new();
	let mut fixed_len_at = Vec::new();
	let mut var_len_at = Vec::new();
	let mut cursor_decls = Vec::new();
	let mut cursor_open_fixed = Vec::new();
	let mut cursor_open_var = Vec::new();
	let mut cursor_open_seq_par_fixed = Vec::new();
	let mut cursor_open_seq_par_var = Vec::new();
	let mut cursor_unwraps = Vec::new();
	let mut cursor_inits = Vec::new();
	let mut cursor_idents = Vec::new();
	let mut elem_slots = Vec::new();
	let mut elem_fixed = Vec::new();
	let mut elem_var = Vec::new();
	let mut elem_inits = Vec::new();

	// Parallel row-chunk pieces (used when `#[bin_serialize(par)]` & active >= 2).
	let mut par_send_checks = Vec::new();
	let mut par_cursor_decls = Vec::new();
	let mut par_cursor_open_fixed = Vec::new();
	let mut par_cursor_open_var = Vec::new();
	let mut par_split_steps = Vec::new();
	let mut par_into_cursors = Vec::new();
	let mut par_left_idents = Vec::new();
	let mut par_right_idents = Vec::new();
	let mut par_active_nexts = Vec::new();
	let mut par_active_val_idents = Vec::new();
	let mut par_build_inits = Vec::new();

	for field in &active {
		let ty = field.ty;
		let fixed = field_is_fixed(crate_path, ty);
		let access_item = field.access(quote! { __bin_item });
		let seq_alg =
			quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
		let direct_ty = quote! {
			<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::Direct
		};
		let elem_slot = format_ident!("__bin_elem_{}", field.index);
		let cursor_slot = format_ident!("__bin_cur_{}", field.index);
		let m_ident = format_ident!("__bin_m_{}", field.index);
		let len_ident = format_ident!("__bin_dlen_{}", field.index);
		let w_ident = format_ident!("__bin_w_{}", field.index);

		cursor_idents.push(cursor_slot.clone());
		cursor_decls.push(quote! {
			let mut #cursor_slot: ::std::option::Option<
				<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::Cursor<'_>,
			> = ::std::option::Option::None;
		});
		let open_step = quote! {
			#cursor_slot = ::std::option::Option::Some(if __bin_range.len() == count {
				<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::open_cursor(
					reader, count,
				)?
			} else {
				<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::open_cursor_range(
					reader, count, __bin_range.clone(),
				)?
			});
		};
		let open_seq_par_step = quote! {
			#cursor_slot = ::std::option::Option::Some(
				#crate_path::__private::ParColumnCursor::into_cursor(
					<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::open_par_cursor(
						reader,
						count,
					)?,
				)?,
			);
		};
		cursor_open_fixed.push(quote! { if #fixed { #open_step } });
		cursor_open_var.push(quote! { if !#fixed { #open_step } });
		cursor_open_seq_par_fixed.push(quote! { if #fixed { #open_seq_par_step } });
		cursor_open_seq_par_var.push(quote! { if !#fixed { #open_seq_par_step } });
		cursor_unwraps.push(quote! {
			let mut #cursor_slot = #cursor_slot.ok_or(#crate_path::BinError::InvalidValue {
				type_name: ::std::any::type_name::<Self>(),
				detail: "missing column cursor",
			})?;
		});

		all_direct_checks.push(quote! {
			&& <#direct_ty as #crate_path::__private::DirectEncode<#ty>>::LAYOUT.supported()
		});
		needs_measure_checks.push(quote! {
			|| <#direct_ty as #crate_path::__private::DirectEncode<#ty>>::LAYOUT.needs_measure()
		});
		measure_decls.push(quote! {
			let mut #m_ident = <#direct_ty as ::std::default::Default>::default();
		});
		measure_steps.push(quote! {
			if <#direct_ty as #crate_path::__private::DirectEncode<#ty>>::LAYOUT.needs_measure() {
				#crate_path::__private::DirectEncode::<#ty>::measure(
					&mut #m_ident,
					&#access_item,
				);
			}
		});
		measured_len_decls.push(quote! {
			let #len_ident = #crate_path::__private::DirectEncode::<#ty>::measured_len(
				&#m_ident,
				__bin_count,
			);
			__bin_total += #len_ident;
		});
		writer_decls.push(quote! {
			let mut #w_ident = <<#direct_ty as #crate_path::__private::DirectEncode<#ty>>::Writer<'_> as ::std::default::Default>::default();
		});
		let make_writer_init = |cond: proc_macro2::TokenStream| {
			quote! {
				if #cond {
					let __bin_col_dst = __bin_region.take_prefix(#len_ident);
					#w_ident = #crate_path::__private::DirectEncode::<#ty>::init_writer(
						&#m_ident,
						__bin_col_dst,
						__bin_count,
					);
				}
			}
		};
		fixed_writer_inits.push(make_writer_init(fixed.clone()));
		var_writer_inits.push(make_writer_init(quote! { !#fixed }));
		all_tile_writes_slice.push(quote! {
			<#direct_ty as #crate_path::__private::DirectEncode<#ty>>::write_tile(
				&mut #w_ident,
				__bin_chunk.iter().map(|__bin_item| &#access_item),
				__bin_tile_len,
			);
		});
		all_tile_writes_refs.push(quote! {
			<#direct_ty as #crate_path::__private::DirectEncode<#ty>>::write_tile(
				&mut #w_ident,
				__bin_chunk.iter().copied().map(|__bin_item| &#access_item),
				__bin_tile_len,
			);
		});
		all_writer_finishes.push(quote! {
			#crate_path::__private::Finish::finish(#w_ident);
		});

		min_bytes_terms.push(quote! {
			__bin_min = __bin_min.checked_add(
				<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::min_column_bytes(count)?,
			)?;
		});
		all_hints.push(quote! {
			__bin_total_hint = __bin_total_hint.saturating_add(
				<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::column_size_hint(
					__bin_iter.clone().map(|__bin_item| &#access_item),
					__bin_count,
				),
			);
		});

		let ser_step = quote! {
			<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::serialize_column(
				__bin_iter.clone().map(|__bin_item| &#access_item),
				__bin_count,
				buffer,
			);
		};
		let len_step = quote! {
			__bin_total += <#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::column_serialized_len(
				__bin_iter.clone().map(|__bin_item| &#access_item),
				__bin_count,
			);
		};
		let len_at_step = quote! {
			let __bin_len = <#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::column_serialized_len_at(
				bytes,
				__bin_cursor,
				count,
			)?;
			__bin_cursor = __bin_cursor
				.checked_add(__bin_len)
				.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
		};
		let elem_step = quote! {
			let (__bin_val, __bin_len) =
				<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::deserialize_column_element_with_len(
					bytes,
					__bin_cursor,
					count,
					index,
				)?;
			#elem_slot = ::std::option::Option::Some(__bin_val);
			__bin_cursor = __bin_cursor
				.checked_add(__bin_len)
				.ok_or(#crate_path::BinError::LengthOverflow(__bin_len as u64))?;
		};

		fixed_ser.push(quote! { if #fixed { #ser_step } });
		var_ser.push(quote! { if !#fixed { #ser_step } });
		fixed_len.push(quote! { if #fixed { #len_step } });
		var_len.push(quote! { if !#fixed { #len_step } });
		fixed_len_at.push(quote! { if #fixed { #len_at_step } });
		var_len_at.push(quote! { if !#fixed { #len_at_step } });

		elem_slots.push(quote! {
			let mut #elem_slot: ::std::option::Option<#ty> = ::std::option::Option::None;
		});
		elem_fixed.push(quote! { if #fixed { #elem_step } });
		elem_var.push(quote! { if !#fixed { #elem_step } });

		if parallel_struct_enabled {
			par_send_checks.push(quote! {
				#crate_path::__private::assert_send::<#ty>();
			});
			let open_par_step = if type_mentions_param(ty, &type_param_names) {
				par_cursor_decls.push(quote! {
					let mut #cursor_slot: ::std::option::Option<
						#crate_path::__private::VecDequeCursor<#ty>,
					> = ::std::option::Option::None;
				});
				quote! {
					#cursor_slot = ::std::option::Option::Some(
						#crate_path::__private::VecDequeCursor(
							<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::deserialize_column_par(
								reader,
								count,
							)?
							.into(),
						),
					);
				}
			} else {
				par_cursor_decls.push(quote! {
					let mut #cursor_slot: ::std::option::Option<
						<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::ParCursor<'_>,
					> = ::std::option::Option::None;
				});
				quote! {
					#cursor_slot = ::std::option::Option::Some(
						<#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>>::open_par_cursor(
							reader,
							count,
						)?,
					);
				}
			};
			par_cursor_open_fixed.push(quote! { if #fixed { #open_par_step } });
			par_cursor_open_var.push(quote! { if !#fixed { #open_par_step } });
			let left_ident = format_ident!("__bin_l_{}", field.index);
			let right_ident = format_ident!("__bin_r_{}", field.index);
			par_split_steps.push(quote! {
				let (#left_ident, #right_ident) =
					#crate_path::__private::ParColumnCursor::split_at(
						#cursor_slot,
						__bin_mid,
						__bin_total,
					)?;
			});
			par_into_cursors.push(quote! {
				let mut #cursor_slot = #crate_path::__private::ParColumnCursor::into_cursor(#cursor_slot)?;
			});
			par_left_idents.push(left_ident);
			par_right_idents.push(right_ident);
			par_active_nexts.push(quote! {
				#crate_path::__private::ColumnCursor::next_item(&mut #cursor_slot)?
			});
			par_active_val_idents.push(format_ident!("__bin_v_{}", field.index));
		}
	}

	for field in fields {
		if field.skipped {
			elem_inits
				.push(field.init(quote! { ::std::default::Default::default() }));
			cursor_inits
				.push(field.init(quote! { ::std::default::Default::default() }));
			par_build_inits
				.push(field.init(quote! { ::std::default::Default::default() }));
		} else {
			let elem_slot = format_ident!("__bin_elem_{}", field.index);
			let cursor_slot = format_ident!("__bin_cur_{}", field.index);
			let val_ident = format_ident!("__bin_v_{}", field.index);
			elem_inits.push(field.init(quote! {
				#elem_slot.ok_or(#crate_path::BinError::InvalidValue {
					type_name: ::std::any::type_name::<Self>(),
					detail: "missing decoded column element field",
				})?
			}));
			cursor_inits.push(field.init(quote! {
				#crate_path::__private::ColumnCursor::next_item(&mut #cursor_slot)?
			}));
			par_build_inits.push(field.init(quote! { #val_ident }));
		}
	}

	let build_elem = construct_self(kind, &elem_inits);
	let build_from_cursors = construct_self(kind, &cursor_inits);
	let build_from_par_vals = construct_self(kind, &par_build_inits);

	let min_bytes_check = quote! {
		let __bin_min_bytes =
			<Self as #crate_path::__private::ColumnarSequence>::min_column_bytes(count)
				.ok_or(#crate_path::BinError::LengthOverflow(count as u64))?;
		if __bin_min_bytes > reader.remaining() {
			return ::std::result::Result::Err(#crate_path::BinError::UnexpectedEof {
				needed: __bin_min_bytes,
				remaining: reader.remaining(),
			});
		}
	};

	let deser_par_body = if parallel_struct_enabled {
		let split_fn = quote! {
			|(#(#cursor_idents,)*), __bin_mid, __bin_total| {
				#(#par_split_steps)*
				::std::result::Result::Ok((
					(#(#par_left_idents,)*),
					(#(#par_right_idents,)*),
				))
			}
		};
		if !has_skipped {
			quote! {
				#(#par_send_checks)*
				#min_bytes_check
				let __bin_start_rem = reader.remaining();
				#(#par_cursor_decls)*
				#(#par_cursor_open_fixed)*
				#(#par_cursor_open_var)*
				let __bin_wire_bytes = __bin_start_rem - reader.remaining();
				#(#cursor_unwraps)*
				#crate_path::__private::decode_column_cursor_par(
					(#(#cursor_idents,)*),
					count,
					__bin_wire_bytes,
					#split_fn,
					|(#(#cursor_idents,)*), __bin_n| {
						#(#par_into_cursors)*
						let mut __bin_out = ::std::vec::Vec::with_capacity(__bin_n);
						for _ in 0..__bin_n {
							let __bin_val = #build_from_cursors;
							// Safe-Rust hint: proves `len < capacity` so LLVM elides `Vec::grow_one`.
							if __bin_out.len() == __bin_out.capacity() {
								return ::std::result::Result::Err(
									#crate_path::BinError::LengthOverflow(__bin_n as u64),
								);
							}
							__bin_out.push(__bin_val);
						}
						::std::result::Result::Ok(__bin_out)
					},
				)
			}
		} else {
			quote! {
				#(#par_send_checks)*
				#min_bytes_check
				let __bin_start_rem = reader.remaining();
				#(#par_cursor_decls)*
				#(#par_cursor_open_fixed)*
				#(#par_cursor_open_var)*
				let __bin_wire_bytes = __bin_start_rem - reader.remaining();
				#(#cursor_unwraps)*
				let __bin_rows = #crate_path::__private::decode_column_cursor_par(
					(#(#cursor_idents,)*),
					count,
					__bin_wire_bytes,
					#split_fn,
					|(#(#cursor_idents,)*), __bin_n| {
						#(#par_into_cursors)*
						let mut __bin_out = ::std::vec::Vec::with_capacity(__bin_n);
						for _ in 0..__bin_n {
							let __bin_row = (#(#par_active_nexts,)*);
							if __bin_out.len() == __bin_out.capacity() {
								return ::std::result::Result::Err(
									#crate_path::BinError::LengthOverflow(__bin_n as u64),
								);
							}
							__bin_out.push(__bin_row);
						}
						::std::result::Result::Ok(__bin_out)
					},
				)?;
				::std::result::Result::Ok(
					__bin_rows
						.into_iter()
						.map(|(#(#par_active_val_idents,)*)| #build_from_par_vals)
						.collect(),
				)
			}
		}
	} else {
		quote! {
			#min_bytes_check
			#(#cursor_decls)*
			#(#cursor_open_seq_par_fixed)*
			#(#cursor_open_seq_par_var)*
			#(#cursor_unwraps)*
			let mut __bin_out = ::std::vec::Vec::with_capacity(count);
			for _ in 0..count {
				let __bin_val = #build_from_cursors;
				if __bin_out.len() == __bin_out.capacity() {
					return ::std::result::Result::Err(
						#crate_path::BinError::LengthOverflow(count as u64),
					);
				}
				__bin_out.push(__bin_val);
			}
			::std::result::Result::Ok(__bin_out)
		}
	};

	let make_serialize_body =
		|with_len: bool, is_refs: bool| -> proc_macro2::TokenStream {
			let item_pat = if is_refs {
				quote! { &__bin_item }
			} else {
				quote! { __bin_item }
			};
			let iter_init = if is_refs {
				quote! { let __bin_iter = values.iter().copied(); }
			} else {
				quote! { let __bin_iter = values.iter(); }
			};
			let tile_writes = if is_refs {
				&all_tile_writes_refs
			} else {
				&all_tile_writes_slice
			};
			let direct_prefix = if with_len {
				quote! {
					let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count);
					buffer.reserve(__bin_prefix + __bin_total);
					#crate_path::__private::write_len(buffer, __bin_count);
				}
			} else {
				quote! {}
			};
			let fallback_prefix = if with_len {
				quote! {
					let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count);
					let __bin_min_needed = __bin_prefix.saturating_add(
						<Self as #crate_path::__private::ColumnarSequence>::min_column_bytes(__bin_count)
							.unwrap_or(usize::MAX),
					);
					if buffer.capacity() - buffer.len() < __bin_min_needed {
						let mut __bin_total_hint = 0usize;
						#(#all_hints)*
						buffer.reserve(__bin_prefix.saturating_add(__bin_total_hint));
					}
					#crate_path::__private::write_len(buffer, __bin_count);
				}
			} else {
				quote! {
					let __bin_min_hint =
						<Self as #crate_path::__private::ColumnarSequence>::min_column_bytes(__bin_count)
							.unwrap_or(usize::MAX);
					if buffer.capacity() - buffer.len() < __bin_min_hint {
						let mut __bin_total_hint = 0usize;
						#(#all_hints)*
						buffer.reserve(__bin_total_hint);
					}
				}
			};
			quote! {
				if const { true #(#all_direct_checks)* } {
					#(#measure_decls)*
					if const { false #(#needs_measure_checks)* } {
						for #item_pat in values {
							#(#measure_steps)*
						}
					}
					let mut __bin_total = 0usize;
					#(#measured_len_decls)*
					#direct_prefix
					#crate_path::__private::append_reserved_vec(
						buffer,
						__bin_total,
						|mut __bin_region| {
							#(#writer_decls)*
							#(#fixed_writer_inits)*
							#(#var_writer_inits)*
							for __bin_chunk in values.chunks(64) {
								let __bin_tile_len = __bin_chunk.len();
								#(#tile_writes)*
							}
							#(#all_writer_finishes)*
						},
					);
					return;
				}
				#iter_init
				#fallback_prefix
				#(#fixed_ser)*
				#(#var_ser)*
			}
		};

	let ser_slice_with_len = make_serialize_body(true, false);
	let ser_slice = make_serialize_body(false, false);
	let ser_refs = make_serialize_body(false, true);

	let has_zero_wire_width_terms = active.iter().map(|f| {
		let ty = &f.ty;
		quote! {
			<<#ty as #crate_path::BinSerialize>::SequenceAlgorithm as #crate_path::__private::SequenceColumnExt<#ty>>::IS_ZERO_WIRE_WIDTH
		}
	});

	quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			const HAS_ZERO_WIRE_WIDTH: bool = true #(&& #has_zero_wire_width_terms)*;

			#[inline]
			fn min_column_bytes(count: usize) -> ::std::option::Option<usize> {
				let mut __bin_min = 0usize;
				#(#min_bytes_terms)*
				::std::option::Option::Some(__bin_min)
			}

			fn column_size_hint_slice(values: &[Self]) -> usize {
				let __bin_iter = values.iter();
				let __bin_count = values.len();
				let mut __bin_total_hint = 0usize;
				#(#all_hints)*
				__bin_total_hint
			}

			fn serialize_slice_with_len(
				values: &[Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				let __bin_count = values.len();
				if __bin_count == 0 {
					#crate_path::__private::write_len(buffer, 0);
					return;
				}
				#ser_slice_with_len
			}

			fn serialize_column_slice(
				values: &[Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				let __bin_count = values.len();
				#ser_slice
			}

			fn serialize_column_refs(
				values: &[&Self],
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				let __bin_count = values.len();
				#ser_refs
			}

			fn column_serialized_len_slice(values: &[Self]) -> usize {
				let __bin_iter = values.iter();
				let __bin_count = values.len();
				let mut __bin_total = 0usize;
				#(#fixed_len)*
				#(#var_len)*
				__bin_total
			}

			fn column_serialized_len_refs(values: &[&Self]) -> usize {
				let __bin_iter = values.iter().copied();
				let __bin_count = values.len();
				let mut __bin_total = 0usize;
				#(#fixed_len)*
				#(#var_len)*
				__bin_total
			}

			fn column_serialized_len_at(
				bytes: &[u8],
				offset: usize,
				count: usize,
			) -> #crate_path::BinResult<usize> {
				let mut __bin_cursor = offset;
				#(#fixed_len_at)*
				#(#var_len_at)*
				::std::result::Result::Ok(__bin_cursor - offset)
			}

			fn deserialize_column(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				<Self as #crate_path::__private::ColumnarSequence>::deserialize_column_range(
					reader, count, 0..count,
				)
			}

			fn deserialize_column_range(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
				__bin_range: ::std::ops::Range<usize>,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#min_bytes_check
				#(#cursor_decls)*
				#(#cursor_open_fixed)*
				#(#cursor_open_var)*
				#(#cursor_unwraps)*
				let mut __bin_out = ::std::vec::Vec::with_capacity(__bin_range.len());
				for _ in __bin_range {
					let __bin_val = #build_from_cursors;
					if __bin_out.len() == __bin_out.capacity() {
						return ::std::result::Result::Err(
							#crate_path::BinError::LengthOverflow(count as u64),
						);
					}
					__bin_out.push(__bin_val);
				}
				::std::result::Result::Ok(__bin_out)
			}

			fn deserialize_column_par(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#deser_par_body
			}

			fn deserialize_column_element(
				bytes: &[u8],
				offset: usize,
				count: usize,
				index: usize,
			) -> #crate_path::BinResult<Self> {
				let mut __bin_cursor = offset;
				#(#elem_slots)*
				#(#elem_fixed)*
				#(#elem_var)*
				::std::result::Result::Ok(#build_elem)
			}
		}
	}
}

fn expand_empty_struct_columnar(
	crate_path: &Path,
	type_ident: &syn::Ident,
	generics: &syn::Generics,
	kind: &StructKind,
	fields: &[StructField<'_>],
) -> proc_macro2::TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let default_inits: Vec<_> = fields
		.iter()
		.map(|f| f.init(quote! { ::std::default::Default::default() }))
		.collect();
	let default_self = construct_self(kind, &default_inits);
	quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			const HAS_ZERO_WIRE_WIDTH: bool = true;

			fn serialize_column_slice(
				_values: &[Self],
				_buffer: &mut ::std::vec::Vec<u8>,
			) {}
			fn serialize_column_refs(
				_values: &[&Self],
				_buffer: &mut ::std::vec::Vec<u8>,
			) {}
			fn column_serialized_len_slice(_values: &[Self]) -> usize {
				0
			}
			fn column_serialized_len_refs(_values: &[&Self]) -> usize {
				0
			}
			fn column_serialized_len_at(
				bytes: &[u8],
				offset: usize,
				_count: usize,
			) -> #crate_path::BinResult<usize> {
				#crate_path::__private::ensure_len_at(bytes, offset, 0)?;
				::std::result::Result::Ok(0)
			}
			fn deserialize_column(
				_reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				let mut out = ::std::vec::Vec::with_capacity(count);
				for _ in 0..count {
					out.push(#default_self);
				}
				::std::result::Result::Ok(out)
			}
			fn deserialize_column_par(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				Self::deserialize_column(reader, count)
			}
			fn deserialize_column_element(
				bytes: &[u8],
				offset: usize,
				_count: usize,
				_index: usize,
			) -> #crate_path::BinResult<Self> {
				#crate_path::__private::ensure_len_at(bytes, offset, 0)?;
				::std::result::Result::Ok(#default_self)
			}
		}
	}
}
