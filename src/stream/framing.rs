// SPDX-License-Identifier: Apache-2.0

//! The descriptor words a mainframe puts in front of variable-length records.
//!
//! A record descriptor word (RDW) is four bytes ahead of a record, a block
//! descriptor word (BDW) is four bytes ahead of a block of such records. Both
//! begin with the length of what follows, their own four bytes included.

use crate::error::ParseError;

/// Width of a record or block descriptor word.
pub(super) const DESCRIPTOR_BYTES: usize = 4;

/// Read a record descriptor word and return the record's length, the word
/// included.
///
/// # Errors
///
/// [`ParseError::Unsupported`] for a segment of a spanned record,
/// [`ParseError::Invalid`] for a word that is not a descriptor word.
pub(super) fn record_length(word: [u8; DESCRIPTOR_BYTES], at: u64) -> Result<usize, ParseError> {
    let [high, low, segment, reserved] = word;
    let length = usize::from(u16::from_be_bytes([high, low]));
    let problem = if length < DESCRIPTOR_BYTES {
        "its length is shorter than the word itself"
    } else if reserved != 0 || segment > 3 {
        "its last two bytes are neither zero nor a segment code"
    } else if segment != 0 {
        return Err(ParseError::unsupported(format!(
            "the record at byte {at} is one segment of a spanned record (segment code \
             {segment}); this build does not put segments together"
        )));
    } else {
        return Ok(length);
    };
    Err(ParseError::invalid(format!(
        "no record descriptor word at byte {at}: found {}, and {problem}",
        hex(word)
    )))
}

/// Where the walk is within the blocks of a blocked file.
#[derive(Debug, Default)]
pub(super) struct Blocks {
    /// Bytes of the current block still to read; zero ahead of a block.
    left: u64,
    /// Whether the rest of the current block is padding.
    padding: bool,
}

/// What stands at the front of the unread input of a blocked file.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    /// A record descriptor word.
    Record,
    /// This many bytes to step over, and then look again.
    Skip(usize),
    /// Too few bytes to tell.
    Wait,
}

impl Blocks {
    /// Look at the front of the unread input, `pending`, which starts at byte
    /// `at`, and take note of the bytes to step over.
    ///
    /// # Errors
    ///
    /// [`ParseError::Invalid`] for a block descriptor word that is not one,
    /// and for the end of a block that is neither a record nor zeros.
    pub(super) fn next(&mut self, pending: &[u8], at: u64) -> Result<Next, ParseError> {
        let word = pending.first_chunk::<DESCRIPTOR_BYTES>().copied();
        if self.left == 0 {
            let Some(word) = word else {
                return Ok(Next::Wait);
            };
            self.left = block_length(word, at)? - DESCRIPTOR_BYTES as u64;
            self.padding = false;
            return Ok(Next::Skip(DESCRIPTOR_BYTES));
        }
        if !self.padding {
            if self.left >= DESCRIPTOR_BYTES as u64 {
                match word {
                    None => return Ok(Next::Wait),
                    Some(word) if word != [0; DESCRIPTOR_BYTES] => return Ok(Next::Record),
                    Some(_) => {}
                }
            }
            self.padding = true;
        }
        let here = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(pending.len());
        if here == 0 {
            return Ok(Next::Wait);
        }
        if let Some(offset) = pending[..here].iter().position(|&byte| byte != 0) {
            return Err(ParseError::invalid(format!(
                "the block ends with bytes that are neither a record nor zeros: byte {} is \
                 {:#04x}",
                at + offset as u64,
                pending[offset]
            )));
        }
        self.left -= here as u64;
        Ok(Next::Skip(here))
    }

    /// Check that a record of `length` bytes at byte `at` ends within its
    /// block.
    ///
    /// # Errors
    ///
    /// [`ParseError::Invalid`] when it does not.
    pub(super) fn check_record(&self, length: usize, at: u64) -> Result<(), ParseError> {
        if length as u64 > self.left {
            return Err(ParseError::invalid(format!(
                "the record at byte {at} says it has {length} bytes, and its block has {} left",
                self.left
            )));
        }
        Ok(())
    }

    /// Check that the block has room for a record's prefix of `size` bytes at
    /// byte `at`, which is then read from this block and not from the next.
    ///
    /// # Errors
    ///
    /// [`ParseError::Invalid`] when it has not.
    pub(super) fn check_prefix(&self, size: usize, at: u64) -> Result<(), ParseError> {
        if size as u64 > self.left {
            return Err(ParseError::invalid(format!(
                "the record at byte {at} needs {size} bytes in front of its fields, and its block \
                 has {} left",
                self.left
            )));
        }
        Ok(())
    }

    /// Note that a record of `length` bytes was read.
    pub(super) const fn read_record(&mut self, length: usize) {
        self.left -= length as u64;
    }

    /// Bytes that the current block still says it has.
    pub(super) const fn left(&self) -> u64 {
        self.left
    }
}

/// Read a block descriptor word and return the block's length, the word
/// included. The first bit tells the two forms apart: clear for a 15-bit
/// length and two zero bytes, set for a 31-bit length (a large block).
fn block_length(word: [u8; DESCRIPTOR_BYTES], at: u64) -> Result<u64, ParseError> {
    let value = u32::from_be_bytes(word);
    let (length, spare) = if value >> 31 == 1 {
        (value & 0x7fff_ffff, 0)
    } else {
        (value >> 16, value & 0xffff)
    };
    if length < 4 || spare != 0 {
        return Err(ParseError::invalid(format!(
            "no block descriptor word at byte {at}: found {}, and {}",
            hex(word),
            if spare == 0 {
                "its length is shorter than the word itself"
            } else {
                "its last two bytes are not zero"
            }
        )));
    }
    Ok(u64::from(length))
}

/// The four bytes as the eight digits a hex dump shows.
fn hex(word: [u8; DESCRIPTOR_BYTES]) -> String {
    format!("{:08x}", u32::from_be_bytes(word))
}

#[cfg(test)]
mod tests;
