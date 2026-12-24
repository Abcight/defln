use std::collections::HashSet;

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Ident, Path, Type};

use crate::bounds::type_mentions_param;

use super::{StructField, StructKind, construct_self, field_is_fixed};

/// Evaluates whether every active field has `BinSerialize::WIRE_WIDTH.is_zero()`.
///
/// Computed directly over active field types rather than `<Self as BinSerialize>`
/// so accessors can perform the same wire check even when skipped fields do not
/// implement `Default`.
pub(super) fn fields_zero_width<'a>(
	crate_path: &Path,
	fields: impl Iterator<Item = &'a Type>,
) -> TokenStream {
	let checks = fields.map(
		|ty| quote! { <#ty as #crate_path::BinSerialize>::WIRE_WIDTH.is_zero() },
	);
	quote! { true #(&& #checks)* }
}

/// Computes the checked minimum wire bytes for `count` rows across active columns.
pub(super) fn min_column_bytes_expr<'a>(
	crate_path: &Path,
	fields: impl Iterator<Item = &'a Type>,
) -> TokenStream {
	let columns = fields.map(|ty| {
		quote! {
			<<#ty as #crate_path::BinSerialize>::SequenceAlgorithm as #crate_path::__private::SequenceColumnExt<#ty>>
		}
	});
	quote! {{
		let mut __bin_min = 0usize;
		#(__bin_min = __bin_min.checked_add(#columns::min_column_bytes(count)?)?;)*
		::std::option::Option::Some(__bin_min)
	}}
}

struct ColumnField<'a> {
	crate_path: &'a Path,
	field: &'a StructField<'a>,
	fixed: TokenStream,
	col_ext: TokenStream,
	direct_ext: TokenStream,
	direct_ty: TokenStream,
	cursor: Ident,
	measure: Ident,
	dlen: Ident,
	writer: Ident,
	left: Ident,
	right: Ident,
	val: Ident,
	mentions_param: bool,
}

impl<'a> ColumnField<'a> {
	fn new(
		crate_path: &'a Path,
		field: &'a StructField<'a>,
		type_param_names: &HashSet<String>,
	) -> Self {
		let ty = field.ty;
		let seq_alg =
			quote! { <#ty as #crate_path::BinSerialize>::SequenceAlgorithm };
		let col_ext =
			quote! { <#seq_alg as #crate_path::__private::SequenceColumnExt<#ty>> };
		let direct_ty = quote! { #col_ext::Direct };
		let direct_ext =
			quote! { <#direct_ty as #crate_path::__private::DirectEncode<#ty>> };
		let idx = field.index;
		Self {
			crate_path,
			field,
			fixed: field_is_fixed(crate_path, ty),
			col_ext,
			direct_ext,
			direct_ty,
			cursor: format_ident!("__bin_cur_{idx}"),
			measure: format_ident!("__bin_m_{idx}"),
			dlen: format_ident!("__bin_dlen_{idx}"),
			writer: format_ident!("__bin_w_{idx}"),
			left: format_ident!("__bin_l_{idx}"),
			right: format_ident!("__bin_r_{idx}"),
			val: format_ident!("__bin_v_{idx}"),
			mentions_param: type_mentions_param(ty, type_param_names),
		}
	}

	fn ty(&self) -> &'a Type {
		self.field.ty
	}

	fn access_item(&self) -> TokenStream {
		self.field.access(quote! { __bin_item })
	}

	fn borrow_field_closure(&self) -> TokenStream {
		let access = self.access_item();
		quote! {
			|__bin_raw| {
				let __bin_item: &Self = ::std::borrow::Borrow::borrow(__bin_raw);
				&#access
			}
		}
	}

	// -- Direct scatter encoding --

	fn direct_supported(&self) -> TokenStream {
		let direct_ext = &self.direct_ext;
		quote! { && #direct_ext::LAYOUT.supported() }
	}

	fn direct_needs_measure(&self) -> TokenStream {
		let direct_ext = &self.direct_ext;
		quote! { || #direct_ext::LAYOUT.needs_measure() }
	}

	fn measure_decl(&self) -> TokenStream {
		let m = &self.measure;
		let direct_ty = &self.direct_ty;
		quote! {
			let mut #m = <#direct_ty as ::std::default::Default>::default();
		}
	}

	fn measure_step(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let ty = self.ty();
		let m = &self.measure;
		let direct_ext = &self.direct_ext;
		let access = self.access_item();
		quote! {
			if #direct_ext::LAYOUT.needs_measure() {
				#crate_path::__private::DirectEncode::<#ty>::measure(&mut #m, &#access);
			}
		}
	}

	fn measured_len_decl(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let ty = self.ty();
		let m = &self.measure;
		let dlen = &self.dlen;
		quote! {
			let #dlen = #crate_path::__private::DirectEncode::<#ty>::measured_len(
				&#m,
				__bin_count,
			);
			__bin_total += #dlen;
		}
	}

	fn writer_decl(&self) -> TokenStream {
		let w = &self.writer;
		let direct_ext = &self.direct_ext;
		quote! {
			let mut #w = <#direct_ext::Writer<'_> as ::std::default::Default>::default();
		}
	}

	fn init_writer(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let ty = self.ty();
		let m = &self.measure;
		let dlen = &self.dlen;
		let w = &self.writer;
		quote! {
			let __bin_col_dst = __bin_region.take_prefix(#dlen);
			#w = #crate_path::__private::DirectEncode::<#ty>::init_writer(
				&#m,
				__bin_col_dst,
				__bin_count,
			);
		}
	}

	fn write_tile(&self) -> TokenStream {
		let w = &self.writer;
		let direct_ext = &self.direct_ext;
		let borrow = self.borrow_field_closure();
		quote! {
			#direct_ext::write_tile(
				&mut #w,
				__bin_chunk.iter().map(#borrow),
				__bin_tile_len,
			);
		}
	}

	fn finish_writer(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let w = &self.writer;
		quote! { #crate_path::__private::Finish::finish(#w); }
	}

	// -- Fallback column serialization, sizing, skipping --

	fn size_hint(&self) -> TokenStream {
		let col_ext = &self.col_ext;
		let borrow = self.borrow_field_closure();
		quote! {
			__bin_total_hint = __bin_total_hint.saturating_add(
				#col_ext::column_size_hint(values.iter().map(#borrow), __bin_count),
			);
		}
	}

	fn serialize_column(&self) -> TokenStream {
		let col_ext = &self.col_ext;
		let borrow = self.borrow_field_closure();
		quote! {
			#col_ext::serialize_column(values.iter().map(#borrow), __bin_count, buffer);
		}
	}

	fn column_serialized_len(&self) -> TokenStream {
		let col_ext = &self.col_ext;
		let access = self.access_item();
		quote! {
			__bin_total += #col_ext::column_serialized_len(
				values.clone().map(|__bin_item| &#access),
				__bin_count,
			);
		}
	}

	fn skip_column(&self) -> TokenStream {
		let col_ext = &self.col_ext;
		quote! { #col_ext::skip_column(reader, count)?; }
	}

	// -- Cursor opening, unwrapping, and row reconstruction --

	fn cursor_decl(&self) -> TokenStream {
		let cur = &self.cursor;
		let col_ext = &self.col_ext;
		quote! {
			let mut #cur: ::std::option::Option<#col_ext::Cursor<'_>> =
				::std::option::Option::None;
		}
	}

	fn open_cursor_range(&self) -> TokenStream {
		let cur = &self.cursor;
		let col_ext = &self.col_ext;
		quote! {
			#cur = ::std::option::Option::Some(if __bin_range.len() == count {
				#col_ext::open_cursor(reader, count)?
			} else {
				#col_ext::open_cursor_range(reader, count, __bin_range.clone())?
			});
		}
	}

	fn open_seq_par_cursor(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let cur = &self.cursor;
		let col_ext = &self.col_ext;
		quote! {
			#cur = ::std::option::Option::Some(
				#crate_path::__private::ParColumnCursor::into_cursor(
					#col_ext::open_par_cursor(reader, count)?,
				)?,
			);
		}
	}

	fn unwrap_cursor(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let cur = &self.cursor;
		quote! {
			let mut #cur = #cur.ok_or(#crate_path::BinError::InvalidValue {
				type_name: ::std::any::type_name::<Self>(),
				detail: "missing column cursor",
			})?;
		}
	}

	fn next_row(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let cur = &self.cursor;
		quote! {
			#crate_path::__private::ColumnCursor::next_row(&mut #cur, __bin_row, reader)?
		}
	}

	// -- Parallel row-chunk cursor helpers --

	fn assert_send(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let ty = self.ty();
		quote! { #crate_path::__private::assert_send::<#ty>(); }
	}

	fn par_cursor_decl(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let cur = &self.cursor;
		if self.mentions_param {
			let ty = self.ty();
			quote! {
				let mut #cur: ::std::option::Option<
					#crate_path::__private::VecDequeCursor<#ty>,
				> = ::std::option::Option::None;
			}
		} else {
			let col_ext = &self.col_ext;
			quote! {
				let mut #cur: ::std::option::Option<#col_ext::ParCursor<'_>> =
					::std::option::Option::None;
			}
		}
	}

	fn open_par_cursor(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let cur = &self.cursor;
		let col_ext = &self.col_ext;
		if self.mentions_param {
			quote! {
				#cur = ::std::option::Option::Some(
					#crate_path::__private::VecDequeCursor(
						#col_ext::deserialize_column_par(reader, count)?.into(),
					),
				);
			}
		} else {
			quote! {
				#cur = ::std::option::Option::Some(
					#col_ext::open_par_cursor(reader, count)?,
				);
			}
		}
	}

	fn par_split(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let cur = &self.cursor;
		let left = &self.left;
		let right = &self.right;
		quote! {
			let (#left, #right) = #crate_path::__private::ParColumnCursor::split_at(
				#cur,
				__bin_mid,
				reader,
			)?;
		}
	}

	fn par_into_cursor(&self) -> TokenStream {
		let crate_path = self.crate_path;
		let cur = &self.cursor;
		quote! {
			let mut #cur = #crate_path::__private::ParColumnCursor::into_cursor(#cur)?;
		}
	}
}

/// Emits a per-field operation in canonical reordered wire order:
/// all fixed-width fields first, then all variable-width fields.
fn emit_wire_order<'a>(
	cols: &[ColumnField<'a>],
	emit: fn(&ColumnField<'a>) -> TokenStream,
) -> TokenStream {
	let fixed_pass = cols.iter().map(|col| {
		let cond = &col.fixed;
		let step = emit(col);
		quote! { if #cond { #step } }
	});
	let var_pass = cols.iter().map(|col| {
		let cond = &col.fixed;
		let step = emit(col);
		quote! { if !#cond { #step } }
	});
	quote! { #(#fixed_pass)* #(#var_pass)* }
}

fn emit_direct_serialize(crate_path: &Path, cols: &[ColumnField<'_>]) -> TokenStream {
	let all_direct = cols.iter().map(ColumnField::direct_supported);
	let needs_measure = cols.iter().map(ColumnField::direct_needs_measure);
	let measure_decls = cols.iter().map(ColumnField::measure_decl);
	let measure_steps = cols.iter().map(ColumnField::measure_step);
	let measured_lens = cols.iter().map(ColumnField::measured_len_decl);
	let writer_decls = cols.iter().map(ColumnField::writer_decl);
	let writer_inits = emit_wire_order(cols, ColumnField::init_writer);
	let tile_writes = cols.iter().map(ColumnField::write_tile);
	let writer_finishes = cols.iter().map(ColumnField::finish_writer);

	quote! {
		if const { true #(#all_direct)* } {
			#(#measure_decls)*
			if const { false #(#needs_measure)* } {
				for __bin_raw in values {
					let __bin_item: &Self = ::std::borrow::Borrow::borrow(__bin_raw);
					#(#measure_steps)*
				}
			}
			let mut __bin_total = 0usize;
			#(#measured_lens)*
			if with_len {
				let __bin_prefix = #crate_path::__private::serialized_len_prefix(__bin_count);
				buffer.reserve(__bin_prefix + __bin_total);
				#crate_path::__private::write_len(buffer, __bin_count);
			}
			#crate_path::__private::append_reserved_vec(
				buffer,
				__bin_total,
				|mut __bin_region| {
					#(#writer_decls)*
					#writer_inits
					for __bin_chunk in values.chunks(64) {
						let __bin_tile_len = __bin_chunk.len();
						#(#tile_writes)*
					}
					#(#writer_finishes)*
				},
			);
			return;
		}
	}
}

fn emit_deserialize_par_body(
	crate_path: &Path,
	cols: &[ColumnField<'_>],
	build_from_cursors: &TokenStream,
	build_from_par_vals: &TokenStream,
	has_skipped: bool,
	parallel_struct_enabled: bool,
) -> TokenStream {
	let unwraps = cols.iter().map(ColumnField::unwrap_cursor);
	if !parallel_struct_enabled {
		let decls = cols.iter().map(ColumnField::cursor_decl);
		let opens = emit_wire_order(cols, ColumnField::open_seq_par_cursor);
		return quote! {
			#(#decls)*
			#opens
			#(#unwraps)*
			reader.collect_rows(count, |__bin_row, reader| {
				::std::result::Result::Ok(#build_from_cursors)
			})
		};
	}

	let send_checks = cols.iter().map(ColumnField::assert_send);
	let decls = cols.iter().map(ColumnField::par_cursor_decl);
	let opens = emit_wire_order(cols, ColumnField::open_par_cursor);
	let cursors: Vec<&Ident> = cols.iter().map(|c| &c.cursor).collect();
	let lefts: Vec<&Ident> = cols.iter().map(|c| &c.left).collect();
	let rights: Vec<&Ident> = cols.iter().map(|c| &c.right).collect();
	let splits = cols.iter().map(ColumnField::par_split);
	let into_cursors = cols.iter().map(ColumnField::par_into_cursor);

	let row_expr = if has_skipped {
		let next_rows = cols.iter().map(ColumnField::next_row);
		quote! { (#(#next_rows,)*) }
	} else {
		build_from_cursors.clone()
	};
	let finish_rows = if has_skipped {
		let vals: Vec<&Ident> = cols.iter().map(|c| &c.val).collect();
		quote! {
			let __bin_rows = __bin_rows?;
			let mut __bin_out = reader.alloc_vec(count)?;
			__bin_out.extend(
				__bin_rows
					.into_iter()
					.map(|(#(#vals,)*)| #build_from_par_vals),
			);
			::std::result::Result::Ok(__bin_out)
		}
	} else {
		quote! { __bin_rows }
	};

	quote! {
		#(#send_checks)*
		let __bin_start_rem = reader.remaining();
		#(#decls)*
		#opens
		let __bin_wire_bytes = __bin_start_rem - reader.remaining();
		#(#unwraps)*
		let __bin_rows = #crate_path::__private::decode_column_cursor_par(
			reader,
			(#(#cursors,)*),
			count,
			__bin_wire_bytes,
			|(#(#cursors,)*), __bin_mid| {
				#(#splits)*
				::std::result::Result::Ok((
					(#(#lefts,)*),
					(#(#rights,)*),
				))
			},
			|(#(#cursors,)*), __bin_n| {
				#(#into_cursors)*
				reader.child(&[]).collect_rows(__bin_n, |__bin_row, reader| {
					::std::result::Result::Ok(#row_expr)
				})
			},
		);
		#finish_rows
	}
}

pub(crate) fn expand_reordered_struct_columnar(
	crate_path: &Path,
	type_ident: &Ident,
	generics: &syn::Generics,
	kind: &StructKind,
	fields: &[StructField<'_>],
	parallel_struct_enabled: bool,
) -> TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let active: Vec<&StructField<'_>> =
		fields.iter().filter(|f| !f.skipped).collect();

	if active.is_empty() {
		return expand_empty_struct_columnar(
			crate_path, type_ident, generics, kind, fields,
		);
	}

	let has_skipped = fields.iter().any(|f| f.skipped);
	let type_param_names: HashSet<String> = generics
		.type_params()
		.map(|p| p.ident.to_string())
		.collect();
	let cols: Vec<ColumnField<'_>> = active
		.iter()
		.map(|field| ColumnField::new(crate_path, field, &type_param_names))
		.collect();

	let mut cursor_inits = Vec::with_capacity(fields.len());
	let mut par_build_inits = Vec::with_capacity(fields.len());
	let mut col_iter = cols.iter();
	for field in fields {
		if field.skipped {
			cursor_inits
				.push(field.init(quote! { ::std::default::Default::default() }));
			par_build_inits
				.push(field.init(quote! { ::std::default::Default::default() }));
		} else {
			let col = col_iter.next().expect("active column descriptor");
			let val = &col.val;
			cursor_inits.push(field.init(col.next_row()));
			par_build_inits.push(field.init(quote! { #val }));
		}
	}
	let build_from_cursors = construct_self(kind, &cursor_inits);
	let build_from_par_vals = construct_self(kind, &par_build_inits);

	let min_bytes = min_column_bytes_expr(crate_path, active.iter().map(|f| f.ty));
	let direct_ser = emit_direct_serialize(crate_path, &cols);
	let size_hints = cols.iter().map(ColumnField::size_hint);
	let fallback_ser = emit_wire_order(&cols, ColumnField::serialize_column);
	let col_lens = cols.iter().map(ColumnField::column_serialized_len);
	let col_skips = emit_wire_order(&cols, ColumnField::skip_column);
	let cursor_decls = cols.iter().map(ColumnField::cursor_decl);
	let cursor_opens = emit_wire_order(&cols, ColumnField::open_cursor_range);
	let cursor_unwraps = cols.iter().map(ColumnField::unwrap_cursor);
	let deser_par_body = emit_deserialize_par_body(
		crate_path,
		&cols,
		&build_from_cursors,
		&build_from_par_vals,
		has_skipped,
		parallel_struct_enabled,
	);

	quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			#[inline]
			fn min_column_bytes(count: usize) -> ::std::option::Option<usize> #min_bytes

			fn serialize_column_items<__BinS: ::std::borrow::Borrow<Self>>(
				values: &[__BinS],
				with_len: bool,
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				let __bin_count = values.len();
				if __bin_count == 0 {
					if with_len {
						#crate_path::__private::write_len(buffer, 0);
					}
					return;
				}
				#direct_ser
				let __bin_prefix = if with_len {
					#crate_path::__private::serialized_len_prefix(__bin_count)
				} else {
					0usize
				};
				let __bin_min_needed = __bin_prefix.saturating_add(
					<Self as #crate_path::__private::ColumnarSequence>::min_column_bytes(__bin_count)
						.unwrap_or(usize::MAX),
				);
				if buffer.capacity() - buffer.len() < __bin_min_needed {
					let mut __bin_total_hint = 0usize;
					#(#size_hints)*
					buffer.reserve(__bin_prefix.saturating_add(__bin_total_hint));
				}
				if with_len {
					#crate_path::__private::write_len(buffer, __bin_count);
				}
				#fallback_ser
			}

			fn column_serialized_len<'__bin_a, __BinI>(
				values: __BinI,
				__bin_count: usize,
			) -> usize
			where
				Self: '__bin_a,
				__BinI: ::std::iter::Iterator<Item = &'__bin_a Self> + ::std::clone::Clone,
			{
				let mut __bin_total = 0usize;
				#(#col_lens)*
				__bin_total
			}

			fn skip_column(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<()> {
				#col_skips
				::std::result::Result::Ok(())
			}

			fn deserialize_column_range(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
				__bin_range: ::std::ops::Range<usize>,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#(#cursor_decls)*
				#cursor_opens
				#(#cursor_unwraps)*
				reader.collect_rows(__bin_range.len(), |__bin_row, reader| {
					::std::result::Result::Ok(#build_from_cursors)
				})
			}

			fn deserialize_column_par(
				reader: &mut #crate_path::BinReader<'_>,
				count: usize,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				#deser_par_body
			}
		}
	}
}

fn expand_empty_struct_columnar(
	crate_path: &Path,
	type_ident: &Ident,
	generics: &syn::Generics,
	kind: &StructKind,
	fields: &[StructField<'_>],
) -> TokenStream {
	let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
	let default_inits: Vec<_> = fields
		.iter()
		.map(|f| f.init(quote! { ::std::default::Default::default() }))
		.collect();
	let default_self = construct_self(kind, &default_inits);
	quote! {
		#[allow(unused_variables, unused_mut)]
		impl #impl_generics #crate_path::__private::ColumnarSequence for #type_ident #ty_generics #where_clause {
			fn serialize_column_items<__BinS: ::std::borrow::Borrow<Self>>(
				values: &[__BinS],
				with_len: bool,
				buffer: &mut ::std::vec::Vec<u8>,
			) {
				if with_len {
					#crate_path::__private::write_len(buffer, values.len());
				}
			}
			fn column_serialized_len<'__bin_a, __BinI>(
				_values: __BinI,
				_count: usize,
			) -> usize
			where
				Self: '__bin_a,
				__BinI: ::std::iter::Iterator<Item = &'__bin_a Self> + ::std::clone::Clone,
			{
				0
			}
			fn skip_column(
				_reader: &mut #crate_path::BinReader<'_>,
				_count: usize,
			) -> #crate_path::BinResult<()> {
				::std::result::Result::Ok(())
			}
			fn deserialize_column_range(
				_reader: &mut #crate_path::BinReader<'_>,
				_count: usize,
				range: ::std::ops::Range<usize>,
			) -> #crate_path::BinResult<::std::vec::Vec<Self>> {
				_reader.collect_rows(range.len(), |_, _| ::std::result::Result::Ok(#default_self))
			}
		}
	}
}
