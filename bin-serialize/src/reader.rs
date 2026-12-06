use crate::{BinError, BinResult};

pub struct BinReader<'a> {
	bytes: &'a [u8],
	cursor: usize,
}

impl<'a> BinReader<'a> {
	pub fn new(bytes: &'a [u8]) -> Self {
		Self { bytes, cursor: 0 }
	}

	pub fn remaining(&self) -> usize {
		self.bytes.len().saturating_sub(self.cursor)
	}

	pub fn bytes(&self) -> &'a [u8] {
		self.bytes
	}

	pub fn position(&self) -> usize {
		self.cursor
	}

	pub fn is_empty(&self) -> bool {
		self.cursor == self.bytes.len()
	}

	pub fn read_exact(&mut self, len: usize) -> BinResult<&'a [u8]> {
		let remaining = self.remaining();
		if remaining < len {
			return Err(BinError::UnexpectedEof {
				needed: len,
				remaining,
			});
		}
		let start = self.cursor;
		self.cursor += len;
		Ok(&self.bytes[start..self.cursor])
	}

	pub fn skip(&mut self, len: usize) -> BinResult<()> {
		self.read_exact(len)?;
		Ok(())
	}
}
