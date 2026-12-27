//! Property-based tests of the reader and the emitter.

use std::io::{BufRead, Error, ErrorKind, Read};

use libyaml_safer::{
    Emitter, Encoding, Event, EventData, Parser, ScalarStyle, SequenceStyle, VersionDirective,
};
use proptest::{collection::vec, prelude::*, sample::select};

/// Gives out its input in chunks, with an interrupted read before each one.
struct Interrupted {
    data: Vec<u8>,
    pos: usize,
    chunk: usize,
    interrupt: bool,
}

impl BufRead for Interrupted {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if std::mem::take(&mut self.interrupt) {
            return Err(Error::from(ErrorKind::Interrupted));
        }
        let end = self.data.len().min(self.pos + self.chunk);
        Ok(&self.data[self.pos..end])
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
        self.interrupt = true;
    }
}

impl Read for Interrupted {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let available = self.fill_buf()?;
        let n = available.len().min(buf.len());
        buf[..n].copy_from_slice(&available[..n]);
        self.consume(n);
        Ok(n)
    }
}

fn encode(text: &str, encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Utf16Le => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        Encoding::Utf16Be => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        _ => text.as_bytes().to_vec(),
    }
}

/// The events in `text`, up to and including the first error's message.
fn events(text: &str, encoding: Encoding, chunk: usize) -> Vec<String> {
    let mut parser = Parser::new();
    parser.set_encoding(encoding);
    parser.set_input(Interrupted {
        data: encode(text, encoding),
        pos: 0,
        chunk,
        interrupt: true,
    });
    let mut events = Vec::new();
    for event in &mut parser {
        match event {
            Ok(event) => match event.data {
                EventData::StreamStart { .. } => {}
                data => events.push(format!("{data:?}")),
            },
            Err(error) => {
                events.push(error.to_string());
                break;
            }
        }
    }
    events
}

/// Fails once, then gives out its input.
struct FailsOnce<'a> {
    data: &'a [u8],
    failed: bool,
}

impl BufRead for FailsOnce<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if !std::mem::replace(&mut self.failed, true) {
            return Err(Error::from(ErrorKind::ConnectionReset));
        }
        Ok(self.data)
    }

    fn consume(&mut self, n: usize) {
        self.data = &self.data[n..];
    }
}

impl Read for FailsOnce<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.fill_buf()?;
        self.data.read(buf)
    }
}

#[test]
fn other_read_errors_are_not_retried() {
    for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        let mut parser = Parser::new();
        parser.set_encoding(encoding);
        parser.set_input(FailsOnce {
            data: &[],
            failed: false,
        });
        let result = parser.by_ref().collect::<Result<Vec<_>, _>>();
        assert!(result.is_err(), "{encoding:?}");
    }
}

#[test]
fn utf16_is_detected_by_its_bom() {
    for encoding in [Encoding::Utf16Le, Encoding::Utf16Be] {
        let mut parser = Parser::new();
        parser.set_input(std::io::Cursor::new(encode("\u{feff}[a, 😀]", encoding)));
        let scalars: Vec<_> = parser
            .filter_map(|event| match event.unwrap().data {
                EventData::Scalar { value, .. } => Some(value),
                _ => None,
            })
            .collect();
        assert_eq!(scalars, ["a", "😀"]);
    }
}

#[test]
fn unpaired_utf16_surrogates_are_errors() {
    for units in [
        [0x61, 0xd800, 0x62],
        [0x61, 0xdc00, 0x62],
        [0xd800, 0xd800, 0xdc00],
    ] {
        let mut parser = Parser::new();
        parser.set_encoding(Encoding::Utf16Le);
        let bytes: Vec<u8> = units.into_iter().flat_map(u16::to_le_bytes).collect();
        parser.set_input(std::io::Cursor::new(bytes));
        let error = parser.collect::<Result<Vec<_>, _>>().unwrap_err();
        assert!(error.to_string().contains("invalid UTF-16"), "{error}");
    }
}

/// `value` as a single-quoted document, folded like libyaml: a line ends at the
/// first lone space past `width`, and the next one is indented by two.
fn single_quoted(value: &str, width: usize) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut output = String::from("'");
    let mut column = 1;
    for (i, &ch) in chars.iter().enumerate() {
        let lone_space = ch == ' '
            && i > 0
            && chars[i - 1] != ' '
            && chars.get(i + 1).is_some_and(|&next| next != ' ');
        if lone_space && column > width {
            output.push_str("\n  ");
            column = 2;
        } else if ch == '\'' {
            output.push_str("''");
            column += 2;
        } else {
            output.push(ch);
            column += 1;
        }
    }
    output + "'\n"
}

/// Text made of YAML's indicators, line breaks and characters of every width.
fn yaml_text() -> impl Strategy<Value = String> {
    let pieces = [
        "a", "b1", " ", "  ", "\n", "- ", ": ", ",", "[", "]", "{", "}", "'", "\"", "#", "é", "中",
        "😀",
    ];
    vec(select(pieces.to_vec()), 0..30).prop_map(|pieces| pieces.concat())
}

proptest! {
    #[test]
    fn utf8_input_in_any_chunks(text in yaml_text(), chunk in 1usize..12) {
        prop_assert_eq!(
            events(&text, Encoding::Utf8, chunk),
            events(&text, Encoding::Utf8, usize::MAX / 2)
        );
    }

    #[test]
    fn utf16_input_one_byte_at_a_time(
        text in yaml_text(),
        encoding in select(&[Encoding::Utf16Le, Encoding::Utf16Be]),
    ) {
        prop_assert_eq!(
            events(&text, encoding, 1),
            events(&text, Encoding::Utf8, usize::MAX / 2)
        );
    }

    #[test]
    fn utf16_input_in_any_chunks(
        text in yaml_text(),
        encoding in select(&[Encoding::Utf16Le, Encoding::Utf16Be]),
        chunk in 1usize..200,
    ) {
        prop_assert_eq!(
            events(&text, encoding, chunk),
            events(&text, Encoding::Utf8, usize::MAX / 2)
        );
    }

    #[test]
    fn reader_errors_have_byte_offsets(
        text in vec(select(vec!["a", "é", "中", "😀"]), 0..20),
        encoding in select(vec![Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be]),
        chunk in 1usize..100,
    ) {
        let text = text.concat();
        let offset = encode(&text, encoding).len();
        let error = events(&(text + "\u{7}"), encoding, chunk).pop().unwrap();
        prop_assert!(error.contains(&format!("(offset {offset}, value 7)")), "{}", error);
    }

    #[test]
    fn quoted_scalars_round_trip(
        value in yaml_text(),
        style in select(&[ScalarStyle::SingleQuoted, ScalarStyle::DoubleQuoted]),
        width in 1i32..40,
        unicode in any::<bool>(),
    ) {
        let mut output = Vec::new();
        let mut emitter = Emitter::new();
        emitter.set_output_string(&mut output);
        emitter.set_width(width);
        emitter.set_unicode(unicode);
        for event in [
            Event::stream_start(Encoding::Utf8),
            Event::document_start(None, &[], true),
            Event::sequence_start(None, None, true, SequenceStyle::Block),
            Event::scalar(None, None, value.as_str(), false, true, style),
            Event::sequence_end(),
            Event::document_end(true),
            Event::stream_end(),
        ] {
            emitter.emit(event).unwrap();
        }
        drop(emitter);

        let mut parser = Parser::new();
        let mut input = output.as_slice();
        parser.set_input_string(&mut input);
        let parsed = parser
            .find_map(|event| match event.unwrap().data {
                EventData::Scalar { value, .. } => Some(value),
                _ => None,
            })
            .expect("a scalar");
        prop_assert_eq!(parsed, value, "{}", String::from_utf8_lossy(&output));
    }

    #[test]
    fn single_quoted_scalars_fold_past_the_width(
        value in vec(select(vec!["a", "word", " ", " ", "  ", "'", "é", "中"]), 1..30),
        width in 5usize..30,
    ) {
        let value = value.concat();
        let mut output = Vec::new();
        let mut emitter = Emitter::new();
        emitter.set_output_string(&mut output);
        emitter.set_width(width as i32);
        emitter.set_unicode(true);
        for event in [
            Event::stream_start(Encoding::Utf8),
            Event::document_start(None, &[], true),
            Event::scalar(None, None, value.as_str(), false, true, ScalarStyle::SingleQuoted),
            Event::document_end(true),
            Event::stream_end(),
        ] {
            emitter.emit(event).unwrap();
        }
        drop(emitter);
        prop_assert_eq!(String::from_utf8(output).unwrap(), single_quoted(&value, width));
    }

    #[test]
    fn only_yaml_1_1_and_1_2_directives_are_written(major in 0i32..4, minor in 0i32..4) {
        let mut output = Vec::new();
        let mut emitter = Emitter::new();
        emitter.set_output_string(&mut output);
        emitter.emit(Event::stream_start(Encoding::Utf8)).unwrap();
        let version = VersionDirective { major, minor };
        // The emitter looks one event past the start of a document.
        let result = emitter
            .emit(Event::document_start(Some(version), &[], false))
            .and_then(|()| {
                emitter.emit(Event::scalar(None, None, "a", true, true, ScalarStyle::Plain))
            });
        prop_assert_eq!(result.is_ok(), matches!((major, minor), (1, 1 | 2)));
    }
}
