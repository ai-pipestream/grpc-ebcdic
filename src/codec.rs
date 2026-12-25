// SPDX-License-Identifier: Apache-2.0

//! EBCDIC code pages: byte-to-Unicode decoding, and the reverse map the tests
//! and the worked README example use to author record bytes.
//!
//! There is no `encoding_rs` support for EBCDIC: it implements the encodings
//! the WHATWG spec lists, and none of them are EBCDIC. So the tables in
//! `src/codepages.rs` are the whole implementation. The seven oldest are those
//! of the Python codecs of the same name, which Docling's
//! `EbcdicDocumentBackend` decodes with, so the two agree byte for byte. The
//! others are IBM's own maps, as published with ICU.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::codepages::{self, CODE_PAGES};

/// Code page used when a request leaves `encoding` empty.
pub const DEFAULT_ENCODING: &str = "cp037";

/// One supported code page: its canonical name and its 256-entry table.
#[derive(Debug)]
pub(crate) struct CodePage {
    /// Canonical name, as echoed back in `LayoutInfo.encoding`.
    pub(crate) name: &'static str,
    /// Byte-to-scalar table; `codepages::UNDEFINED` marks an unassigned byte.
    pub(crate) table: &'static [u16; 256],
}

/// The IANA names that are not a number with a prefix, normalized. A number,
/// with or without a prefix, needs no entry (see [`number`]).
static ALIASES: &[(&str, u16)] = &[
    ("ebcdiccpus", 37),
    ("ebcdiccpca", 37),
    ("ebcdiccpwt", 37),
    ("ebcdiccpnl", 37),
    ("ebcdiccpdk", 277),
    ("ebcdiccpno", 277),
    ("ebcdiccpfi", 278),
    ("ebcdiccpse", 278),
    ("ebcdiccpit", 280),
    ("ebcdiccpes", 284),
    ("ebcdiccpgb", 285),
    ("ebcdiccpfr", 297),
    ("ebcdiccphe", 424),
    ("ebcdiccpbe", 500),
    ("ebcdiccpch", 500),
    ("ibmthai", 838),
    ("csibmthai", 838),
    ("ebcdiccproece", 870),
    ("ebcdiccpyu", 870),
    ("ebcdiccpis", 871),
    ("ebcdicgreek", 875),
    ("ebcdicuscanadaeuro", 1140),
    ("ebcdicus37+euro", 1140),
    ("ebcdicde273+euro", 1141),
    ("ebcdicdk277+euro", 1142),
    ("ebcdicno277+euro", 1142),
    ("ebcdicfi278+euro", 1143),
    ("ebcdicse278+euro", 1143),
    ("ebcdicit280+euro", 1144),
    ("ebcdices284+euro", 1145),
    ("ebcdicgb285+euro", 1146),
    ("ebcdicfr297+euro", 1147),
    ("ebcdicinternational500+euro", 1148),
    ("ebcdicis871+euro", 1149),
];

/// EBCDIC code pages that this build does not carry: every other page whose
/// table in ICU, in glibc or in Java has the blank at 0x40 and the digit 1 at
/// 0xF1. Many shift between one and two bytes for a character, which one table
/// of 256 cannot express. The host pages that hold only the two-byte half, whose
/// blank is 0x4040, are here too: 300, 4396, 16684 (also 20780), 834, 4930, 835,
/// 837 and 4933.
static NOT_CARRIED: &[u16] = &[
    38, 256, 274, 275, 281, 282, 286, 290, 293, 300, 420, 423, 425, 803, 833, 834, 835, 836, 837,
    880, 905, 918, 924, 930, 931, 933, 935, 937, 939, 1027, 1070, 1079, 1081, 1084, 1097, 1130,
    1132, 1137, 1159, 1164, 1165, 1166, 1364, 1371, 1377, 1388, 1390, 1399, 4396, 4517, 4899, 4930,
    4933, 4971, 5026, 5035, 5123, 5233, 5473, 5486, 5495, 8482, 8612, 9030, 9067, 9580, 12712,
    13121, 13124, 13218, 13676, 16684, 16804, 20780, 28709, 33058,
];

/// A resolved code page, ready to decode field bytes.
#[derive(Clone, Copy, Debug)]
pub struct Codec {
    /// The code page this codec decodes with.
    page: &'static CodePage,
}

/// Why a code page name or a run of bytes could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// The requested code page is not one this build carries.
    UnknownEncoding {
        /// The name exactly as the caller spelled it.
        requested: String,
    },
    /// An EBCDIC code page, but not one this build carries.
    NotCarried {
        /// The name exactly as the caller spelled it.
        requested: String,
    },
    /// A byte the code page leaves unassigned.
    UndefinedByte {
        /// Canonical name of the code page.
        encoding: &'static str,
        /// The offending byte.
        byte: u8,
        /// Its index within the field's bytes.
        index: usize,
    },
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownEncoding { requested } => write!(
                f,
                "unknown EBCDIC code page {requested:?}; this build carries {}",
                supported_encodings().join(", ")
            ),
            Self::NotCarried { requested } => write!(
                f,
                "the EBCDIC code page {requested:?} is not in this build; it carries {}",
                supported_encodings().join(", ")
            ),
            Self::UndefinedByte {
                encoding,
                byte,
                index,
            } => write!(
                f,
                "byte 0x{byte:02x} at index {index} is unassigned in {encoding}"
            ),
        }
    }
}

impl std::error::Error for CodecError {}

/// Canonical names of every code page this build can decode.
#[must_use]
pub fn supported_encodings() -> Vec<&'static str> {
    CODE_PAGES.iter().map(|page| page.name).collect()
}

/// Normalize a code page name for lookup: lowercase, and without the spacing
/// characters people sprinkle through CCSID spellings.
fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '-' | '_' | ' ' | '.'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// The number in a normalized name such as `cp037`, `ibm37`, `ccsid1141`,
/// `csibm1141` or `37`. IANA writes `IBM01141`, so zeros in front do not count.
fn number(name: &str) -> Option<u16> {
    let digits = ["csibm", "xibm", "ibm", "ccsid", "cp"]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .unwrap_or(name);
    // `parse` alone would take a sign.
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

impl Codec {
    /// Resolve a code page by name. An empty name selects [`DEFAULT_ENCODING`].
    ///
    /// # Errors
    ///
    /// [`CodecError::NotCarried`] for an EBCDIC code page that is not in this
    /// build, and [`CodecError::UnknownEncoding`] for any other name.
    pub fn resolve(name: &str) -> Result<Self, CodecError> {
        let wanted = if name.trim().is_empty() {
            DEFAULT_ENCODING
        } else {
            name.trim()
        };
        let key = normalize(wanted);
        let wanted_number = ALIASES
            .iter()
            .find(|(alias, _)| *alias == key)
            .map(|(_, number)| *number)
            .or_else(|| number(&key));
        let requested = wanted.to_string();
        let Some(wanted_number) = wanted_number else {
            // Such as `EBCDIC-AT-DE-A`: the name itself says what it is.
            return Err(if key.contains("ebcdic") {
                CodecError::NotCarried { requested }
            } else {
                CodecError::UnknownEncoding { requested }
            });
        };
        CODE_PAGES
            .iter()
            .find(|page| number(page.name) == Some(wanted_number))
            .map(|page| Self { page })
            .ok_or_else(|| {
                if NOT_CARRIED.contains(&wanted_number) {
                    CodecError::NotCarried { requested }
                } else {
                    CodecError::UnknownEncoding { requested }
                }
            })
    }

    /// Canonical name of the resolved code page.
    #[must_use]
    pub const fn name(self) -> &'static str {
        self.page.name
    }

    /// Decode field bytes into a Rust string.
    ///
    /// Strict, like Python's codecs and therefore like Docling: an unassigned
    /// byte is an error rather than a replacement character, because silently
    /// substituting U+FFFD into a mainframe account number is worse than
    /// refusing the record.
    ///
    /// # Errors
    ///
    /// [`CodecError::UndefinedByte`] on the first byte the code page does not
    /// assign.
    pub fn decode(self, bytes: &[u8]) -> Result<String, CodecError> {
        let mut out = String::with_capacity(bytes.len());
        for (index, &byte) in bytes.iter().enumerate() {
            let scalar = self.page.table[byte as usize];
            if scalar == codepages::UNDEFINED {
                return Err(CodecError::UndefinedByte {
                    encoding: self.page.name,
                    byte,
                    index,
                });
            }
            // Every table entry is a BMP scalar taken from a published map, so
            // it is never a surrogate and the conversion cannot fail.
            out.push(char::from_u32(u32::from(scalar)).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
        Ok(out)
    }

    /// Encode text back into this code page.
    ///
    /// Not on the decode path: the server never encodes anything, because
    /// record selectors are compared against *decoded* text exactly as Docling
    /// compares them. This exists so tests and the README example can author
    /// EBCDIC record bytes from readable literals instead of committing binary
    /// fixtures.
    ///
    /// # Errors
    ///
    /// Returns the first character with no representation in this code page.
    pub fn encode(self, text: &str) -> Result<Vec<u8>, char> {
        let reverse = self.reverse_map();
        text.chars()
            .map(|ch| {
                u16::try_from(u32::from(ch))
                    .ok()
                    .and_then(|scalar| reverse.get(&scalar).copied())
                    .ok_or(ch)
            })
            .collect()
    }

    /// The lazily built scalar-to-byte map for this code page.
    ///
    /// Built once per code page and cached. Where several bytes decode to the
    /// same scalar the lowest byte wins, which is arbitrary but stable.
    fn reverse_map(self) -> &'static HashMap<u16, u8> {
        static MAPS: OnceLock<Vec<HashMap<u16, u8>>> = OnceLock::new();
        let maps = MAPS.get_or_init(|| {
            CODE_PAGES
                .iter()
                .map(|page| {
                    let mut map = HashMap::with_capacity(256);
                    for (byte, &scalar) in page.table.iter().enumerate() {
                        if scalar != codepages::UNDEFINED {
                            map.entry(scalar)
                                .or_insert_with(|| u8::try_from(byte).unwrap_or(0));
                        }
                    }
                    map
                })
                .collect()
        });
        let index = CODE_PAGES
            .iter()
            .position(|page| std::ptr::eq(page, self.page))
            .unwrap_or(0);
        &maps[index]
    }
}

#[cfg(test)]
mod tests {
    use super::{Codec, CodecError};

    #[test]
    fn cp037_maps_the_invariant_characters() {
        let codec = Codec::resolve("cp037").expect("cp037 is carried");
        // The four anchors every EBCDIC layout depends on: space, the digits,
        // and both letter runs, which are not contiguous the way ASCII's are.
        assert_eq!(codec.decode(&[0x40]).unwrap(), " ");
        assert_eq!(codec.decode(&[0xf0, 0xf5, 0xf9]).unwrap(), "059");
        assert_eq!(codec.decode(&[0xc1, 0xc9, 0xd1, 0xe2]).unwrap(), "AIJS");
        assert_eq!(codec.decode(&[0x81, 0x89, 0x91, 0xa2]).unwrap(), "aijs");
    }

    #[test]
    fn cp037_and_cp500_disagree_where_they_are_known_to() {
        // The two code pages shuffle the same seven punctuation marks around
        // seven byte positions. Decoding with the wrong one of the pair
        // produces text that looks plausible and is wrong, which is why the
        // encoding is a request option and never a guess.
        let us = Codec::resolve("cp037").unwrap();
        let international = Codec::resolve("cp500").unwrap();
        for (byte, in_us, in_international) in [
            (0x4a_u8, "\u{a2}", "["),
            (0x4f, "|", "!"),
            (0x5a, "!", "]"),
            (0x5f, "\u{ac}", "^"),
            (0xb0, "^", "\u{a2}"),
            (0xba, "[", "\u{ac}"),
            (0xbb, "]", "|"),
        ] {
            assert_eq!(us.decode(&[byte]).unwrap(), in_us, "cp037 0x{byte:02x}");
            assert_eq!(
                international.decode(&[byte]).unwrap(),
                in_international,
                "cp500 0x{byte:02x}"
            );
        }
    }

    #[test]
    fn cp1140_is_cp037_with_a_euro() {
        let legacy = Codec::resolve("cp037").unwrap();
        let euro = Codec::resolve("cp1140").unwrap();
        assert_eq!(legacy.decode(&[0x9f]).unwrap(), "\u{a4}");
        assert_eq!(euro.decode(&[0x9f]).unwrap(), "\u{20ac}");
        // And identical everywhere else.
        for byte in 0u8..=255 {
            if byte != 0x9f {
                assert_eq!(
                    legacy.decode(&[byte]),
                    euro.decode(&[byte]),
                    "byte 0x{byte:02x}"
                );
            }
        }
    }

    #[test]
    fn names_are_resolved_through_aliases_and_spacing() {
        for spelling in [
            "cp037",
            "CP037",
            "IBM-037",
            "ibm037",
            "037",
            "  cp037  ",
            "ebcdic-cp-us",
        ] {
            assert_eq!(
                Codec::resolve(spelling).unwrap().name(),
                "cp037",
                "{spelling}"
            );
        }
        assert_eq!(Codec::resolve("").unwrap().name(), "cp037");
    }

    /// The characters that every EBCDIC layout depends on.
    #[test]
    fn every_code_page_has_the_invariant_characters() {
        let bytes: Vec<u8> = [
            0x40..=0x40,
            0xf0..=0xf9,
            0xc1..=0xc9,
            0xd1..=0xd9,
            0xe2..=0xe9,
        ]
        .into_iter()
        .flatten()
        .collect();
        let expected = " 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let names = super::supported_encodings();
        assert_eq!(names.len(), 37);
        for name in names {
            let codec = Codec::resolve(name).unwrap();
            assert_eq!(codec.name(), name);
            assert_eq!(codec.decode(&bytes).unwrap(), expected, "{name}");
        }
    }

    /// One place on every page where a neighbour in the list says otherwise.
    #[test]
    fn every_added_code_page_is_the_one_it_is_called() {
        for (name, byte, character) in [
            ("cp277", 0x5b, "\u{c5}"),
            ("cp278", 0x5b, "\u{c5}"),
            ("cp278", 0x7b, "\u{c4}"),
            ("cp280", 0x7b, "\u{a3}"),
            ("cp284", 0x7b, "\u{d1}"),
            ("cp285", 0x5b, "\u{a3}"),
            ("cp297", 0x7b, "\u{a3}"),
            ("cp297", 0xe0, "\u{e7}"),
            ("cp838", 0x42, "\u{e01}"),
            ("cp870", 0x9c, "\u{161}"),
            ("cp871", 0x7c, "\u{d0}"),
            ("cp1025", 0x77, "\u{430}"),
            ("cp1047", 0xad, "["),
            ("cp1047", 0xbd, "]"),
            ("cp1112", 0x42, "\u{161}"),
            ("cp1122", 0x8e, "\u{17e}"),
            ("cp1123", 0x43, "\u{491}"),
            ("cp1141", 0x9f, "\u{20ac}"),
            ("cp1141", 0x4a, "\u{c4}"),
            ("cp1142", 0x5a, "\u{20ac}"),
            ("cp1143", 0x5a, "\u{20ac}"),
            ("cp1144", 0x9f, "\u{20ac}"),
            ("cp1145", 0x9f, "\u{20ac}"),
            ("cp1146", 0x9f, "\u{20ac}"),
            ("cp1147", 0x9f, "\u{20ac}"),
            ("cp1148", 0x9f, "\u{20ac}"),
            ("cp1149", 0x9f, "\u{20ac}"),
            ("cp1153", 0x9f, "\u{20ac}"),
            ("cp1154", 0xe1, "\u{20ac}"),
            ("cp1155", 0x9f, "\u{20ac}"),
            ("cp1156", 0x9f, "\u{20ac}"),
            ("cp1157", 0x5a, "\u{20ac}"),
            ("cp1158", 0xe1, "\u{20ac}"),
            ("cp1160", 0xfe, "\u{20ac}"),
        ] {
            let codec = Codec::resolve(name).unwrap();
            assert_eq!(
                codec.decode(&[byte]).unwrap(),
                character,
                "{name} 0x{byte:02x}"
            );
        }
    }

    #[test]
    fn a_number_is_found_however_it_is_written() {
        for (spelling, name) in [
            ("1141", "cp1141"),
            ("IBM01141", "cp1141"),
            ("csIBM01141", "cp1141"),
            ("CCSID 1141", "cp1141"),
            ("ebcdic-de-273+euro", "cp1141"),
            ("cp37", "cp037"),
            ("ibm-1047", "cp1047"),
            ("ebcdic-cp-gb", "cp285"),
            ("IBM-Thai", "cp838"),
        ] {
            assert_eq!(Codec::resolve(spelling).unwrap().name(), name, "{spelling}");
        }
        for name in [
            "cp", "+37", "cp-1", "0", "cp1252", "99999999", "ibmcp037", "latin1",
            // Lao and Thai pages that extend ASCII.
            "cp1133", "cp1161",
        ] {
            assert!(
                matches!(
                    Codec::resolve(name),
                    Err(CodecError::UnknownEncoding { requested }) if requested == name
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn an_ebcdic_code_page_that_is_not_carried_is_told_from_no_code_page() {
        for name in [
            "cp939",
            "IBM-930",
            // Two bytes for every character.
            "cp300",
            "x-IBM300",
            "IBM-834",
            "835",
            "cp837",
            "ibm-16684",
            "cp20780",
            "1399",
            "cp274",
            "cp1137",
            "IBM038",
            "csEBCDICATDEA",
            "EBCDIC-BE",
        ] {
            let error = Codec::resolve(name).unwrap_err();
            assert!(
                matches!(&error, CodecError::NotCarried { requested } if requested == name),
                "{error:?}"
            );
            assert!(error.to_string().contains("cp1047"), "{error}");
        }
    }

    #[test]
    fn an_unknown_code_page_is_named_in_the_error() {
        let err = Codec::resolve("utf-8").unwrap_err();
        assert!(matches!(&err, CodecError::UnknownEncoding { requested } if requested == "utf-8"));
        assert!(
            err.to_string().contains("cp1140"),
            "the error lists what is available"
        );
    }

    #[test]
    fn an_unassigned_byte_is_an_error_not_a_replacement_character() {
        // cp424 (Hebrew) leaves 38 bytes unassigned; cp037 assigns all 256.
        let hebrew = Codec::resolve("cp424").unwrap();
        let err = hebrew.decode(&[0xc1, 0x70]).unwrap_err();
        assert!(
            matches!(
                err,
                CodecError::UndefinedByte {
                    byte: 0x70,
                    index: 1,
                    ..
                }
            ),
            "{err:?}"
        );
        for byte in 0u8..=255 {
            assert!(
                Codec::resolve("cp037").unwrap().decode(&[byte]).is_ok(),
                "0x{byte:02x}"
            );
        }
    }

    #[test]
    fn encode_round_trips_through_decode() {
        for name in ["cp037", "cp500", "cp1140"] {
            let codec = Codec::resolve(name).unwrap();
            let text = "ACCT-0042 Jones, R.  ";
            let bytes = codec.encode(text).expect("all ASCII is representable");
            assert_eq!(codec.decode(&bytes).unwrap(), text, "{name}");
        }
    }

    #[test]
    fn encode_reports_the_character_it_cannot_represent() {
        let codec = Codec::resolve("cp037").unwrap();
        assert_eq!(codec.encode("\u{1f600}"), Err('\u{1f600}'));
    }
}
