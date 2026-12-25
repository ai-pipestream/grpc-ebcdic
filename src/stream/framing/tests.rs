// SPDX-License-Identifier: Apache-2.0

use super::{Blocks, Next, block_length, record_length};
use crate::error::ParseError;

/// The message of an `INVALID_ARGUMENT`.
fn invalid<T: std::fmt::Debug>(result: Result<T, ParseError>) -> String {
    match result {
        Err(ParseError::Invalid(message)) => message,
        other => panic!("expected an invalid argument, got {other:?}"),
    }
}

#[test]
fn a_record_word_gives_the_length_with_itself() {
    assert_eq!(record_length([0, 4, 0, 0], 0), Ok(4));
    assert_eq!(record_length([0x7f, 0xf8, 0, 0], 0), Ok(32760));
    assert_eq!(record_length([0xff, 0xff, 0, 0], 0), Ok(65535));
}

#[test]
fn bytes_that_are_no_record_word_are_refused_with_their_place() {
    for word in [[0, 0, 0, 0], [0, 3, 0, 0]] {
        let message = invalid(record_length(word, 17));
        assert!(message.contains("byte 17"), "{message}");
        assert!(message.contains("shorter than the word"), "{message}");
    }
    // Two EBCDIC letters and two digits read as a word.
    let message = invalid(record_length([0xc1, 0xc2, 0xf0, 0xf1], 0));
    assert!(message.contains("c1c2f0f1"), "{message}");
    assert!(message.contains("nor a segment code"), "{message}");
    let message = invalid(record_length([0, 8, 0, 1], 0));
    assert!(message.contains("nor a segment code"), "{message}");
}

#[test]
fn a_segment_of_a_spanned_record_is_not_implemented() {
    for code in 1..=3 {
        match record_length([0, 20, code, 0], 9) {
            Err(ParseError::Unsupported(message)) => {
                assert!(message.contains("spanned"), "{message}");
                assert!(message.contains("byte 9"), "{message}");
            }
            other => panic!("segment code {code}: {other:?}"),
        }
    }
}

#[test]
fn a_block_word_has_two_forms() {
    assert_eq!(block_length([0, 4, 0, 0], 0), Ok(4));
    assert_eq!(block_length([0x7f, 0xff, 0, 0], 0), Ok(32767));
    assert_eq!(block_length([0x80, 0x01, 0x00, 0x04], 0), Ok(65540));
    assert_eq!(block_length([0xff; 4], 0), Ok(0x7fff_ffff));
    assert!(invalid(block_length([0, 3, 0, 0], 5)).contains("byte 5"));
    assert!(invalid(block_length([0x80, 0, 0, 3], 0)).contains("shorter"));
    assert!(invalid(block_length([0, 9, 0, 1], 0)).contains("not zero"));
}

#[test]
fn a_block_is_walked_from_word_to_word() {
    let mut blocks = Blocks::default();
    assert_eq!(blocks.next(&[0, 14, 0], 0), Ok(Next::Wait));
    assert_eq!(blocks.next(&[0, 14, 0, 0], 0), Ok(Next::Skip(4)));
    assert_eq!(blocks.left(), 10);
    assert_eq!(blocks.next(&[0, 5, 0], 4), Ok(Next::Wait));
    assert_eq!(blocks.next(&[0, 5, 0, 0], 4), Ok(Next::Record));
    assert_eq!(blocks.check_record(10, 4), Ok(()));
    assert!(invalid(blocks.check_record(11, 4)).contains("10 left"));
    blocks.read_record(5);
    // Five bytes left: a word of zeros and one more byte are padding.
    assert_eq!(blocks.next(&[0, 0, 0, 0], 9), Ok(Next::Skip(4)));
    assert_eq!(blocks.next(&[], 13), Ok(Next::Wait));
    assert_eq!(blocks.next(&[0, 0, 9], 13), Ok(Next::Skip(1)));
    assert_eq!(blocks.left(), 0);
    // The next block begins there.
    assert_eq!(blocks.next(&[0, 9, 0, 0], 14), Ok(Next::Skip(4)));
}

#[test]
fn a_block_that_ends_in_something_else_is_refused() {
    let mut blocks = Blocks::default();
    assert_eq!(blocks.next(&[0, 7, 0, 0], 0), Ok(Next::Skip(4)));
    let message = invalid(blocks.next(&[0, 0xc1, 0, 0], 4));
    assert!(message.contains("byte 5 is 0xc1"), "{message}");
}
